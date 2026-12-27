use super::*;

#[cfg(test)]
mod tests;

const INLINE_IMPLEMENTATION_DECLARATION_BYTES: usize = 64 * 1024;

struct DeclarationPublication {
    retired: Retired<ContentKey, DeclarationProjection>,
    pool: CacheKind,
    _flight: Arc<DeclarationFlight>,
    _loading: Option<(ContentKey, SourceFlights)>,
}

impl DeclarationPublication {
    fn report(self) {
        self.retired.report(self.pool);
    }
}

impl SharedDiskCache {
    pub(in crate::semantic) fn declarations_snapshot(
        &self,
        parser: &mut Parser,
        path: &Path,
        text: NavigationText,
        cancelled: Option<&AtomicBool>,
        probe: Option<&NavigationProbe>,
    ) -> Result<PreparedDeclarations> {
        self.project_snapshot(parser, path, text, cancelled, probe, false, false)
    }

    pub(in crate::semantic) fn implementation_declarations_snapshot(
        &self,
        parser: &mut Parser,
        path: &Path,
        text: NavigationText,
        cancelled: Option<&AtomicBool>,
        probe: Option<&NavigationProbe>,
        stub_checked: bool,
    ) -> Result<PreparedDeclarations> {
        let inline = text.text.len() <= INLINE_IMPLEMENTATION_DECLARATION_BYTES;
        self.project_snapshot(parser, path, text, cancelled, probe, inline, stub_checked)
    }

    fn project_snapshot(
        &self,
        parser: &mut Parser,
        path: &Path,
        text: NavigationText,
        cancelled: Option<&AtomicBool>,
        probe: Option<&NavigationProbe>,
        inline: bool,
        stub_checked: bool,
    ) -> Result<PreparedDeclarations> {
        let key = ContentKey::new(&text);
        if let Some(core) = self.cached_core_for_bytes(
            path,
            key.fingerprint(),
            &text.text,
            text.read_ticket.as_ref(),
        ) {
            return Ok(PreparedDeclarations::from_text(
                path,
                core,
                text,
                key.fingerprint(),
            ));
        }
        let mut produced = false;
        let declarations =
            self.project_declarations(path, &key, cancelled, probe, inline, |slot, trace| {
                produced = true;
                // A postings or exact read has already checked this file's
                // Stub. Revisit it when another reader has since offered one.
                let ticket = text.read_ticket.clone();
                let probe_stub = !stub_checked
                    || ticket
                        .as_ref()
                        .is_some_and(|ticket| self.has_pending_or_ready_file_stub(&ticket.key));
                let produce =
                    self.declaration_job(path.to_owned(), key.clone(), ticket, probe_stub, trace);
                Self::dispatch_parse(parser, slot, trace, produce)
            })?;
        let mut prepared =
            PreparedDeclarations::from_text(path, declarations, text, key.fingerprint());
        prepared.produced = produced;
        Ok(prepared)
    }

    pub(in crate::semantic) fn source_declarations(
        &self,
        source: &IndexedSource,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Arc<SharedDeclarations>> {
        let key = ContentKey::for_source(source);
        if let ContentKey::Disk { .. } = &key
            && let Some(core) =
                self.cached_core_for_bytes(&source.path, key.fingerprint(), &source.text, None)
        {
            return Ok(core);
        }
        self.project_declarations(&source.path, &key, cancelled, None, false, |slot, trace| {
            let abort = self.abort_parse(&key, DeclarationProducer::Stub);
            let produce = move |source: &IndexedSource, cache: &Self, key: &ContentKey| {
                let mut abort = abort;
                let result = trace::measure(trace, FlightPhase::Index, None, || {
                    cache.collect_declarations(&source.path, source)
                });
                cache.publish_declarations(
                    &source.path,
                    key,
                    DeclarationProducer::Stub,
                    result,
                    trace,
                );
                abort.0.take();
            };
            // The full snapshot already verifies the syntax and byte positions.
            // Refill the bounded declaration cache without parsing it again.
            if let Some(slot) = slot {
                let revision = source.revision();
                let cache = self.clone();
                let key = key.clone();
                slot.submit_traced(
                    trace,
                    Box::new(move |_| produce(&revision.into_indexed(), &cache, &key)),
                )
            } else {
                produce(source, self, &key);
                Ok(())
            }
        })
    }

    fn project_declarations(
        &self,
        path: &Path,
        key: &ContentKey,
        cancelled: Option<&AtomicBool>,
        probe: Option<&NavigationProbe>,
        inline: bool,
        produce: impl FnOnce(Option<LoadSlot>, Option<FlightTrace>) -> Result<()>,
    ) -> Result<Arc<SharedDeclarations>> {
        loop {
            check_cancelled(cancelled.unwrap_or(&SHARED_LOAD))?;
            let mut slot = None;
            let request = {
                let mut parsed = self.parsed.lock().unwrap();
                parsed.request_declarations(
                    path,
                    key,
                    &self.wake.0,
                    DeclarationProducer::Stub,
                    || {
                        // The implementation worker already has a parser. Avoid a
                        // second worker dispatch for a bounded source, while
                        // keeping shared flights and cancellable joins.
                        if inline {
                            Ok(())
                        } else {
                            self.reserve_for(cancelled, &mut slot)
                        }
                    },
                )
            };
            request.trace(Artifact::Declarations);
            match request {
                SourceRequest::Cached(declarations) => return Ok(declarations),
                SourceRequest::Join(flight) => {
                    diagnostic_cold_parse(path);
                    #[cfg(test)]
                    self.test_event(&path_key(path), CacheEvent::WaitDeclarations);
                    return flight.wait(cancelled);
                }
                SourceRequest::Produce(flight) => {
                    let _parse = sample(probe, |counts| &mut counts.parse);
                    produce(slot, flight.trace)?;
                    diagnostic_cold_parse(path);
                    return flight.wait(cancelled);
                }
                SourceRequest::Busy(pending) => pending.wait_for_slot(cancelled)?,
            }
        }
    }

    pub(in crate::semantic) fn parse_snapshot_with(
        &self,
        parser: &mut Parser,
        path: &Path,
        text: NavigationText,
        cancelled: Option<&AtomicBool>,
        probe: Option<&NavigationProbe>,
    ) -> Result<PreparedReferenceSource> {
        let key = ContentKey::new(&text);
        let revision = loop {
            check_cancelled(cancelled.unwrap_or(&SHARED_LOAD))?;
            let mut slot = None;
            let request = {
                let mut parsed = self.parsed.lock().unwrap();
                parsed.request_full(path, &key, &self.wake.0, || {
                    self.reserve_for(cancelled, &mut slot)
                })
            };
            request.trace(Artifact::FullAst);
            match request {
                SourceRequest::Cached(revision) => break revision,
                SourceRequest::Join(flight) => {
                    diagnostic_cold_parse(path);
                    #[cfg(test)]
                    self.test_event(&path_key(path), CacheEvent::WaitParse);
                    break flight.wait(cancelled)?;
                }
                SourceRequest::Produce(flight) => {
                    let _parse = sample(probe, |counts| &mut counts.parse);
                    let produce = self.full_job(
                        path.to_owned(),
                        key.clone(),
                        text.read_ticket.clone(),
                        flight.trace,
                        "full",
                    );
                    Self::dispatch_parse(parser, slot, flight.trace, produce)?;
                    record(probe, |counts| counts.ast_parses += 1);
                    diagnostic_cold_parse(path);
                    break flight.wait(cancelled)?;
                }
                SourceRequest::Busy(pending) => pending.wait_for_slot(cancelled)?,
            }
        };
        Ok(PreparedReferenceSource::new(
            revision,
            path,
            text,
            key.fingerprint(),
        ))
    }

    fn dispatch_parse(
        parser: &mut Parser,
        slot: Option<LoadSlot>,
        trace: Option<FlightTrace>,
        produce: impl FnOnce(&mut Parser) + Send + 'static,
    ) -> Result<()> {
        if let Some(slot) = slot {
            slot.submit_traced(trace, Box::new(produce))
        } else {
            produce(parser);
            Ok(())
        }
    }

    pub(super) fn declaration_job(
        &self,
        path: PathBuf,
        key: ContentKey,
        ticket: Option<FileReadTicket>,
        probe_stub: bool,
        trace: Option<FlightTrace>,
    ) -> impl FnOnce(&mut Parser) + Send + 'static {
        let cache = self.clone();
        let abort = self.abort_parse(&key, DeclarationProducer::Stub);
        move |parser| {
            let mut abort = abort;
            cache.produce_declarations(parser, &path, &key, ticket.as_ref(), probe_stub, trace);
            abort.0.take();
        }
    }

    pub(super) fn full_job(
        &self,
        path: PathBuf,
        key: ContentKey,
        ticket: Option<FileReadTicket>,
        trace: Option<FlightTrace>,
        parse_mode: &'static str,
    ) -> impl FnOnce(&mut Parser) + Send + 'static {
        let cache = self.clone();
        let abort = self.abort_parse(&key, DeclarationProducer::Full);
        move |parser| {
            let mut abort = abort;
            cache.produce_full(parser, &path, &key, ticket.as_ref(), trace, parse_mode);
            abort.0.take();
        }
    }

    pub(super) fn abort_parse(
        &self,
        key: &ContentKey,
        producer: DeclarationProducer,
    ) -> AbortOnDrop<impl FnOnce() + use<>> {
        let parsed = self.parsed.clone();
        let key = key.clone();
        AbortOnDrop(Some(move || {
            let mut parsed = parsed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(loads) = parsed.loading.get_mut(&key) else {
                return;
            };
            let full = if producer == DeclarationProducer::Full {
                loads.full.take()
            } else {
                None
            };
            if let Some(full) = &full {
                full.finish(Err(anyhow::anyhow!("shared Go source parse aborted")));
            }
            let declarations = if loads
                .declarations
                .as_ref()
                .is_some_and(|(owner, _)| *owner == producer)
            {
                loads.declarations.take()
            } else {
                None
            };
            if let Some((_, declarations)) = &declarations {
                declarations.finish(Err(anyhow::anyhow!("shared Go declarations aborted")));
            }
            let _retired = parsed.retire_flights(&key);
            drop(parsed);
        }))
    }

    fn produce_declarations(
        &self,
        parser: &mut Parser,
        path: &Path,
        key: &ContentKey,
        ticket: Option<&FileReadTicket>,
        probe_stub: bool,
        trace: Option<FlightTrace>,
    ) {
        let producer = DeclarationProducer::Stub;
        let full = self.parsed.lock().unwrap().cached.get(key).cloned();
        if let Some(revision) = full {
            let source = revision.as_ref().clone().into_indexed();
            let result = trace::measure(trace, FlightPhase::Index, None, || {
                self.collect_declarations(path, &source)
            });
            self.publish_disk_declarations(path, key, ticket, producer, result, None, false, trace);
            return;
        }

        if probe_stub
            && let Some(ticket) = ticket
            && let Some(prepared) = self.hydrate_file_stub(path, key, ticket)
        {
            self.publish_disk_declarations(
                path,
                key,
                prepared.ticket.as_ref().or(Some(ticket)),
                producer,
                Ok(prepared.declarations),
                prepared.persistent_spellings.as_ref(),
                true,
                trace,
            );
            return;
        }

        #[cfg(test)]
        self.test_event(&path_key(path), CacheEvent::Declarations);
        // Generated tables can be megabytes of declarations without any
        // function bodies. The same syntax checks still run on the full tree.
        let bodies = if key.disk_text().contains("func") {
            scan_function_bodies(key.disk_text())
        } else {
            Some(Vec::new())
        };
        let projected = bodies
            .map(|bodies| {
                self.note_stub_parse(path);
                let mode = if bodies.is_empty() {
                    "full"
                } else {
                    "body_elided"
                };
                trace::measure(trace, FlightPhase::Parse, Some(mode), || {
                    Source::try_parse_dependency_declarations(
                        parser,
                        path,
                        key.disk_text().clone(),
                        &bodies,
                        &SHARED_LOAD,
                        self.large_file_memory(),
                    )
                })
            })
            .transpose()
            .map(Option::flatten)
            .and_then(|source| match source {
                Some(source)
                    if has_reliable_package_scope(source.tree.root_node(), Some(&SHARED_LOAD))? =>
                {
                    // The verified elided tree is about to be discarded. Preserve
                    // only its syntax, never the source or the declaration index.
                    if source.text.len() >= LARGE_DECLARATION_ITEM_BYTES
                        && let Some(ticket) = ticket
                    {
                        self.remember_doc_syntax(ticket, &source);
                    }
                    trace::measure(trace, FlightPhase::Index, None, || {
                        self.collect_declarations(path, &IndexedSource::new(source, None))
                    })
                    .map(Some)
                }
                _ => Ok(None),
            });
        match projected {
            Ok(None) => self.fallback_to_full(parser, path, key, ticket, trace),
            result => self.publish_disk_declarations(
                path,
                key,
                ticket,
                producer,
                result.map(|declarations| declarations.expect("successful projection")),
                None,
                false,
                trace,
            ),
        }
    }

    fn fallback_to_full(
        &self,
        parser: &mut Parser,
        path: &Path,
        key: &ContentKey,
        ticket: Option<&FileReadTicket>,
        trace: Option<FlightTrace>,
    ) {
        let (full, fallback_trace) = {
            let mut parsed = self.parsed.lock().unwrap();
            let cached = parsed.cached.get(key).cloned();
            let Some(loads) = parsed.loading.get_mut(key) else {
                return;
            };
            let full_active = loads.active_full().is_some();
            let Some((owner @ DeclarationProducer::Stub, _)) = &mut loads.declarations else {
                return;
            };
            if full_active {
                // That producer will publish to the existing declaration
                // flight. A loader must never wait for another loader.
                *owner = DeclarationProducer::Full;
                return;
            }
            let full = cached.or_else(|| loads.full.as_ref()?.completed());
            let fallback_trace = if full.is_none() {
                *owner = DeclarationProducer::Full;
                let flight = Flight::traced(&self.wake.0, Artifact::FullAst, path);
                let trace = flight.trace;
                loads.full = Some(Arc::new(flight));
                trace
            } else {
                None
            };
            (full, fallback_trace)
        };
        if let Some(revision) = full {
            let source = revision.as_ref().clone().into_indexed();
            let result = trace::measure(trace, FlightPhase::Index, None, || {
                self.collect_declarations(path, &source)
            });
            self.publish_disk_declarations(
                path,
                key,
                ticket,
                DeclarationProducer::Stub,
                result,
                None,
                false,
                trace,
            );
        } else {
            self.full_job(
                path.to_owned(),
                key.clone(),
                ticket.cloned(),
                fallback_trace,
                "fallback_full",
            )(parser);
        }
    }

    pub(super) fn collect_declarations(
        &self,
        path: &Path,
        source: &IndexedSource,
    ) -> Result<Arc<SharedDeclarations>> {
        #[cfg(test)]
        self.test_event(&path_key(path), CacheEvent::DeclarationBuild);
        #[cfg(not(test))]
        let _ = path;
        SharedDeclarations::collect(source, &SHARED_LOAD).map(Arc::new)
    }

    fn produce_full(
        &self,
        parser: &mut Parser,
        path: &Path,
        key: &ContentKey,
        ticket: Option<&FileReadTicket>,
        trace: Option<FlightTrace>,
        parse_mode: &'static str,
    ) {
        self.note_stub_parse(path);
        #[cfg(test)]
        self.test_event(&path_key(path), CacheEvent::Parse);
        let result = trace::measure(trace, FlightPhase::Parse, Some(parse_mode), || {
            Source::parse_cancellable(parser, path, key.disk_text().clone(), &SHARED_LOAD)
        })
        .and_then(|mut source| {
            source.set_large_file_memory(self.large_file_memory());
            trace::measure(trace, FlightPhase::Index, None, || {
                IndexedSourceRevision::from_disk_source(source, &SHARED_LOAD)
            })
            .map(|(revision, nodes)| (Arc::new(revision), nodes))
        });
        let source = result
            .as_ref()
            .ok()
            .map(|(revision, _)| revision.as_ref().clone().into_indexed());
        let recovery = source.as_ref().is_some_and(|source| {
            !has_reliable_package_scope(source.tree.root_node(), None).unwrap_or(false)
                || self.full_disproves_stub(path, key, source)
        });
        if recovery {
            self.disprove_file_stub(path, key);
        }
        let mut parsed = self.parsed.lock().unwrap();
        let needs_recovery = recovery
            && !matches!(
                parsed.declarations.peek(key),
                Some(DeclarationProjection::FullRecovery(_))
            );
        let _retired_packages =
            needs_recovery.then(|| self.invalidate_package_content(key.fingerprint()));
        let superseded = needs_recovery
            .then(|| parsed.declarations.remove_entry(key))
            .flatten();
        let loads = parsed.loading.get_mut(key).expect("registered full parse");
        if needs_recovery {
            // Prefer the full recovery projection when it disproves the
            // declaration boundaries used by a concurrent elided parse.
            match &mut loads.declarations {
                Some((owner, _)) => *owner = DeclarationProducer::Full,
                None => {
                    loads.declarations = Some((
                        DeclarationProducer::Full,
                        Arc::new(Flight::traced(&self.wake.0, Artifact::Declarations, path)),
                    ))
                }
            }
        }
        let mut large = None;
        let mut files = None;
        let mut declarations =
            if let Some((DeclarationProducer::Full, flight)) = &loads.declarations {
                let declarations_trace = flight.trace;
                drop(parsed);
                if let Some((declarations, full)) = declarations_trace.zip(trace) {
                    declarations.handoff(full);
                }
                let cached = (!recovery)
                    .then(|| {
                        self.cached_core_for_bytes(path, key.fingerprint(), key.disk_text(), ticket)
                    })
                    .flatten();
                let declarations = match (cached, source) {
                    (Some(declarations), _) => Ok(declarations),
                    (None, Some(source)) => {
                        trace::measure(declarations_trace, FlightPhase::Index, None, || {
                            self.collect_declarations(path, &source)
                        })
                    }
                    (None, None) => Err(anyhow::anyhow!(
                        "full Go parse failed: {:#}",
                        result.as_ref().err().unwrap()
                    )),
                };
                if let (Some(ticket), Ok(core)) = (ticket, &declarations) {
                    large = self.prepare_large_core(
                        path,
                        ticket,
                        Some(key.disk_text()),
                        core,
                        None,
                        declarations_trace,
                    );
                    if large.is_some() {
                        files = Some(self.files.lock().unwrap());
                    }
                }
                let declarations =
                    Self::weigh_declarations(path, key, declarations, declarations_trace);
                parsed = self.parsed.lock().unwrap();
                Some(declarations)
            } else {
                None
            };
        let mut retired_full = Retired::empty();
        let result = result.map(|(revision, nodes)| {
            // Tree-sitter does not expose an allocation size. Use a per-node
            // allowance plus the input bytes.
            let weight = nodes
                .saturating_mul(64)
                .saturating_add(key.source_capacity());
            retired_full = parsed.cached.insert(key.clone(), revision.clone(), weight);
            revision
        });
        let mut retired_large = Retired::empty();
        let published =
            parsed.publish_declarations(key, DeclarationProducer::Full, &mut declarations, || {
                if let (Some(files), Some(large)) = (&mut files, large) {
                    retired_large = files.publish_large_core(large, false);
                }
            });
        let full = parsed
            .loading
            .get(key)
            .and_then(|loads| loads.full.as_ref())
            .unwrap();
        full.finish(result);
        let _retired_flights = parsed.retire_flights(key);
        drop(parsed);
        drop(files);
        retired_large.report(CacheKind::LargeDeclarations);
        retired_full.report(CacheKind::FullAst);
        if let Some(published) = published {
            published.report();
        }
        Removal::Recovery.report(CacheKind::Declarations, usize::from(superseded.is_some()));
    }

    pub(super) fn publish_declarations(
        &self,
        path: &Path,
        key: &ContentKey,
        producer: DeclarationProducer,
        result: Result<Arc<SharedDeclarations>>,
        trace: Option<FlightTrace>,
    ) {
        self.publish_disk_declarations(path, key, None, producer, result, None, false, trace);
    }

    fn publish_disk_declarations(
        &self,
        path: &Path,
        key: &ContentKey,
        ticket: Option<&FileReadTicket>,
        producer: DeclarationProducer,
        result: Result<Arc<SharedDeclarations>>,
        spellings: Option<
            &Arc<crate::semantic::implementation::interface_probe::InterfaceSpellings>,
        >,
        hydrated: bool,
        trace: Option<FlightTrace>,
    ) {
        let large = match (ticket, &result) {
            (Some(ticket), Ok(core)) => {
                self.prepare_large_core(path, ticket, Some(key.disk_text()), core, spellings, trace)
            }
            _ => None,
        };
        // Acquire proof before either lock. Publish the detached core only if
        // this flight remains the producer, before any subscriber can resume.
        let mut files = large.as_ref().map(|_| self.files.lock().unwrap());
        let mut result = Some(Self::weigh_declarations(path, key, result, trace));
        let mut retired_large = Retired::empty();
        let published =
            self.parsed
                .lock()
                .unwrap()
                .publish_declarations(key, producer, &mut result, || {
                    if let (Some(files), Some(large)) = (&mut files, large) {
                        retired_large = files.publish_large_core(large, hydrated);
                    }
                });
        drop(files);
        retired_large.report(CacheKind::LargeDeclarations);
        if let Some(published) = published {
            published.report();
        }
    }

    fn weigh_declarations(
        path: &Path,
        key: &ContentKey,
        result: Result<Arc<SharedDeclarations>>,
        trace: Option<FlightTrace>,
    ) -> Result<(Arc<SharedDeclarations>, usize)> {
        result.map(|declarations| {
            let source = key.source_capacity();
            let weight = declarations.cache_weight().saturating_add(source);
            if matches!(key, ContentKey::Overlay { .. }) && weight > LARGE_DECLARATION_ITEM_BYTES {
                Self::report_declaration_rejection(
                    path,
                    &declarations,
                    weight,
                    LARGE_DECLARATION_ITEM_BYTES,
                    trace,
                );
            }
            (declarations, weight)
        })
    }

    pub(super) fn report_large_core_rejection(
        path: &Path,
        core: &SharedDeclarations,
        weight: usize,
        trace: Option<FlightTrace>,
    ) {
        Self::report_declaration_rejection(path, core, weight, LARGE_CORE_ITEM_BYTES, trace);
    }

    fn report_declaration_rejection(
        path: &Path,
        core: &SharedDeclarations,
        weight: usize,
        limit: usize,
        trace: Option<FlightTrace>,
    ) {
        telemetry::completion_shared_declarations(|stats| stats.oversized += 1);
        if !telemetry::enabled() {
            return;
        }
        let core = core.weights();
        let key = weight.saturating_sub(core.index.saturating_add(core.remaining));
        if let Some(summary) = telemetry::cache_summary() {
            let largest = [
                ("file_index", core.index),
                ("other_declarations", core.remaining),
            ]
            .into_iter()
            .max_by_key(|(_, bytes)| *bytes)
            .unwrap();
            summary.reject(telemetry::Rejection {
                cache: CacheKind::LargeDeclarations,
                object: telemetry::object_key(&path_key(path)),
                weight,
                limit,
                size: telemetry::RejectionSize::Declarations {
                    source_capacity: 0,
                    parts: core,
                },
                largest,
                flight_id: trace.map(FlightTrace::id),
            });
        } else if telemetry::verbose() {
            telemetry::event!("shared_disk_lru", {
                "cache": "large_declarations",
                "reason": "oversized_reject",
                "count": 1,
                "flight_id": trace.map(FlightTrace::id),
                "document": telemetry::path_key(&path_key(path)),
                "weight_bytes": weight,
                "limit_bytes": limit,
                "weight_parts": {
                    "source_capacity": 0,
                    "file_index": core.index,
                    "symbols": core.symbols,
                    "completion_metadata": core.completion_metadata,
                    "export_names": core.export_names,
                    "other_index": core.other_index,
                    "other_declarations": core.remaining,
                    "cache_key": key,
                },
            });
        }
    }
}

impl Parsed {
    pub(super) fn request_declarations(
        &mut self,
        path: &Path,
        key: &ContentKey,
        wake: &Sender<()>,
        producer: DeclarationProducer,
        admit: impl FnOnce() -> Result<(), SharedLoadPending>,
    ) -> SourceRequest<Arc<SharedDeclarations>> {
        if let Some(declarations) = self.declarations.get(key) {
            return SourceRequest::Cached(declarations.declarations().clone());
        }
        if let Some((_, flight)) = self
            .loading
            .get(key)
            .and_then(|loads| loads.declarations.as_ref())
        {
            return SourceRequest::Join(flight.clone());
        }
        if let Some(pending) = self.busy().or_else(|| admit().err()) {
            return SourceRequest::Busy(pending);
        }
        let flight = Arc::new(Flight::traced(wake, Artifact::Declarations, path));
        self.loading.entry(key.clone()).or_default().declarations =
            Some((producer, flight.clone()));
        SourceRequest::Produce(flight)
    }

    pub(super) fn request_full(
        &mut self,
        path: &Path,
        key: &ContentKey,
        wake: &Sender<()>,
        admit: impl FnOnce() -> Result<(), SharedLoadPending>,
    ) -> SourceRequest<Arc<IndexedSourceRevision>> {
        if let Some(revision) = self.cached.get(key) {
            return SourceRequest::Cached(revision.clone());
        }
        if let Some(flight) = self.loading.get(key).and_then(|loads| loads.full.as_ref()) {
            return SourceRequest::Join(flight.clone());
        }
        if let Some(pending) = self.busy().or_else(|| admit().err()) {
            return SourceRequest::Busy(pending);
        }
        let provide_declarations = self.declarations.peek(key).is_none();
        let full = Arc::new(Flight::traced(wake, Artifact::FullAst, path));
        let loads = self.loading.entry(key.clone()).or_default();
        loads.full = Some(full.clone());
        if provide_declarations && loads.declarations.is_none() {
            loads.declarations = Some((
                DeclarationProducer::Full,
                Arc::new(Flight::traced(wake, Artifact::Declarations, path)),
            ));
        }
        SourceRequest::Produce(full)
    }

    fn publish_declarations(
        &mut self,
        key: &ContentKey,
        producer: DeclarationProducer,
        result: &mut Option<Result<(Arc<SharedDeclarations>, usize)>>,
        publish_detached_core: impl FnOnce(),
    ) -> Option<DeclarationPublication> {
        let loads = self.loading.get_mut(key)?;
        if loads
            .declarations
            .as_ref()
            .is_none_or(|(owner, _)| *owner != producer)
        {
            return None;
        }
        let result = result.take()?;
        let (_, flight) = loads.declarations.take().unwrap();
        let mut retired = Retired::empty();
        let mut pool = CacheKind::Declarations;
        let result = result.map(|(declarations, weight)| {
            if !self.overlays.admits(key) {
                return declarations;
            }
            publish_detached_core();
            if weight <= DECLARATION_ITEM_BYTES
                || (matches!(key, ContentKey::Overlay { .. })
                    && weight <= LARGE_DECLARATION_ITEM_BYTES)
            {
                let projection = if declarations.reliable_package_scope {
                    DeclarationProjection::Reliable(declarations.clone())
                } else {
                    DeclarationProjection::FullRecovery(declarations.clone())
                };
                let (destination, other) = if weight <= DECLARATION_ITEM_BYTES {
                    (
                        &mut self.declarations.ordinary,
                        &mut self.declarations.large,
                    )
                } else {
                    pool = CacheKind::LargeDeclarations;
                    (
                        &mut self.declarations.large,
                        &mut self.declarations.ordinary,
                    )
                };
                retired = destination.insert_shared_declarations(key.clone(), projection, weight);
                retired.entries.extend(other.remove_entry(key));
            } else {
                retired.entries.extend(self.declarations.remove_entry(key));
                pool = CacheKind::LargeDeclarations;
            }
            declarations
        });
        flight.finish(result);
        Some(DeclarationPublication {
            retired,
            pool,
            _flight: flight,
            _loading: self.retire_flights(key),
        })
    }
}
