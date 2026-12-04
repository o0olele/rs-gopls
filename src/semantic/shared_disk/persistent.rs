mod codec;
mod package;
mod stamp;
mod store;

use sha2::{Digest as _, Sha256};

use super::*;
use crate::semantic::implementation::interface_probe::interface_spellings_cancellable;
use crate::semantic::index::ExportNames;
use crate::symbols::{DiagnosticOutline, collect_diagnostic_outline};
use crate::telemetry::{StubKind, StubOutcome, stub_event};
use codec::RecordKind;
pub(super) use codec::{Digest, sha256};
use stamp::JournalStamp;
pub(super) use stamp::{SourceProbe, SourceRevision, Verification};
pub(super) use store::PersistentStore;
use store::WriteDeferral;

static STORE: OnceLock<Option<PersistentStore>> = OnceLock::new();
const STUB_MISS_TTL: Duration = Duration::from_secs(1);
const EXPORT_SUMMARY_BYTES: usize = 8 * 1024 * 1024;
const EXPORT_FILES_PER_REQUEST: usize = 8192;

#[cfg(windows)]
// A broad completion can consult directories from both the module graph and SDK.
const SCAN_DIRECTORIES: usize = 768;
#[cfg(windows)]
const SCAN_DIRECTORY_ENTRIES: usize = 16_384;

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
    export_files: HashMap<PathBuf, ExportProof>,
}

struct ExportProof {
    revision: SourceRevision,
    epoch: u64,
    probe_path: Option<PathBuf>,
}

impl ScanValidation {
    pub(super) fn finish_export_files(&self, cancelled: Option<&AtomicBool>) -> Result<bool> {
        check_optional_cancelled(cancelled)?;
        for (key, proof) in &self.export_files {
            let Some(path) = &proof.probe_path else {
                continue;
            };
            check_optional_cancelled(cancelled)?;
            let current = SourceProbe::open(path, key)
                .is_ok_and(|probe| probe.confirms_strong(proof.revision));
            check_optional_cancelled(cancelled)?;
            if !current {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(super) fn finish_export_epochs(
        &mut self,
        cache: &SharedDiskCache,
        cancelled: Option<&AtomicBool>,
    ) -> Result<bool> {
        check_optional_cancelled(cancelled)?;
        let epochs = std::mem::take(&mut self.export_files);
        if epochs.is_empty() {
            return Ok(true);
        }
        let files = cache.files.lock().unwrap();
        for (key, proof) in &epochs {
            check_optional_cancelled(cancelled)?;
            if !files.path_is_current(key, proof.epoch) {
                return Ok(false);
            }
        }
        Ok(true)
    }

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
    pub(super) fn finish(
        &mut self,
        cache: &Mutex<ScanDirectories>,
        queue: &QueueWake,
        cancel: Option<&CancelToken>,
    ) -> Result<bool> {
        let cancelled = cancel.map(CancelToken::flag);
        check_optional_cancelled(cancelled)?;
        self.entries = 0;
        let mut checks: Vec<_> = std::mem::take(&mut self.directories)
            .into_iter()
            .filter_map(|(path, batch)| Some((path, batch.filter(|batch| batch.used)?)))
            .collect();
        if checks.is_empty() {
            return Ok(true);
        }
        let verify = |checks: Vec<(PathBuf, ScanBatch)>,
                      cancelled: Option<&AtomicBool>|
         -> Result<Option<Vec<_>>> {
            let mut verified = Vec::with_capacity(checks.len());
            for (path, batch) in checks {
                check_optional_cancelled(cancelled)?;
                let since = batch.verified_since.expect("verified scan batch");
                let snapshot = batch.directory.finish_scan(&path, since, cancelled);
                check_optional_cancelled(cancelled)?;
                let Some(snapshot) = snapshot else {
                    return Ok(None);
                };
                verified.push((path, snapshot));
            }
            Ok(Some(verified))
        };
        // Reuse the shared loaders for wide searches. The completion worker
        // checks the remaining directories inline, including under queue pressure.
        let (send, receive) = bounded(3);
        let group = checks.len().div_ceil(4);
        let mut submitted = 0;
        while checks.len() > 8 && checks.len() > group {
            check_optional_cancelled(cancelled)?;
            let Ok(slot) = queue.try_reserve() else {
                break;
            };
            let work = checks.split_off(checks.len() - group);
            let send = send.clone();
            let cancel = cancel.cloned();
            if slot
                .submit(Box::new(move |_| {
                    let outcome = verify(work, cancel.as_ref().map(CancelToken::flag));
                    let _ = send.send(outcome);
                }))
                .is_err()
            {
                return Ok(false);
            }
            submitted += 1;
        }
        drop(send);
        let Some(mut verified) = verify(checks, cancelled)? else {
            return Ok(false);
        };
        for _ in 0..submitted {
            let Some(result) = receive_scan_group(&receive, cancelled)?
                .transpose()?
                .flatten()
            else {
                return Ok(false);
            };
            verified.extend(result);
        }
        check_optional_cancelled(cancelled)?;
        let mut cache = cache.lock().unwrap();
        check_optional_cancelled(cancelled)?;
        for (path, snapshot) in verified {
            let weight = snapshot.weight();
            cache.0.insert_untracked(path, Arc::new(snapshot), weight);
        }
        Ok(true)
    }
}

#[cfg(windows)]
fn receive_scan_group<T>(
    receive: &Receiver<T>,
    cancelled: Option<&AtomicBool>,
) -> Result<Option<T>> {
    loop {
        check_optional_cancelled(cancelled)?;
        match receive.recv_timeout(CANCELLATION_INTERVAL) {
            Ok(group) => return Ok(Some(group)),
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => return Ok(None),
        }
    }
}

#[cfg(all(test, windows))]
#[test]
fn scan_group_wait_cancels_without_waiting_for_the_producer() {
    let (producer, receive) = bounded::<()>(1);
    let (started, running) = bounded(0);
    let (result, done) = bounded(1);
    let cancel = CancelToken::default();
    thread::scope(|scope| {
        scope.spawn(|| {
            started.send(()).unwrap();
            result
                .send(receive_scan_group(&receive, Some(cancel.flag())))
                .unwrap();
        });
        running.recv().unwrap();
        cancel.cancel();
        let result = done.recv_timeout(Duration::from_secs(1));
        drop(producer);
        assert!(result.unwrap().is_err());
    });
}

#[cfg(all(test, windows))]
#[test]
fn export_scan_batches_wide_directory_sets_and_rechecks_used_proofs() {
    use crate::test_support::TestProject;

    let project = TestProject::new();
    let paths: Vec<_> = (0..128)
        .flat_map(|directory| (0..2).map(move |source| format!("dep{directory:03}/api{source}.go")))
        .map(|path| project.write(&path, "package dep\nconst Original = 1\n"))
        .collect();
    let proofs: Vec<_> = paths
        .into_iter()
        .map(|path| {
            let key = path_key(&path);
            let proof = SourceProbe::open(&path, &key).unwrap().read().unwrap().1;
            (path, key, proof)
        })
        .collect();
    if proofs.iter().any(|(_, _, proof)| proof.journal.is_none()) {
        return;
    }

    let cache = SharedDiskCache::default();
    let epoch = cache.generation();
    let mut scan = ScanValidation::default();
    for (path, key, proof) in &proofs {
        assert!(cache.proves_completion_exports(path, key, *proof, epoch, &mut scan));
    }
    assert_eq!(scan.directories.len(), 128);
    assert_eq!(scan.export_files.len(), 256);
    assert!(
        scan.export_files
            .values()
            .all(|proof| proof.probe_path.is_none())
    );
    assert!(cache.finish_completion_scan(&mut scan, None).unwrap());

    let (path, key, proof) = &proofs[0];
    let mut weak = *proof;
    weak.journal = None;
    assert!(!cache.proves_completion_exports(path, key, weak, epoch, &mut scan));
    assert!(cache.proves_completion_exports(path, key, *proof, epoch, &mut scan));
    let cancel = CancelToken::default();
    cancel.cancel();
    assert!(
        cache
            .finish_completion_scan(&mut scan, Some(&cancel))
            .is_err()
    );

    assert!(cache.proves_completion_exports(path, key, *proof, epoch, &mut scan));
    cache.invalidate_disk_change(key, true);
    assert!(!cache.finish_completion_scan(&mut scan, None).unwrap());

    let mut scan = ScanValidation::default();
    assert!(cache.proves_completion_exports(path, key, *proof, cache.generation(), &mut scan));
    let modified = fs::metadata(path).unwrap().modified().unwrap();
    fs::write(path, "package dep\nconst Original = 2\n").unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    assert!(!cache.finish_completion_scan(&mut scan, None).unwrap());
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
    if let Some(Some(store)) = STORE.get()
        && !store.flush(Duration::from_millis(1200))
    {
        crate::telemetry::event!("stub_cache_flush_incomplete", {});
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
    export_summaries: Lru<PathBuf, StubExportSummary>,
}

#[derive(Clone)]
struct StubExportSummary {
    names: Arc<ExportNames>,
    revision: SourceRevision,
    fingerprint: u64,
    generation: u64,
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
            export_summaries: Lru::new(DECLARATION_ENTRIES, EXPORT_SUMMARY_BYTES),
        }
    }
}

impl FileStubs {
    pub(super) fn invalidate(&mut self, key: &Path) -> Option<PreparedDeclarations> {
        let retired = self.checked.remove(key).flatten();
        self.hot_misses.remove(key);
        self.loading.remove(key);
        self.offered.remove(key);
        self.export_summaries.remove(key);
        retired
    }

    pub(super) fn ready(&self, key: &Path) -> Option<PreparedDeclarations> {
        self.checked.peek(key)?.clone()
    }

    pub(super) fn has_ready(&self, key: &Path) -> bool {
        self.checked.peek(key).is_some_and(Option::is_some)
    }

    pub(super) fn is_disproved(&self, key: &Path, fingerprint: u64) -> bool {
        self.disproved.peek(key) == Some(&fingerprint)
    }

    pub(super) fn has_pending_or_ready(&self, key: &Path) -> bool {
        self.has_ready(key) || self.loading.contains_key(key) || self.offered.peek(key).is_some()
    }
}

impl SharedDiskCache {
    #[cfg(test)]
    pub(in crate::semantic) fn with_test_stubs(directory: PathBuf, toolchain: Digest) -> Self {
        let mut cache = Self::default();
        cache.file_store = Some(PersistentStore::open(directory).expect("test Stub store"));
        cache.set_stub_toolchain(Some(toolchain));
        cache
    }

    #[cfg(test)]
    pub(in crate::semantic) fn flush_test_stubs(&self) -> bool {
        self.file_store
            .as_ref()
            .unwrap()
            .flush(Duration::from_secs(5))
    }

    /// A negative pruning proof must avoid reading source again. If the OS
    /// cannot attest the stored journal revision, the caller uses its scanner.
    fn proves_completion_exports(
        &self,
        path: &Path,
        key: &Path,
        revision: SourceRevision,
        generation: u64,
        validation: &mut ScanValidation,
    ) -> bool {
        let epoch_is_current = || {
            self.generation() == generation
                || self.files.lock().unwrap().path_is_current(key, generation)
        };
        if revision.journal.is_none() || !epoch_is_current() {
            return false;
        }
        if let Some(previous) = validation.export_files.get(key) {
            return previous.revision == revision && previous.epoch == generation;
        }
        if validation.export_files.len() >= EXPORT_FILES_PER_REQUEST {
            return false;
        }
        #[cfg(windows)]
        let directory_proof =
            validation.confirms(path, key, revision, &self.completion_scan_directories);
        #[cfg(not(windows))]
        let directory_proof = false;
        if (!directory_proof
            && !SourceProbe::open(path, key).is_ok_and(|probe| probe.confirms_strong(revision)))
            || !epoch_is_current()
        {
            return false;
        }
        validation.export_files.insert(
            key.to_owned(),
            ExportProof {
                revision,
                epoch: generation,
                probe_path: (!directory_proof).then(|| path.to_owned()),
            },
        );
        true
    }

    pub(in crate::semantic) fn completion_exports_are_current(
        &self,
        path: &Path,
        key: &Path,
        ticket: &FileReadTicket,
        validation: &mut ScanValidation,
    ) -> bool {
        ticket.key == key
            && !ticket.captured
            && ticket.persistent_revision.is_some_and(|revision| {
                self.proves_completion_exports(path, key, revision, ticket.generation, validation)
            })
    }

    pub(in crate::semantic) fn retained_completion_exports(
        &self,
        key: &Path,
    ) -> Option<(Arc<ExportNames>, FileReadTicket)> {
        let files = self.files.lock().unwrap();
        if let Some(entry) = files.large_core.peek(key) {
            return Some((entry.core.index.export_names.clone()?, entry.ticket.clone()));
        }
        let prepared = files.stubs.ready(key)?;
        Some((
            prepared.declarations.index.export_names.clone()?,
            prepared.ticket?,
        ))
    }

    pub(in crate::semantic) fn load_completion_stub_exports(
        &self,
        path: &Path,
        key: &Path,
        validation: &mut ScanValidation,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Option<Arc<ExportNames>>> {
        check_optional_cancelled(cancelled)?;
        let Some(store) = self.file_store().filter(|_| self.stub_active()) else {
            return Ok(None);
        };
        let (toolchain, generation, cached) = {
            let mut files = self.files.lock().unwrap();
            let Some(toolchain) = files.stubs.toolchain else {
                return Ok(None);
            };
            (
                toolchain,
                files.generation,
                files.stubs.export_summaries.get(key).cloned(),
            )
        };
        if let Some(entry) = cached {
            if self.proves_completion_exports(
                path,
                key,
                entry.revision,
                entry.generation,
                validation,
            ) {
                return Ok(Some(entry.names));
            }
            let mut files = self.files.lock().unwrap();
            if files
                .stubs
                .export_summaries
                .peek(key)
                .is_some_and(|cached| Arc::ptr_eq(&cached.names, &entry.names))
            {
                files.stubs.export_summaries.remove(key);
            }
            return Ok(None);
        }
        let entry = store
            .read(
                RecordKind::File,
                file_locator(toolchain, key),
                |metadata, _| {
                    let mut metadata = metadata;
                    let (revision, fingerprint) = decode_revision(&mut metadata)?;
                    let (exports, _) = codec::split_file_metadata(metadata)?;
                    let names = codec::decode_export_names(exports)?;
                    Some(names.map(|names| StubExportSummary {
                        names,
                        revision,
                        fingerprint,
                        generation,
                    }))
                },
            )
            .flatten();
        check_optional_cancelled(cancelled)?;
        let Some(entry) = entry else { return Ok(None) };
        if !self.proves_completion_exports(path, key, entry.revision, generation, validation) {
            return Ok(None);
        }
        let mut files = self.files.lock().unwrap();
        if files.stubs.toolchain != Some(toolchain)
            || files.stubs.is_disproved(key, entry.fingerprint)
            || !files.path_is_current(key, generation)
        {
            return Ok(None);
        }
        if let Some(cached) = files
            .stubs
            .export_summaries
            .peek(key)
            .filter(|cached| cached.revision == entry.revision)
        {
            return Ok(Some(cached.names.clone()));
        }
        let names = entry.names.clone();
        let weight = key.as_os_str().len()
            + size_of::<StubExportSummary>()
            + 2 * size_of::<usize>()
            + size_of_val(names.as_ref())
            + names.heap_weight();
        let retired = files
            .stubs
            .export_summaries
            .insert_untracked(key.to_owned(), entry, weight);
        drop(files);
        drop(retired);
        Ok(Some(names))
    }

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
                    read_file_stub(&cache, store, &path, &key, toolchain, generation, None)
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
                let large = prepared
                    .as_ref()
                    .is_some_and(PreparedDeclarations::large_disk_declaration);
                let retired = if large {
                    Retired::empty()
                } else {
                    files
                        .stubs
                        .checked
                        .insert_untracked(key, prepared.clone(), weight)
                };
                drop(files);
                if large && let Some(prepared) = &prepared {
                    self.publish_hydrated_large_core(prepared);
                }
                flight.finish(Ok(prepared));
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
            if let Some(prepared) = &prepared {
                self.publish_hydrated_large_core(prepared);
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
            .and_then(|store| read_file_stub(self, store, path, &key, toolchain, generation, None));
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
            let large = entry.large_disk_declaration();
            let retired = if large {
                Retired::empty()
            } else {
                files
                    .stubs
                    .checked
                    .insert_untracked(key, prepared.clone(), weight)
            };
            drop(files);
            if large {
                self.publish_hydrated_large_core(entry);
            }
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
                self,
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
            let retired = if entry.large_disk_declaration() {
                Retired::empty()
            } else {
                files.stubs.checked.insert_untracked(
                    key.clone(),
                    prepared.clone(),
                    key.capacity() + entry.stub_weight(),
                )
            };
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

    pub(super) fn publish_hydrated_large_core(&self, prepared: &PreparedDeclarations) {
        if let Some(ticket) = &prepared.ticket {
            self.remember_large_core(
                &prepared.path,
                ticket,
                None,
                &prepared.declarations,
                prepared.persistent_spellings.as_ref(),
                None,
            );
        }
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
            let outline =
                cache.stub_diagnostic_outline(&path, &text, fingerprint, &declarations)?;
            Some(move |buffers: &mut codec::RecordBuffers| {
                let spellings = interface_spellings_cancellable(&text, &SHARED_LOAD);
                buffers.file(
                    &locator,
                    &revision,
                    source_revision,
                    fingerprint,
                    &spellings,
                    &declarations,
                    &outline,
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
        let projected = hydrated
            .map(|item| item.declarations)
            .or_else(|| {
                self.cached_core_for_bytes(path, content.fingerprint(), content.disk_text(), None)
            })
            .or_else(|| {
                self.parsed
                    .lock()
                    .unwrap()
                    .declarations
                    .peek(content)
                    .map(|item| item.declarations().clone())
            });
        // Elided interiors use a distinct summary representation and their
        // projections are excluded from persistent records.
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
        // The comparison is about declaration boundaries, not diagnostics.
        let outline = DiagnosticOutline {
            package: None,
            declarations: Box::new([]),
        };
        match (
            codec::encode_file(prior, &outline),
            codec::encode_file(&full, &outline),
        ) {
            (Some(prior), Some(full)) => prior != full,
            _ => true,
        }
    }

    fn stub_diagnostic_outline(
        &self,
        path: &Path,
        text: &Arc<String>,
        fingerprint: u64,
        core: &Arc<SharedDeclarations>,
    ) -> Option<Arc<DiagnosticOutline>> {
        if let Some(outline) = self.cached_diagnostic_outline(core) {
            return Some(outline);
        }
        let revision = self
            .parsed
            .lock()
            .ok()?
            .cached
            .peek(&ContentKey::disk(fingerprint, text.clone()))
            .cloned();
        if let Some(revision) = revision {
            let indexed = revision.as_ref().clone().into_indexed();
            return collect_diagnostic_outline(&indexed.tree, &indexed.text, Some(&SHARED_LOAD))
                .ok()
                .map(Arc::new);
        }
        // File Stub v4 includes this field. Derive it for the queued write
        // without adding it or a syntax tree to the declaration cache.
        let mut parser = Parser::new();
        parser.set_language(&tree_sitter_go::LANGUAGE.into()).ok()?;
        let source =
            Source::parse_cancellable(&mut parser, path, text.clone(), &SHARED_LOAD).ok()?;
        collect_diagnostic_outline(&source.tree, &source.text, Some(&SHARED_LOAD))
            .ok()
            .map(Arc::new)
    }

    pub(super) fn disprove_file_stub(&self, path: &Path, content: &ContentKey) {
        if !self.stub_active() || matches!(content, ContentKey::Overlay { .. }) {
            return;
        }
        let key = path_key(path);
        let fingerprint = content.fingerprint();
        let source_sha256 = sha256(content.disk_text().as_bytes());
        let mut files = self.files.lock().unwrap();
        let Some(toolchain) = files.stubs.toolchain else {
            return;
        };
        if files.stubs.disproved.peek(&key) == Some(&fingerprint) {
            return;
        }
        let retired = files.stubs.invalidate(&key);
        let retired_core = files
            .large_core
            .peek(&key)
            .is_some_and(|entry| {
                entry.ticket.fingerprint == fingerprint && entry.key.source_sha256 == source_sha256
            })
            .then(|| files.large_core.remove(&key))
            .flatten();
        files
            .stubs
            .disproved
            .insert(key.clone(), fingerprint, key.capacity() + 8);
        drop(files);
        Removal::Recovery.report(
            CacheKind::LargeDeclarations,
            usize::from(retired_core.is_some()),
        );
        drop((retired, retired_core));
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
    cache: &SharedDiskCache,
    store: &PersistentStore,
    path: &Path,
    key: &Path,
    toolchain: Digest,
    generation: u64,
    warm: Option<(&FileReadTicket, Digest)>,
) -> Option<PreparedDeclarations> {
    let (
        source,
        fingerprint,
        observation,
        (mut declarations, outline),
        persistent_spellings,
        exports,
    ) = store.read(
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
            let (exports, spellings) = codec::split_file_metadata(metadata)?;
            Some(Some((
                saved,
                fingerprint,
                observation,
                codec::decode_file(body, observation.stamp.revision_parts().1)?,
                codec::decode_spellings(spellings)?.map(Arc::new),
                codec::decode_export_names(exports)?,
            )))
        },
    )??;
    if let Some(names) = exports {
        let names = cache
            .files
            .lock()
            .unwrap()
            .stubs
            .export_summaries
            .peek(key)
            .filter(|cached| cached.revision == source && *cached.names == *names)
            .map_or(names, |cached| cached.names.clone());
        Arc::get_mut(&mut declarations.index)?.export_names = Some(names);
        declarations.cache_weight = declarations.measure();
    }
    let declarations = Arc::new(declarations);
    cache.remember_diagnostic_outline(&declarations, outline);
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
