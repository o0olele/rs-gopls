use std::collections::{HashMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{
    AtomicU64, AtomicUsize,
    Ordering::{Relaxed, SeqCst},
};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use crossbeam_channel::{Receiver, Sender, bounded};

use super::codec::{
    Digest, MAX_RECORD_BYTES, RecordBuffers, RecordKind, SCHEMA_VERSION, decode_record, sha256,
};

const MAX_PENDING: usize = 512;
const MAX_PENDING_BYTES: usize = 32 * 1024 * 1024;
const BATCH: usize = 8;
const STORAGE_LIMIT: u64 = 256 * 1024 * 1024;
const EVICTION_TARGET: u64 = 224 * 1024 * 1024;
const TOUCH_INTERVAL: Duration = Duration::from_secs(300);
const ENABLE_ENV: &str = "RS_GOPLS_STUB_CACHE";
const DIRECTORY_ENV: &str = "RS_GOPLS_STUB_CACHE_DIR";

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone)]
pub(in crate::semantic) struct PersistentStore {
    root: Arc<Path>,
    pending: Arc<Mutex<Pending>>,
    wake: Sender<()>,
    flushers: Sender<Sender<()>>,
    revocations: Sender<Revocation>,
    counts: Arc<Counts>,
    deferred: Arc<AtomicUsize>,
}

pub(in crate::semantic) struct WriteDeferral<'a>(&'a PersistentStore);

impl Drop for WriteDeferral<'_> {
    fn drop(&mut self) {
        if self.0.deferred.fetch_sub(1, SeqCst) == 1 {
            let _ = self.0.wake.try_send(());
        }
    }
}

#[derive(Default)]
struct Counts {
    writes: AtomicU64,
    touches: AtomicU64,
    corrupt: AtomicU64,
    repaired: AtomicU64,
    invalidated: AtomicU64,
    access_errors: AtomicU64,
    dropped: AtomicU64,
    evicted: AtomicU64,
    evicted_bytes: AtomicU64,
    quota_skipped: AtomicU64,
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
struct RecordId {
    kind: RecordKind,
    key: Digest,
}

impl RecordId {
    fn path(self, root: &Path) -> PathBuf {
        let digest = hex_digest(&self.key);
        let kind = match self.kind {
            RecordKind::File => "file",
            RecordKind::Package => "package",
        };
        root.join(schema_directory())
            .join(kind)
            .join(&digest[..2])
            .join(format!("{digest}.stub"))
    }
}

fn hex_digest(digest: &Digest) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(digest.len() * 2);
    for &byte in digest {
        output.push(HEX[usize::from(byte >> 4)] as char);
        output.push(HEX[usize::from(byte & 15)] as char);
    }
    output
}

fn schema_directory() -> String {
    format!("v{SCHEMA_VERSION}")
}

fn configured_root(get: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    if get(ENABLE_ENV).as_deref() == Some(OsStr::new("0")) {
        return None;
    }
    if let Some(path) = get(DIRECTORY_ENV).filter(|value| !value.is_empty()) {
        return Some(path.into());
    }
    #[cfg(windows)]
    let root = get("LOCALAPPDATA")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    #[cfg(target_os = "macos")]
    let root = get("HOME")
        .filter(|value| !value.is_empty())
        .map(|path| PathBuf::from(path).join("Library").join("Caches"));
    #[cfg(not(any(windows, target_os = "macos")))]
    let root = get("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            get("HOME")
                .filter(|value| !value.is_empty())
                .map(|path| PathBuf::from(path).join(".cache"))
        });
    root.map(|path| path.join("rs-gopls").join("stub-cache"))
}

#[derive(Clone, Copy)]
struct Quota {
    limit: u64,
    target: u64,
}

impl PersistentStore {
    pub(in crate::semantic) fn from_environment() -> Option<Self> {
        Self::open(configured_root(|name| std::env::var_os(name))?)
    }

    pub(in crate::semantic) fn open(root: PathBuf) -> Option<Self> {
        Self::with_quota(
            root,
            Quota {
                limit: STORAGE_LIMIT,
                target: EVICTION_TARGET,
            },
        )
    }

    fn with_quota(root: PathBuf, quota: Quota) -> Option<Self> {
        let root: Arc<Path> = Arc::from(root);
        let pending = Arc::new(Mutex::new(Pending::default()));
        let (wake, signal) = bounded(1);
        let (flushers, acknowledge) = bounded(8);
        let (revocations, revoke) = bounded(MAX_PENDING);
        let counts = Arc::new(Counts::default());
        let deferred = Arc::new(AtomicUsize::new(0));
        let worker = Worker {
            root: root.clone(),
            pending: pending.clone(),
            counts: counts.clone(),
            deferred: deferred.clone(),
            quota,
        };
        thread::Builder::new()
            .name("go-stub-cache".into())
            .spawn(move || worker.run(signal, acknowledge, revoke))
            .ok()?;
        Some(Self {
            root,
            pending,
            wake,
            flushers,
            revocations,
            counts,
            deferred,
        })
    }

    pub(in crate::semantic) fn read<T>(
        &self,
        kind: RecordKind,
        key: Digest,
        decode: impl FnOnce(&[u8], &[u8]) -> Option<T>,
    ) -> Option<T> {
        let id = RecordId { kind, key };
        #[cfg(windows)]
        if kind == RecordKind::Package {
            super::package::count_syscall(|counts| counts.opens += 1);
        }
        let (bytes, modified) = match read_bytes(&id.path(&self.root)) {
            Ok(record) => record,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                self.repair(id, Repair::Envelope);
                return None;
            }
            Err(_) => {
                self.counts.access_errors.fetch_add(1, Relaxed);
                return None;
            }
        };
        let Some(record) = decode_record(&bytes, kind, &key) else {
            self.repair(id, Repair::Envelope);
            return None;
        };
        let Some(value) = decode(record.metadata, record.body) else {
            self.repair(id, Repair::Payload(sha256(&bytes)));
            return None;
        };
        if modified.is_some_and(touch_due) {
            self.submit(id, Update::Touch);
        }
        Some(value)
    }

    fn repair(&self, id: RecordId, repair: Repair) {
        self.counts.corrupt.fetch_add(1, Relaxed);
        if self.enqueue(id, Update::Repair(repair)) {
            let _ = self.wake.try_send(());
        } else {
            self.revoke(Revocation::Corrupt(id, repair));
        }
    }

    pub(super) fn write<E>(
        &self,
        kind: RecordKind,
        key: Digest,
        revision: Digest,
        weight: usize,
        prepare: impl FnOnce() -> Option<E> + Send + 'static,
    ) -> bool
    where
        E: FnOnce(&mut RecordBuffers) -> Option<()> + 'static,
    {
        self.submit(
            RecordId { kind, key },
            Update::Write(WriteTask {
                revision,
                weight,
                prepare: Box::new(move || Some(Box::new(prepare()?))),
            }),
        )
    }

    pub(in crate::semantic) fn invalidate(&self, kind: RecordKind, key: Digest, revision: Digest) {
        let id = RecordId { kind, key };
        if self.enqueue(id, Update::Invalidate(revision)) {
            let _ = self.wake.try_send(());
        } else {
            self.revoke(Revocation::Record(id, revision));
        }
    }

    pub(in crate::semantic) fn invalidate_packages(
        &self,
        matcher: impl Fn(&[u8]) -> bool + Send + 'static,
    ) {
        self.revoke(Revocation::Packages(Box::new(matcher)));
    }

    fn revoke(&self, revocation: Revocation) {
        if self.revocations.try_send(revocation).is_ok() {
            let _ = self.wake.try_send(());
        } else {
            self.counts.dropped.fetch_add(1, Relaxed);
        }
    }

    fn submit(&self, id: RecordId, update: Update) -> bool {
        if self.enqueue(id, update) {
            let _ = self.wake.try_send(());
            true
        } else {
            self.counts.dropped.fetch_add(1, Relaxed);
            false
        }
    }

    fn enqueue(&self, id: RecordId, update: Update) -> bool {
        self.pending
            .try_lock()
            .is_ok_and(|mut pending| pending.insert(id, update))
    }

    pub(super) fn defer_writes(&self) -> WriteDeferral<'_> {
        self.deferred.fetch_add(1, SeqCst);
        WriteDeferral(self)
    }

    pub(in crate::semantic) fn flush(&self, timeout: Duration) -> bool {
        let (done, result) = bounded(1);
        if self.flushers.try_send(done).is_err() {
            return false;
        }
        let _ = self.wake.try_send(());
        result.recv_timeout(timeout).is_ok()
    }
}

fn touch_due(modified: SystemTime) -> bool {
    modified.elapsed().is_ok_and(|age| age >= TOUCH_INTERVAL)
}

fn read_bytes(path: &Path) -> io::Result<(Vec<u8>, Option<SystemTime>)> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ_WRITE_DELETE: u32 = 0x1 | 0x2 | 0x4;
        options.share_mode(FILE_SHARE_READ_WRITE_DELETE);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    let max = MAX_RECORD_BYTES as u64;
    if !metadata.is_file() || metadata.len() > max {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(max + 1).read_to_end(&mut bytes)?;
    if bytes.len() > MAX_RECORD_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok((bytes, metadata.modified().ok()))
}

#[derive(Clone, Copy)]
enum Repair {
    Envelope,
    Payload(Digest),
}

type RecordEncoder = Box<dyn FnOnce(&mut RecordBuffers) -> Option<()>>;

struct WriteTask {
    revision: Digest,
    weight: usize,
    prepare: Box<dyn FnOnce() -> Option<RecordEncoder> + Send>,
}

struct PreparedWork {
    id: RecordId,
    work: Work,
    write: Option<(Digest, RecordEncoder)>,
}

enum Update {
    Write(WriteTask),
    Invalidate(Digest),
    Repair(Repair),
    Touch,
}

#[derive(Default)]
struct Work {
    write: Option<WriteTask>,
    invalidate: Option<Digest>,
    repair: Option<Repair>,
    touch: bool,
}

#[derive(Default)]
struct Pending {
    order: VecDeque<RecordId>,
    work: HashMap<RecordId, Work>,
    weight: usize,
}

type PackageMatcher = Box<dyn Fn(&[u8]) -> bool + Send>;

enum Revocation {
    Record(RecordId, Digest),
    Corrupt(RecordId, Repair),
    Packages(PackageMatcher),
}

#[derive(Default)]
struct Batch {
    work: Vec<(RecordId, Work)>,
    purges: Vec<PackageMatcher>,
}

impl Pending {
    fn insert(&mut self, id: RecordId, update: Update) -> bool {
        let current = self.work.get(&id);
        if current.is_none() && self.work.len() >= MAX_PENDING {
            return false;
        }
        let replaced = current.and_then(|work| work.write.as_ref());
        let previous_weight = replaced.map_or(0, |write| write.weight);
        if let Update::Write(ref next) = update
            && next.weight > MAX_PENDING_BYTES - (self.weight - previous_weight)
        {
            return false;
        }
        if current.is_none() {
            self.order.push_back(id);
        }
        let work = self.work.entry(id).or_default();
        match update {
            Update::Write(write) => {
                self.weight = self.weight - previous_weight + write.weight;
                work.write = Some(write);
            }
            Update::Invalidate(revision) => {
                self.weight -= Self::cancel_write(work, revision);
                work.invalidate = Some(revision);
            }
            Update::Repair(repair) => {
                if !matches!(work.repair, Some(Repair::Payload(_)))
                    || matches!(repair, Repair::Payload(_))
                {
                    work.repair = Some(repair);
                }
            }
            Update::Touch => work.touch = true,
        }
        true
    }

    fn cancel_write(work: &mut Work, revision: Digest) -> usize {
        if work
            .write
            .as_ref()
            .is_some_and(|write| write.revision == revision)
        {
            return work.write.take().map_or(0, |write| write.weight);
        }
        0
    }

    fn batch(&mut self, revocations: &Receiver<Revocation>) -> Batch {
        let mut batch = Batch::default();
        for revocation in revocations.try_iter().take(BATCH) {
            match revocation {
                Revocation::Record(id, revision) => {
                    if let Some(work) = self.work.get_mut(&id) {
                        self.weight -= Self::cancel_write(work, revision);
                    }
                    batch.work.push((
                        id,
                        Work {
                            invalidate: Some(revision),
                            ..Work::default()
                        },
                    ));
                }
                Revocation::Corrupt(id, repair) => {
                    batch.work.push((
                        id,
                        Work {
                            repair: Some(repair),
                            ..Work::default()
                        },
                    ));
                }
                Revocation::Packages(matcher) => batch.purges.push(matcher),
            }
        }
        let quota = BATCH - batch.work.len() - batch.purges.len();
        batch
            .work
            .extend(self.order.drain(..self.order.len().min(quota)).map(|id| {
                let work = self.work.remove(&id).expect("queued stub work");
                self.weight -= work.write.as_ref().map_or(0, |write| write.weight);
                (id, work)
            }));
        batch
    }
}

struct Worker {
    root: Arc<Path>,
    pending: Arc<Mutex<Pending>>,
    counts: Arc<Counts>,
    deferred: Arc<AtomicUsize>,
    quota: Quota,
}

#[derive(Default)]
struct BatchMetrics {
    encoded_records: usize,
    peak_encoded_bytes: usize,
    peak_encoded_capacity: usize,
    peak_scratch_capacity: usize,
}

impl Worker {
    fn run(
        self,
        wake: Receiver<()>,
        flushers: Receiver<Sender<()>>,
        revocations: Receiver<Revocation>,
    ) {
        let mut buffers = RecordBuffers::default();
        self.report_error(self.process(Batch::default(), true, &mut buffers, true));
        let mut waiting = Vec::new();
        while wake.recv().is_ok() {
            loop {
                // One wake can cover work queued while this thread was writing.
                let _ = wake.try_recv();
                waiting.extend(flushers.try_iter());
                // Finish the current batch, then let completion do its source
                // analysis before taking more background writes. A flush drains
                // the queue even while a completion still holds the deferral.
                if waiting.is_empty() && self.deferred.load(SeqCst) != 0 {
                    break;
                }
                let batch = self.pending.lock().expect("stub queue").batch(&revocations);
                if batch.work.is_empty() && batch.purges.is_empty() {
                    if !waiting.is_empty() {
                        self.report_counts();
                    }
                    for done in waiting.drain(..) {
                        let _ = done.try_send(());
                    }
                    break;
                }
                self.report_error(self.process(batch, false, &mut buffers, waiting.is_empty()));
            }
        }
    }

    fn report_error(&self, result: io::Result<()>) {
        if result.is_err() {
            self.counts.access_errors.fetch_add(1, Relaxed);
        }
    }

    fn report_counts(&self) {
        crate::telemetry::event!("stub_cache_storage", {
            "writes": self.counts.writes.load(Relaxed),
            "touches": self.counts.touches.load(Relaxed),
            "corrupt": self.counts.corrupt.load(Relaxed),
            "repaired": self.counts.repaired.load(Relaxed),
            "invalidated": self.counts.invalidated.load(Relaxed),
            "access_errors": self.counts.access_errors.load(Relaxed),
            "queue_dropped": self.counts.dropped.load(Relaxed),
            "evicted": self.counts.evicted.load(Relaxed),
            "evicted_bytes": self.counts.evicted_bytes.load(Relaxed),
            "quota_skipped": self.counts.quota_skipped.load(Relaxed)
        });
    }

    fn process(
        &self,
        Batch { work, purges }: Batch,
        startup: bool,
        buffers: &mut RecordBuffers,
        _background: bool,
    ) -> io::Result<()> {
        // Source verification can read source files and take cache locks.
        // Finish it before taking the cross-process writer lock.
        let mut work: Vec<_> = work
            .into_iter()
            .map(|(id, mut work)| {
                let write = work
                    .write
                    .take()
                    .and_then(|write| Some((write.revision, (write.prepare)()?)));
                PreparedWork { id, work, write }
            })
            .collect();
        let mut metrics = crate::telemetry::verbose().then(BatchMetrics::default);
        let writes_before = metrics.as_ref().map(|_| self.counts.writes.load(Relaxed));
        let mut locked = None;
        // Encoding and writes share CPU and disk bandwidth with source analysis.
        // Source verification uses shared caches, so only lower priority after it.
        // An explicit flush drains at normal priority.
        #[cfg(windows)]
        let priority = BackgroundWriter::enter(_background);
        // Encode through the first eligible record outside the lock. Following
        // records reuse the same buffers and the single locked inventory.
        let first = work
            .iter_mut()
            .position(|work| Self::encode(work, &purges, buffers, metrics.as_mut()));
        let work_items = work.len();
        let result = (|| {
            let _lock = lock_root(&self.root)?;
            locked = metrics.as_ref().map(|_| Instant::now());
            let mut inventory = if startup || !purges.is_empty() || first.is_some() {
                let mut inventory = Inventory::load(&self.root)?;
                inventory.remove_abandoned();
                if inventory.bytes > self.quota.limit {
                    self.evict(&mut inventory, self.quota.target, None);
                }
                Some(inventory)
            } else {
                None
            };
            if !purges.is_empty() {
                self.purge_packages(&purges, inventory.as_mut().expect("purge inventory"));
            }
            for (index, mut work) in work.into_iter().enumerate() {
                let encoded = Some(index) == first
                    || Self::encode(&mut work, &purges, buffers, metrics.as_mut());
                let path = work.id.path(&self.root);
                self.report_error(self.maintain(work.id, &path, work.work, inventory.as_mut()));
                if encoded {
                    self.report_error(self.publish(
                        work.id,
                        &path,
                        buffers.bytes(),
                        inventory.as_mut().expect("write inventory"),
                    ));
                    buffers.reset();
                }
            }
            Ok(())
        })();
        let lock_hold = locked.map(|start| start.elapsed());
        #[cfg(windows)]
        drop(priority);
        buffers.reset();
        if let Some(((metrics, elapsed), writes_before)) = metrics.zip(lock_hold).zip(writes_before)
        {
            crate::telemetry::event!("stub_cache_write_batch", {
                "startup": startup,
                "work_items": work_items,
                "purges": purges.len(),
                "encoded_records": metrics.encoded_records,
                "peak_encoded_bytes": metrics.peak_encoded_bytes,
                "peak_encoded_capacity": metrics.peak_encoded_capacity,
                "peak_scratch_capacity": metrics.peak_scratch_capacity,
                "writer_lock_hold_us": elapsed.as_micros() as u64,
                "writes": self.counts.writes.load(Relaxed) - writes_before
            });
        }
        result
    }

    fn encode(
        work: &mut PreparedWork,
        purges: &[PackageMatcher],
        buffers: &mut RecordBuffers,
        metrics: Option<&mut BatchMetrics>,
    ) -> bool {
        let Some((revision, encoder)) = work.write.take() else {
            return false;
        };
        let encoded = encoder(buffers).is_some();
        if let Some(metrics) = metrics {
            let (capacity, scratch_capacity) = buffers.capacities();
            metrics.encoded_records += usize::from(encoded);
            metrics.peak_encoded_bytes = metrics.peak_encoded_bytes.max(buffers.bytes().len());
            metrics.peak_encoded_capacity = metrics.peak_encoded_capacity.max(capacity);
            metrics.peak_scratch_capacity = metrics.peak_scratch_capacity.max(scratch_capacity);
        }
        let accepted = encoded
            && decode_record(buffers.bytes(), work.id.kind, &work.id.key).is_some_and(|record| {
                record.revision == &revision
                    && (work.id.kind != RecordKind::Package
                        || !purges.iter().any(|purge| purge(record.metadata)))
            });
        if accepted {
            buffers.reset_scratch();
        } else {
            buffers.reset();
        }
        accepted
    }

    fn purge_packages(&self, purges: &[PackageMatcher], inventory: &mut Inventory) {
        let directory = self.root.join(schema_directory()).join("package");
        let packages: Vec<_> = inventory
            .files
            .keys()
            .filter(|path| path.starts_with(&directory))
            .cloned()
            .collect();
        for path in packages {
            let Some(key) = path
                .file_stem()
                .and_then(OsStr::to_str)
                .and_then(parse_digest)
            else {
                continue;
            };
            let Ok((bytes, _)) = read_bytes(&path) else {
                continue;
            };
            let Some(record) = decode_record(&bytes, RecordKind::Package, &key) else {
                continue;
            };
            if purges.iter().any(|purge| purge(record.metadata)) {
                match inventory.remove(&path) {
                    Ok(_) => {
                        self.counts.invalidated.fetch_add(1, Relaxed);
                    }
                    Err(_) => {
                        self.counts.access_errors.fetch_add(1, Relaxed);
                    }
                }
            }
        }
    }

    fn maintain(
        &self,
        id: RecordId,
        path: &Path,
        work: Work,
        mut inventory: Option<&mut Inventory>,
    ) -> io::Result<()> {
        if work.repair.is_some() || work.invalidate.is_some() {
            let invalidate = match read_bytes(path) {
                Ok((bytes, _)) => {
                    let record = decode_record(&bytes, id.kind, &id.key);
                    match record {
                        None => true,
                        Some(record) => {
                            work.invalidate.as_ref() == Some(record.revision)
                                || matches!(work.repair, Some(Repair::Payload(signature)) if signature == sha256(&bytes))
                        }
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => false,
                Err(error) if error.kind() == io::ErrorKind::InvalidData => true,
                Err(error) => return Err(error),
            };
            if invalidate {
                fs::remove_file(path)?;
                if let Some(inventory) = inventory.as_mut() {
                    inventory.forget(path);
                }
                if work.repair.is_some() {
                    self.counts.repaired.fetch_add(1, Relaxed);
                }
                if work.invalidate.is_some() {
                    self.counts.invalidated.fetch_add(1, Relaxed);
                }
                return Ok(());
            }
        }
        if work.touch {
            let file = match OpenOptions::new().write(true).open(path) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(error),
            };
            if file.metadata()?.modified().is_ok_and(touch_due) {
                let now = SystemTime::now();
                file.set_modified(now)?;
                if let Some(entry) = inventory.and_then(|inventory| inventory.files.get_mut(path)) {
                    entry.modified = now;
                }
                self.counts.touches.fetch_add(1, Relaxed);
            }
        }
        Ok(())
    }

    fn publish(
        &self,
        id: RecordId,
        path: &Path,
        bytes: &[u8],
        inventory: &mut Inventory,
    ) -> io::Result<()> {
        if read_bytes(path).is_ok_and(|(prior, _)| prior == bytes) {
            return Ok(());
        }
        let size = bytes.len() as u64;
        let Some(available) = self.quota.limit.checked_sub(size) else {
            self.counts.quota_skipped.fetch_add(1, Relaxed);
            return Ok(());
        };
        if inventory.bytes > available {
            let target = self.quota.target.saturating_sub(size).min(available);
            self.evict(inventory, target, Some(path));
        }
        if inventory.bytes > available {
            self.counts.quota_skipped.fetch_add(1, Relaxed);
            return Ok(());
        }
        let directory = path.parent().expect("stub record directory");
        create_private_dirs(directory)?;
        let sequence = TEMP_SEQUENCE.fetch_add(1, Relaxed);
        let temp = directory.join(format!(
            ".{}.{}.{sequence}.tmp",
            hex_digest(&id.key),
            std::process::id()
        ));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        let result = file.write_all(bytes).and_then(|()| file.sync_all());
        drop(file);
        match result.and_then(|()| fs::rename(&temp, path)) {
            Ok(()) => {
                inventory.insert(
                    path.to_owned(),
                    Entry {
                        bytes: size,
                        modified: SystemTime::now(),
                        abandoned: false,
                    },
                );
                self.counts.writes.fetch_add(1, Relaxed);
                Ok(())
            }
            Err(error) => {
                if fs::remove_file(&temp).is_err() {
                    // Charge a failed temporary write until the next scan can reclaim it.
                    inventory.insert(
                        temp,
                        Entry {
                            bytes: size,
                            modified: SystemTime::now(),
                            abandoned: true,
                        },
                    );
                }
                Err(error)
            }
        }
    }

    fn evict(&self, inventory: &mut Inventory, target: u64, keep: Option<&Path>) {
        let mut oldest: Vec<_> = inventory
            .files
            .iter()
            .filter(|(path, _)| keep != Some(path.as_path()))
            .map(|(path, entry)| (entry.modified, path.clone()))
            .collect();
        oldest.sort_unstable();
        for (_, path) in oldest {
            if inventory.bytes <= target {
                break;
            }
            if let Ok(bytes) = inventory.remove(&path) {
                self.counts.evicted.fetch_add(1, Relaxed);
                self.counts.evicted_bytes.fetch_add(bytes, Relaxed);
            }
        }
    }
}

#[cfg(windows)]
struct BackgroundWriter(bool);

#[cfg(windows)]
impl BackgroundWriter {
    fn enter(enabled: bool) -> Self {
        const THREAD_MODE_BACKGROUND_BEGIN: i32 = 0x0001_0000;
        Self(enabled && Self::set_priority(THREAD_MODE_BACKGROUND_BEGIN))
    }

    fn set_priority(priority: i32) -> bool {
        use std::os::windows::io::RawHandle;

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentThread() -> RawHandle;
            fn SetThreadPriority(thread: RawHandle, priority: i32) -> i32;
        }

        // SAFETY: The pseudo-handle refers to this worker thread and requires no close.
        unsafe { SetThreadPriority(GetCurrentThread(), priority) != 0 }
    }
}

#[cfg(windows)]
impl Drop for BackgroundWriter {
    fn drop(&mut self) {
        const THREAD_MODE_BACKGROUND_END: i32 = 0x0002_0000;
        if self.0 {
            BackgroundWriter::set_priority(THREAD_MODE_BACKGROUND_END);
        }
    }
}

fn create_private_dirs(path: &Path) -> io::Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

fn lock_root(root: &Path) -> io::Result<File> {
    create_private_dirs(root)?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join("writer.lock"))?;
    lock.lock()?;
    Ok(lock)
}

struct Entry {
    bytes: u64,
    modified: SystemTime,
    abandoned: bool,
}

#[derive(Default)]
struct Inventory {
    files: HashMap<PathBuf, Entry>,
    bytes: u64,
}

impl Inventory {
    fn load(root: &Path) -> io::Result<Self> {
        let mut inventory = Self::default();
        for schema in fs::read_dir(root)? {
            let schema = schema?;
            let name = schema.file_name();
            let Some(version) = name
                .to_str()
                .and_then(|name| name.strip_prefix('v'))
                .filter(|version| {
                    !version.is_empty() && version.bytes().all(|byte| byte.is_ascii_digit())
                })
            else {
                continue;
            };
            if !schema.file_type()?.is_dir() {
                continue;
            }
            let obsolete = version
                .parse::<u64>()
                .is_ok_and(|version| version < u64::from(SCHEMA_VERSION));
            for kind in fs::read_dir(schema.path())? {
                let kind = kind?;
                if !matches!(kind.file_name().to_str(), Some("file" | "package"))
                    || !kind.file_type()?.is_dir()
                {
                    continue;
                }
                inventory.scan_kind(&kind.path(), obsolete)?;
            }
        }
        Ok(inventory)
    }

    fn scan_kind(&mut self, kind: &Path, obsolete: bool) -> io::Result<()> {
        for shard in fs::read_dir(kind)? {
            let shard = shard?;
            let name = shard.file_name();
            let Some(prefix) = name.to_str().filter(|name| is_hex(name, 2)) else {
                continue;
            };
            if !shard.file_type()?.is_dir() {
                continue;
            }
            for file in fs::read_dir(shard.path())? {
                let file = file?;
                let name = file.file_name();
                let Some(name) = name.to_str() else { continue };
                let record = name
                    .strip_suffix(".stub")
                    .is_some_and(|digest| digest.starts_with(prefix) && is_hex(digest, 64));
                let temp = is_temp(name, prefix);
                if (record || temp) && file.file_type()?.is_file() {
                    let metadata = file.metadata()?;
                    self.insert(
                        file.path(),
                        Entry {
                            bytes: metadata.len(),
                            modified: metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                            abandoned: obsolete || temp,
                        },
                    );
                }
            }
        }
        Ok(())
    }

    fn remove_abandoned(&mut self) {
        let abandoned: Vec<_> = self
            .files
            .iter()
            .filter_map(|(path, entry)| entry.abandoned.then(|| path.clone()))
            .collect();
        for path in abandoned {
            let _ = self.remove(&path);
        }
    }

    fn insert(&mut self, path: PathBuf, entry: Entry) {
        let bytes = entry.bytes;
        if let Some(old) = self.files.insert(path, entry) {
            self.bytes -= old.bytes;
        }
        self.bytes = self.bytes.saturating_add(bytes);
    }

    fn forget(&mut self, path: &Path) -> u64 {
        let bytes = self.files.remove(path).map_or(0, |entry| entry.bytes);
        self.bytes -= bytes;
        bytes
    }

    fn remove(&mut self, path: &Path) -> io::Result<u64> {
        match fs::remove_file(path) {
            Ok(()) => Ok(self.forget(path)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(self.forget(path)),
            Err(error) => Err(error),
        }
    }
}

fn is_hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn parse_digest(name: &str) -> Option<Digest> {
    if name.len() != 64 {
        return None;
    }
    let mut digest = [0; 32];
    for (byte, pair) in digest.iter_mut().zip(name.as_bytes().chunks_exact(2)) {
        let high = (pair[0] as char).to_digit(16)? as u8;
        let low = (pair[1] as char).to_digit(16)? as u8;
        *byte = (high << 4) | low;
    }
    Some(digest)
}

fn is_temp(name: &str, prefix: &str) -> bool {
    let Some(name) = name
        .strip_prefix('.')
        .and_then(|name| name.strip_suffix(".tmp"))
    else {
        return false;
    };
    let mut parts = name.split('.');
    parts
        .next()
        .is_some_and(|digest| digest.starts_with(prefix) && is_hex(digest, 64))
        && parts.next().is_some_and(decimal_nonempty)
        && parts.next().is_some_and(decimal_nonempty)
        && parts.next().is_none()
}

fn decimal_nonempty(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
}

#[cfg(test)]
mod tests;
