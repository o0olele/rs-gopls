use std::borrow::Cow;
use std::collections::HashSet;

use lsp_types::{CompletionItemKind, Range};
use tree_sitter::Node;

use crate::semantic::completion::render::{Description, describe_with_docs};
use crate::semantic::hover::{projected_package_documentation, projected_signature};
use crate::semantic::source::node_text;
use crate::symbols::{
    WorkspaceSymbolProjection, collect_workspace_symbol_projection, named_type_name,
};

use super::declarations::ARC_HEADER;
use super::*;

const PRESENTATION_ENTRIES: usize = 1024;
const PRESENTATION_BYTES: usize = 32 * 1024 * 1024;
type PresentationFlight = Flight<Arc<SharedPresentation>>;

pub(super) struct PresentationCache {
    cached: Lru<ContentKey, Arc<SharedPresentation>>,
    loading: HashMap<ContentKey, Arc<PresentationFlight>>,
}

impl Default for PresentationCache {
    fn default() -> Self {
        Self {
            cached: Lru::new(PRESENTATION_ENTRIES, PRESENTATION_BYTES),
            loading: HashMap::new(),
        }
    }
}

impl PresentationCache {
    pub(super) fn request(
        &mut self,
        key: &ContentKey,
        wake: &Sender<()>,
        reserve: impl FnOnce() -> Result<(), SharedLoadPending>,
    ) -> SourceRequest<Arc<SharedPresentation>> {
        if let Some(presentation) = self.cached.get(key) {
            return SourceRequest::Cached(presentation.clone());
        }
        if let Some(flight) = self.loading.get(key) {
            return SourceRequest::Join(flight.clone());
        }
        if self.loading.len() >= SOURCE_FLIGHTS {
            let flight = self.loading.values().next().expect("active display flight");
            return SourceRequest::Busy(SharedLoadPending::new(flight.finished.clone()));
        }
        if let Err(pending) = reserve() {
            return SourceRequest::Busy(pending);
        }
        let flight = Arc::new(Flight::traced(wake, Artifact::Presentation));
        self.loading.insert(key.clone(), flight.clone());
        SourceRequest::Produce(flight)
    }

    fn finish(
        &mut self,
        key: ContentKey,
        result: Result<Arc<SharedPresentation>>,
    ) -> Retired<Arc<SharedPresentation>> {
        let flight = self
            .loading
            .remove(&key)
            .expect("registered display flight");
        let retired = match &result {
            Ok(display) => {
                let weight = display.cache_weight() + key.text.capacity();
                self.cached.insert(key, display.clone(), weight)
            }
            Err(_) => Retired::empty(),
        };
        flight.finish(result);
        retired
    }
}

impl SharedDiskCache {
    #[cfg(test)]
    pub(in crate::semantic) fn clear_presentation_cache(&self) {
        let mut presentation = self.presentation.lock().unwrap();
        let retired = std::mem::replace(
            &mut presentation.cached,
            Lru::new(PRESENTATION_ENTRIES, PRESENTATION_BYTES),
        );
        drop(presentation);
        drop(retired);
    }

    pub(in crate::semantic) fn can_document_presentation(
        &self,
        text: &NavigationText,
        display: &SharedPresentation,
        foreground: bool,
    ) -> Result<bool> {
        if !display.recovered_without_ast {
            return Ok(true);
        }
        // Documentation-only requests have historically consumed recovery
        // declarations only after a semantic or full syntax request built them.
        let key = ContentKey::new(text);
        let parsed = if foreground {
            self.parsed.foreground()?
        } else {
            self.parsed.lock().unwrap()
        };
        Ok(parsed.cached.peek(&key).is_some() || parsed.declarations.peek(&key).is_some())
    }

    pub(in crate::semantic) fn source_presentation(
        &self,
        source: &IndexedSource,
        parser: &mut Parser,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Arc<SharedPresentation>> {
        let key = Self::presentation_source_key(source);
        self.project_presentation(parser, &source.path, &key, Some(source), cancelled)
    }

    pub(in crate::semantic) fn presentation_snapshot(
        &self,
        parser: &mut Parser,
        path: &Path,
        text: &NavigationText,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Arc<SharedPresentation>> {
        self.project_presentation(parser, path, &ContentKey::new(text), None, cancelled)
    }

    pub(super) fn presentation_source_key(source: &IndexedSource) -> ContentKey {
        let overlay_syntax = source.document_version.map(|_| source.syntax_revision);
        ContentKey {
            fingerprint: overlay_syntax.map_or_else(|| source.fingerprint(), |_| 0),
            text: source.text.clone(),
            overlay_syntax,
        }
    }

    fn project_presentation(
        &self,
        parser: &mut Parser,
        path: &Path,
        key: &ContentKey,
        overlay: Option<&IndexedSource>,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Arc<SharedPresentation>> {
        loop {
            check_cancelled(cancelled.unwrap_or(&SHARED_LOAD))?;
            let mut slot = None;
            let request = self
                .presentation
                .lock()
                .unwrap()
                .request(key, &self.wake.0, || self.reserve_for(cancelled, &mut slot));
            request.trace(Artifact::Presentation);
            match request {
                SourceRequest::Cached(display) => return Ok(display),
                SourceRequest::Join(flight) => return flight.wait(cancelled),
                SourceRequest::Produce(flight) => {
                    let job = self.presentation_job(path, key, overlay, flight.trace);
                    if let Some(slot) = slot {
                        slot.submit_traced(flight.trace, Box::new(job))?;
                    } else {
                        job(parser);
                    }
                    return flight.wait(cancelled);
                }
                SourceRequest::Busy(pending) => pending.wait_for_slot(cancelled)?,
            }
        }
    }

    pub(super) fn presentation_job(
        &self,
        path: &Path,
        key: &ContentKey,
        overlay: Option<&IndexedSource>,
        trace: Option<FlightTrace>,
    ) -> impl FnOnce(&mut Parser) + Send + 'static + use<> {
        let cache = self.clone();
        let path = path.to_owned();
        let key = key.clone();
        let overlay = overlay.map(IndexedSource::revision);
        let abort = AbortOnDrop(Some({
            let cache = cache.presentation.clone();
            let key = key.clone();
            move || {
                let mut cache = cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(flight) = cache.loading.remove(&key) {
                    flight.finish(Err(anyhow::anyhow!("Go declaration display aborted")));
                }
            }
        }));
        move |parser| {
            let mut abort = abort;
            let result = cache.build_presentation(parser, &path, &key, overlay, trace);
            let retired = cache.presentation.lock().unwrap().finish(key, result);
            abort.0.take();
            retired.report(CacheKind::Presentation);
        }
    }

    fn build_presentation(
        &self,
        parser: &mut Parser,
        path: &Path,
        key: &ContentKey,
        overlay: Option<IndexedSourceRevision>,
        trace: Option<FlightTrace>,
    ) -> Result<Arc<SharedPresentation>> {
        let full = overlay.or_else(|| {
            self.parsed
                .lock()
                .unwrap()
                .cached
                .get(key)
                .map(|source| source.as_ref().clone())
        });
        let (source, recovered_without_ast) = match full {
            Some(source) => (source.into_indexed(), false),
            None => {
                let (source, recovered) = trace::measure(trace, FlightPhase::Parse, None, || {
                    if let Some(bodies) = scan_function_bodies(&key.text)
                        && let Some(source) = Source::try_parse_dependency_declarations(
                            parser,
                            path,
                            key.text.clone(),
                            &bodies,
                            &SHARED_LOAD,
                        )?
                        && has_reliable_package_scope(source.tree.root_node(), Some(&SHARED_LOAD))?
                    {
                        return Ok((source, false));
                    }
                    Source::parse_cancellable(parser, path, key.text.clone(), &SHARED_LOAD)
                        .map(|source| (source, true))
                })?;
                let source = IndexedSource::new(source, None);
                let index = self
                    .parsed
                    .lock()
                    .unwrap()
                    .declarations
                    .peek(key)
                    .map(|cached| cached.declarations().index.clone());
                if let Some(index) = index {
                    source.remember_file_index(index);
                }
                (source, recovered)
            }
        };
        trace::measure(trace, FlightPhase::Index, None, || {
            #[cfg(test)]
            self.test_event(&path_key(path), CacheEvent::PresentationBuild);
            let mut display = SharedPresentation::collect(&source, &SHARED_LOAD)?;
            display.recovered_without_ast = recovered_without_ast;
            Ok(Arc::new(display))
        })
    }
}

pub(in crate::semantic) struct SharedPresentation {
    pub(in crate::semantic) workspace_symbols: Arc<WorkspaceSymbolProjection>,
    pub(in crate::semantic) presentation: HashMap<Range, DeclPresentation>,
    pub(in crate::semantic) package_doc: Option<(Arc<str>, Arc<str>)>,
    cache_weight: usize,
    recovered_without_ast: bool,
}

pub(in crate::semantic) struct DeclPresentation {
    pub(in crate::semantic) documentation: Option<Arc<str>>,
    hover: Option<HoverSignature>,
    kind_override: Option<CompletionItemKind>,
    detail: Option<Box<str>>,
    label_suffix: Option<Box<str>>,
    deprecated: bool,
    has_parameters: bool,
}

enum HoverSignature {
    CompletionDetail,
    Separate(Box<str>),
}

impl DeclPresentation {
    pub(in crate::semantic) fn hover(&self) -> Option<(&str, &str)> {
        let signature = match self.hover.as_ref()? {
            HoverSignature::CompletionDetail => self.detail.as_deref()?,
            HoverSignature::Separate(signature) => signature,
        };
        Some((signature, self.documentation.as_deref().unwrap_or_default()))
    }

    pub(in crate::semantic) fn description(
        &self,
        default_kind: CompletionItemKind,
        detect_deprecation: bool,
    ) -> Description {
        Description {
            kind: self.kind_override.unwrap_or(default_kind),
            detail: self.detail.as_deref().map(str::to_owned),
            label_suffix: self.label_suffix.as_deref().map(str::to_owned),
            deprecated: detect_deprecation && self.deprecated,
            has_parameters: self.has_parameters,
        }
    }
}

impl SharedPresentation {
    pub(super) fn collect(source: &IndexedSource, cancelled: &AtomicBool) -> Result<Self> {
        let index = source.declaration_index(cancelled)?;
        let root = source.tree.root_node();
        let workspace_symbols =
            collect_workspace_symbol_projection(&source.tree, &source.text, cancelled, |offset| {
                source.lines.position(&source.text, offset)
            })?;
        let mut presentation = HashMap::new();
        let mut docs = HashSet::<Arc<str>>::new();
        let mut intern_doc = |documentation: String| {
            if documentation.is_empty() {
                None
            } else if let Some(existing) = docs.get(documentation.as_str()) {
                Some(existing.clone())
            } else {
                let documentation: Arc<str> = documentation.into();
                docs.insert(documentation.clone());
                Some(documentation)
            }
        };
        let package_doc = projected_package_documentation(source)
            .and_then(|(name, doc)| Some((Arc::from(name), intern_doc(doc)?)));
        let mut project = |range, name: &str| {
            let std::collections::hash_map::Entry::Vacant(entry) = presentation.entry(range) else {
                return;
            };
            let default_kind = CompletionItemKind::TEXT;
            let (description, documentation) =
                describe_with_docs(source, range, name, default_kind);
            let documentation = intern_doc(documentation);
            let hover = projected_signature(source, range, description.detail.as_deref()).map(
                |signature| match signature {
                    Cow::Borrowed(_) => HoverSignature::CompletionDetail,
                    Cow::Owned(signature) if description.detail.as_deref() == Some(&signature) => {
                        HoverSignature::CompletionDetail
                    }
                    Cow::Owned(signature) => HoverSignature::Separate(signature.into_boxed_str()),
                },
            );
            entry.insert(DeclPresentation {
                documentation,
                hover,
                kind_override: (description.kind != default_kind).then_some(description.kind),
                detail: description.detail.map(String::into_boxed_str),
                label_suffix: description.label_suffix.map(String::into_boxed_str),
                deprecated: description.deprecated,
                has_parameters: description.has_parameters,
            });
        };
        for (name, symbol) in index.symbols.declarations().chain(index.symbols.members()) {
            check_cancelled(cancelled)?;
            project(symbol.range, name);
        }
        collect_member_names(root, cancelled, |name| {
            project(source.range(name), node_text(name, &source.text));
        })?;

        let mut display = Self {
            workspace_symbols: Arc::new(workspace_symbols),
            presentation,
            package_doc,
            cache_weight: 0,
            recovered_without_ast: false,
        };
        display.cache_weight = display.measure(docs.iter().map(|doc| doc.len() + ARC_HEADER).sum());
        check_cancelled(cancelled)?;
        Ok(display)
    }

    pub(super) fn cache_weight(&self) -> usize {
        self.cache_weight
    }

    fn measure(&self, documentation_weight: usize) -> usize {
        size_of::<Self>()
            + ARC_HEADER
            + size_of::<WorkspaceSymbolProjection>()
            + ARC_HEADER
            + self.workspace_symbols.heap_weight()
            + (self.presentation.capacity() * 8).div_ceil(7)
                * (size_of::<(Range, DeclPresentation)>() + 1)
            + self
                .presentation
                .values()
                .map(|presentation| {
                    presentation
                        .detail
                        .as_ref()
                        .map_or(0, |detail| detail.len())
                        + presentation
                            .label_suffix
                            .as_ref()
                            .map_or(0, |suffix| suffix.len())
                        + presentation.hover.as_ref().map_or(0, |hover| match hover {
                            HoverSignature::CompletionDetail => 0,
                            HoverSignature::Separate(signature) => signature.len(),
                        })
                })
                .sum::<usize>()
            + documentation_weight
            + self
                .package_doc
                .as_ref()
                .map_or(0, |(name, _)| name.len() + ARC_HEADER)
    }
}

// Fields and methods inside anonymous types are referenced by their selection
// ranges, but do not have an entry in the file's named receiver index.
fn collect_member_names<'tree>(
    root: Node<'tree>,
    cancelled: &AtomicBool,
    mut member: impl FnMut(Node<'tree>),
) -> Result<()> {
    let mut cursor = root.walk();
    loop {
        check_cancelled(cancelled)?;
        let node = cursor.node();
        if matches!(node.kind(), "field_declaration" | "method_elem") {
            let mut names_cursor = node.walk();
            let mut names = node
                .children_by_field_name("name", &mut names_cursor)
                .peekable();
            if names.peek().is_some() {
                for name in names {
                    member(name);
                }
            } else if node.kind() == "field_declaration"
                && let Some(name) = node.child_by_field_name("type").and_then(named_type_name)
            {
                member(name);
            }
        }
        if node.kind() != "block" && cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestProject;

    #[test]
    fn core_load_defers_display_and_concurrent_subscribers_share_it() {
        let project = TestProject::new();
        let file = project.write(
            "sample.go",
            "// Package sample has documentation.\npackage sample\n\
             // Value has documentation.\nvar Value int\n",
        );
        let cache = SharedDiskCache::default();
        let mut parser = super::super::tests::parser();
        let prepared = cache
            .load_declarations(&mut parser, &file, None, None, None)
            .unwrap();
        let range = prepared
            .declarations
            .index
            .symbols
            .declaration("Value")
            .unwrap()
            .range;
        let text = prepared.text.unwrap();
        let key = ContentKey::new(&text);

        let flight = {
            let mut pool = cache.presentation.lock().unwrap();
            assert!(pool.cached.peek(&key).is_none());
            let SourceRequest::Produce(flight) = pool.request(&key, &cache.wake.0, || Ok(()))
            else {
                panic!("first display request must produce");
            };
            let SourceRequest::Join(waiter) =
                pool.request(&key, &cache.wake.0, || panic!("no slot needed to join"))
            else {
                panic!("concurrent display request must join");
            };
            assert!(Arc::ptr_eq(&flight, &waiter));
            flight
        };
        cache.presentation_job(&file, &key, None, flight.trace)(&mut parser);
        let display = flight.wait(None).unwrap();
        let cached = cache
            .presentation_snapshot(&mut parser, &file, &text, None)
            .unwrap();
        assert!(Arc::ptr_eq(&display, &cached));
        assert_eq!(
            display.package_doc.as_ref().unwrap().1.as_ref(),
            "Package sample has documentation."
        );
        assert_eq!(
            display.presentation[&range].hover(),
            Some(("var Value int", "Value has documentation."))
        );
        assert!(Arc::ptr_eq(
            &prepared.declarations,
            &cache.cached_declarations(&text).unwrap()
        ));
    }

    #[test]
    fn display_pool_evicts_only_oldest_entries_under_both_limits() {
        let project = TestProject::new();
        let files = ["a.go", "b.go", "c.go"]
            .map(|name| project.write(name, &format!("package sample\nvar {} int\n", &name[..1])));
        let mut parser = super::super::tests::parser();
        let cache = SharedDiskCache::default();
        let texts = files
            .each_ref()
            .map(|file| cache.read(file, None, None).unwrap());
        let keys = texts.each_ref().map(ContentKey::new);

        let display = cache
            .presentation_snapshot(&mut parser, &files[0], &texts[0], None)
            .unwrap();
        let weight = display.cache_weight() + keys[0].text.capacity();
        for (entries, bytes) in [(2, usize::MAX), (usize::MAX, 2 * weight)] {
            cache.presentation.lock().unwrap().cached = Lru::new(entries, bytes);
            for ordinal in [0, 1, 0, 2] {
                cache
                    .presentation_snapshot(&mut parser, &files[ordinal], &texts[ordinal], None)
                    .unwrap();
            }
            let pool = cache.presentation.lock().unwrap();
            assert!(pool.cached.peek(&keys[0]).is_some());
            assert!(pool.cached.peek(&keys[1]).is_none());
            assert!(pool.cached.peek(&keys[2]).is_some());
            assert_eq!(pool.cached.bytes, 2 * weight);
        }

        cache.presentation.lock().unwrap().cached = Lru::new(2, weight - 1);
        let delivered = cache
            .presentation_snapshot(&mut parser, &files[0], &texts[0], None)
            .unwrap();
        assert_eq!(delivered.workspace_symbols, display.workspace_symbols);
        assert!(
            cache
                .presentation
                .lock()
                .unwrap()
                .cached
                .peek(&keys[0])
                .is_none()
        );
    }

    #[test]
    fn docs_only_keeps_the_full_recovery_requirement_for_malformed_source() {
        let project = TestProject::new();
        let file = project.write(
            "sample.go",
            "package sample\nvar =\n\n// Show is documented.\nvar Show int\n",
        );
        let cache = SharedDiskCache::default();
        let mut parser = super::super::tests::parser();
        let text = cache.read(&file, None, None).unwrap();
        let display = cache
            .presentation_snapshot(&mut parser, &file, &text, None)
            .unwrap();
        assert!(
            !cache
                .can_document_presentation(&text, &display, false)
                .unwrap()
        );

        cache
            .load_declarations(&mut parser, &file, Some(text.clone()), None, None)
            .unwrap();
        assert!(
            cache
                .can_document_presentation(&text, &display, false)
                .unwrap()
        );
    }
}
