use std::borrow::Cow;
use std::collections::HashSet;
use std::rc::Rc;

use lsp_types::{CompletionItemKind, Range};

use crate::semantic::completion::render::describe_with_docs;
use crate::semantic::completion::sdk_names::scan_function_bodies_cancellable;
use crate::semantic::hover::{projected_package_documentation, projected_signature};
use crate::semantic::presentation::collect_member_names;
use crate::semantic::source::node_text;
use crate::symbols::{WorkspaceSymbolProjection, collect_workspace_symbol_projection};
use crate::telemetry::PresentationAdmission;

use super::declarations::ARC_HEADER;
use super::*;

const PRESENTATION_ENTRIES: usize = 1024;
const PRESENTATION_BYTES: usize = 32 * 1024 * 1024;
type PresentationFlight = Flight<Arc<SharedPresentation>>;

fn presentation_key(
    content: &ContentKey,
    ticket: Option<&FileReadTicket>,
) -> Option<ProjectionContentKey> {
    // A captured scan still carries the SHA-256 of its own bytes. Reuse the
    // projection for that exact revision without keeping the source text.
    let verified = ticket.and_then(ProjectionContentKey::verified_ticket);
    verified.or_else(|| {
        (!ticket.is_some_and(FileReadTicket::is_scanned))
            .then(|| ProjectionContentKey::Exact(content.clone()))
    })
}

pub(super) struct PresentationCache {
    cached: Lru<ProjectionContentKey, Arc<SharedPresentation>>,
    loading: HashMap<ContentKey, Arc<PresentationFlight>>,
    overlays: ActiveOverlays,
}

impl Default for PresentationCache {
    fn default() -> Self {
        Self {
            cached: Lru::new(PRESENTATION_ENTRIES, PRESENTATION_BYTES),
            loading: HashMap::new(),
            overlays: ActiveOverlays::default(),
        }
    }
}

impl PresentationCache {
    pub(super) fn cached_display(
        &mut self,
        text: &NavigationText,
    ) -> Option<Arc<SharedPresentation>> {
        let key = presentation_key(&ContentKey::new(text), text.read_ticket.as_ref())?;
        self.cached.get(&key).cloned()
    }

    pub(super) fn set_overlay(
        &mut self,
        path: &Path,
        source: Option<&IndexedSource>,
    ) -> Option<(ContentKey, Arc<SharedPresentation>)> {
        let previous = self.overlays.update(path, source)?;
        self.cached
            .remove(&ProjectionContentKey::Exact(previous.clone()))
            .map(|display| (previous, display))
    }

    pub(super) fn request(
        &mut self,
        path: &Path,
        key: &ContentKey,
        ticket: Option<&FileReadTicket>,
        wake: &Sender<()>,
        reserve: impl FnOnce() -> Result<(), SharedLoadPending>,
    ) -> SourceRequest<Arc<SharedPresentation>> {
        if let Some(cached) = presentation_key(key, ticket)
            && let Some(display) = self.cached.get(&cached)
        {
            return SourceRequest::Cached(display.clone());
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
        let trace = FlightTrace::new(Artifact::Presentation, Operation::Source, path);
        let flight = Arc::new(Flight::with_trace(Some(wake.clone()), trace));
        self.loading.insert(key.clone(), flight.clone());
        SourceRequest::Produce(flight)
    }

    fn finish(
        &mut self,
        key: ContentKey,
        admission: std::result::Result<ProjectionContentKey, PresentationAdmission>,
        result: Result<Arc<SharedPresentation>>,
    ) -> (
        Retired<ProjectionContentKey, Arc<SharedPresentation>>,
        Arc<PresentationFlight>,
        Option<PresentationAdmission>,
    ) {
        let flight = self
            .loading
            .remove(&key)
            .expect("registered display flight");
        let (retired, outcome) = match (admission, &result) {
            (Ok(cached), Ok(display)) if self.overlays.admits(&key) => {
                let weight = display
                    .cache_weight()
                    .saturating_add(cached.source_weight());
                if self.cached.get(&cached).is_some() {
                    (Retired::empty(), Some(PresentationAdmission::AlreadyCached))
                } else {
                    let outcome = if weight > self.cached.byte_limit || self.cached.entry_limit == 0
                    {
                        PresentationAdmission::Oversized
                    } else {
                        PresentationAdmission::Admitted
                    };
                    (
                        self.cached.insert(cached, display.clone(), weight),
                        Some(outcome),
                    )
                }
            }
            (Ok(_), Ok(_)) => (Retired::empty(), Some(PresentationAdmission::Overlay)),
            (Err(reason), _) => (Retired::empty(), Some(reason)),
            (Ok(_), Err(_)) => (Retired::empty(), None),
        };
        flight.finish(result);
        (retired, flight, outcome)
    }
}

impl SharedDiskCache {
    pub(in crate::semantic) fn renew_completion_text_ticket(
        &self,
        path: &Path,
        text: &mut NavigationText,
        cancelled: Option<&AtomicBool>,
    ) -> Result<bool> {
        let Some(ticket) = &mut text.read_ticket else {
            return Ok(false);
        };
        if self.generation() == ticket.generation {
            return Ok(true);
        }
        let generation = {
            let files = self.files.lock().unwrap();
            match files.path_invalidated_since(&ticket.key, ticket.generation) {
                Some(changed) => return Ok(!changed),
                None if !files.holds_text(&ticket.key, ticket.observation, &text.text) => {
                    return Ok(false);
                }
                None => files.generation,
            }
        };
        // The invalidation window no longer covers this ticket. Prove the
        // retained bytes against the live file before giving it a new epoch.
        let cancelled = cancelled.unwrap_or(&SHARED_LOAD);
        check_cancelled(cancelled)?;
        let mut renewed = FileReadTicket {
            generation,
            persistent_revision: None,
            ..ticket.clone()
        };
        let verified =
            Self::prove_presentation_bytes(path, &renewed, &text.text).and_then(|proof| {
                if proof.is_none() {
                    Self::check_presentation_bytes(path, &renewed, &text.text, cancelled)?;
                }
                Ok(proof)
            });
        let proof = match verified {
            Ok(proof) => proof,
            Err(error) => {
                check_cancelled(cancelled)?;
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|error| error.kind() == io::ErrorKind::Interrupted)
                {
                    self.invalidate_key_if(&ticket.key, true, Removal::Validation, |files| {
                        files.path_is_current(&ticket.key, generation)
                            && files.holds_text(&ticket.key, ticket.observation, &text.text)
                    });
                }
                return Err(error);
            }
        };
        check_cancelled(cancelled)?;
        let files = self.files.lock().unwrap();
        if !files.path_is_current(&ticket.key, generation)
            || !files.holds_text(&ticket.key, ticket.observation, &text.text)
        {
            return Ok(false);
        }
        let revision = proof.as_ref().map(|(_, revision)| *revision);
        drop(proof);
        renewed.persistent_revision = revision;
        *ticket = renewed;
        Ok(true)
    }

    pub(in crate::semantic) fn recover_presentation_proof(
        &self,
        path: &Path,
        text: &mut NavigationText,
        cancelled: Option<&AtomicBool>,
    ) -> Result<()> {
        let Some(ticket) = text
            .read_ticket
            .as_mut()
            .filter(|ticket| ticket.scanned && ticket.persistent_revision.is_none())
        else {
            return Ok(());
        };
        let cancelled = cancelled.unwrap_or(&SHARED_LOAD);
        check_cancelled(cancelled)?;
        if ticket.captured && !ticket.matches_disk(path) && self.ticket_path_is_current(ticket) {
            // The frozen batch can still use its bytes. Without a matching
            // live file there is no proof to promote to the shared cache.
            return Ok(());
        }
        let proof = Self::prove_presentation_bytes(path, ticket, &text.text)?;
        if proof.is_none() {
            // A shared writer can prevent the guarded handle on Windows. The
            // exact contents are still usable in the request if rereading them
            // confirms the snapshot, but have no durable cache key.
            Self::check_presentation_bytes(path, ticket, &text.text, cancelled)?;
        }
        check_cancelled(cancelled)?;
        match self
            .files
            .lock()
            .unwrap()
            .path_invalidated_since(&ticket.key, ticket.generation)
        {
            Some(true) => return Err(changed_source(path)),
            None => return Ok(()),
            Some(false) => {}
        }
        let revision = proof.as_ref().map(|(_, revision)| *revision);
        drop(proof);
        ticket.persistent_revision = revision;
        Ok(())
    }

    fn prove_presentation_bytes<'a>(
        path: &'a Path,
        ticket: &'a FileReadTicket,
        text: &str,
    ) -> Result<Option<(persistent::SourceProbe<'a>, persistent::SourceRevision)>> {
        if ticket.key != path_key(path) || !ticket.matches_disk(path) {
            return Err(changed_source(path));
        }
        let Ok(source) = persistent::SourceProbe::open(path, &ticket.key) else {
            return Ok(None);
        };
        if !ticket.matches_handle(&source) {
            return Err(changed_source(path));
        }
        let proof = if let Some(proof) = ticket.persistent_revision {
            source
                .verify(proof, false)
                .is_ok_and(|verification| {
                    matches!(
                        verification,
                        persistent::Verification::StrongHit | persistent::Verification::WeakHit
                    )
                })
                .then_some(proof)
        } else {
            source.verify_bytes(text.as_bytes()).ok().flatten()
        };
        proof
            .map(|proof| Some((source, proof)))
            .ok_or_else(|| changed_source(path))
    }

    fn check_presentation_bytes(
        path: &Path,
        ticket: &FileReadTicket,
        text: &str,
        cancelled: &AtomicBool,
    ) -> Result<()> {
        let read = NavigationText::read_observation(path, ticket.observation, cancelled)?;
        if read.is_none_or(|read| read.text.as_str() != text) {
            return Err(changed_source(path));
        }
        Ok(())
    }

    pub(in crate::semantic) fn attach_presentation_proof(
        &self,
        path: &Path,
        text: &mut NavigationText,
        stub: &FileReadTicket,
    ) -> Result<()> {
        if let Some(ticket) = &mut text.read_ticket
            && !ticket.captured
            && ticket.persistent_revision.is_none()
            && let Some(saved) = stub.persistent_revision
            && ticket.same_revision(stub)
        {
            self.validate_stub_ticket_text(path, stub, &text.text)?;
            ticket.persistent_revision = Some(saved);
        }
        Ok(())
    }

    pub(in crate::semantic) fn stub_presentation(
        &self,
        path: &Path,
        ticket: &FileReadTicket,
        memo: Option<&QueryReadMemo>,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Option<Arc<SharedPresentation>>> {
        let Some(saved) = ticket.persistent_revision else {
            return Ok(None);
        };
        if ticket.captured || ticket.key != path_key(path) {
            return Ok(None);
        }
        let fresh_stub = memo.is_some_and(|memo| memo.verified_stub_in_request(ticket));
        if !fresh_stub && saved.journal.is_none() {
            return Ok(None);
        }
        let key = ProjectionContentKey::verified_ticket(ticket).expect("Stub revision");
        let mut cache = match memo {
            Some(_) => self.presentation.foreground()?,
            None => self.presentation.lock().unwrap(),
        };
        let display = cache.cached.get(&key).cloned();
        drop(cache);
        let Some(display) = display else {
            return Ok(None);
        };
        let verified = if fresh_stub {
            self.generation() == ticket.generation
        } else if let Some(memo) = memo {
            self.verify_presentation_foreground(path, &key, ticket, memo)?
        } else {
            check_cancelled(cancelled.unwrap_or(&SHARED_LOAD))?;
            let generation = self.generation();
            let verified = ticket.confirms_presentation(path);
            check_cancelled(cancelled.unwrap_or(&SHARED_LOAD))?;
            verified && self.generation() == generation
        };
        if verified {
            trace::lookup(Artifact::Presentation, telemetry::DiskLookup::Hit, None);
        }
        Ok(verified.then_some(display))
    }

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
        self.can_document_recovery(&ContentKey::new(text), foreground)
    }

    pub(super) fn can_document_recovery(&self, key: &ContentKey, foreground: bool) -> Result<bool> {
        let parsed = if foreground {
            self.parsed.foreground()?
        } else {
            self.parsed.lock().unwrap()
        };
        Ok(parsed.cached.peek(key).is_some() || parsed.declarations.peek(key).is_some())
    }

    pub(super) fn completion_doc_syntax(
        &self,
        parser: &mut Parser,
        path: &Path,
        text: &NavigationText,
        cached: Option<Rc<IndexedSource>>,
        cancelled: Option<&AtomicBool>,
    ) -> Result<(Rc<IndexedSource>, bool)> {
        let cancelled = cancelled.unwrap_or(&SHARED_LOAD);
        check_cancelled(cancelled)?;
        if let Some(source) = cached {
            let root = source.tree.root_node();
            if (Arc::ptr_eq(&source.text, &text.text) || source.text == text.text)
                && !root.has_error()
                && has_reliable_package_scope(root, Some(cancelled))?
            {
                return Ok((source, false));
            }
        }
        if let Some(full) = self.cached_parse(path, text) {
            return Ok((Rc::new(full.into_indexed()), false));
        }

        #[cfg(test)]
        self.test_event(&path_key(path), CacheEvent::DocParse);
        let (source, recovered) =
            self.parse_presentation_syntax(parser, path, text.text.clone(), cancelled)?;
        check_cancelled(cancelled)?;
        // Each subscriber must check the recovery proof at delivery time.
        Ok((Rc::new(source), recovered))
    }

    pub(in crate::semantic) fn source_presentation(
        &self,
        source: &IndexedSource,
        parser: &mut Parser,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Arc<SharedPresentation>> {
        let key = ContentKey::for_source(source);
        self.project_presentation(parser, &source.path, &key, None, Some(source), cancelled)
    }

    pub(in crate::semantic) fn presentation_snapshot(
        &self,
        parser: &mut Parser,
        path: &Path,
        text: &NavigationText,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Arc<SharedPresentation>> {
        self.project_presentation(
            parser,
            path,
            &ContentKey::new(text),
            text.read_ticket.as_ref(),
            None,
            cancelled,
        )
    }

    fn project_presentation(
        &self,
        parser: &mut Parser,
        path: &Path,
        key: &ContentKey,
        ticket: Option<&FileReadTicket>,
        overlay: Option<&IndexedSource>,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Arc<SharedPresentation>> {
        loop {
            check_cancelled(cancelled.unwrap_or(&SHARED_LOAD))?;
            if let Some(ticket) =
                ticket.filter(|ticket| !ticket.captured && self.generation() != ticket.generation)
                && self
                    .files
                    .lock()
                    .unwrap()
                    .path_invalidated_since(&ticket.key, ticket.generation)
                    == Some(true)
            {
                return Err(changed_source(path));
            }
            let mut slot = None;
            let request =
                self.presentation
                    .lock()
                    .unwrap()
                    .request(path, key, ticket, &self.wake.0, || {
                        self.reserve_for(cancelled, &mut slot)
                    });
            request.trace(Artifact::Presentation);
            match request {
                SourceRequest::Cached(display) => {
                    if let Some(ticket) = ticket
                        .filter(|ticket| !ticket.captured && self.generation() != ticket.generation)
                        && self.files.lock().unwrap().holds_text(
                            &ticket.key,
                            ticket.observation,
                            key.disk_text(),
                        )
                    {
                        let flag = cancelled.unwrap_or(&SHARED_LOAD);
                        let source = Self::prove_presentation_bytes(path, ticket, key.disk_text())?;
                        if source.is_none() {
                            Self::check_presentation_bytes(path, ticket, key.disk_text(), flag)?;
                        }
                        check_cancelled(flag)?;
                        if self
                            .files
                            .lock()
                            .unwrap()
                            .path_invalidated_since(&ticket.key, ticket.generation)
                            == Some(true)
                        {
                            return Err(changed_source(path));
                        }
                    }
                    return Ok(display);
                }
                SourceRequest::Join(flight) => return flight.wait(cancelled),
                SourceRequest::Produce(flight) => {
                    let job = self.presentation_job(path, key, ticket, overlay, flight.trace);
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
        ticket: Option<&FileReadTicket>,
        overlay: Option<&IndexedSource>,
        trace: Option<FlightTrace>,
    ) -> impl FnOnce(&mut Parser) + Send + 'static + use<> {
        let cache = self.clone();
        let path = path.to_owned();
        let key = key.clone();
        let ticket = ticket.cloned();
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
            let mut result = cache.build_presentation(parser, &path, &key, overlay, trace);
            let mut admission =
                presentation_key(&key, ticket.as_ref()).ok_or(PresentationAdmission::MissingProof);
            let mut verified = None;
            if let Some(ticket) = &ticket
                && result.is_ok()
                && !ticket.captured
                && cache.generation() != ticket.generation
                && cache.files.lock().unwrap().holds_text(
                    &ticket.key,
                    ticket.observation,
                    key.disk_text(),
                )
            {
                match Self::prove_presentation_bytes(&path, ticket, key.disk_text()) {
                    Ok(current) => verified = current,
                    Err(error) => {
                        result = Err(error);
                        admission = Err(PresentationAdmission::StalePath);
                    }
                }
            }
            // Keep a short-lived guarded handle and the path invalidation
            // check until publication. Cache readers never acquire Files
            // while holding PresentationCache.
            let files = ticket.as_ref().map(|_| cache.files.lock().unwrap());
            if let Some((ticket, files)) = ticket.as_ref().zip(files.as_ref()) {
                match files.path_invalidated_since(&ticket.key, ticket.generation) {
                    Some(true) => {
                        admission = Err(PresentationAdmission::StalePath);
                        if !ticket.captured && result.is_ok() {
                            result = Err(changed_source(&path));
                        }
                    }
                    None => admission = Err(PresentationAdmission::OldGeneration),
                    Some(false)
                        if !ticket.captured
                            && files.generation != ticket.generation
                            && admission.is_ok()
                            && (verified.is_none()
                                || !files.holds_text(
                                    &ticket.key,
                                    ticket.observation,
                                    key.disk_text(),
                                )) =>
                    {
                        admission = Err(PresentationAdmission::OldGeneration);
                    }
                    Some(false) => {}
                }
            }
            let (retired, _flight, outcome) = cache
                .presentation
                .lock()
                .unwrap()
                .finish(key, admission, result);
            drop(files);
            drop(verified);
            abort.0.take();
            if let Some((trace, outcome)) = trace.zip(outcome) {
                trace.presentation_admission(outcome);
            }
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
                    self.parse_presentation_syntax(
                        parser,
                        path,
                        key.disk_text().clone(),
                        &SHARED_LOAD,
                    )
                })?;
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

    pub(super) fn parse_presentation_syntax(
        &self,
        parser: &mut Parser,
        path: &Path,
        text: Arc<String>,
        cancelled: &AtomicBool,
    ) -> Result<(IndexedSource, bool)> {
        if let Some(bodies) = scan_function_bodies_cancellable(&text, Some(cancelled))?
            && let Some(source) = Source::try_parse_dependency_declarations(
                parser,
                path,
                text.clone(),
                &bodies,
                cancelled,
                self.large_file_memory(),
            )?
            && has_reliable_package_scope(source.tree.root_node(), Some(cancelled))?
        {
            return Ok((IndexedSource::new(source, None), false));
        }
        let source = Source::parse_cancellable(parser, path, text, cancelled)?;
        Ok((IndexedSource::new(source, None), true))
    }
}

impl FileReadTicket {
    pub(super) fn confirms_presentation(&self, path: &Path) -> bool {
        self.persistent_revision.is_some_and(|saved| {
            persistent::SourceProbe::open(path, &self.key)
                .is_ok_and(|source| self.matches_handle(&source) && source.confirms_strong(saved))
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
    hover: Option<Box<str>>,
}

impl DeclPresentation {
    pub(in crate::semantic) fn hover(&self) -> Option<(&str, &str)> {
        Some((
            self.hover.as_deref()?,
            self.documentation.as_deref().unwrap_or_default(),
        ))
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
            let (description, documentation) =
                describe_with_docs(source, range, name, CompletionItemKind::TEXT);
            let documentation = intern_doc(documentation);
            let detail = description.detail;
            let hover = match projected_signature(source, range, detail.as_deref()) {
                Some(Cow::Borrowed(_)) => detail.map(String::into_boxed_str),
                Some(Cow::Owned(signature)) => Some(signature.into_boxed_str()),
                None => None,
            };
            entry.insert(DeclPresentation {
                documentation,
                hover,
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

    pub(in crate::semantic) fn cache_weight(&self) -> usize {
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
                .map(|presentation| presentation.hover.as_deref().map_or(0, str::len))
                .sum::<usize>()
            + documentation_weight
            + self
                .package_doc
                .as_ref()
                .map_or(0, |(name, _)| name.len() + ARC_HEADER)
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use lsp_types::{Position, TextDocumentContentChangeEvent};

    use super::*;
    use crate::semantic::{Engine, source::LARGE_OPEN_BYTES};
    use crate::test_support::TestProject;

    fn edit_overlay(engine: &mut Engine, path: &Path, version: i32, text: String) {
        engine
            .edit(
                path,
                &[TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text,
                }],
                version,
            )
            .unwrap();
    }

    fn has_projection(cache: &SharedDiskCache, key: &ContentKey) -> (bool, bool, bool) {
        let (ordinary, large) = {
            let parsed = cache.parsed.lock().unwrap();
            (
                parsed.declarations.ordinary.peek(key).is_some(),
                parsed.declarations.large.peek(key).is_some(),
            )
        };
        let presentation = cache
            .presentation
            .lock()
            .unwrap()
            .cached
            .peek(&ProjectionContentKey::Exact(key.clone()))
            .is_some();
        (ordinary, large, presentation)
    }

    #[test]
    fn overlay_comment_and_body_edits_keep_one_projection_and_current_utf16_docs() {
        let project = TestProject::new();
        let path = project.root.join("p.go");
        let key = path_key(&path);
        let mut engine = Engine::new(project.root.clone());
        let cache = engine.state.shared_disk.clone();
        let mut parser = super::super::tests::parser();
        let text = |comment: i32, body: i32| {
            format!(
                "package p\n{}// Value has revision {comment}.\nvar Value = \"😀\"; var Tail = 1\n\
                 func F() int {{ local{body} := {body}; return local{body} }}\n",
                "\n".repeat((comment % 2) as usize)
            )
        };
        engine.open(path.clone(), text(0, 0), 1).unwrap();
        let declaration_revision = engine.state.documents[&key].declaration_revision;
        for i in 0..=60 {
            let comment = (i + 1) / 2;
            let source = &engine.state.documents[&key];
            assert_eq!(source.declaration_revision, declaration_revision);
            let projection_key = ContentKey::for_source(source);
            let declarations = cache.source_declarations(source, None).unwrap();
            let display = cache
                .source_presentation(source, &mut parser, None)
                .unwrap();
            let value = declarations.index.symbols.declaration("Value").unwrap();
            let tail = declarations.index.symbols.declaration("Tail").unwrap();
            assert_eq!(
                value.range.start,
                Position::new((2 + comment % 2) as u32, 4)
            );
            assert_eq!(
                tail.range.start,
                Position::new(
                    value.range.start.line,
                    "var Value = \"😀\"; var ".encode_utf16().count() as u32
                )
            );
            assert_eq!(
                display.presentation[&value.range].documentation.as_deref(),
                Some(format!("Value has revision {comment}.").as_str())
            );
            assert_eq!(has_projection(&cache, &projection_key), (true, false, true));
            {
                let parsed = cache.parsed.lock().unwrap();
                assert_eq!(parsed.declarations.ordinary.len(), 1);
                assert_eq!(
                    parsed.declarations.ordinary.bytes,
                    declarations.cache_weight()
                );
            }
            assert_eq!(cache.presentation.lock().unwrap().cached.len(), 1);
            let old_text = Arc::downgrade(&source.text);
            let old_declarations = Arc::downgrade(&declarations);
            let old_display = Arc::downgrade(&display);
            drop(declarations);
            drop(display);
            if i == 60 {
                edit_overlay(
                    &mut engine,
                    &path,
                    62,
                    "package p\nvar =\n\n// Value is recovered.\nvar Value int\n".to_owned(),
                );
            } else {
                edit_overlay(&mut engine, &path, i + 2, text((i + 2) / 2, (i + 1) / 2));
            }
            assert_eq!(
                has_projection(&cache, &projection_key),
                (false, false, false)
            );
            cache.wait_for_overlay_retirement();
            assert!(old_text.upgrade().is_none());
            assert!(old_declarations.upgrade().is_none());
            assert!(old_display.upgrade().is_none());
        }
        let source = &engine.state.documents[&key];
        let recovered = cache.source_declarations(source, None).unwrap();
        let display = cache
            .source_presentation(source, &mut parser, None)
            .unwrap();
        let value = recovered.index.symbols.declaration("Value").unwrap();
        assert!(!recovered.reliable_package_scope);
        assert_eq!(value.range.start, Position::new(4, 4));
        assert_eq!(
            display.presentation[&value.range].documentation.as_deref(),
            Some("Value is recovered.")
        );
        let projection_key = ContentKey::for_source(source);
        engine.close(&path);
        assert_eq!(
            has_projection(&cache, &projection_key),
            (false, false, false)
        );
    }

    #[test]
    fn late_overlay_flights_complete_for_subscribers_after_reopen() {
        let project = TestProject::new();
        let path = project.root.join("p.go");
        let key = path_key(&path);
        let mut engine = Engine::new(project.root.clone());
        let cache = engine.state.shared_disk.clone();
        let mut parser = super::super::tests::parser();
        engine
            .open(path.clone(), "package p\nvar Old int\n".to_owned(), 1)
            .unwrap();
        let old = engine.state.documents[&key].revision();
        let old = old.into_indexed();
        let old_key = ContentKey::for_source(&old);
        let old_text = Arc::downgrade(&old.text);
        let memo = QueryReadMemo::default();
        engine.track_query_overlay(&memo, &path);
        assert!(engine.query_overlays_current(&memo));
        let producer = DeclarationProducer::Stub;
        let SourceRequest::Produce(declarations_flight) = cache
            .parsed
            .lock()
            .unwrap()
            .request_declarations(&path, &old_key, &cache.wake.0, producer, || Ok(()))
        else {
            panic!("first overlay declaration request must produce");
        };
        let SourceRequest::Produce(presentation_flight) = cache
            .presentation
            .lock()
            .unwrap()
            .request(&path, &old_key, None, &cache.wake.0, || Ok(()))
        else {
            panic!("first overlay presentation request must produce");
        };
        let presentation =
            cache.presentation_job(&path, &old_key, None, Some(&old), presentation_flight.trace);
        engine.close(&path);
        engine
            .open(path.clone(), "package p\nvar New int\n".to_owned(), 1)
            .unwrap();

        let current = &engine.state.documents[&key];
        let current_key = ContentKey::for_source(current);
        cache.source_declarations(current, None).unwrap();
        cache
            .source_presentation(current, &mut parser, None)
            .unwrap();
        let declarations = cache.collect_declarations(&path, &old);
        cache.publish_declarations(
            &path,
            &old_key,
            producer,
            declarations,
            declarations_flight.trace,
        );
        presentation(&mut parser);
        drop(old);
        assert!(old_text.upgrade().is_none());

        let declarations = declarations_flight.wait(None).unwrap();
        let display = presentation_flight.wait(None).unwrap();
        let old = declarations.index.symbols.declaration("Old").unwrap();
        assert!(display.presentation.contains_key(&old.range));
        assert!(!engine.query_overlays_current(&memo));
        assert_eq!(has_projection(&cache, &old_key), (false, false, false));
        assert_eq!(has_projection(&cache, &current_key), (true, false, true));
    }

    #[test]
    fn pending_large_reopen_retires_old_projections_and_admits_only_the_committed_parse() {
        let project = TestProject::new();
        let path = project.root.join("p.go");
        let key = path_key(&path);
        let mut engine = Engine::new(project.root.clone());
        let cache = engine.state.shared_disk.clone();
        let mut parser = super::super::tests::parser();
        let mut generated = "package p\n".to_owned();
        for i in 0..5000 {
            writeln!(generated, "var Symbol{i} int").unwrap();
        }
        assert!(generated.len() < LARGE_OPEN_BYTES);
        engine.open(path.clone(), generated, 1).unwrap();
        let old = &engine.state.documents[&key];
        let old_key = ContentKey::for_source(old);
        cache.source_declarations(old, None).unwrap();
        cache.source_presentation(old, &mut parser, None).unwrap();
        assert_eq!(has_projection(&cache, &old_key), (false, true, true));

        engine
            .open(
                path.clone(),
                format!("package p\n/*{}*/\n", " ".repeat(LARGE_OPEN_BYTES)),
                2,
            )
            .unwrap();
        assert!(engine.document_parse_pending(&path));
        assert_eq!(has_projection(&cache, &old_key), (false, false, false));
        edit_overlay(
            &mut engine,
            &path,
            3,
            "package p\nvar Latest int\n".to_owned(),
        );
        let result = engine
            .open_parse_wake()
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        assert_eq!(engine.complete_open_parse(result).unwrap(), None);
        let result = engine
            .open_parse_wake()
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        assert_eq!(
            engine.complete_open_parse(result).unwrap(),
            Some(path.clone())
        );
        let current = &engine.state.documents[&key];
        let current_key = ContentKey::for_source(current);
        let declarations = cache.source_declarations(current, None).unwrap();
        assert!(declarations.index.symbols.declaration("Latest").is_some());
        cache
            .source_presentation(current, &mut parser, None)
            .unwrap();
        assert_eq!(has_projection(&cache, &current_key), (true, false, true));
        engine.close(&path);
        assert_eq!(has_projection(&cache, &current_key), (false, false, false));
    }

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
        let ticket = text.read_ticket.as_ref();

        let flight = {
            let mut pool = cache.presentation.lock().unwrap();
            assert!(
                pool.cached
                    .peek(&presentation_key(&key, ticket).unwrap())
                    .is_none()
            );
            let SourceRequest::Produce(flight) =
                pool.request(&file, &key, ticket, &cache.wake.0, || Ok(()))
            else {
                panic!("first display request must produce");
            };
            let SourceRequest::Join(waiter) =
                pool.request(&file, &key, ticket, &cache.wake.0, || {
                    panic!("no slot needed to join")
                })
            else {
                panic!("concurrent display request must join");
            };
            assert!(Arc::ptr_eq(&flight, &waiter));
            flight
        };
        cache.presentation_job(&file, &key, ticket, None, flight.trace)(&mut parser);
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
        let keys = texts.each_ref().map(|text| {
            presentation_key(&ContentKey::new(text), text.read_ticket.as_ref()).unwrap()
        });

        let display = cache
            .presentation_snapshot(&mut parser, &files[0], &texts[0], None)
            .unwrap();
        let weight = display.cache_weight() + keys[0].source_weight();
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
    fn live_display_keeps_its_digest_and_releases_scanned_source_bytes() {
        let project = TestProject::new();
        let file = project.write(
            "sample.go",
            "package sample\n\n// Value is documented.\nvar Value int\n",
        );
        let cache = SharedDiskCache::default();
        let mut parser = super::super::tests::parser();
        let (text, _) = cache.read_scan(&file, None, None).unwrap();
        let ticket = text.read_ticket.as_ref().unwrap().clone();
        let source = Arc::downgrade(&text.text);
        let key = ProjectionContentKey::verified_ticket(&ticket).unwrap();
        let captured = text.clone().capture();
        let display = cache
            .presentation_snapshot(&mut parser, &file, &captured, None)
            .unwrap();
        let reused = cache
            .presentation_snapshot(&mut parser, &file, &text, None)
            .unwrap();
        assert!(Arc::ptr_eq(&display, &reused));
        drop(captured);
        drop(text);
        assert!(source.upgrade().is_none());
        {
            let presentations = cache.presentation.lock().unwrap();
            assert!(Arc::ptr_eq(
                &display,
                presentations.cached.peek(&key).unwrap()
            ));
            let mut wrong = ticket.clone();
            wrong.persistent_revision.as_mut().unwrap().source_sha256 = [0; 32];
            let wrong = ProjectionContentKey::verified_ticket(&wrong).unwrap();
            assert!(presentations.cached.peek(&wrong).is_none());
        }
        let verified = cache.stub_presentation(&file, &ticket, None, None).unwrap();
        if ticket.confirms_presentation(&file) {
            assert!(Arc::ptr_eq(&display, &verified.unwrap()));
        } else {
            assert!(verified.is_none());
        }
    }

    #[test]
    fn scan_without_proof_delivers_display_without_retaining_its_bytes() {
        let project = TestProject::new();
        let file = project.write("sample.go", "package sample\nvar Value int\n");
        let cache = SharedDiskCache::default();
        let mut parser = super::super::tests::parser();
        let (mut text, _) = cache.read_scan(&file, None, None).unwrap();
        text.read_ticket.as_mut().unwrap().persistent_revision = None;
        let source = Arc::downgrade(&text.text);
        let key = path_key(&file);
        let mut request = crate::semantic::index::CompletionRead::new(None);
        let first = request
            .disk_presentation(&cache, &file, &key, text.clone(), |text| {
                cache.presentation_snapshot(&mut parser, &file, text, None)
            })
            .unwrap();
        let repeated = request
            .disk_presentation(&cache, &file, &key, text.clone(), |_| {
                unreachable!("the request retains its exact projection without a cache key")
            })
            .unwrap();
        assert!(Arc::ptr_eq(&first, &repeated));
        assert_eq!(cache.presentation_builds(&file), 1);
        assert_eq!(cache.presentation.lock().unwrap().cached.len(), 0);
        drop(request);
        drop(text);
        assert!(source.upgrade().is_none());
    }

    #[test]
    fn unchanged_scan_recovers_display_proof_without_retaining_source_bytes() {
        let project = TestProject::new();
        let file = project.write("sample.go", "package sample\nvar Value int\n");
        let cache = SharedDiskCache::default();
        let mut parser = super::super::tests::parser();
        let (mut first, _) = cache.read_scan(&file, None, None).unwrap();
        first.read_ticket.as_mut().unwrap().persistent_revision = None;
        let mut next = first.clone().capture();
        let source = Arc::downgrade(&first.text);
        cache
            .recover_presentation_proof(&file, &mut first, None)
            .unwrap();
        assert!(
            first
                .read_ticket
                .as_ref()
                .unwrap()
                .source_sha256()
                .is_some()
        );
        let display = cache
            .presentation_snapshot(&mut parser, &file, &first, None)
            .unwrap();
        cache
            .recover_presentation_proof(&file, &mut next, None)
            .unwrap();
        let repeated = cache
            .presentation_snapshot(&mut parser, &file, &next, None)
            .unwrap();
        assert!(Arc::ptr_eq(&display, &repeated));
        assert_eq!(cache.presentation_builds(&file), 1);
        drop((first, next));
        assert!(source.upgrade().is_none());
    }

    #[test]
    fn restoring_mtime_does_not_prove_old_scan_bytes() {
        let project = TestProject::new();
        let file = project.write("sample.go", "package sample\nvar Old int\n");
        let cache = SharedDiskCache::default();
        let (mut old, _) = cache.read_scan(&file, None, None).unwrap();
        old.read_ticket.as_mut().unwrap().persistent_revision = None;
        let modified = fs::metadata(&file).unwrap().modified().unwrap();
        fs::write(&file, "package sample\nvar New int\n").unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let error = cache
            .recover_presentation_proof(&file, &mut old, None)
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::Interrupted
        );
        assert!(old.read_ticket.as_ref().unwrap().source_sha256().is_none());
    }

    #[test]
    fn live_display_admits_old_generation_hot_text_after_unrelated_invalidation() {
        let project = TestProject::new();
        let file = project.write("sample.go", "package sample\nvar Old int\n");
        let cache = SharedDiskCache::default();
        let mut parser = super::super::tests::parser();
        let text = cache.read(&file, None, None).unwrap();
        cache.invalidate_disk_change(&path_key(&project.root.join("other.go")), true);
        let display = cache
            .presentation_snapshot(&mut parser, &file, &text, None)
            .unwrap();
        let key = presentation_key(&ContentKey::new(&text), text.read_ticket.as_ref()).unwrap();
        assert!(
            cache
                .presentation
                .lock()
                .unwrap()
                .cached
                .peek(&key)
                .is_some()
        );
        let repeated = cache
            .presentation_snapshot(&mut parser, &file, &text, None)
            .unwrap();
        assert!(Arc::ptr_eq(&display, &repeated));
        assert_eq!(cache.presentation_builds(&file), 1);

        let modified = fs::metadata(&file).unwrap().modified().unwrap();
        fs::write(&file, "package sample\nvar New int\n").unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let error = cache
            .presentation_snapshot(&mut parser, &file, &text, None)
            .err()
            .unwrap();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::Interrupted
        );

        cache.invalidate_disk_change(&path_key(&file), true);
        let error = cache
            .presentation_snapshot(&mut parser, &file, &text, None)
            .err()
            .unwrap();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::Interrupted
        );
        let current = cache.read(&file, None, None).unwrap();
        let changed = cache
            .presentation_snapshot(&mut parser, &file, &current, None)
            .unwrap();
        assert_ne!(changed.workspace_symbols, display.workspace_symbols);
    }

    #[test]
    fn expired_completion_ticket_cannot_be_renewed_after_same_length_rewrite() {
        let project = TestProject::new();
        let file = project.write("sample.go", "package sample\nvar Old int\n");
        let cache = SharedDiskCache::default();
        let mut old = cache.read(&file, None, None).unwrap();
        let unrelated = path_key(&project.root.join("other.go"));
        for _ in 0..=INVALIDATION_HISTORY {
            cache.invalidate(&unrelated);
        }
        assert!(!cache.ticket_path_is_current(old.read_ticket.as_ref().unwrap()));
        let modified = fs::metadata(&file).unwrap().modified().unwrap();
        let changed = "package sample\nvar New int\n";
        fs::write(&file, changed).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(modified)
            .unwrap();

        let error = cache
            .renew_completion_text_ticket(&file, &mut old, None)
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::Interrupted
        );
        assert_eq!(
            cache.read(&file, None, None).unwrap().text.as_str(),
            changed
        );
    }

    #[test]
    fn live_display_checks_exact_source_bytes_when_only_observation_matches() {
        let project = TestProject::new();
        let file = project.write("sample.go", "package sample\nvar Old int\n");
        let cache = SharedDiskCache::default();
        let mut parser = super::super::tests::parser();
        let text = cache.read(&file, None, None).unwrap();
        let first = cache
            .presentation_snapshot(&mut parser, &file, &text, None)
            .unwrap();

        let mut rewritten = text.clone();
        rewritten.text = Arc::new("package sample\nvar New int\n".into());
        let second = cache
            .presentation_snapshot(&mut parser, &file, &rewritten, None)
            .unwrap();
        assert!(!Arc::ptr_eq(&first, &second));
        let first_again = cache
            .presentation_snapshot(&mut parser, &file, &text, None)
            .unwrap();
        assert_eq!(first_again.workspace_symbols, first.workspace_symbols);
        assert_ne!(second.workspace_symbols, first.workspace_symbols);
    }

    #[test]
    fn docs_only_keeps_the_full_recovery_requirement_for_malformed_source() {
        let project = TestProject::new();
        let file = project.write(
            "sample.go",
            "package sample\nvar =\n\n// Show is documented.\nvar Show int\n",
        );
        let cache = SharedDiskCache::default();
        cache.force_export_slices(true);
        let mut parser = super::super::tests::parser();
        let text = cache.read(&file, None, None).unwrap();
        assert!(
            cache
                .eager_completion_doc(
                    &file,
                    &text,
                    Range::new(
                        lsp_types::Position::new(4, 4),
                        lsp_types::Position::new(4, 8)
                    ),
                    None,
                    false,
                    None
                )
                .unwrap()
                .is_none()
        );
        assert_eq!(cache.presentation_builds(&file), 0);
        let display = cache
            .presentation_snapshot(&mut parser, &file, &text, None)
            .unwrap();
        assert!(
            !cache
                .can_document_presentation(&text, &display, false)
                .unwrap()
        );
        assert!(
            cache
                .eager_completion_doc(
                    &file,
                    &text,
                    Range::new(Position::new(4, 4), Position::new(4, 8)),
                    None,
                    false,
                    None
                )
                .unwrap()
                .is_none()
        );

        cache
            .load_declarations(&mut parser, &file, Some(text.clone()), None, None)
            .unwrap();
        assert!(
            cache
                .can_document_presentation(&text, &display, false)
                .unwrap()
        );
        assert!(
            cache
                .eager_completion_doc(
                    &file,
                    &text,
                    Range::new(
                        lsp_types::Position::new(4, 4),
                        lsp_types::Position::new(4, 8)
                    ),
                    None,
                    false,
                    None
                )
                .unwrap()
                .is_some()
        );
        assert_eq!(cache.presentation_builds(&file), 1);
    }

    #[test]
    fn doc_syntax_is_bounded_and_does_not_keep_disk_source_alive() {
        let project = TestProject::new();
        let file = project.write("revision.go", "package sample\n");
        let cache = SharedDiskCache::default();
        let range = Range::new(Position::new(2, 4), Position::new(2, 9));
        for i in 0..20 {
            let comment = format!("Value {i:02}");
            fs::write(
                &file,
                format!("package sample\n// {comment}\nvar Value int\n"),
            )
            .unwrap();
            let text = cache.read(&file, None, None).unwrap();
            let weak = Arc::downgrade(&text.text);
            let doc = cache
                .eager_completion_doc(&file, &text, range, None, false, None)
                .unwrap();
            assert_eq!(doc.as_deref(), Some(comment.as_str()));
            drop(text);
            cache.invalidate_disk_change(&path_key(&file), true);
            let deadline = Instant::now() + Duration::from_secs(5);
            while weak.strong_count() != 0 && Instant::now() < deadline {
                thread::yield_now();
            }
            assert_eq!(weak.strong_count(), 0);
        }
        let [(syntax, tree_bytes), (docs, doc_bytes)] = cache.doc_cache_usage();
        assert_eq!((syntax, docs), (16, 20));
        assert!(tree_bytes < 80 * 1024 * 1024 && doc_bytes < 2 * 1024 * 1024);
    }

    #[test]
    fn single_targets_match_the_full_projection_and_reuse_verified_results() {
        let project = TestProject::new();
        let code = concat!(
            "package sample\n",
            "// Grouped constants.\nconst (\n A = 1 // a tail\n // B only.\n B = 2\n)\n",
            "// Grouped variables.\nvar (\n C, D = A, B\n // E only.\n E int // e tail\n)\n",
            "// Grouped types.\ntype (\n F = int\n // G only.\n G struct {\n",
            " // Embedded.\n F\n /* 😀 */ 字段 int // 中文\n }\n)\n",
            "// Detached.\n\nvar NoDoc int\n",
            "// Deprecated: use G.\n//go:noinline\nfunc Example(\n arg F,\n) G { return G{} }\n",
            "/* A long\n block. */\nvar Wide = 0 // end\n",
            "type Interface interface {\n // Do something.\n Do()\n}\n",
            "// Method.\nfunc (G) Method() {}\n",
        );
        let file = project.write("doc.go", code);
        let cache = SharedDiskCache::default();
        let mut parser = super::super::tests::parser();
        let text = cache.read(&file, None, None).unwrap();
        let reference = SharedDiskCache::default()
            .presentation_snapshot(&mut parser, &file, &text, None)
            .unwrap();
        let get = |range| {
            cache
                .eager_completion_doc(&file, &text, range, None, false, None)
                .unwrap()
        };
        assert!(reference.presentation.len() >= 14);
        for (&range, entry) in &reference.presentation {
            assert_eq!(get(range), entry.documentation, "{range:?}");
        }
        let total = reference.presentation.len();
        assert_eq!(cache.doc_counts(&file), (1, total));
        assert_eq!(cache.projection_counts(&file), (0, 0));
        assert_eq!(cache.presentation_builds(&file), 0);
        let (_, stats) = telemetry::capture_shared_disk_stats(|| {
            for (&range, entry) in &reference.presentation {
                assert_eq!(get(range), entry.documentation, "{range:?}");
            }
        });
        let mut fields = serde_json::json!({});
        stats.add_fields(&mut fields);
        assert_eq!(
            fields["shared_disk"]["completion_docs"]["target_hit"],
            total
        );
        assert_eq!(cache.doc_counts(&file), (1, total));
        // A use inside a documented spec must not inherit the spec's docs.
        let use_of_a = Range::new(Position::new(9, 8), Position::new(9, 9));
        assert_eq!(&code.lines().nth(9).unwrap()[8..9], "A");
        assert!(get(use_of_a).is_none());
        let before = cache.doc_counts(&file);
        cache
            .presentation_snapshot(&mut parser, &file, &text, None)
            .unwrap();
        cache.clear_completion_docs();
        for (&range, entry) in &reference.presentation {
            assert_eq!(get(range), entry.documentation, "{range:?}");
        }
        assert_eq!(cache.doc_counts(&file), before);
    }

    #[test]
    fn cancellation_does_not_publish_a_target_or_poison_another_subscriber() {
        for sliced in [false, true] {
            cancelled_target_with_rewrite(sliced);
        }
    }

    fn cancelled_target_with_rewrite(sliced: bool) {
        let project = TestProject::new();
        let file = project.write("cancel.go", "package sample\n// Old doc.\nvar Value int\n");
        let cache = SharedDiskCache::default();
        cache.force_export_slices(sliced);
        let parses = usize::from(!sliced);
        let text = cache.read(&file, None, None).unwrap();
        let range = Range::new(Position::new(2, 4), Position::new(2, 9));
        let key = (text.read_ticket.as_ref().unwrap().source_revision(), range);
        let (entered, started) = bounded(1);
        let (release, blocked) = bounded(1);
        let limit = Duration::from_secs(10);
        cache.set_hook(Some(Arc::new(move |_, event| {
            if event == CacheEvent::DocBuild {
                let _ = entered.try_send(());
                let _ = blocked.recv_timeout(limit);
            }
        })));
        let pending = cache
            .request_doc(&file, &text, &key, None, None, None)
            .unwrap();
        let SourceRequest::Produce(flight) = pending else {
            panic!("expected cold production")
        };
        started.recv_timeout(limit).unwrap();
        let other = cache
            .request_doc(&file, &text, &key, None, None, None)
            .unwrap();
        let SourceRequest::Join(joined) = other else {
            panic!("expected a join")
        };
        assert!(Arc::ptr_eq(&flight, &joined));
        assert!(flight.wait(Some(&AtomicBool::new(true))).is_err());
        cache.set_hook(None);
        release.send(()).unwrap();
        let doc = joined.wait(Some(&SHARED_LOAD)).unwrap();
        assert!(!cache.has_completion_doc(&key));
        let delivered = cache.deliver_doc(&text, key, doc, false, false).unwrap();
        assert_eq!(delivered.as_deref(), Some("Old doc."));
        assert_eq!(cache.doc_counts(&file), (parses, 1));

        let modified = fs::metadata(&file).unwrap().modified().unwrap();
        fs::write(&file, "package sample\n// New doc.\nvar Value int\n").unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        cache.invalidate_disk_change(&path_key(&file), true);
        let new = cache.read(&file, None, None).unwrap();
        let get =
            |cancelled| cache.eager_completion_doc(&file, &new, range, None, false, cancelled);
        let cancelled = AtomicBool::new(true);
        assert!(get(Some(&cancelled)).is_err());
        assert_eq!(cache.doc_counts(&file), (parses, 1));
        assert_eq!(get(None).unwrap().as_deref(), Some("New doc."));
        assert_eq!(cache.doc_counts(&file), (2 * parses, 2));
        assert_eq!(cache.locator_builds(&file), 2 * usize::from(sliced));
    }

    #[test]
    fn completion_docs_reuse_exact_syntax_and_honor_cancellation() {
        let project = TestProject::new();
        let file = project.write("sample.go", "package sample\n// Old doc.\nvar Value int\n");
        let cache = SharedDiskCache::default();
        let mut parser = super::super::tests::parser();
        let old = cache.read(&file, None, None).unwrap();
        let (old_source, _) = cache
            .completion_doc_syntax(&mut parser, &file, &old, None, None)
            .unwrap();
        let (repeated, _) = cache
            .completion_doc_syntax(&mut parser, &file, &old, Some(old_source.clone()), None)
            .unwrap();
        assert!(Rc::ptr_eq(&old_source, &repeated));

        fs::write(&file, "package sample\n// New doc.\nvar Value int\n").unwrap();
        cache.invalidate_disk_change(&path_key(&file), true);
        let new = cache.read(&file, None, None).unwrap();
        let (new_source, _) = cache
            .completion_doc_syntax(&mut parser, &file, &new, Some(old_source), None)
            .unwrap();
        assert!(new_source.text.contains("New doc."));
        assert!(
            cache
                .completion_doc_syntax(
                    &mut parser,
                    &file,
                    &new,
                    Some(new_source),
                    Some(&AtomicBool::new(true)),
                )
                .is_err()
        );
        assert_eq!(cache.presentation_builds(&file), 0);
    }
}
