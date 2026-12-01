use super::*;
#[cfg(windows)]
use stamp::DirectoryBatch;

#[cfg(windows)]
const DIRECTORY_JOURNAL_TAG: &[u8; 4] = b"USN1";

#[derive(Clone, Copy)]
pub(super) struct PackageJournal {
    #[cfg(windows)]
    pub id: u64,
    #[cfg(windows)]
    pub cursor: u64,
}

impl PackageJournal {
    #[cfg(windows)]
    fn encode(self, output: &mut Vec<u8>) {
        output.extend_from_slice(DIRECTORY_JOURNAL_TAG);
        output.extend_from_slice(&self.id.to_le_bytes());
        output.extend_from_slice(&self.cursor.to_le_bytes());
    }

    #[cfg(windows)]
    fn decode(input: &[u8]) -> Option<Self> {
        let (id, cursor) = input
            .strip_prefix(DIRECTORY_JOURNAL_TAG)?
            .split_at_checked(8)?;
        Some(Self {
            id: u64::from_le_bytes(id.try_into().ok()?),
            cursor: u64::from_le_bytes(cursor.try_into().ok()?),
        })
    }

    #[cfg(not(windows))]
    fn decode(_: &[u8]) -> Option<Self> {
        None
    }
}

#[derive(Default)]
pub(super) struct PackageSyscalls {
    pub opens: usize,
    pub journal_queries: usize,
    pub journal_reads: usize,
    pub file_usn_queries: usize,
    pub directory_queries: usize,
}

thread_local! {
    static PACKAGE_SYSCALLS: std::cell::RefCell<Option<PackageSyscalls>> =
        const { std::cell::RefCell::new(None) };
}

pub(super) fn count_syscall(update: impl FnOnce(&mut PackageSyscalls)) {
    PACKAGE_SYSCALLS.with_borrow_mut(|active| {
        if let Some(counts) = active {
            update(counts);
        }
    });
}

struct PackageTiming<'a> {
    directory: &'a Path,
    files: usize,
    start: Instant,
    record: Duration,
    decode: Duration,
    listing: Duration,
    verify: Duration,
    batch: Duration,
    batch_recheck: Duration,
    batch_used: bool,
    hit: bool,
}

impl<'a> PackageTiming<'a> {
    fn start(directory: &'a Path, files: usize) -> Option<Self> {
        telemetry::verbose().then(|| {
            PACKAGE_SYSCALLS.with_borrow_mut(|current| *current = Some(PackageSyscalls::default()));
            Self {
                directory,
                files,
                start: Instant::now(),
                record: Duration::ZERO,
                decode: Duration::ZERO,
                listing: Duration::ZERO,
                verify: Duration::ZERO,
                batch: Duration::ZERO,
                batch_recheck: Duration::ZERO,
                batch_used: false,
                hit: false,
            }
        })
    }
}

impl Drop for PackageTiming<'_> {
    fn drop(&mut self) {
        let counts = PACKAGE_SYSCALLS
            .with_borrow_mut(Option::take)
            .unwrap_or_default();
        let millis = |duration: Duration| duration.as_secs_f64() * 1000.0;
        telemetry::event!("stub_cache_package_verify", {
            "document": telemetry::path_key(self.directory),
            "hit": self.hit, "selected_files": self.files, "total_ms": millis(self.start.elapsed()),
            "record_ms": millis(self.record.saturating_sub(self.decode)),
            "decode_ms": millis(self.decode), "directory_ms": millis(self.listing),
            "verify_ms": millis(self.verify), "create_file": counts.opens,
            "journal_queries": counts.journal_queries, "journal_reads": counts.journal_reads,
            "file_usn_queries": counts.file_usn_queries,
            "directory_queries": counts.directory_queries,
            "batch_ms": millis(self.batch), "batch_recheck_ms": millis(self.batch_recheck),
            "batch_used": self.batch_used,
        });
    }
}

pub(in crate::semantic::shared_disk) fn invalidate_package_stub(key: Digest, revision: Digest) {
    if let Some(store) = store() {
        store.invalidate(RecordKind::Package, key, revision);
    }
}

impl SharedDiskCache {
    pub(in crate::semantic::shared_disk) fn enqueue_package_stub(
        &self,
        locator: Digest,
        view: &Arc<package_views::LivePackageView>,
        index: &Arc<PackageDeclIndex>,
        files: &Arc<[PackageViewFile]>,
    ) {
        if !index.persistent_eligible {
            return;
        }
        let Some(store) = store() else {
            return;
        };
        if files.is_empty()
            || files.len() != index.files.len()
            || files
                .iter()
                .any(|file| file.overlay.is_some() || file.disk.is_none())
        {
            return;
        }
        // Retain the exact declarations/bytes revision accepted by the live proof.
        let mut candidates = Vec::with_capacity(files.len());
        let Ok(current) = self.files.try_lock() else {
            return;
        };
        let Some(toolchain) = current.stubs.toolchain else {
            return;
        };
        for file in files.iter() {
            let (observation, fingerprint) = file.disk.unwrap();
            let bytes = current
                .cached
                .peek(&file.key)
                .filter(|text| text.observation == observation && text.fingerprint == fingerprint)
                .map(|text| text.text.text.clone());
            let saved = current
                .stubs
                .ready(&file.key)
                .filter(|entry| entry.fingerprint == fingerprint)
                .and_then(|entry| entry.ticket?.persistent_revision);
            if bytes.is_none() && saved.is_none() {
                return;
            }
            candidates.push((file.key.clone(), observation, fingerprint, bytes, saved));
        }
        drop(current);
        let view = view.clone();
        let index = index.clone();
        let cache = self.clone();
        let weight = index.cache_weight().saturating_add(
            candidates
                .iter()
                .filter_map(|entry| entry.3.as_ref())
                .map(|text| text.capacity())
                .sum(),
        );
        let mut revision_hasher = Sha256::new();
        for (_, _, fingerprint, _, _) in &candidates {
            revision_hasher.update(fingerprint.to_le_bytes());
        }
        let revision = revision_hasher.finalize().into();
        let _ = view.persistent.set((locator, revision));
        store.write(RecordKind::Package, locator, revision, weight, move || {
            if !view.valid.load(Ordering::Acquire) {
                return None;
            }
            let dir = index.files.first()?.parent()?;
            let mut verification = PackageVerification::start(dir, &index.files);
            let directory_stamp = verification.directory_stamp(dir, &index.files, false)?;
            #[cfg(windows)]
            let _excluded_guards = match &verification.batch {
                Some(batch) => batch.guard_excluded(dir, &index.files)?,
                None => Vec::new(),
            };
            // Keep the verified revisions in the queued file list until this
            // record is encoded, releasing each source text after verification.
            for (path, (key, observation, fingerprint, bytes, saved)) in
                index.files.iter().zip(&mut candidates)
            {
                let key = key.as_path();
                if cache.files.lock().ok()?.stubs.disproved.peek(key) == Some(&*fingerprint) {
                    return None;
                }
                let source = if verification.batched() {
                    SourceProbe::open(path, key).ok()?
                } else {
                    SourceProbe::open_for_content(path, key).ok()?
                };
                if FileObservation::from_metadata(source.metadata().ok()?) != *observation {
                    return None;
                }
                let revision = if let Some(text) = bytes.take() {
                    source.verify_bytes(text.as_bytes()).ok()??
                } else {
                    let saved = (*saved)?;
                    match source.verify(saved, false).ok()? {
                        Verification::StrongHit | Verification::WeakHit => saved,
                        Verification::Changed { .. } => return None,
                    }
                };
                #[cfg(windows)]
                if let Some(batch) = &verification.batch
                    && batch.source_stamp(path, key)? != revision.stamp
                {
                    return None;
                }
                *saved = Some(revision);
            }
            if !view.valid.load(Ordering::Acquire) {
                return None;
            }
            let journal = verification.finish_record(dir, &index.files, directory_stamp)?;
            Some(move |buffers: &mut codec::RecordBuffers| {
                buffers.package(
                    &locator,
                    &revision,
                    |metadata| {
                        metadata.extend_from_slice(&directory_stamp);
                        for (key, _, fingerprint, _, verified) in &candidates {
                            metadata.extend_from_slice(&file_locator(toolchain, key));
                            encode_revision(metadata, (*verified)?, *fingerprint);
                            if metadata.len() > codec::MAX_RECORD_BYTES {
                                return None;
                            }
                        }
                        #[cfg(windows)]
                        if let Some(journal) = journal {
                            journal.encode(metadata);
                        }
                        #[cfg(not(windows))]
                        let _ = journal;
                        Some(())
                    },
                    &index,
                )
            })
        });
    }
}

#[derive(Default)]
struct PackageVerification {
    #[cfg(windows)]
    batch: Option<DirectoryBatch>,
    guarded: Vec<fs::File>,
    weak_names: Option<Vec<std::ffi::OsString>>,
}

impl PackageVerification {
    fn start(directory: &Path, paths: &[PathBuf]) -> Self {
        #[cfg(windows)]
        if paths.iter().all(|path| path.parent() == Some(directory)) {
            return Self {
                batch: DirectoryBatch::open(directory),
                guarded: Vec::new(),
                weak_names: None,
            };
        }
        let _ = (directory, paths);
        Self::default()
    }

    fn matches_journal(&self, saved: Option<PackageJournal>) -> bool {
        #[cfg(windows)]
        if let Some(batch) = &self.batch {
            // Older NTFS package records need to be republished with the
            // batch proof. File records still use the same wire format.
            return saved.is_some_and(|saved| batch.contains(saved));
        }
        saved.is_none()
    }

    fn batched(&self) -> bool {
        #[cfg(windows)]
        return self.batch.is_some();
        #[cfg(not(windows))]
        false
    }

    fn directory_stamp(
        &mut self,
        directory: &Path,
        selected: &[PathBuf],
        reading: bool,
    ) -> Option<Digest> {
        #[cfg(windows)]
        if let Some(batch) = &self.batch {
            return Some(batch.digest());
        }
        let names = directory_names(directory)?;
        let digest = directory_listing(
            directory,
            selected,
            &names,
            reading.then_some(&mut self.guarded),
        )?;
        self.weak_names = reading.then_some(names);
        Some(digest)
    }

    fn observation(
        &mut self,
        path: &Path,
        key: &Path,
        revision: SourceRevision,
    ) -> Option<FileObservation> {
        #[cfg(windows)]
        if let Some(batch) = &self.batch {
            return batch.observation(path);
        }
        let source = SourceProbe::open_for_content(path, key).ok()?;
        if !verified(&source, revision, StubKind::Package, key) {
            return None;
        }
        let observation = FileObservation::from_metadata(source.metadata().ok()?);
        self.guarded.push(source.into_guard());
        Some(observation)
    }

    fn finish_record(
        &self,
        directory: &Path,
        selected: &[PathBuf],
        directory_stamp: Digest,
    ) -> Option<Option<PackageJournal>> {
        #[cfg(windows)]
        if let Some(batch) = &self.batch {
            let cursor = batch.cursor();
            batch.unchanged(directory, cursor)?;
            return Some(Some(cursor));
        }
        let names = directory_names(directory)?;
        (directory_listing(directory, selected, &names, None)? == directory_stamp).then_some(None)
    }

    fn unchanged(&self, directory: &Path, saved: Option<PackageJournal>) -> Option<()> {
        #[cfg(windows)]
        if let Some(batch) = &self.batch {
            return batch.unchanged(directory, saved?);
        }
        let _ = saved;
        (directory_names(directory)? == *self.weak_names.as_ref()?).then_some(())
    }
}

fn directory_names(directory: &Path) -> Option<Vec<std::ffi::OsString>> {
    count_syscall(|counts| counts.directory_queries += 1);
    let mut names = Vec::new();
    for entry in fs::read_dir(directory).ok()? {
        let entry = entry.ok()?;
        let name = entry.file_name();
        if Path::new(&name).extension().is_some_and(|ext| ext == "go")
            && !entry.file_type().ok()?.is_dir()
        {
            names.push(name);
        }
    }
    names.sort_unstable();
    Some(names)
}

fn directory_listing(
    directory: &Path,
    selected: &[PathBuf],
    names: &[std::ffi::OsString],
    mut guarded: Option<&mut Vec<fs::File>>,
) -> Option<Digest> {
    let selected: std::collections::HashSet<_> =
        selected.iter().map(|path| path_key(path)).collect();
    let mut hash = Sha256::new();
    for name in names {
        let path = directory.join(name);
        let key = path_key(&path);
        let encoded = name.as_encoded_bytes();
        hash.update((encoded.len() as u64).to_le_bytes());
        hash.update(encoded);
        if !selected.contains(&key) {
            // These files were excluded by the installed graph. A build-tag or
            // package-clause edit can change the selection without renaming one.
            let source = SourceProbe::open_for_content(&path, &key).ok()?;
            let fingerprint = source.content_fingerprint().ok()?;
            if let Some(guarded) = guarded.as_deref_mut() {
                note_weak_read(StubKind::Package, &key);
                guarded.push(source.into_guard());
            }
            hash.update(fingerprint);
        }
    }
    Some(hash.finalize().into())
}

pub(in crate::semantic::shared_disk) fn read_package_stub(
    cache: &SharedDiskCache,
    locator: Digest,
    directory: &Path,
    paths: &[PathBuf],
) -> Option<(Arc<[PackageViewFile]>, Arc<PackageDeclIndex>, Digest)> {
    use telemetry::PackageOutcome;
    let result = read_package_stub_inner(cache, locator, directory, paths);
    if let Some(summary) = telemetry::cache_summary() {
        summary.package(if result.is_some() {
            PackageOutcome::VerifyHit
        } else {
            PackageOutcome::VerifyMiss
        });
    }
    result
}

fn read_package_stub_inner(
    cache: &SharedDiskCache,
    locator: Digest,
    directory: &Path,
    paths: &[PathBuf],
) -> Option<(Arc<[PackageViewFile]>, Arc<PackageDeclIndex>, Digest)> {
    if paths.len() > 4096 {
        return None;
    }
    let store = store()?;
    let toolchain = cache.files.lock().ok()?.stubs.toolchain?;
    let keys: Vec<_> = paths.iter().map(|path| path_key(path)).collect();
    let mut timing = PackageTiming::start(directory, paths.len());
    let record_start = timing.as_ref().map(|_| Instant::now());
    let record = store.read(RecordKind::Package, locator, |meta, body| {
        let decode_start = timing.as_ref().map(|_| Instant::now());
        let decoded = (|| {
            let (directory_stamp, mut meta) = meta.split_at_checked(32)?;
            let mut revisions = Vec::with_capacity(paths.len());
            for key in &keys {
                let (locator, revision, fingerprint) = decode_package_file(&mut meta)?;
                if locator != file_locator(toolchain, key) {
                    return None;
                }
                revisions.push((revision, fingerprint));
            }
            let journal = if meta.is_empty() {
                None
            } else {
                Some(PackageJournal::decode(meta)?)
            };
            let index = codec::decode_package(body)?;
            if index.files != paths {
                return None;
            }
            Some((
                Digest::try_from(directory_stamp).ok()?,
                revisions,
                index,
                journal,
            ))
        })();
        if let Some((timing, start)) = timing.as_mut().zip(decode_start) {
            timing.decode = start.elapsed();
        }
        decoded
    });
    if let Some((timing, start)) = timing.as_mut().zip(record_start) {
        timing.record = start.elapsed();
    }
    let (directory_stamp, revisions, index, journal) = record?;
    {
        let files = cache.files.lock().ok()?;
        if keys
            .iter()
            .zip(&revisions)
            .any(|(key, (_, fingerprint))| files.stubs.disproved.peek(key) == Some(fingerprint))
        {
            return None;
        }
    }
    // The workspace stores a normalized directory key but preserves each
    // selected file's spelling. Open the actual graph directory, including
    // case-sensitive NTFS directories.
    let disk_directory = paths
        .first()
        .and_then(|path| path.parent())
        .filter(|parent| path_key(parent) == directory)
        .unwrap_or(directory);
    let batch_start = timing.as_ref().map(|_| Instant::now());
    let mut verification = PackageVerification::start(disk_directory, paths);
    if let Some((timing, start)) = timing.as_mut().zip(batch_start) {
        timing.batch = start.elapsed();
        timing.batch_used = verification.batched();
    }
    if !verification.matches_journal(journal) {
        return None;
    }
    let directory_start = timing.as_ref().map(|_| Instant::now());
    let listing = verification.directory_stamp(disk_directory, paths, true);
    if let Some((timing, start)) = timing.as_mut().zip(directory_start) {
        timing.listing = start.elapsed();
    }
    if listing? != directory_stamp {
        return None;
    }

    let verify_start = timing.as_ref().map(|_| Instant::now());
    let verified_files = (|| {
        let mut files = Vec::with_capacity(paths.len());
        let mut revision_hasher = Sha256::new();
        for ((path, key), (revision, fingerprint)) in paths.iter().zip(&keys).zip(revisions) {
            let observation = verification.observation(path, key, revision)?;
            files.push(PackageViewFile {
                key: key.clone(),
                overlay: None,
                disk: Some((observation, fingerprint)),
                fingerprint,
            });
            revision_hasher.update(fingerprint.to_le_bytes());
        }
        Some((
            files.into(),
            Arc::new(index),
            revision_hasher.finalize().into(),
        ))
    })();
    if let Some((timing, start)) = timing.as_mut().zip(verify_start) {
        timing.verify = start.elapsed();
    }
    let verified_files = verified_files?;
    let recheck_start = timing.as_ref().map(|_| Instant::now());
    let unchanged = verification.unchanged(disk_directory, journal);
    if let Some((timing, start)) = timing.as_mut().zip(recheck_start) {
        timing.batch_recheck = start.elapsed();
        timing.hit = unchanged.is_some();
    }
    unchanged?;
    note_hit(StubKind::Package, directory);
    Some(verified_files)
}

fn decode_package_file(input: &mut &[u8]) -> Option<(Digest, SourceRevision, u64)> {
    let (locator, rest) = input.split_at_checked(32)?;
    *input = rest;
    let (source, fingerprint) = decode_revision(input)?;
    Some((locator.try_into().ok()?, source, fingerprint))
}

pub(super) fn package_contains_revision(
    metadata: &[u8],
    locator: Digest,
    fingerprint: u64,
) -> bool {
    let Some((_, mut input)) = metadata.split_at_checked(32) else {
        return false;
    };
    while let Some((file, _, revision)) = decode_package_file(&mut input) {
        if file == locator && revision == fingerprint {
            return true;
        }
    }
    false
}
