mod codec;
mod package;
mod stamp;
mod store;

use sha2::{Digest as _, Sha256};

use super::*;
use crate::semantic::implementation::interface_probe::interface_spellings_cancellable;
pub(super) use codec::Digest;
use codec::{RecordKind, sha256};
pub(super) use stamp::SourceRevision;
use stamp::{JournalStamp, SourceProbe, Verification};
use store::PersistentStore;

static STORE: OnceLock<Option<PersistentStore>> = OnceLock::new();

fn store() -> Option<&'static PersistentStore> {
    STORE
        .get_or_init(PersistentStore::from_environment)
        .as_ref()
}

pub(crate) fn enabled() -> bool {
    #[cfg(test)]
    {
        false
    }
    #[cfg(not(test))]
    {
        store().is_some()
    }
}

pub(crate) fn flush() {
    if let Some(Some(store)) = STORE.get() {
        store.flush(Duration::from_millis(1200));
    }
}

pub(super) struct FileStubs {
    toolchain: Option<Digest>,
    checked: Lru<PathBuf, Option<PreparedDeclarations>>,
    loading: HashMap<PathBuf, Arc<StubFlight>>,
    offered: Lru<PathBuf, u64>,
    disproved: Lru<PathBuf, u64>,
}

type StubFlight = Flight<Option<PreparedDeclarations>>;

impl Default for FileStubs {
    fn default() -> Self {
        Self {
            toolchain: None,
            checked: Lru::new(DECLARATION_ENTRIES, DECLARATION_BYTES),
            loading: HashMap::new(),
            offered: Lru::new(DECLARATION_ENTRIES, 2 * 1024 * 1024),
            disproved: Lru::new(DECLARATION_ENTRIES, 2 * 1024 * 1024),
        }
    }
}

impl FileStubs {
    pub(super) fn invalidate(&mut self, key: &Path) {
        self.checked.remove(key);
        self.loading.remove(key);
        self.offered.remove(key);
    }

    pub(super) fn ready(&self, key: &Path) -> Option<PreparedDeclarations> {
        self.checked.peek(key)?.clone()
    }
}

impl SharedDiskCache {
    pub(in crate::semantic) fn set_stub_toolchain(&self, toolchain: Option<Digest>) {
        if toolchain.is_none() && !self.stub_active() {
            return;
        }
        let mut files = self.files.lock().unwrap();
        if files.stubs.toolchain != toolchain {
            files.stubs = FileStubs {
                toolchain,
                ..FileStubs::default()
            };
        }
        self.persistent_active
            .store(toolchain.is_some(), Ordering::Release);
    }

    pub(in crate::semantic) fn stub_active(&self) -> bool {
        self.persistent_active.load(Ordering::Acquire)
    }

    pub(super) fn start_file_stub(
        &self,
        path: &Path,
        key: &Path,
        generation: u64,
        reserve: impl FnOnce() -> Result<LoadSlot, SharedLoadPending>,
    ) -> Result<SourceRequest<Option<PreparedDeclarations>>> {
        let (toolchain, flight, slot) = {
            let mut files = self.files.foreground()?;
            if files.generation != generation {
                return Err(changed_source(path));
            }
            let Some(toolchain) = files.stubs.toolchain else {
                return Ok(SourceRequest::Cached(None));
            };
            if let Some(ready) = files.stubs.checked.get(key) {
                return Ok(SourceRequest::Cached(ready.clone()));
            }
            if let Some(loading) = files.stubs.loading.get(key) {
                return Ok(SourceRequest::Join(loading.clone()));
            }
            let slot = reserve()?;
            let flight = Arc::new(Flight::new(Some(self.wake.0.clone())));
            files.stubs.loading.insert(key.to_owned(), flight.clone());
            (toolchain, flight, slot)
        };
        let path = path.to_owned();
        let key = key.to_owned();
        let cache = self.clone();
        let producing = flight.clone();
        let abort = AbortOnDrop(Some({
            let key = key.clone();
            let cache = cache.clone();
            let flight = producing.clone();
            move || cache.finish_file_stub(key, &flight, generation, None)
        }));
        slot.submit_traced(
            None,
            Box::new(move |_| {
                let mut abort = abort;
                let prepared = read_file_stub(&path, &key, toolchain, generation);
                cache.finish_file_stub(key, &producing, generation, prepared);
                abort.0.take();
            }),
        )?;
        Ok(SourceRequest::Produce(flight))
    }

    fn finish_file_stub(
        &self,
        key: PathBuf,
        flight: &Arc<StubFlight>,
        generation: u64,
        mut prepared: Option<PreparedDeclarations>,
    ) {
        let mut files = self.files.lock().unwrap();
        if files
            .stubs
            .loading
            .get(&key)
            .is_some_and(|active| Arc::ptr_eq(active, flight))
        {
            files.stubs.loading.remove(&key);
            if files.generation == generation {
                if prepared
                    .as_ref()
                    .is_some_and(|item| files.stubs.disproved.peek(&key) == Some(&item.fingerprint))
                {
                    prepared = None;
                }
                let weight = key.capacity()
                    + prepared
                        .as_ref()
                        .map_or(0, PreparedDeclarations::stub_weight);
                files.stubs.checked.insert(key, prepared.clone(), weight);
                flight.finish(Ok(prepared));
                return;
            }
        }
        flight.finish(Ok(None));
    }

    pub(in crate::semantic) fn load_file_stub(
        &self,
        path: &Path,
        probe: Option<&NavigationProbe>,
    ) -> Result<Option<PreparedDeclarations>> {
        if !self.stub_active() {
            return Ok(None);
        }
        let key = path_key(path);
        let (toolchain, generation) = {
            let files = self.files.lock().unwrap();
            if files.cached.peek(&key).is_some() {
                return Ok(None);
            }
            if let Some(Some(entry)) = files.stubs.checked.peek(&key)
                && entry
                    .ticket
                    .as_ref()
                    .is_some_and(|ticket| ticket.generation == files.generation)
            {
                let entry = entry.clone();
                drop(files);
                if let Some(saved) = entry
                    .ticket
                    .as_ref()
                    .and_then(|ticket| ticket.persistent_revision)
                    && let Ok(source) = SourceProbe::open(path, &key)
                    && verified(&source, saved, "file", &key)
                {
                    return Ok(Some(entry));
                }
                return Ok(None);
            }
            let Some(toolchain) = files.stubs.toolchain else {
                return Ok(None);
            };
            (toolchain, files.generation)
        };
        let prepared = read_file_stub(path, &key, toolchain, generation);
        let mut files = self.files.lock().unwrap();
        if files.generation != generation || files.stubs.toolchain != Some(toolchain) {
            return Ok(None);
        }
        if let Some(entry) = &prepared {
            if files.stubs.disproved.peek(&key) == Some(&entry.fingerprint) {
                return Ok(None);
            }
            let weight = key.capacity() + entry.stub_weight();
            files.stubs.checked.insert(key, prepared.clone(), weight);
            record(probe, |counts| counts.declaration_hits += 1);
        }
        Ok(prepared)
    }

    pub(super) fn enqueue_file_stub(&self, prepared: &PreparedDeclarations) {
        self.enqueue_prepared_stub(prepared, false);
    }

    pub(super) fn enqueue_prepared_stub(&self, prepared: &PreparedDeclarations, background: bool) {
        if !self.stub_active()
            || !prepared.declarations.reliable_declarations
            || !prepared.declarations.reliable_package_scope
        {
            return;
        }
        let (Some(text), Some(ticket)) = (&prepared.text, &prepared.ticket) else {
            return;
        };
        if ticket.captured {
            return;
        }
        self.offer_file_stub(
            prepared.path.clone(),
            ticket.key.clone(),
            ticket.fingerprint,
            Some(ticket.generation),
            text.text.clone(),
            prepared.declarations.clone(),
            background,
        );
    }

    pub(in crate::semantic) fn enqueue_saved_stub(&self, path: &Path, source: &IndexedSource) {
        if !self.stub_active() {
            return;
        }
        let Some(declarations) = source.cached_overlay_declarations() else {
            return;
        };
        if declarations.reliable_declarations && declarations.reliable_package_scope {
            self.offer_file_stub(
                path.to_owned(),
                path_key(path),
                source.fingerprint(),
                None,
                source.text.clone(),
                declarations.clone(),
                false,
            );
        }
    }

    fn offer_file_stub(
        &self,
        path: PathBuf,
        key: PathBuf,
        fingerprint: u64,
        generation: Option<u64>,
        text: Arc<String>,
        declarations: Arc<SharedDeclarations>,
        background: bool,
    ) {
        let Some(store) = store() else { return };
        let files = if background {
            self.files.lock().ok()
        } else {
            self.files.try_lock().ok()
        };
        let Some(mut files) = files else { return };
        let Some(toolchain) = files.stubs.toolchain else {
            return;
        };
        if generation.is_some_and(|generation| files.generation != generation)
            || files.stubs.offered.peek(&key) == Some(&fingerprint)
            || files.stubs.disproved.peek(&key) == Some(&fingerprint)
        {
            return;
        }
        let revision = file_revision_tag(fingerprint);
        let locator = file_locator(toolchain, &key);
        let cache = self.clone();
        let weight = declarations.cache_weight().saturating_add(text.capacity());
        let write_key = key.clone();
        let admitted = store.write(RecordKind::File, locator, revision, weight, move || {
            let source = SourceProbe::open(&path, &write_key).ok()?;
            // The source may have changed after the foreground read.
            let source_revision = source.verify_bytes(text.as_bytes()).ok()??;
            let files = cache.files.lock().ok()?;
            if files.stubs.toolchain != Some(toolchain)
                || files.stubs.disproved.peek(&write_key) == Some(&fingerprint)
            {
                return None;
            }
            drop(files);
            let mut metadata = Vec::new();
            encode_revision(&mut metadata, source_revision, fingerprint);
            let spellings = interface_spellings_cancellable(&text, &SHARED_LOAD);
            metadata.extend(codec::encode_spellings(&spellings)?);
            let body = codec::encode_file(&declarations)?;
            codec::encode_record(RecordKind::File, &locator, &revision, &metadata, &body)
        });
        if admitted {
            let weight = key.capacity() + size_of::<u64>();
            files.stubs.offered.insert(key, fingerprint, weight);
        }
    }

    pub(super) fn note_source_read(&self, key: &Path) {
        if self.stub_active() && telemetry::enabled() {
            if self.files.lock().unwrap().stubs.ready(key).is_some() {
                telemetry::event!("stub_cache", { "outcome": "on_demand_text_read", "kind": "file", "document": telemetry::path_key(key) });
            }
            telemetry::event!("stub_cache", { "outcome": "source_read", "kind": "file", "document": telemetry::path_key(key) });
        }
    }

    pub(super) fn matches_stub_text(&self, key: &Path, text: &str) -> bool {
        if !self.stub_active() {
            return true;
        }
        let ticket = self
            .files
            .lock()
            .unwrap()
            .stubs
            .ready(key)
            .and_then(|entry| entry.ticket);
        let Some(ticket) = ticket else { return true };
        if ticket.source_sha256() == Some(sha256(text.as_bytes())) {
            return true;
        }
        self.invalidate_key(key, false, Removal::Validation);
        false
    }

    pub(in crate::semantic) fn validate_stub_ticket_text(
        &self,
        path: &Path,
        ticket: &FileReadTicket,
        text: &str,
    ) -> Result<()> {
        if ticket
            .source_sha256()
            .is_some_and(|saved| saved != sha256(text.as_bytes()))
        {
            self.invalidate_key(&ticket.key, false, Removal::Validation);
            return Err(changed_source(path));
        }
        Ok(())
    }

    pub(super) fn full_disproves_stub(
        &self,
        path: &Path,
        content: &ContentKey,
        source: &IndexedSource,
    ) -> bool {
        if !self.stub_active() || content.overlay_syntax.is_some() {
            return false;
        }
        let key = path_key(path);
        let hydrated = self.files.lock().unwrap().stubs.ready(&key).filter(|item| {
            item.fingerprint == content.fingerprint
                && item.ticket.as_ref().and_then(FileReadTicket::source_sha256)
                    == Some(sha256(content.text.as_bytes()))
        });
        let projected = hydrated.map(|item| item.declarations).or_else(|| {
            self.parsed
                .lock()
                .unwrap()
                .declarations
                .peek(content)
                .map(|item| item.declarations().clone())
        });
        let Some(projected) = projected else {
            return false;
        };
        match (&projected.summary, source.declaration_summary()) {
            (Some(prior), Some(full)) => prior != full,
            _ => Self::compare_full_projection(&projected, source),
        }
    }

    fn compare_full_projection(prior: &SharedDeclarations, source: &IndexedSource) -> bool {
        let Ok(full) = SharedDeclarations::collect(source, &SHARED_LOAD) else {
            return true;
        };
        match (codec::encode_file(prior), codec::encode_file(&full)) {
            (Some(prior), Some(full)) => prior != full,
            _ => true,
        }
    }

    pub(super) fn disprove_file_stub(&self, path: &Path, content: &ContentKey) {
        if !self.stub_active() || content.overlay_syntax.is_some() {
            return;
        }
        let key = path_key(path);
        let mut files = self.files.lock().unwrap();
        let Some(toolchain) = files.stubs.toolchain else {
            return;
        };
        let fingerprint = content.fingerprint;
        if files.stubs.disproved.peek(&key) == Some(&fingerprint) {
            return;
        }
        files.stubs.invalidate(&key);
        files
            .stubs
            .disproved
            .insert(key.clone(), fingerprint, key.capacity() + 8);
        drop(files);
        self.revoke_persistent_package_content(fingerprint);
        if let Some(store) = store() {
            let locator = file_locator(toolchain, &key);
            store.invalidate(RecordKind::File, locator, file_revision_tag(fingerprint));
            store.invalidate_packages(move |metadata| {
                package::package_contains_revision(metadata, locator, fingerprint)
            });
        }
    }
}

fn file_locator(toolchain: Digest, key: &Path) -> Digest {
    let mut hash = Sha256::new();
    hash.update(b"rs-gopls file v1");
    hash.update(toolchain);
    hash.update(key.as_os_str().as_encoded_bytes());
    hash.finalize().into()
}

fn file_revision_tag(fingerprint: u64) -> Digest {
    sha256(&fingerprint.to_le_bytes())
}

fn read_file_stub(
    path: &Path,
    key: &Path,
    toolchain: Digest,
    generation: u64,
) -> Option<PreparedDeclarations> {
    let store = store()?;
    let (source, fingerprint, observation, declarations, persistent_spellings) = store.read(
        RecordKind::File,
        file_locator(toolchain, key),
        |metadata, body| {
            let mut metadata = metadata;
            let (saved, fingerprint) = decode_revision(&mut metadata)?;
            let Some(source) = SourceProbe::open(path, key).ok() else {
                return Some(None);
            };
            if !verified(&source, saved, "file", key) {
                return Some(None);
            }
            let Some(observation) = source.metadata().ok().map(FileObservation::from_metadata)
            else {
                return Some(None);
            };
            Some(Some((
                saved,
                fingerprint,
                observation,
                Arc::new(codec::decode_file(
                    body,
                    observation.stamp.revision_parts().1,
                )?),
                codec::decode_spellings(metadata)?.map(Arc::new),
            )))
        },
    )??;
    note_hit("file", key);
    Some(PreparedDeclarations {
        declarations,
        text: None,
        persistent_spellings,
        ticket: Some(FileReadTicket {
            observation,
            key: key.to_owned(),
            fingerprint,
            generation,
            captured: false,
            persistent_revision: Some(source),
        }),
        fingerprint,
        path: path.to_owned(),
    })
}

fn note_hit(kind: &'static str, path: &Path) {
    telemetry::event!("stub_cache", {
        "outcome": "persistent_hit", "kind": kind, "document": telemetry::path_key(path),
    });
}

fn verified(
    probe: &SourceProbe,
    revision: SourceRevision,
    kind: &'static str,
    path: &Path,
) -> bool {
    let verification = probe.verify(revision, false);
    let (hit, read) = match verification {
        Ok(Verification::StrongHit) => (true, false),
        Ok(Verification::WeakHit) => (true, true),
        Ok(Verification::Changed { content_read }) => (false, content_read),
        Err(error) => {
            telemetry::event!("stub_cache", {
                "outcome": "stamp_access_error", "kind": kind,
                "document": telemetry::path_key(path), "error_kind": format!("{:?}", error.error.kind()),
            });
            (false, error.content_read)
        }
    };
    if read {
        note_weak_read(kind, path);
    }
    hit
}

fn note_weak_read(kind: &'static str, path: &Path) {
    telemetry::event!("stub_cache", {
        "outcome": "weak_stamp_verify", "kind": kind, "document": telemetry::path_key(path),
    });
    telemetry::event!("stub_cache", {
        "outcome": "source_read", "kind": kind, "document": telemetry::path_key(path),
    });
}

fn encode_revision(out: &mut Vec<u8>, source: SourceRevision, fingerprint: u64) {
    out.extend_from_slice(&source.stamp);
    out.extend_from_slice(&source.source_sha256);
    out.extend_from_slice(&fingerprint.to_le_bytes());
    out.push(u8::from(source.journal.is_some()));
    if let Some(journal) = source.journal {
        for field in [journal.id, journal.file_usn, journal.cursor] {
            out.extend_from_slice(&field.to_le_bytes());
        }
    }
}

fn decode_revision(input: &mut &[u8]) -> Option<(SourceRevision, u64)> {
    fn take<const N: usize>(input: &mut &[u8]) -> Option<[u8; N]> {
        let (bytes, tail) = input.split_at_checked(N)?;
        *input = tail;
        bytes.try_into().ok()
    }
    let stamp = take(input)?;
    let source_sha256 = take(input)?;
    let fingerprint = u64::from_le_bytes(take(input)?);
    let journal = match take(input)? {
        [0] => None,
        [1] => Some(JournalStamp {
            id: u64::from_le_bytes(take(input)?),
            file_usn: u64::from_le_bytes(take(input)?),
            cursor: u64::from_le_bytes(take(input)?),
        }),
        _ => return None,
    };
    Some((
        SourceRevision {
            stamp,
            source_sha256,
            journal,
        },
        fingerprint,
    ))
}

pub(super) use package::{invalidate_package_stub, read_package_stub};
