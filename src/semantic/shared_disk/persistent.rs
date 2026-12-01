mod codec;
mod package;
mod stamp;
mod store;

use sha2::{Digest as _, Sha256};

use super::*;
use crate::semantic::implementation::interface_probe::interface_spellings_cancellable;
use crate::telemetry::{StubKind, StubOutcome, stub_event};
pub(super) use codec::Digest;
use codec::{RecordKind, sha256};
use stamp::JournalStamp;
pub(super) use stamp::{SourceProbe, SourceRevision, Verification};
pub(super) use store::PersistentStore;
use store::WriteDeferral;

static STORE: OnceLock<Option<PersistentStore>> = OnceLock::new();
const STUB_MISS_TTL: Duration = Duration::from_secs(1);

#[cfg(windows)]
const SCAN_DIRECTORIES: usize = 96;
#[cfg(windows)]
const SCAN_DIRECTORY_ENTRIES: usize = 4096;

#[cfg(windows)]
pub(super) struct ScanDirectories(Lru<PathBuf, Arc<stamp::ScanDirectory>>);

#[cfg(windows)]
impl Default for ScanDirectories {
    fn default() -> Self {
        Self(Lru::new(SCAN_DIRECTORIES, SCAN_DIRECTORY_ENTRIES))
    }
}

#[cfg(windows)]
struct ScanBatch {
    directory: stamp::DirectoryBatch,
    verified_since: Option<package::PackageJournal>,
    used: bool,
}

/// Directory proofs shared by one completion request. Keep the original
/// listing alive through response validation, and fall back to a file probe
/// when the filesystem cannot supply a batch proof.
#[derive(Default)]
pub(in crate::semantic) struct ScanValidation {
    #[cfg(windows)]
    directories: HashMap<PathBuf, Option<ScanBatch>>,
    #[cfg(windows)]
    entries: usize,
}

impl ScanValidation {
    #[cfg(windows)]
    pub(super) fn confirms(
        &mut self,
        path: &Path,
        key: &Path,
        proof: SourceRevision,
        cache: &Mutex<ScanDirectories>,
    ) -> bool {
        let Some(directory) = path.parent().filter(|_| proof.journal.is_some()) else {
            return false;
        };
        let batch = if let Some(batch) = self.directories.get_mut(directory) {
            batch
        } else if self.directories.len() < SCAN_DIRECTORIES {
            let previous = cache.lock().unwrap().0.get(directory).cloned();
            let opened = previous
                .as_ref()
                .and_then(|previous| stamp::DirectoryBatch::reopen_scan(directory, previous))
                .map(|(batch, cursor)| (batch, Some(cursor)))
                .or_else(|| stamp::DirectoryBatch::open(directory).map(|batch| (batch, None)))
                .filter(|(batch, _)| self.entries + batch.entry_count() <= SCAN_DIRECTORY_ENTRIES)
                .map(|(directory, verified_since)| {
                    self.entries += directory.entry_count();
                    ScanBatch {
                        directory,
                        verified_since,
                        used: false,
                    }
                });
            self.directories
                .entry(directory.to_owned())
                .insert_entry(opened)
                .into_mut()
        } else {
            return false;
        };
        batch.as_mut().is_some_and(|batch| {
            let confirmed = batch.directory.confirms_scan(
                directory,
                path,
                key,
                proof,
                &mut batch.verified_since,
            );
            batch.used |= confirmed;
            confirmed
        })
    }

    #[cfg(windows)]
    pub(super) fn finish(&mut self, cache: &Mutex<ScanDirectories>, queue: &QueueWake) -> bool {
        self.entries = 0;
        let mut checks: Vec<_> = std::mem::take(&mut self.directories)
            .into_iter()
            .filter_map(|(path, batch)| Some((path, batch.filter(|batch| batch.used)?)))
            .collect();
        if checks.is_empty() {
            return true;
        }
        let verify = |checks: Vec<(PathBuf, ScanBatch)>| {
            checks
                .into_iter()
                .map(|(path, batch)| {
                    let since = batch.verified_since.expect("verified scan batch");
                    let snapshot = batch.directory.finish_scan(&path, since)?;
                    Some((path, snapshot))
                })
                .collect::<Option<Vec<_>>>()
        };
        // Reuse the shared loaders for wide searches. The completion worker
        // checks the remaining directories inline, including under queue pressure.
        let (send, receive) = bounded(3);
        let group = checks.len().div_ceil(4);
        let mut submitted = 0;
        while checks.len() > 8 && checks.len() > group {
            let Ok(slot) = queue.try_reserve() else {
                break;
            };
            let work = checks.split_off(checks.len() - group);
            let send = send.clone();
            if slot
                .submit(Box::new(move |_| {
                    let _ = send.send(verify(work));
                }))
                .is_err()
            {
                return false;
            }
            submitted += 1;
        }
        drop(send);
        let Some(mut verified) = verify(checks) else {
            return false;
        };
        for _ in 0..submitted {
            let Some(result) = receive.recv().ok().flatten() else {
                return false;
            };
            verified.extend(result);
        }
        let mut cache = cache.lock().unwrap();
        for (path, snapshot) in verified {
            let weight = snapshot.weight();
            cache.0.insert_untracked(path, Arc::new(snapshot), weight);
        }
        true
    }
}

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

pub(in crate::semantic) fn defer_writes() -> Option<WriteDeferral<'static>> {
    STORE.get()?.as_ref().map(PersistentStore::defer_writes)
}

pub(super) struct FileStubs {
    toolchain: Option<Digest>,
    checked: Lru<PathBuf, Option<PreparedDeclarations>>,
    hot_misses: Lru<PathBuf, ((FileObservation, u64), Instant)>,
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
            hot_misses: Lru::new(DECLARATION_ENTRIES, 2 * 1024 * 1024),
            loading: HashMap::new(),
            offered: Lru::new(DECLARATION_ENTRIES, 2 * 1024 * 1024),
            disproved: Lru::new(DECLARATION_ENTRIES, 2 * 1024 * 1024),
        }
    }
}

impl FileStubs {
    pub(super) fn invalidate(&mut self, key: &Path) -> Option<PreparedDeclarations> {
        let retired = self.checked.remove(key).flatten();
        self.hot_misses.remove(key);
        self.loading.remove(key);
        self.offered.remove(key);
        retired
    }

    pub(super) fn ready(&self, key: &Path) -> Option<PreparedDeclarations> {
        self.checked.peek(key)?.clone()
    }

    pub(super) fn has_ready(&self, key: &Path) -> bool {
        self.checked.peek(key).is_some_and(Option::is_some)
    }

    pub(super) fn has_pending_or_ready(&self, key: &Path) -> bool {
        self.has_ready(key) || self.loading.contains_key(key) || self.offered.peek(key).is_some()
    }
}

impl SharedDiskCache {
    fn file_store(&self) -> Option<&PersistentStore> {
        #[cfg(test)]
        if let Some(store) = &self.file_store {
            return Some(store);
        }
        store()
    }

    pub(in crate::semantic) fn set_stub_toolchain(&self, toolchain: Option<Digest>) {
        if toolchain.is_none() && !self.stub_active() {
            return;
        }
        let retired = {
            let mut files = self.files.lock().unwrap();
            let retired = (files.stubs.toolchain != toolchain).then(|| {
                let next = FileStubs {
                    toolchain,
                    ..FileStubs::default()
                };
                std::mem::replace(&mut files.stubs, next)
            });
            self.persistent_active
                .store(toolchain.is_some(), Ordering::Release);
            retired
        };
        drop(retired);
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
                let prepared = cache.file_store().and_then(|store| {
                    read_file_stub(store, &path, &key, toolchain, generation, None)
                });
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
                let disproved = prepared.as_ref().is_some_and(|item| {
                    files.stubs.disproved.peek(&key) == Some(&item.fingerprint)
                });
                let disproved = if disproved { prepared.take() } else { None };
                if prepared.is_some() {
                    files.stubs.hot_misses.remove(&key);
                }
                let weight = key.capacity()
                    + prepared
                        .as_ref()
                        .map_or(0, PreparedDeclarations::stub_weight);
                let retired = files
                    .stubs
                    .checked
                    .insert_untracked(key, prepared.clone(), weight);
                flight.finish(Ok(prepared));
                drop(files);
                drop((retired, disproved));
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
        let warm = {
            let files = self.files.lock().unwrap();
            files
                .cached
                .peek(&key)
                .map(|text| (text.clone(), files.generation))
        };
        if let Some((warm, generation)) = warm {
            let text = warm.navigation_text(&key, generation);
            let content = ContentKey::new(&text);
            let prepared =
                self.hydrate_file_stub(path, &content, text.read_ticket.as_ref().unwrap());
            if prepared.is_some() {
                record(probe, |counts| counts.declaration_hits += 1);
            }
            return Ok(prepared);
        }
        let (toolchain, generation) = {
            let files = self.files.lock().unwrap();
            if let Some(Some(entry)) = files.stubs.checked.peek(&key)
                && entry
                    .ticket
                    .as_ref()
                    .is_some_and(|ticket| ticket.generation == files.generation)
            {
                let entry = entry.clone();
                let generation = files.generation;
                let toolchain = files.stubs.toolchain;
                drop(files);
                if let Some(saved) = entry
                    .ticket
                    .as_ref()
                    .and_then(|ticket| ticket.persistent_revision)
                    && let Ok(source) = SourceProbe::open(path, &key)
                    && verified(&source, saved, StubKind::File, &key)
                {
                    let files = self.files.lock().unwrap();
                    if files.generation == generation
                        && files.stubs.toolchain == toolchain
                        && files.stubs.disproved.peek(&key) != Some(&entry.fingerprint)
                    {
                        return Ok(Some(entry));
                    }
                }
                return Ok(None);
            }
            let Some(toolchain) = files.stubs.toolchain else {
                return Ok(None);
            };
            (toolchain, files.generation)
        };
        let prepared = self
            .file_store()
            .and_then(|store| read_file_stub(store, path, &key, toolchain, generation, None));
        let mut files = self.files.lock().unwrap();
        if files.generation != generation || files.stubs.toolchain != Some(toolchain) {
            return Ok(None);
        }
        if let Some(entry) = &prepared {
            if files.stubs.disproved.peek(&key) == Some(&entry.fingerprint) {
                return Ok(None);
            }
            let weight = key.capacity() + entry.stub_weight();
            files.stubs.hot_misses.remove(&key);
            let retired = files
                .stubs
                .checked
                .insert_untracked(key, prepared.clone(), weight);
            drop(files);
            drop(retired);
            record(probe, |counts| counts.declaration_hits += 1);
        }
        Ok(prepared)
    }

    // Called by the declaration flight owner with the exact bytes it would
    // otherwise parse. Captured bytes can use a matching record after a path
    // change, but cannot publish a path binding for that old revision.
    pub(super) fn hydrate_file_stub(
        &self,
        path: &Path,
        content: &ContentKey,
        ticket: &FileReadTicket,
    ) -> Option<PreparedDeclarations> {
        if !self.stub_active() || ticket.key != path_key(path) {
            return None;
        }
        let key = &ticket.key;
        let fingerprint = content.fingerprint();
        let revision = (ticket.observation, fingerprint);
        let (toolchain, checked) = {
            let mut files = self.files.lock().unwrap();
            if files.stubs.disproved.peek(key) == Some(&fingerprint) {
                return None;
            }
            let checked = files.stubs.ready(key).filter(|entry| {
                entry
                    .ticket
                    .as_ref()
                    .is_some_and(|saved| saved.same_revision(ticket))
            });
            if checked.is_none()
                && files
                    .stubs
                    .hot_misses
                    .get(key)
                    .is_some_and(|(miss, at)| *miss == revision && at.elapsed() < STUB_MISS_TTL)
            {
                return None;
            }
            (files.stubs.toolchain?, checked)
        };
        let digest = sha256(content.disk_text().as_bytes());
        let checked = checked.filter(|entry| {
            entry
                .ticket
                .as_ref()
                .and_then(|saved| saved.persistent_revision)
                .is_some_and(|saved| warm_stub_matches(path, ticket, saved, digest))
        });
        let prepared = if let Some(mut checked) = checked {
            let persistent_revision = checked.ticket.and_then(|saved| saved.persistent_revision);
            checked.ticket = Some(FileReadTicket {
                persistent_revision,
                ..ticket.clone()
            });
            Some(checked)
        } else {
            read_file_stub(
                self.file_store()?,
                path,
                key,
                toolchain,
                ticket.generation,
                Some((ticket, digest)),
            )
        };
        let mut files = self.files.lock().unwrap();
        if files.stubs.toolchain != Some(toolchain)
            || files.stubs.disproved.peek(key) == Some(&fingerprint)
        {
            return None;
        }
        if ticket.captured {
            return prepared;
        }
        if files.generation != ticket.generation {
            return None;
        }
        let retired = if let Some(entry) = &prepared {
            files.stubs.hot_misses.remove(key);
            let retired = files.stubs.checked.insert_untracked(
                key.clone(),
                prepared.clone(),
                key.capacity() + entry.stub_weight(),
            );
            files
                .stubs
                .offered
                .insert(key.clone(), fingerprint, key.capacity() + size_of::<u64>());
            Some(retired)
        } else {
            let miss = (revision, Instant::now());
            files
                .stubs
                .hot_misses
                .insert(key.clone(), miss, key.capacity() + size_of_val(&miss));
            None
        };
        drop(files);
        drop(retired);
        prepared
    }

    pub(in crate::semantic) fn enqueue_file_stub(&self, prepared: &PreparedDeclarations) {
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
        if declarations.scalar_elided {
            return;
        }
        let Some(store) = self.file_store() else {
            return;
        };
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
            Some(move |buffers: &mut codec::RecordBuffers| {
                let spellings = interface_spellings_cancellable(&text, &SHARED_LOAD);
                buffers.file(
                    &locator,
                    &revision,
                    source_revision,
                    fingerprint,
                    &spellings,
                    &declarations,
                )
            })
        });
        if admitted {
            let weight = key.capacity() + size_of::<u64>();
            files.stubs.offered.insert(key, fingerprint, weight);
        }
    }

    pub(super) fn note_source_read(&self, key: &Path, on_demand: bool) {
        if self.stub_active() {
            if on_demand {
                stub_event(StubKind::File, StubOutcome::OnDemandTextRead, key, None);
            }
            stub_event(StubKind::File, StubOutcome::SourceRead, key, None);
        }
    }

    pub(super) fn note_stub_parse(&self, path: &Path) {
        if self.stub_active() {
            if let Some(summary) = telemetry::cache_summary() {
                summary.stub(StubKind::File, StubOutcome::Parse);
            } else if telemetry::verbose() {
                stub_event(StubKind::File, StubOutcome::Parse, &path_key(path), None);
            }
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
        if !self.stub_active() || matches!(content, ContentKey::Overlay { .. }) {
            return false;
        }
        let key = path_key(path);
        let hydrated = self.files.lock().unwrap().stubs.ready(&key);
        let hydrated = hydrated.filter(|item| {
            item.fingerprint == content.fingerprint()
                && item.ticket.as_ref().and_then(FileReadTicket::source_sha256)
                    == Some(sha256(content.disk_text().as_bytes()))
        });
        let projected = hydrated.map(|item| item.declarations).or_else(|| {
            self.parsed
                .lock()
                .unwrap()
                .declarations
                .peek(content)
                .map(|item| item.declarations().clone())
        });
        // Elided interiors use a distinct summary representation and their
        // projections are excluded from v3 records.
        let Some(projected) = projected.filter(|projected| !projected.scalar_elided) else {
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
        if !self.stub_active() || matches!(content, ContentKey::Overlay { .. }) {
            return;
        }
        let key = path_key(path);
        let mut files = self.files.lock().unwrap();
        let Some(toolchain) = files.stubs.toolchain else {
            return;
        };
        let fingerprint = content.fingerprint();
        if files.stubs.disproved.peek(&key) == Some(&fingerprint) {
            return;
        }
        let retired = files.stubs.invalidate(&key);
        files
            .stubs
            .disproved
            .insert(key.clone(), fingerprint, key.capacity() + 8);
        drop(files);
        drop(retired);
        self.revoke_persistent_package_content(fingerprint);
        if let Some(store) = self.file_store() {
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

fn warm_stub_matches(
    path: &Path,
    ticket: &FileReadTicket,
    saved: SourceRevision,
    digest: Digest,
) -> bool {
    digest == saved.source_sha256
        && (ticket.captured
            || SourceProbe::open_for_content(path, &ticket.key).is_ok_and(|source| {
                source.metadata().ok().map(FileObservation::from_metadata)
                    == Some(ticket.observation)
                    && source.accepts_fingerprint(saved, digest)
            }))
}

fn read_file_stub(
    store: &PersistentStore,
    path: &Path,
    key: &Path,
    toolchain: Digest,
    generation: u64,
    warm: Option<(&FileReadTicket, Digest)>,
) -> Option<PreparedDeclarations> {
    let (source, fingerprint, observation, declarations, persistent_spellings) = store.read(
        RecordKind::File,
        file_locator(toolchain, key),
        |metadata, body| {
            let mut metadata = metadata;
            let (saved, fingerprint) = decode_revision(&mut metadata)?;
            let observation = match warm {
                Some((ticket, digest)) => {
                    if ticket.fingerprint != fingerprint
                        || !warm_stub_matches(path, ticket, saved, digest)
                    {
                        return Some(None);
                    }
                    ticket.observation
                }
                None => {
                    let Some(source) = SourceProbe::open(path, key).ok() else {
                        return Some(None);
                    };
                    if !verified(&source, saved, StubKind::File, key) {
                        return Some(None);
                    }
                    let Some(observation) =
                        source.metadata().ok().map(FileObservation::from_metadata)
                    else {
                        return Some(None);
                    };
                    observation
                }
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
    note_hit(StubKind::File, key);
    Some(PreparedDeclarations {
        declarations,
        text: None,
        persistent_spellings,
        ticket: Some(FileReadTicket {
            observation,
            key: key.to_owned(),
            fingerprint,
            generation,
            captured: warm.is_some_and(|(ticket, _)| ticket.captured),
            scanned: warm.is_some_and(|(ticket, _)| ticket.scanned),
            persistent_revision: Some(source),
        }),
        fingerprint,
        path: path.to_owned(),
        produced: false,
    })
}

fn note_hit(kind: StubKind, path: &Path) {
    stub_event(kind, StubOutcome::PersistentHit, path, None);
}

fn verified(probe: &SourceProbe, revision: SourceRevision, kind: StubKind, path: &Path) -> bool {
    let verification = probe.verify(revision, false);
    let (hit, read) = match verification {
        Ok(Verification::StrongHit) => (true, false),
        Ok(Verification::WeakHit) => (true, true),
        Ok(Verification::Changed { content_read }) => (false, content_read),
        Err(error) => {
            stub_event(
                kind,
                StubOutcome::StampAccessError,
                path,
                Some(error.error.kind()),
            );
            (false, error.content_read)
        }
    };
    if read {
        note_weak_read(kind, path);
    }
    hit
}

fn note_weak_read(kind: StubKind, path: &Path) {
    stub_event(kind, StubOutcome::WeakStampVerify, path, None);
    stub_event(kind, StubOutcome::SourceRead, path, None);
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
