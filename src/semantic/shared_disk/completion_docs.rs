//! Disk documentation for one verified completion target. These products
//! deliberately cannot be used as a full AST, FileIndex or presentation.
use std::rc::Rc;

use lsp_types::Range;
use tree_sitter::Tree;

use super::*;
use crate::semantic::completion::exports::{Locator, RequestLocator};
use crate::semantic::{completion::render::target_documentation, source::LineIndex};
use crate::telemetry::CompletionDocPath as Route;

#[cfg(test)]
mod tests;

const DOC_BYTES: usize = 2 * 1024 * 1024;
const SYNTAX_BYTES: usize = 80 * 1024 * 1024 - locators::BYTES;

// DiskSourceRev already includes the normalized file path, observation and
// fingerprint. Never keep a ContentKey (and thus the entire String) here.
pub(super) type DocKey = (DiskSourceRev, Range);

struct Syntax {
    tree: Tree,
    lines: LineIndex,
}

type Fallback = Arc<OnceLock<(Arc<Syntax>, bool)>>;

/// Owned by one EagerDocs::fill, after the revision has been validated.
/// A recovered or oversized tree can be reused here without LRU admission.
pub(in crate::semantic) struct EagerFileDocs {
    request: Option<RequestLocator>,
    fallback: Fallback,
}

impl EagerFileDocs {
    pub(in crate::semantic) fn new(request: Option<RequestLocator>) -> Self {
        Self {
            request,
            fallback: Arc::default(),
        }
    }
}

impl Syntax {
    fn new(source: &Source) -> Self {
        Self {
            tree: source.tree.clone(),
            lines: source.lines.clone(),
        }
    }
}

#[derive(Clone)]
pub(super) struct Doc {
    pub(super) value: Option<Arc<str>>,
    route: Route,
    recovered: bool,
    confirmed: bool,
}

impl Doc {
    fn cached(value: Option<Arc<str>>, route: Route) -> Self {
        Self {
            value,
            route,
            recovered: false,
            confirmed: false,
        }
    }
}

pub(super) struct DocCache {
    docs: Lru<DocKey, Option<Arc<str>>>,
    syntax: Lru<DiskSourceRev, Arc<Syntax>>,
    loading: HashMap<DiskSourceRev, (Range, Arc<Flight<Doc>>)>,
}

impl Default for DocCache {
    fn default() -> Self {
        Self {
            docs: Lru::new(4096, DOC_BYTES),
            syntax: Lru::new(16, SYNTAX_BYTES),
            loading: HashMap::new(),
        }
    }
}

impl DocCache {
    fn take_flight(
        &mut self,
        rev: &DiskSourceRev,
        task: &Weak<Flight<Doc>>,
    ) -> Option<Arc<Flight<Doc>>> {
        let (_, active) = self.loading.get(rev)?;
        if Arc::as_ptr(active) != task.as_ptr() {
            return None;
        }
        self.loading.remove(rev).map(|(_, flight)| flight)
    }
}

impl SharedDiskCache {
    #[cfg(test)]
    pub(in crate::semantic) fn force_export_slices(&self, enabled: bool) {
        self.checks.lock().unwrap().slice_exports = Some(enabled);
    }

    #[cfg(test)]
    pub(in crate::semantic) fn locator_builds(&self, path: &Path) -> usize {
        self.checks
            .lock()
            .unwrap()
            .locator_builds
            .get(&path_key(path))
            .copied()
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub(in crate::semantic) fn locator_bytes(&self) -> usize {
        self.locator_stats().bytes
    }

    pub(in crate::semantic) fn use_export_slices(&self, bytes: u64) -> bool {
        #[cfg(test)]
        if let Some(force) = self.checks.lock().unwrap().slice_exports {
            return force;
        }
        // Small files already amortize their full index across other queries.
        bytes >= 256 * 1024
    }

    #[cfg(test)]
    pub(super) fn has_completion_doc(&self, key: &DocKey) -> bool {
        self.completion_docs
            .lock()
            .unwrap()
            .docs
            .peek(key)
            .is_some()
    }

    #[cfg(test)]
    pub(in crate::semantic) fn doc_cache_usage(&self) -> [(usize, usize); 2] {
        let cache = self.completion_docs.lock().unwrap();
        [
            (cache.syntax.len(), cache.syntax.bytes()),
            (cache.docs.len(), cache.docs.bytes()),
        ]
    }

    #[cfg(test)]
    pub(in crate::semantic) fn set_doc_syntax_budget(&self, bytes: usize) {
        self.completion_docs.lock().unwrap().syntax = Lru::new(16, bytes);
    }

    #[cfg(test)]
    pub(in crate::semantic) fn clear_completion_docs(&self) {
        let mut cache = self.completion_docs.lock().unwrap();
        assert!(cache.loading.is_empty());
        let retired = std::mem::take(&mut *cache);
        drop(cache);
        drop(retired);
        self.clear_locators();
    }

    pub(super) fn remember_doc_syntax(&self, ticket: &FileReadTicket, source: &Source) {
        let syntax = Arc::new(Syntax::new(source));
        self.store_doc_syntax(ticket, syntax);
    }

    fn store_doc_syntax(&self, ticket: &FileReadTicket, syntax: Arc<Syntax>) {
        // Same per-node estimate as the parsed LRU. Charge line offsets as
        // well. Releasing a detached tree can be expensive, do it off-lock
        // on the producing worker.
        let weight = syntax
            .tree
            .root_node()
            .descendant_count()
            .saturating_mul(64)
            .saturating_add(syntax.lines.heap_weight())
            .saturating_add(
                size_of::<DiskSourceRev>() + size_of::<Syntax>() + ticket.path_capacity(),
            );
        let rev = ticket.source_revision();
        let mut cache = self.completion_docs.lock().unwrap();
        if cache.syntax.get(&rev).is_some() {
            return;
        }
        let retired = cache.syntax.insert(rev, syntax, weight);
        drop(cache);
        retired.report(CacheKind::CompletionSyntax);
    }

    pub(super) fn request_doc(
        &self,
        path: &Path,
        text: &NavigationText,
        key: &DocKey,
        memo: Option<&QueryReadMemo>,
        cached: Option<&Rc<IndexedSource>>,
        eager: Option<&EagerFileDocs>,
    ) -> Result<SourceRequest<Doc>> {
        let display = match memo {
            Some(_) => self.presentation.foreground()?.cached_display(text),
            None => self.presentation.lock().unwrap().cached_display(text),
        };
        if let Some(display) = display {
            // A locally clean slice cannot supersede known recovery in the
            // same revision. Recheck permission for each subscriber at delivery.
            let guarded = !self.can_document_presentation(text, &display, memo.is_some())?;
            let doc = display
                .presentation
                .get(&key.1)
                .and_then(|entry| entry.documentation.clone());
            trace::lookup(Artifact::Presentation, telemetry::DiskLookup::Hit, None);
            return Ok(SourceRequest::Cached(Doc {
                recovered: guarded,
                ..Doc::cached(doc, Route::DiskPresentation)
            }));
        }

        let mut cache = match memo {
            Some(_) => self.completion_docs.foreground()?,
            None => self.completion_docs.lock().unwrap(),
        };
        if let Some(value) = cache.docs.get(key) {
            return Ok(SourceRequest::Cached(Doc::cached(
                value.clone(),
                Route::TargetHit,
            )));
        }
        let request = eager.and_then(|eager| eager.request.as_ref());
        if let Some(value) = request.and_then(|memo| memo.docs.get(&key.1)) {
            return Ok(SourceRequest::Cached(Doc {
                confirmed: true,
                ..Doc::cached(value.clone(), Route::TargetSyntax)
            }));
        }
        // Distinct targets in one revision share a cold parse. Only the
        // exact range joins the result, other subscribers retry after wake.
        if let Some((range, flight)) = cache.loading.get(&key.0) {
            return Ok(if *range == key.1 {
                SourceRequest::Join(flight.clone())
            } else {
                SourceRequest::Busy(SharedLoadPending::new(flight.finished.clone()))
            });
        }
        if cache.loading.len() >= SOURCE_FLIGHTS {
            let (_, flight) = cache.loading.values().next().unwrap();
            return Ok(SourceRequest::Busy(SharedLoadPending::new(
                flight.finished.clone(),
            )));
        }
        let slot = match memo {
            Some(memo) => memo.try_reserve(&self.queue_wake),
            None => self.queue_wake.try_reserve(),
        };
        let slot = match slot {
            Ok(slot) => slot,
            Err(pending) => return Ok(SourceRequest::Busy(pending)),
        };
        let flight = Arc::new(Flight::traced(&self.wake.0, Artifact::CompletionDoc, path));
        cache.loading.insert(key.0.clone(), (key.1, flight.clone()));
        drop(cache);
        let abort = AbortOnDrop(Some({
            let docs = self.completion_docs.clone();
            let rev = key.0.clone();
            let task = Arc::downgrade(&flight);
            move || {
                if let Some(flight) = docs
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take_flight(&rev, &task)
                {
                    flight.finish(Err(anyhow::anyhow!("completion documentation aborted")));
                }
            }
        }));
        let cache = self.clone();
        let path = path.to_owned();
        let text = text.clone();
        let key = key.clone();
        let cached = cached.map(|s| s.revision());
        let locator = request.and_then(|memo| memo.locator.clone());
        let fallback = eager.map(|eager| eager.fallback.clone());
        let trace = flight.trace;
        let subscribers = Arc::downgrade(&flight);
        slot.submit_traced(
            trace,
            Box::new(move |parser| {
                let mut abort = abort;
                let result = cache.build_doc(
                    parser,
                    &path,
                    &text,
                    &key,
                    cached,
                    locator,
                    trace,
                    &subscribers,
                    fallback,
                );
                let mut docs = cache.completion_docs.lock().unwrap();
                if let Some(producer) = docs.take_flight(&key.0, &subscribers) {
                    producer.finish(result);
                }
                abort.0.take();
            }),
        )?;
        Ok(SourceRequest::Produce(flight))
    }

    // One strong reference belongs to the loading map. Recheck under the
    // same lock as subscription so a newly joined reader never loses a job.
    fn check_doc_readers(&self, rev: &DiskSourceRev, task: &Weak<Flight<Doc>>) -> Result<()> {
        if task.strong_count() <= 1 {
            let mut docs = self.completion_docs.lock().unwrap();
            if task.strong_count() <= 1 {
                if let Some(flight) = docs.take_flight(rev, task) {
                    flight.finish(Err(anyhow::anyhow!("no documentation subscribers")));
                }
                anyhow::bail!("no documentation subscribers");
            }
        }
        Ok(())
    }

    fn build_doc(
        &self,
        parser: &mut Parser,
        path: &Path,
        text: &NavigationText,
        key: &DocKey,
        cached: Option<IndexedSourceRevision>,
        locator: Option<Arc<Locator>>,
        trace: Option<FlightTrace>,
        subscribers: &Weak<Flight<Doc>>,
        fallback: Option<Fallback>,
    ) -> Result<Doc> {
        self.check_doc_readers(&key.0, subscribers)?;
        let syntax = self
            .completion_docs
            .lock()
            .unwrap()
            .syntax
            .get(&key.0)
            .cloned();
        let (syntax, recovered) = if let Some(saved) = fallback.as_ref().and_then(|slot| slot.get())
        {
            saved.clone()
        } else if let Some(syntax) = syntax {
            (syntax, false)
        } else if self.use_export_slices(text.text.len() as u64)
            && let Some(raw) = trace::measure(trace, FlightPhase::Index, None, || -> Result<_> {
                let locator = match locator {
                    Some(locator) => locator,
                    // The loading map owns one reference. Every other one is
                    // a subscriber. Only admit while at least one still waits.
                    None => match self
                        .locate(text, None, Some(parser), || subscribers.strong_count() > 1)?
                    {
                        Some(locator) => locator,
                        None => return Ok(None),
                    },
                };
                self.check_doc_readers(&key.0, subscribers)?;
                locator.documentation(parser, path, &text.text, key.1)
            })?
        {
            #[cfg(test)]
            self.test_event(&path_key(path), CacheEvent::DocBuild);
            return Ok(Doc {
                confirmed: true,
                value: (!raw.is_empty()).then(|| Arc::from(raw)),
                recovered: false,
                route: Route::TargetBuild,
            });
        } else {
            self.check_doc_readers(&key.0, subscribers)?;
            let cached = cached.map(|rev| Rc::new(rev.into_indexed()));
            let (source, recovered) = trace::measure(trace, FlightPhase::Parse, None, || {
                self.completion_doc_syntax(parser, path, text, cached, None)
            })?;
            self.check_doc_readers(&key.0, subscribers)?;
            let syntax = Arc::new(Syntax::new(&source));
            let recovered = recovered || syntax.tree.root_node().has_error();
            if !recovered {
                self.store_doc_syntax(text.read_ticket.as_ref().unwrap(), syntax.clone());
            }
            (syntax, recovered)
        };
        if let Some(slot) = fallback {
            let _ = slot.set((syntax.clone(), recovered));
        }
        #[cfg(test)]
        self.test_event(&path_key(path), CacheEvent::DocBuild);
        let raw = trace::measure(trace, FlightPhase::Index, None, || {
            syntax
                .lines
                .node_at_range(&syntax.tree, &text.text, key.1)
                // LSP offsets beyond the end of a line are normally clamped.
                // A target must match the exact UTF-16 declaration range.
                .filter(|token| {
                    syntax.lines.position(&text.text, token.start_byte()) == key.1.start
                        && syntax.lines.position(&text.text, token.end_byte()) == key.1.end
                })
                .and_then(|token| target_documentation(token, &text.text))
        });
        Ok(Doc {
            confirmed: raw.is_some(),
            value: raw.filter(|s| !s.is_empty()).map(Arc::from),
            recovered,
            route: Route::TargetBuild,
        })
    }

    // Publish only after the subscriber has verified its revision. Recovery
    // permission can disappear with eviction, so never memoize it or a miss
    // caused by a missing proof / invalid range.
    pub(super) fn deliver_doc(
        &self,
        text: &NavigationText,
        key: DocKey,
        doc: Doc,
        foreground: bool,
        prepared: bool,
    ) -> Result<Option<Arc<str>>> {
        if doc.recovered
            && !prepared
            && !self.can_document_recovery(&ContentKey::new(text), foreground)?
        {
            telemetry::completion_doc(Route::RecoverySkipped);
            return Ok(None);
        }
        if doc.confirmed && !doc.recovered {
            let weight = size_of::<DocKey>()
                + text.read_ticket.as_ref().unwrap().path_capacity()
                + size_of::<Option<Arc<str>>>()
                + doc
                    .value
                    .as_ref()
                    .map_or(0, |s| s.len() + 2 * size_of::<usize>());
            let mut cache = match foreground {
                true => self.completion_docs.foreground()?,
                false => self.completion_docs.lock().unwrap(),
            };
            let retired = cache.docs.insert(key, doc.value.clone(), weight);
            drop(cache);
            retired.report(CacheKind::CompletionDocs);
        }
        telemetry::completion_doc(doc.route);
        Ok(doc.value)
    }

    #[cfg(test)]
    pub(in crate::semantic) fn eager_completion_doc(
        &self,
        path: &Path,
        text: &NavigationText,
        range: Range,
        cached: Option<&Rc<IndexedSource>>,
        prepared: bool,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Option<Arc<str>>> {
        self.eager_completion_doc_with_locator(path, text, range, cached, prepared, cancelled, None)
    }

    pub(in crate::semantic) fn eager_completion_doc_with_locator(
        &self,
        path: &Path,
        text: &NavigationText,
        range: Range,
        cached: Option<&Rc<IndexedSource>>,
        prepared: bool,
        cancelled: Option<&AtomicBool>,
        request: Option<&EagerFileDocs>,
    ) -> Result<Option<Arc<str>>> {
        let key = (
            text.read_ticket
                .as_ref()
                .context("missing document ticket")?
                .source_revision(),
            range,
        );
        let cancelled = Some(cancelled.unwrap_or(&SHARED_LOAD));
        loop {
            check_optional_cancelled(cancelled)?;
            let request = self.request_doc(path, text, &key, None, cached, request)?;
            request.trace(Artifact::CompletionDoc);
            let doc = match request {
                SourceRequest::Cached(doc) => doc,
                SourceRequest::Join(flight) | SourceRequest::Produce(flight) => {
                    flight.wait(cancelled)?
                }
                SourceRequest::Busy(pending) => {
                    pending.wait_for_slot(cancelled)?;
                    continue;
                }
            };
            check_optional_cancelled(cancelled)?;
            return self.deliver_doc(text, key, doc, false, prepared);
        }
    }
}
