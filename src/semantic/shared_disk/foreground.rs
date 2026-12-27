use std::cell::Cell;
use std::collections::HashSet;
use std::ffi::OsString;
use std::ops::{Deref, DerefMut};
use std::sync::{LockResult, MutexGuard, PoisonError, TryLockError, TryLockResult};

use crate::go_environment::GoEnvironment;
use crate::workspace::find_builtin_source;

use super::completion_docs::{Doc, DocKey};
use super::*;

#[cfg(test)]
mod tests;

const QUERY_ENTRIES: usize = 4096;
const QUERY_BYTES: usize = 512 * 1024 * 1024;

#[derive(Clone, Copy, Debug)]
pub(in crate::semantic) enum QueryReadLimit {
    Sources,
    Bytes,
}

impl std::fmt::Display for QueryReadLimit {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Sources => "Go query source count limit exceeded",
            Self::Bytes => "Go query source memory limit exceeded",
        })
    }
}

impl std::error::Error for QueryReadLimit {}

#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(in crate::semantic) struct DiskSourceRev {
    key: PathBuf,
    #[serde(with = "wire_integer")]
    length: u64,
    #[serde(with = "wire_integer")]
    modified: Option<i128>,
    #[serde(with = "wire_integer")]
    created: Option<i128>,
    #[cfg(unix)]
    #[serde(with = "wire_integer")]
    identity: (u64, u64, i64, i64),
    #[serde(with = "wire_integer")]
    fingerprint: u64,
}

impl DiskSourceRev {
    pub(in crate::semantic) fn object_hash(&self) -> String {
        telemetry::path_key(&self.key)
    }
}

impl FileReadTicket {
    pub(in crate::semantic) fn source_revision(&self) -> DiskSourceRev {
        let (modified, length) = self.observation.stamp.revision_parts();
        DiskSourceRev {
            key: self.key.clone(),
            length,
            modified: modified.map(timestamp),
            created: self.observation.created.map(timestamp),
            #[cfg(unix)]
            identity: self.observation.identity,
            fingerprint: self.fingerprint,
        }
    }
}

fn timestamp(time: SystemTime) -> i128 {
    match time.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(duration) => duration.as_nanos() as i128,
        Err(before_epoch) => -(before_epoch.duration().as_nanos() as i128),
    }
}

// Client implementations may pass item data through JavaScript's Number.
// Encode fields wider than 53 bits as strings to preserve their exact value.
mod wire_integer {
    use serde::{Deserialize, Deserializer, Serialize, Serializer, de, ser};

    pub(super) fn serialize<T: Serialize, S: Serializer>(
        value: &T,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let encoded = serde_json::to_string(value).map_err(ser::Error::custom)?;
        serializer.serialize_str(&encoded)
    }

    pub(super) fn deserialize<'de, T: de::DeserializeOwned, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<T, D::Error> {
        let encoded = String::deserialize(deserializer)?;
        serde_json::from_str(&encoded).map_err(de::Error::custom)
    }
}

/// A replay retains its dependencies even when the shared LRU declines them.
#[derive(Default)]
pub(crate) struct QueryReadMemo {
    pub(super) package_views:
        RefCell<HashMap<LivePackageKey, Arc<super::package_views::LivePackageView>>>,
    pub(in crate::semantic) ordered_package_scans: RefCell<HashSet<LivePackageKey>>,
    pub(super) pending_type_locations: RefCell<HashSet<LivePackageKey>>,
    generation: Cell<Option<u64>>,
    persistent: RefCell<HashMap<PathBuf, ReadState<Option<PreparedDeclarations>>>>,
    large_cores: RefCell<HashMap<PathBuf, ReadState<Option<PreparedDeclarations>>>>,
    confirmed_stub_text: RefCell<HashSet<(PathBuf, usize)>>,
    collecting_batch: Cell<bool>,
    inline_reads: RefCell<HashMap<(PathBuf, bool), InlineDeclarations>>,
    inline_checks: RefCell<HashSet<ValidationKey>>,
    pub(super) batch: RefCell<super::batch::QueryBatch>,
    text: RefCell<HashMap<PathBuf, ReadState<Option<Arc<TextRevision>>>>>,
    verified: RefCell<HashMap<PathBuf, ReadState<Option<Arc<TextRevision>>>>>,
    full: RefCell<HashMap<ContentKey, ReadState<Arc<IndexedSourceRevision>>>>,
    declarations: RefCell<HashMap<ContentKey, ReadState<Arc<SharedDeclarations>>>>,
    presentation: RefCell<HashMap<ContentKey, ReadState<Arc<SharedPresentation>>>>,
    completion_docs: RefCell<HashMap<DocKey, ReadState<Doc>>>,
    display_verification: RefCell<HashMap<ProjectionContentKey, ReadState<bool>>>,
    builtin: RefCell<HashMap<BuiltinKey, ReadState<Arc<PathBuf>>>>,
    validated: RefCell<HashMap<ValidationKey, ReadState<()>>>,
    retention: Retention,
    pub(in crate::semantic) overlays: RefCell<HashMap<PathBuf, Option<(u64, u64)>>>,
    semantic_tokens: RefCell<Option<SemanticTokenReads>>,
}

struct SemanticTokenReads {
    capture: u64,
    first_package_capture: Option<u64>,
    directories: HashMap<PathBuf, (u64, Option<FileObservation>)>,
}

pub(super) type InlineDeclarations = Arc<OnceLock<InlineDeclaration>>;

pub(super) enum InlineDeclaration {
    Cached(Arc<SharedDeclarations>),
    Flight {
        flight: Arc<Flight<Arc<SharedDeclarations>>>,
        validated: bool,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QueryTextProduct {
    Text,
    Declarations,
    InlineDeclarations,
}

#[derive(Default)]
struct Retention {
    entries: Cell<usize>,
    bytes: Cell<usize>,
}

#[derive(Clone, Copy)]
enum ReadOrigin {
    Cached,
    Joined,
    Produced,
}

enum ReadState<T> {
    InFlight {
        flight: Arc<Flight<T>>,
        subscribed: Option<Instant>,
        origin: ReadOrigin,
    },
    Ready {
        value: T,
        origin: ReadOrigin,
    },
    Failed(Arc<anyhow::Error>),
}

impl<T: Clone> ReadState<T> {
    fn poll(&mut self, retention: &Retention, weight: impl FnOnce(&T) -> usize) -> Result<T> {
        if let Self::InFlight {
            flight,
            subscribed,
            origin,
        } = self
        {
            let result = flight
                .result
                .get()
                .ok_or_else(|| SharedLoadPending::new(flight.finished.clone()))?;
            if let Some(trace) = flight.trace {
                let outcome = if result.is_ok() {
                    WaitOutcome::Ready
                } else {
                    WaitOutcome::Failed
                };
                trace.wait(*subscribed, outcome);
            }
            *self = match result {
                Ok(value) => Self::retain(value.clone(), *origin, retention, weight),
                Err(error) => Self::Failed(error.clone()),
            };
        }
        match self {
            Self::Ready { value, .. } => Ok(value.clone()),
            Self::Failed(error) => Err(clone_load_error(error.clone())),
            Self::InFlight { .. } => unreachable!("ready flight result"),
        }
    }

    fn retain(
        value: T,
        origin: ReadOrigin,
        retention: &Retention,
        weight: impl FnOnce(&T) -> usize,
    ) -> Self {
        let bytes = retention.bytes.get().saturating_add(weight(&value));
        if bytes > QUERY_BYTES {
            return Self::Failed(Arc::new(QueryReadLimit::Bytes.into()));
        }
        retention.bytes.set(bytes);
        Self::Ready { value, origin }
    }
}

impl QueryReadMemo {
    pub(in crate::semantic) fn begin_semantic_token_read(&self, capture: u64) {
        let mut reads = self.semantic_tokens.borrow_mut();
        let reads = reads.get_or_insert_with(|| SemanticTokenReads {
            capture,
            first_package_capture: None,
            directories: HashMap::new(),
        });
        reads.capture = capture;
    }

    pub(in crate::semantic) fn track_semantic_token_package(&self, directory: &Path) {
        if let Some(reads) = self.semantic_tokens.borrow_mut().as_mut()
            && !reads.directories.contains_key(directory)
        {
            // Workspace package directories are already path keys.
            let capture = reads.capture;
            reads.first_package_capture.get_or_insert(capture);
            reads.directories.insert(
                directory.to_owned(),
                (capture, FileObservation::read(directory).ok()),
            );
        }
    }

    pub(in crate::semantic) fn semantic_token_packages_current(
        &self,
        changes: u64,
        history: &VecDeque<Option<PathBuf>>,
    ) -> bool {
        let reads = self.semantic_tokens.borrow();
        let Some(reads) = reads.as_ref() else {
            return true;
        };
        let Some(first) = reads.first_package_capture else {
            return true;
        };
        let count = changes.saturating_sub(first) as usize;
        let Some(start) = history.len().checked_sub(count) else {
            return false;
        };
        history.range(start..).enumerate().all(|(offset, path)| {
            let Some(path) = path.as_deref() else {
                return false;
            };
            let change = first + offset as u64 + 1;
            path.parent()
                .and_then(|dir| reads.directories.get(dir))
                .is_none_or(|(capture, _)| change <= *capture)
                // Open parser publication keeps the same content revision.
                || self.overlays.borrow().get(path).is_some_and(Option::is_some)
        })
    }

    pub(in crate::semantic) fn validate_semantic_token_disk(
        &self,
        cache: &SharedDiskCache,
        cancel: &CancelToken,
    ) -> Result<bool> {
        cancel.check()?;
        if !self.disk_generation_current(cache) {
            return Ok(false);
        }
        let mut sources = HashMap::new();
        let mut record = |key: &Path, observation| {
            if let Some(previous) = sources.get(key) {
                return *previous == observation;
            }
            sources.insert(key.to_owned(), observation);
            true
        };
        let text = self.text.borrow();
        let verified = self.verified.borrow();
        let persistent = self.persistent.borrow();
        let large = self.large_cores.borrow();
        for (key, overlay) in self.overlays.borrow().iter() {
            cancel.check()?;
            if overlay.is_some() {
                continue;
            }
            for state in [text.get(key), verified.get(key)].into_iter().flatten() {
                let observation = match state {
                    ReadState::Ready {
                        value: Some(text), ..
                    } => Some(text.observation),
                    ReadState::Failed(error)
                        if error.downcast_ref::<io::Error>().is_some_and(|error| {
                            matches!(
                                error.kind(),
                                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                            )
                        }) =>
                    {
                        None
                    }
                    _ => continue,
                };
                if !record(key, observation) {
                    return Ok(false);
                }
            }
            for state in [persistent.get(key), large.get(key)].into_iter().flatten() {
                if let ReadState::Ready {
                    value: Some(source),
                    ..
                } = state
                    && let Some(ticket) = &source.ticket
                    && !record(key, Some(ticket.observation))
                {
                    return Ok(false);
                }
            }
        }
        for view in self.package_views.borrow().values() {
            for (key, observation) in view.disk_observations() {
                cancel.check()?;
                if !record(key, Some(observation)) {
                    return Ok(false);
                }
            }
        }
        for (key, observation) in sources {
            cancel.check()?;
            let current = FileObservation::read(&key);
            let matches = match observation {
                Some(observation) => current.ok() == Some(observation),
                None => current.is_err_and(|error| {
                    matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    )
                }),
            };
            if !matches {
                // Retire only the stale artifact so a later request can observe
                // an unreported disk edit without waiting for a watcher event.
                if let Some(observation) = observation {
                    cache.invalidate_key_if(&key, false, Removal::Modified, |files| {
                        files
                            .cached
                            .peek(&key)
                            .is_none_or(|cached| cached.observation == observation)
                    });
                }
                return Ok(false);
            }
        }
        if let Some(reads) = self.semantic_tokens.borrow().as_ref() {
            for (directory, (_, observation)) in &reads.directories {
                cancel.check()?;
                if FileObservation::read(directory).ok() != *observation {
                    return Ok(false);
                }
            }
        }
        cancel.check()?;
        Ok(self.disk_generation_current(cache))
    }

    pub(in crate::semantic) fn disk_generation_current(&self, cache: &SharedDiskCache) -> bool {
        self.generation
            .get()
            .is_none_or(|generation| generation == cache.generation())
    }

    pub(in crate::semantic) fn package_views_current(&self, graph: u64) -> bool {
        self.package_views
            .borrow()
            .values()
            .all(|view| view.current(graph))
    }

    pub(in crate::semantic) fn touched_package_view(&self, key: &Path) -> bool {
        self.package_views
            .borrow()
            .values()
            .any(|view| view.contains(key))
    }

    pub(super) fn collect_batch_inputs<T>(&self, collect: impl FnOnce() -> T) -> T {
        let collecting = self.collecting_batch.replace(true);
        let result = collect();
        self.collecting_batch.set(collecting);
        result
    }

    pub(super) fn try_reserve(&self, wake: &QueueWake) -> Result<LoadSlot, SharedLoadPending> {
        if self.collecting_batch.get() {
            return Err(SharedLoadPending(PendingLoad::Unsubmitted));
        }
        wake.try_reserve()
    }

    fn check_generation(&self, cache: &SharedDiskCache, path: &Path) -> Result<u64> {
        let generation = cache.generation();
        if self
            .generation
            .get()
            .is_some_and(|captured| captured != generation)
        {
            return Err(changed_source(path));
        }
        self.generation.set(Some(generation));
        Ok(generation)
    }

    pub(super) fn verified_stub_in_request(&self, ticket: &FileReadTicket) -> bool {
        // A completed load flight validated the disk revision for its result.
        // A process-wide Stub cache hit still needs its own proof check.
        matches!(
            self.persistent.borrow().get(&ticket.key),
            Some(ReadState::Ready {
                value: Some(prepared),
                origin: ReadOrigin::Joined | ReadOrigin::Produced,
            }) if prepared.ticket.as_ref().is_some_and(|loaded| {
                loaded.persistent_revision == ticket.persistent_revision
                    && loaded.generation == ticket.generation
                    && loaded.same_revision(ticket)
            })
        )
    }

    fn product<K: Clone + Eq + Hash, T: Clone>(
        &self,
        entries: &RefCell<HashMap<K, ReadState<T>>>,
        key: &K,
        weight: impl FnOnce(&T) -> usize + Copy,
        start: impl FnOnce() -> Result<SourceRequest<T>>,
    ) -> Result<T> {
        let mut entries = entries.borrow_mut();
        if let Some(state) = entries.get_mut(key) {
            return state.poll(&self.retention, weight);
        }
        if self.retention.entries.get() == QUERY_ENTRIES {
            return Err(QueryReadLimit::Sources.into());
        }
        let request = start()?;
        let origin = match &request {
            SourceRequest::Join(_) => ReadOrigin::Joined,
            SourceRequest::Produce(_) => ReadOrigin::Produced,
            _ => ReadOrigin::Cached,
        };
        let state = match request {
            SourceRequest::Cached(value) => {
                ReadState::retain(value, origin, &self.retention, weight)
            }
            SourceRequest::Join(flight) | SourceRequest::Produce(flight) => ReadState::InFlight {
                subscribed: flight.trace.and_then(|_| trace::verbose_now()),
                flight,
                origin,
            },
            SourceRequest::Busy(pending) => return Err(pending.into()),
        };
        self.retention.entries.set(self.retention.entries.get() + 1);
        entries
            .entry(key.clone())
            .or_insert(state)
            .poll(&self.retention, weight)
    }
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
enum ParsedArtifact {
    Full,
    Declarations,
    Presentation,
    CompletionDoc,
    ScanText(usize),
}

impl ParsedArtifact {
    fn trace_artifact(self) -> Artifact {
        match self {
            Self::Full => Artifact::FullAst,
            Self::Declarations => Artifact::Declarations,
            Self::Presentation => Artifact::Presentation,
            Self::CompletionDoc => Artifact::CompletionDoc,
            Self::ScanText(_) => Artifact::Text,
        }
    }
}

#[derive(Clone, Eq, Hash, PartialEq)]
pub(super) struct ValidationKey {
    path: PathBuf,
    observation: FileObservation,
    generation: u64,
    artifact: ParsedArtifact,
}

impl ValidationKey {
    fn new(text: &NavigationText, artifact: ParsedArtifact) -> Self {
        let ticket = text.read_ticket.as_ref().expect("disk artifact ticket");
        Self {
            path: ticket.key.clone(),
            generation: ticket.generation,
            observation: ticket.observation,
            artifact,
        }
    }
}

pub(super) struct CacheLock<T> {
    value: Mutex<T>,
    wake: Option<CacheWake>,
}

struct CacheWake {
    epoch: Arc<AtomicU64>,
    waiting: AtomicBool,
    sender: Sender<()>,
}

impl<T> CacheLock<T> {
    pub(super) fn new(value: T, wake: &Sender<()>) -> Self {
        Self {
            value: Mutex::new(value),
            wake: Some(CacheWake {
                epoch: Arc::default(),
                waiting: AtomicBool::default(),
                sender: wake.clone(),
            }),
        }
    }

    pub(super) fn registry(value: T) -> Self {
        Self {
            value: Mutex::new(value),
            wake: None,
        }
    }

    fn guard<'a>(&'a self, guard: MutexGuard<'a, T>, start: Option<Instant>) -> CacheGuard<'a, T> {
        CacheGuard {
            guard: Some(guard),
            cache: self,
            wait: start.map(|start| start.elapsed()),
        }
    }

    pub(super) fn lock(&self) -> LockResult<CacheGuard<'_, T>> {
        let start = telemetry::disk_stats_enabled().then(Instant::now);
        self.value
            .lock()
            .map(|guard| self.guard(guard, start))
            .map_err(|error| PoisonError::new(self.guard(error.into_inner(), start)))
    }

    pub(super) fn try_lock(&self) -> TryLockResult<CacheGuard<'_, T>> {
        self.value
            .try_lock()
            .map(|guard| self.guard(guard, None))
            .map_err(|error| match error {
                TryLockError::WouldBlock => {
                    if telemetry::disk_stats_enabled() {
                        telemetry::disk_mutex(None);
                    }
                    TryLockError::WouldBlock
                }
                TryLockError::Poisoned(error) => {
                    TryLockError::Poisoned(PoisonError::new(self.guard(error.into_inner(), None)))
                }
            })
    }

    pub(super) fn foreground(&self) -> Result<CacheGuard<'_, T>, SharedLoadPending> {
        let wake = self
            .wake
            .as_ref()
            .expect("foreground cache lock has a wake");
        let observed = wake.epoch.load(Ordering::SeqCst);
        match self.try_lock() {
            Ok(guard) => Ok(guard),
            Err(TryLockError::Poisoned(error)) => Ok(error.into_inner()),
            Err(TryLockError::WouldBlock) => {
                wake.waiting.store(true, Ordering::SeqCst);
                let pending = SharedLoadPending::epoch(wake.epoch.clone(), observed);
                if pending.ready() {
                    let _ = wake.sender.try_send(());
                }
                Err(pending)
            }
        }
    }
}

pub(super) struct CacheGuard<'a, T> {
    guard: Option<MutexGuard<'a, T>>,
    cache: &'a CacheLock<T>,
    wait: Option<Duration>,
}

impl<T> Deref for CacheGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        self.guard.as_deref().unwrap()
    }
}

impl<T> DerefMut for CacheGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.guard.as_deref_mut().unwrap()
    }
}

impl<T> Drop for CacheGuard<'_, T> {
    fn drop(&mut self) {
        drop(self.guard.take());
        if let Some(wake) = &self.cache.wake {
            wake.epoch.fetch_add(1, Ordering::SeqCst);
            if wake.waiting.load(Ordering::SeqCst) && wake.waiting.swap(false, Ordering::SeqCst) {
                let _ = wake.sender.try_send(());
            }
        }
        if let Some(wait) = self.wait {
            telemetry::disk_mutex(Some(wait));
        }
    }
}

#[derive(Clone)]
struct BuiltinKey {
    root: PathBuf,
    environment: Arc<BTreeMap<OsString, OsString>>,
}

impl PartialEq for BuiltinKey {
    fn eq(&self, other: &Self) -> bool {
        self.root == other.root && Arc::ptr_eq(&self.environment, &other.environment)
    }
}

impl Eq for BuiltinKey {}

impl Hash for BuiltinKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.root.hash(state);
        Arc::as_ptr(&self.environment).hash(state);
    }
}

pub(super) struct BuiltinPaths {
    cached: Lru<BuiltinKey, Arc<PathBuf>>,
    loading: HashMap<BuiltinKey, Arc<Flight<Arc<PathBuf>>>>,
}

impl Default for BuiltinPaths {
    fn default() -> Self {
        Self {
            cached: Lru::new(16, 64 * 1024),
            loading: HashMap::new(),
        }
    }
}

impl SharedDiskCache {
    pub(in crate::semantic) fn ready_package_declarations(
        &self,
        key: &Path,
    ) -> Result<Option<PreparedDeclarations>> {
        let text = {
            let files = self.files.foreground()?;
            // The caller's package observation only checks metadata. A
            // detached core must go through foreground_large_core's proof.
            let Some(text) = files.cached.peek(key) else {
                return Ok(files.stubs.ready(key));
            };
            text.navigation_text(key, files.generation)
        };
        let declarations = self
            .parsed
            .foreground()?
            .declarations
            .peek(&ContentKey::new(&text))
            .map(|entry| entry.declarations().clone());
        Ok(declarations.map(|declarations| {
            let fingerprint = text
                .read_ticket
                .as_ref()
                .expect("verified disk read")
                .fingerprint;
            PreparedDeclarations::from_text(key, declarations, text, fingerprint)
        }))
    }

    pub(in crate::semantic) fn read_foreground(
        &self,
        path: &Path,
        memo: &QueryReadMemo,
        probe: Option<&NavigationProbe>,
    ) -> Result<NavigationText> {
        let verified = memo.verified.borrow().contains_key(&path_key(path));
        self.read_query_text(path, memo, probe, verified, QueryTextProduct::Text, None)
    }

    pub(in crate::semantic) fn read_foreground_verified(
        &self,
        path: &Path,
        memo: &QueryReadMemo,
        probe: Option<&NavigationProbe>,
    ) -> Result<NavigationText> {
        self.read_query_text(path, memo, probe, true, QueryTextProduct::Text, None)
    }

    fn read_query_text(
        &self,
        path: &Path,
        memo: &QueryReadMemo,
        probe: Option<&NavigationProbe>,
        verify: bool,
        product: QueryTextProduct,
        warm: Option<Arc<TextRevision>>,
    ) -> Result<NavigationText> {
        let generation = memo.check_generation(self, path)?;
        let key = path_key(path);
        let entries = if verify { &memo.verified } else { &memo.text };
        let text = memo.product(
            entries,
            &key,
            |value| value.as_ref().map_or(0, |text| text.text.text.capacity()),
            || {
                if let Some(text) = warm {
                    record(probe, |counts| counts.text_hits += 1);
                    let request = SourceRequest::Cached(Some(text));
                    request.trace(Artifact::Text);
                    return Ok(request);
                }
                let (flight, slot, declarations) = {
                    let mut files = self.files.foreground()?;
                    if files.generation != generation {
                        return Err(changed_source(path));
                    }
                    if !verify && let Some(text) = files.cached.get(&key) {
                        let request = SourceRequest::Cached(Some(text.clone()));
                        drop(files);
                        record(probe, |counts| counts.text_hits += 1);
                        request.trace(Artifact::Text);
                        return Ok(request);
                    }
                    if let Some(load) = files.loading.get(&key) {
                        if product != QueryTextProduct::Text
                            && let Some(declarations) = &load.declarations
                        {
                            memo.inline_reads
                                .borrow_mut()
                                .insert((key.clone(), verify), declarations.clone());
                        }
                        let request = SourceRequest::Join(load.flight.clone());
                        drop(files);
                        request.trace(Artifact::Text);
                        return Ok(request);
                    }
                    let slot = memo.try_reserve(&self.queue_wake)?;
                    let flight = Arc::new(Flight::traced(&self.wake.0, Artifact::Text, path));
                    let declarations = (product == QueryTextProduct::InlineDeclarations)
                        .then(InlineDeclarations::default);
                    if let Some(declarations) = &declarations {
                        memo.inline_reads
                            .borrow_mut()
                            .insert((key.clone(), verify), declarations.clone());
                    }
                    files.loading.insert(
                        key.clone(),
                        FileLoad {
                            observation: None,
                            flight: flight.clone(),
                            declarations: declarations.clone(),
                        },
                    );
                    (flight, slot, declarations)
                };
                let request = SourceRequest::Produce(flight.clone());
                request.trace(Artifact::Text);
                record(probe, |counts| counts.text_misses += 1);
                let abort = self.abort_read(&key, &flight);
                let cache = self.clone();
                let load_path = path.to_owned();
                let load_key = key.clone();
                let produce = flight.clone();
                slot.submit_traced(
                    flight.trace,
                    Box::new(move |parser| {
                        let mut abort = abort;
                        let result = cache
                            .observe_and_read(&load_path, &load_key, produce.trace)
                            .and_then(|text| {
                                if let (Some(text), Some(declarations)) = (&text, &declarations) {
                                    cache.produce_inline_declarations(
                                        parser,
                                        &load_path,
                                        &load_key,
                                        text,
                                        generation,
                                        declarations,
                                    )?;
                                }
                                Ok(text)
                            });
                        cache.publish_read(&load_key, &produce, result, TextAdmission::Interactive);
                        #[cfg(test)]
                        cache.test_event(&load_key, CacheEvent::ReadPublished);
                        if declarations.is_some()
                            && let Some(Some(text)) = produce.completed()
                        {
                            cache.remember_package_names(&load_key, &text, generation);
                        }
                        abort.0.take();
                    }),
                )?;
                Ok(request)
            },
        )?;
        let text = text.ok_or_else(|| changed_source(path))?;
        memo.check_generation(self, path)?;
        let mut reply = text.navigation_text(&key, generation);
        if let Some(ReadState::Ready {
            value: Some(stub), ..
        }) = memo.persistent.borrow().get(&key)
            && let Some(ticket) = &stub.ticket
        {
            // Both ordinary and verified products may coexist. Confirm the
            // Stub against the actual bytes held by this query product.
            let identity = (key.clone(), Arc::as_ptr(&text.text.text) as usize);
            if !memo.confirmed_stub_text.borrow().contains(&identity) {
                self.validate_stub_ticket_text(path, ticket, &text.text.text)?;
                memo.confirmed_stub_text.borrow_mut().insert(identity);
            }
            if let Some(proof) = ticket.persistent_revision
                && ticket.key == key
                && ticket.observation == text.observation
                && ticket.fingerprint == text.fingerprint
            {
                reply.read_ticket.as_mut().unwrap().persistent_revision = Some(proof);
            }
        }
        // A foreground-owned read observes metadata before returning an
        // already-admitted hot scan. Only a joined scan can still need promotion.
        if text.scanned
            && matches!(
                entries.borrow().get(&key),
                Some(ReadState::Ready {
                    origin: ReadOrigin::Joined,
                    ..
                })
            )
        {
            self.validate_artifact(
                path,
                &reply,
                memo,
                ParsedArtifact::ScanText(Arc::as_ptr(&text.text.text) as usize),
                None,
            )?;
        }
        Ok(reply)
    }

    fn produce_inline_declarations(
        &self,
        parser: &mut Parser,
        path: &Path,
        file_key: &Path,
        text: &TextRevision,
        generation: u64,
        output: &InlineDeclarations,
    ) -> Result<()> {
        let key = ContentKey::disk(text.fingerprint, text.text.text.clone());
        let producer = DeclarationProducer::Stub;
        // This job was admitted with the text stage.
        let request = self.parsed.lock().unwrap().request_declarations(
            path,
            &key,
            &self.wake.0,
            producer,
            || Ok(()),
        );
        request.trace(Artifact::Declarations);
        let declaration = match request {
            SourceRequest::Cached(cached) => InlineDeclaration::Cached(cached),
            SourceRequest::Join(flight) => InlineDeclaration::Flight {
                flight,
                validated: false,
            },
            SourceRequest::Busy(_) => return Ok(()),
            SourceRequest::Produce(flight) => {
                let ticket = text.navigation_text(file_key, generation).read_ticket;
                self.declaration_job(path.to_owned(), key, ticket, true, flight.trace)(parser);
                // Recovery may have handed production to a running full parse.
                let validated = flight.result.get().is_some();
                if validated
                    && trace::measure(flight.trace, FlightPhase::Metadata, None, || {
                        FileObservation::read(path)
                    })
                    .ok()
                        != Some(text.observation)
                {
                    if self.generation() == generation {
                        self.invalidate_key(file_key, false, Removal::Validation);
                    }
                    return Err(changed_source(path));
                }
                InlineDeclaration::Flight { flight, validated }
            }
        };
        if self.stub_active()
            && let Some(projected) = match &declaration {
                InlineDeclaration::Cached(value) => Some(value.clone()),
                InlineDeclaration::Flight {
                    flight,
                    validated: true,
                } => flight.completed(),
                InlineDeclaration::Flight { .. } => None,
            }
        {
            self.enqueue_prepared_stub(
                &PreparedDeclarations::from_text(
                    path,
                    projected,
                    text.navigation_text(file_key, generation),
                    text.fingerprint,
                ),
                true,
            );
        }
        let _ = output.set(declaration);
        Ok(())
    }

    fn observe_and_read(
        &self,
        path: &Path,
        key: &Path,
        trace: Option<FlightTrace>,
    ) -> Result<Option<Arc<TextRevision>>> {
        for _ in 0..OBSERVATION_RETRIES {
            let observation = trace::measure(trace, FlightPhase::Metadata, None, || {
                FileObservation::read(path)
            })
            .with_context(|| format!("reading {}", path.display()))?;
            let on_demand = {
                let mut files = self.files.lock().unwrap();
                if let Some(text) = files
                    .cached
                    .get(key)
                    .filter(|text| text.observation == observation)
                {
                    return Ok(Some(text.clone()));
                }
                telemetry::enabled() && files.stubs.has_ready(key)
            };
            if let Some(text) = self.read_observed_text(
                path,
                key,
                observation,
                trace,
                on_demand,
                TextAdmission::Interactive,
            )? {
                return Ok(Some(text));
            }
        }
        Err(changed_source(path))
    }

    pub(in crate::semantic) fn load_foreground(
        &self,
        path: &Path,
        memo: &QueryReadMemo,
        probe: Option<&NavigationProbe>,
    ) -> Result<PreparedReferenceSource> {
        let text = self.read_foreground(path, memo, probe)?;
        self.parse_foreground(path, text, memo, probe)
    }

    pub(in crate::semantic) fn parse_foreground(
        &self,
        path: &Path,
        text: NavigationText,
        memo: &QueryReadMemo,
        probe: Option<&NavigationProbe>,
    ) -> Result<PreparedReferenceSource> {
        let key = ContentKey::new(&text);
        let revision = memo.product(
            &memo.full,
            &key,
            |revision| {
                let source = revision.as_ref().clone().into_indexed();
                source
                    .tree
                    .root_node()
                    .descendant_count()
                    .saturating_mul(64)
            },
            || {
                let mut slot = None;
                let request =
                    self.parsed
                        .foreground()?
                        .request_full(path, &key, &self.wake.0, || self.reserve(memo, &mut slot));
                request.trace(Artifact::FullAst);
                if let (Some(slot), SourceRequest::Produce(flight)) = (slot, &request) {
                    slot.submit_traced(
                        flight.trace,
                        Box::new(self.full_job(
                            path.to_owned(),
                            key.clone(),
                            text.read_ticket.clone(),
                            flight.trace,
                            "full",
                        )),
                    )?;
                    record(probe, |counts| counts.ast_parses += 1);
                }
                Ok(request)
            },
        )?;
        if text.read_ticket.is_some()
            && matches!(
                memo.full.borrow().get(&key),
                Some(ReadState::Ready {
                    origin: ReadOrigin::Joined | ReadOrigin::Produced,
                    ..
                })
            )
        {
            self.validate_artifact(path, &text, memo, ParsedArtifact::Full, None)?;
        }
        Ok(PreparedReferenceSource::new(
            revision,
            path,
            text,
            key.fingerprint(),
        ))
    }

    pub(in crate::semantic) fn load_declarations_foreground(
        &self,
        path: &Path,
        memo: &QueryReadMemo,
        probe: Option<&NavigationProbe>,
    ) -> Result<PreparedDeclarations> {
        self.project_foreground(path, memo, probe, false)
    }

    pub(in crate::semantic) fn load_declarations_batch_item(
        &self,
        path: &Path,
        memo: &QueryReadMemo,
        probe: Option<&NavigationProbe>,
    ) -> Result<PreparedDeclarations> {
        self.project_foreground(path, memo, probe, true)
    }

    pub(in crate::semantic) fn completion_doc_foreground(
        &self,
        path: &Path,
        text: &NavigationText,
        key: DocKey,
        memo: &QueryReadMemo,
    ) -> Result<Option<Arc<str>>> {
        // The caller has already matched this ticket's revision to the item.
        let doc = memo.product(
            &memo.completion_docs,
            &key,
            |doc| doc.value.as_ref().map_or(0, |s| s.len()),
            || {
                let request = self.request_doc(path, text, &key, Some(memo), None, None)?;
                request.trace(Artifact::CompletionDoc);
                Ok(request)
            },
        )?;
        if matches!(
            memo.completion_docs.borrow().get(&key),
            Some(ReadState::Ready {
                origin: ReadOrigin::Joined | ReadOrigin::Produced,
                ..
            })
        ) {
            self.validate_artifact(path, text, memo, ParsedArtifact::CompletionDoc, None)?;
        }
        self.deliver_doc(text, key, doc, true, false)
    }

    pub(in crate::semantic) fn presentation_foreground(
        &self,
        path: &Path,
        text: &NavigationText,
        memo: &QueryReadMemo,
    ) -> Result<Arc<SharedPresentation>> {
        let key = ContentKey::new(text);
        let presentation = self.project_presentation_foreground(
            path,
            &key,
            text.read_ticket.as_ref(),
            memo,
            None,
        )?;
        if text.read_ticket.is_some()
            && matches!(
                memo.presentation.borrow().get(&key),
                Some(ReadState::Ready {
                    origin: ReadOrigin::Joined | ReadOrigin::Produced,
                    ..
                })
            )
        {
            self.validate_artifact(path, text, memo, ParsedArtifact::Presentation, None)?;
        }
        Ok(presentation)
    }

    pub(in crate::semantic) fn source_presentation_foreground(
        &self,
        source: &IndexedSource,
        memo: &QueryReadMemo,
    ) -> Result<Arc<SharedPresentation>> {
        let key = ContentKey::for_source(source);
        self.project_presentation_foreground(&source.path, &key, None, memo, Some(source))
    }

    pub(super) fn verify_presentation_foreground(
        &self,
        path: &Path,
        key: &ProjectionContentKey,
        ticket: &FileReadTicket,
        memo: &QueryReadMemo,
    ) -> Result<bool> {
        memo.check_generation(self, path)?;
        let verified = memo.product(
            &memo.display_verification,
            key,
            |_| 0,
            || {
                let slot = memo.try_reserve(&self.queue_wake)?;
                let trace = FlightTrace::new(Artifact::Presentation, Operation::Validation, path);
                let flight = Arc::new(Flight::with_trace(Some(self.wake.0.clone()), trace));
                let producer = flight.clone();
                let path = path.to_owned();
                let ticket = ticket.clone();
                let abort = AbortOnDrop(Some({
                    let flight = flight.clone();
                    move || flight.finish(Ok(false))
                }));
                slot.submit_traced(
                    flight.trace,
                    Box::new(move |_| {
                        let mut abort = abort;
                        let verified =
                            trace::measure(producer.trace, FlightPhase::Metadata, None, || {
                                ticket.confirms_presentation(&path)
                            });
                        producer.finish(Ok(verified));
                        abort.0.take();
                    }),
                )?;
                Ok(SourceRequest::Produce(flight))
            },
        )?;
        memo.check_generation(self, path)?;
        Ok(verified)
    }

    fn project_presentation_foreground(
        &self,
        path: &Path,
        key: &ContentKey,
        ticket: Option<&FileReadTicket>,
        memo: &QueryReadMemo,
        overlay: Option<&IndexedSource>,
    ) -> Result<Arc<SharedPresentation>> {
        memo.product(
            &memo.presentation,
            key,
            |display| display.cache_weight(),
            || {
                let mut slot = None;
                let request = self.presentation.foreground()?.request(
                    path,
                    key,
                    ticket,
                    &self.wake.0,
                    || self.reserve(memo, &mut slot),
                );
                request.trace(Artifact::Presentation);
                if let (Some(slot), SourceRequest::Produce(flight)) = (slot, &request) {
                    let job = self.presentation_job(path, key, ticket, overlay, flight.trace);
                    slot.submit_traced(flight.trace, Box::new(job))?;
                }
                Ok(request)
            },
        )
    }

    fn project_foreground(
        &self,
        path: &Path,
        memo: &QueryReadMemo,
        probe: Option<&NavigationProbe>,
        inline: bool,
    ) -> Result<PreparedDeclarations> {
        let path_key = path_key(path);
        if let Some(core) = self.foreground_large_core(path, &path_key, memo)? {
            record(probe, |counts| counts.declaration_hits += 1);
            return Ok(core);
        }
        let verified = memo.verified.borrow().contains_key(&path_key);
        let mut warm = None;
        if self.stub_active() && !verified && !memo.text.borrow().contains_key(&path_key) {
            // Cold stubs can answer without reading text. The declaration
            // producer probes persistence when warm text misses the core cache.
            warm = self.files.foreground()?.cached.get(&path_key).cloned();
            if warm.is_none()
                && let Some(prepared) = self.foreground_file_stub(path, &path_key, memo, probe)?
            {
                return Ok(prepared);
            }
        }
        let product = if inline {
            QueryTextProduct::InlineDeclarations
        } else {
            QueryTextProduct::Declarations
        };
        let text = self.read_query_text(path, memo, probe, verified, product, warm)?;
        let key = ContentKey::new(&text);
        let cold_text = self.stub_active()
            && matches!(
                (if verified { &memo.verified } else { &memo.text })
                    .borrow()
                    .get(&path_key),
                Some(ReadState::Ready {
                    origin: ReadOrigin::Joined | ReadOrigin::Produced,
                    ..
                })
            );
        self.adopt_inline_declarations(memo, (path_key, verified), &key, &text)?;
        let result =
            self.declarations_foreground(path, &key, memo, text.read_ticket.as_ref(), None);
        let projected_by_worker = matches!(
            memo.declarations.borrow().get(&key),
            Some(ReadState::Ready {
                origin: ReadOrigin::Joined | ReadOrigin::Produced,
                ..
            })
        );
        if text.read_ticket.is_some() && (projected_by_worker || cold_text) {
            let persist = if self.stub_active() {
                result.as_ref().ok().cloned()
            } else {
                None
            };
            self.validate_artifact(path, &text, memo, ParsedArtifact::Declarations, persist)?;
        }
        let declarations = result?;
        let prepared = PreparedDeclarations::from_text(path, declarations, text, key.fingerprint());
        if projected_by_worker || cold_text {
            self.enqueue_file_stub(&prepared);
        }
        Ok(prepared)
    }

    fn foreground_large_core(
        &self,
        path: &Path,
        key: &Path,
        memo: &QueryReadMemo,
    ) -> Result<Option<PreparedDeclarations>> {
        if !memo.large_cores.borrow().contains_key(key)
            && self.files.foreground()?.large_core.peek(key).is_none()
        {
            return Ok(None);
        }
        memo.check_generation(self, path)?;
        let key = key.to_owned();
        let prepared = memo.product(
            &memo.large_cores,
            &key,
            |value| value.as_ref().map_or(0, PreparedDeclarations::stub_weight),
            || {
                let slot = memo.try_reserve(&self.queue_wake)?;
                let flight = Arc::new(Flight::new(Some(self.wake.0.clone())));
                let producing = flight.clone();
                let cache = self.clone();
                let path = path.to_owned();
                let key = key.clone();
                let abort = AbortOnDrop(Some({
                    let flight = producing.clone();
                    move || flight.finish(Err(anyhow::anyhow!("Go declaration validation aborted")))
                }));
                slot.submit(Box::new(move |_| {
                    let mut abort = abort;
                    producing.finish(cache.load_cached_core(&path, &key, None, None));
                    abort.0.take();
                }))?;
                Ok(SourceRequest::Produce(flight))
            },
        )?;
        memo.check_generation(self, path)?;
        Ok(prepared)
    }

    fn adopt_inline_declarations(
        &self,
        memo: &QueryReadMemo,
        path: (PathBuf, bool),
        key: &ContentKey,
        text: &NavigationText,
    ) -> Result<()> {
        let Some(inline) = memo.inline_reads.borrow_mut().remove(&path) else {
            return Ok(());
        };
        let Some(inline) = inline.get() else {
            return Ok(());
        };
        if matches!(
            inline,
            InlineDeclaration::Flight {
                validated: true,
                ..
            }
        ) {
            let validation = ValidationKey::new(text, ParsedArtifact::Declarations);
            memo.inline_checks.borrow_mut().insert(validation);
        }
        let mut entries = memo.declarations.borrow_mut();
        if entries.contains_key(key) {
            return Ok(());
        }
        if memo.retention.entries.get() == QUERY_ENTRIES {
            return Err(QueryReadLimit::Sources.into());
        }
        let state = match inline {
            InlineDeclaration::Cached(value) => ReadState::retain(
                value.clone(),
                ReadOrigin::Cached,
                &memo.retention,
                |value| value.cache_weight(),
            ),
            InlineDeclaration::Flight { flight, .. } => ReadState::InFlight {
                origin: ReadOrigin::Joined,
                flight: flight.clone(),
                subscribed: flight.trace.and_then(|_| trace::verbose_now()),
            },
        };
        entries.insert(key.clone(), state);
        memo.retention.entries.set(memo.retention.entries.get() + 1);
        Ok(())
    }

    pub(in crate::semantic) fn source_declarations_foreground(
        &self,
        source: &IndexedSource,
        memo: &QueryReadMemo,
    ) -> Result<Arc<SharedDeclarations>> {
        if let Some(declarations) = source.cached_overlay_declarations() {
            return Ok(declarations.clone());
        }
        let key = ContentKey::for_source(source);
        let declarations =
            self.declarations_foreground(&source.path, &key, memo, None, Some(source))?;
        source.remember_file_index(declarations.index.clone());
        Ok(declarations)
    }

    fn declarations_foreground(
        &self,
        path: &Path,
        key: &ContentKey,
        memo: &QueryReadMemo,
        ticket: Option<&FileReadTicket>,
        overlay: Option<&IndexedSource>,
    ) -> Result<Arc<SharedDeclarations>> {
        let producer = DeclarationProducer::Stub;
        memo.product(
            &memo.declarations,
            key,
            |declarations| declarations.cache_weight(),
            || {
                let mut slot = None;
                let request = self.parsed.foreground()?.request_declarations(
                    path,
                    key,
                    &self.wake.0,
                    producer,
                    || self.reserve(memo, &mut slot),
                );
                request.trace(Artifact::Declarations);
                if let (Some(slot), SourceRequest::Produce(flight)) = (slot, &request) {
                    let trace = flight.trace;
                    let job: LoadJob = if let Some(overlay) = overlay {
                        let abort = self.abort_parse(key, producer);
                        let revision = overlay.revision();
                        let key = key.clone();
                        let cache = self.clone();
                        Box::new(move |_| {
                            let mut abort = abort;
                            let source = revision.into_indexed();
                            #[cfg(test)]
                            cache.test_event(&path_key(&source.path), CacheEvent::DeclarationBuild);
                            let result = trace::measure(trace, FlightPhase::Index, None, || {
                                source.shared_declarations(&SHARED_LOAD)
                            });
                            cache.publish_declarations(&source.path, &key, producer, result, trace);
                            abort.0.take();
                        })
                    } else {
                        Box::new(self.declaration_job(
                            path.to_owned(),
                            key.clone(),
                            ticket.cloned(),
                            true,
                            trace,
                        ))
                    };
                    slot.submit_traced(trace, job)?;
                }
                Ok(request)
            },
        )
    }

    fn validate_artifact(
        &self,
        path: &Path,
        text: &NavigationText,
        memo: &QueryReadMemo,
        artifact: ParsedArtifact,
        persist: Option<Arc<SharedDeclarations>>,
    ) -> Result<()> {
        memo.check_generation(self, path)?;
        let trace_artifact = artifact.trace_artifact();
        let key = ValidationKey::new(text, artifact);
        if memo.inline_checks.borrow().contains(&key) {
            return Ok(());
        }
        memo.product(
            &memo.validated,
            &key,
            |_| 0,
            || {
                let (flight, slot) = {
                    let mut files = self.files.foreground()?;
                    if let Some(flight) = files.checking.get(&key) {
                        let request = SourceRequest::Join(flight.clone());
                        drop(files);
                        request.trace(trace_artifact);
                        return Ok(request);
                    }
                    let slot = memo.try_reserve(&self.queue_wake)?;
                    let flight = Arc::new(Flight::validation(&self.wake.0, trace_artifact, path));
                    files.checking.insert(key.clone(), flight.clone());
                    (flight, slot)
                };
                let request = SourceRequest::Produce(flight.clone());
                request.trace(trace_artifact);
                let path = path.to_owned();
                let key = key.clone();
                let text = TextRevision {
                    observation: key.observation,
                    text: text.clone(),
                    scanned: matches!(artifact, ParsedArtifact::ScanText(_)),
                    proof: text
                        .read_ticket
                        .as_ref()
                        .and_then(|ticket| ticket.persistent_revision),
                    fingerprint: text
                        .read_ticket
                        .as_ref()
                        .expect("disk artifact ticket")
                        .fingerprint,
                };
                let producing = flight.clone();
                let abort = AbortOnDrop(Some({
                    let files = self.files.clone();
                    let key = key.clone();
                    let flight = flight.clone();
                    move || {
                        files
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .checking
                            .remove(&key);
                        flight.finish(Err(anyhow::anyhow!("Go source verification aborted")));
                    }
                }));
                let cache = self.clone();
                slot.submit_traced(
                    flight.trace,
                    Box::new(move |_| {
                        let mut abort = abort;
                        if text.scanned {
                            let result = cache
                                .promote_scanned_text(
                                    &path,
                                    &key.path,
                                    &Arc::new(text),
                                    key.generation,
                                )
                                .and_then(|promoted| {
                                    if promoted {
                                        Ok(())
                                    } else {
                                        Err(changed_source(&path))
                                    }
                                });
                            let mut files = cache.files.lock().unwrap();
                            files.checking.remove(&key);
                            producing.finish(result);
                            abort.0.take();
                            return;
                        }
                        let matches =
                            trace::measure(producing.trace, FlightPhase::Metadata, None, || {
                                FileObservation::read(&path)
                            })
                            .ok()
                                == Some(key.observation);
                        let result = if matches && cache.generation() == key.generation {
                            cache.remember_package_names(&key.path, &text, key.generation);
                            if let Some(declarations) = persist {
                                let prepared = PreparedDeclarations::from_text(
                                    &path,
                                    declarations,
                                    text.navigation_text(&key.path, key.generation),
                                    text.fingerprint,
                                );
                                cache.enqueue_prepared_stub(&prepared, true);
                            }
                            Ok(())
                        } else {
                            if !matches && cache.generation() == key.generation {
                                cache.invalidate_key(&key.path, false, Removal::Validation);
                            }
                            Err(changed_source(&path))
                        };
                        let mut files = cache.files.lock().unwrap();
                        files.checking.remove(&key);
                        producing.finish(result);
                        abort.0.take();
                    }),
                )?;
                Ok(request)
            },
        )?;
        memo.check_generation(self, path)?;
        Ok(())
    }

    fn foreground_file_stub(
        &self,
        path: &Path,
        key: &Path,
        memo: &QueryReadMemo,
        probe: Option<&NavigationProbe>,
    ) -> Result<Option<PreparedDeclarations>> {
        let generation = memo.check_generation(self, path)?;
        let key = key.to_owned();
        let prepared = memo.product(
            &memo.persistent,
            &key,
            |value| value.as_ref().map_or(0, PreparedDeclarations::stub_weight),
            || {
                self.start_file_stub(path, &key, generation, || {
                    memo.try_reserve(&self.queue_wake)
                })
            },
        )?;
        memo.check_generation(self, path)?;
        if prepared.is_some() {
            record(probe, |counts| counts.declaration_hits += 1);
        }
        Ok(prepared)
    }

    pub(in crate::semantic) fn builtin_path_cancellable(
        &self,
        root: &Path,
        environment: &GoEnvironment,
        cancelled: &AtomicBool,
    ) -> Result<PathBuf> {
        let memo = QueryReadMemo::default();
        loop {
            check_cancelled(cancelled)?;
            match self.builtin_path_foreground(root, environment, &memo) {
                Err(error) if error.is::<SharedLoadPending>() => {
                    error
                        .downcast::<SharedLoadPending>()?
                        .wait_for_slot(Some(cancelled))?;
                }
                result => return result,
            }
        }
    }

    pub(in crate::semantic) fn builtin_path_foreground(
        &self,
        root: &Path,
        environment: &GoEnvironment,
        memo: &QueryReadMemo,
    ) -> Result<PathBuf> {
        let key = BuiltinKey {
            root: root.to_owned(),
            environment: environment.variables().clone(),
        };
        let path = memo.product(
            &memo.builtin,
            &key,
            |path| path.as_os_str().len(),
            || {
                let (flight, slot) = {
                    let mut builtin = self.builtin_paths.foreground()?;
                    if let Some(path) = builtin.cached.get(&key) {
                        return Ok(SourceRequest::Cached(path.clone()));
                    }
                    if let Some(flight) = builtin.loading.get(&key) {
                        return Ok(SourceRequest::Join(flight.clone()));
                    }
                    let slot = self.queue_wake.try_reserve()?;
                    let flight = Arc::new(Flight::new(Some(self.wake.0.clone())));
                    builtin.loading.insert(key.clone(), flight.clone());
                    (flight, slot)
                };
                let paths = self.builtin_paths.clone();
                let environment = environment.clone();
                let key = key.clone();
                let producing = flight.clone();
                let abort = AbortOnDrop(Some({
                    let paths = paths.clone();
                    let key = key.clone();
                    let flight = flight.clone();
                    move || {
                        paths.lock().unwrap().loading.remove(&key);
                        flight.finish(Err(anyhow::anyhow!("Go builtin path load aborted")));
                    }
                }));
                slot.submit(Box::new(move |_| {
                    let mut abort = abort;
                    let result = find_builtin_source(&key.root, &environment).map(Arc::new);
                    let mut builtin = paths.lock().unwrap();
                    let retired = if let Ok(path) = &result {
                        let weight = key
                            .root
                            .as_os_str()
                            .len()
                            .saturating_add(path.as_os_str().len());
                        Some(builtin.cached.insert(key.clone(), path.clone(), weight))
                    } else {
                        None
                    };
                    builtin.loading.remove(&key);
                    producing.finish(result);
                    abort.0.take();
                    drop(builtin);
                    if let Some(retired) = retired {
                        retired.report(CacheKind::BuiltinPaths);
                    }
                }))?;
                Ok(SourceRequest::Produce(flight))
            },
        )?;
        Ok(path.as_ref().clone())
    }

    fn reserve(
        &self,
        memo: &QueryReadMemo,
        slot: &mut Option<LoadSlot>,
    ) -> Result<(), SharedLoadPending> {
        *slot = Some(memo.try_reserve(&self.queue_wake)?);
        Ok(())
    }
}
