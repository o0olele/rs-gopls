use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs;
use std::hash::{BuildHasher, Hash, Hasher, RandomState};
use std::io;
use std::num::NonZeroUsize;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, OnceLock, Weak};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use crossbeam_channel::{Receiver, Sender, TrySendError, bounded};
use tree_sitter::Parser;

use super::completion::prefilter::Stamp;
use super::completion::sdk_names::scan_function_bodies;
use super::diagnostics::has_reliable_package_scope;
use super::index::{
    IndexedSource, IndexedSourceRevision, NavigationText, PreparedReferenceSource,
    ReferenceIdentifiers, text_fingerprint,
};
use super::large_file::LargeFileMemoryOpt;
use super::navigation_trace::{NavigationProbe, record, sample};
use super::package_index::{PackageDeclFile, PackageDeclIndex, PackageDeclKey};
use super::source::{EditorNames, Source, check_cancelled, check_optional_cancelled};
use crate::telemetry;
use crate::workspace::{CancelToken, path_key};

mod batch;
mod completion_docs;
pub(super) use completion_docs::EagerFileDocs;
mod declarations;
mod diagnostic_outlines;
mod foreground;
#[cfg(all(test, target_pointer_width = "64"))]
mod large_core_tests;
mod locators;
mod package_views;
mod parsing;
mod persistent;
pub(super) use persistent::{ScanValidation, defer_writes as defer_stub_writes};
pub(crate) use persistent::{enabled as stub_cache_enabled, flush as flush_stub_cache};
mod presentation;
mod queue;
mod trace;
pub(super) use batch::BatchReader;
pub(super) use declarations::SharedDeclarations;
use foreground::CacheLock;
pub(crate) use foreground::QueryReadMemo;
pub(super) use foreground::{DiskSourceRev, QueryReadLimit};
pub(in crate::semantic) use package_views::{
    LivePackageKey, PackageIndexProof, PackageInputObservation, PackageViewFile, PackageViewStart,
};
pub(super) use presentation::SharedPresentation;
use queue::{LoadSlot, QueueWake};
use trace::{
    Artifact, CacheKind, FlightPhase, FlightTrace, Operation, Removal, Retired, WaitOutcome,
};

const TEXT_ENTRIES: usize = 2048;
const TEXT_BYTES: usize = 64 * 1024 * 1024;
const PARSED_ENTRIES: usize = 1024;
const PARSED_BYTES: usize = 256 * 1024 * 1024;
const DECLARATION_ENTRIES: usize = 4096;
const DECLARATION_BYTES: usize = 64 * 1024 * 1024;
const DECLARATION_ITEM_BYTES: usize = 1024 * 1024;
const LARGE_DECLARATION_ENTRIES: usize = 12;
const LARGE_DECLARATION_BYTES: usize = 48 * 1024 * 1024;
pub(super) const LARGE_DECLARATION_ITEM_BYTES: usize = 4 * 1024 * 1024;
pub(super) const LARGE_CORE_ITEM_BYTES: usize = 24 * 1024 * 1024;
const PACKAGE_NAMES_ENTRIES: usize = 4096;
const PACKAGE_NAMES_BYTES: usize = 16 * 1024 * 1024;
const PACKAGE_INDEX_BYTES: usize = 32 * 1024 * 1024;
const PACKAGE_INDEX_ITEM_BYTES: usize = 8 * 1024 * 1024;
const REFERENCE_INDEX_ENTRIES: usize = 1024;
const REFERENCE_INDEX_BYTES: usize = 64 * 1024 * 1024;
const OBSERVATION_RETRIES: usize = 3;
const LOAD_QUEUE: usize = 32;
const MAX_LOAD_THREADS: usize = 8;
const SOURCE_FLIGHTS: usize = LOAD_QUEUE + MAX_LOAD_THREADS;
const CANCELLATION_INTERVAL: Duration = Duration::from_millis(5);
const INVALIDATION_HISTORY: usize = 128;
// A single edit can retire projections, package views, and type postings.
const OVERLAY_RETIREMENT_QUEUE: usize = 3;

// A subscriber's cancellation does not cancel the shared producer.
static SHARED_LOAD: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Default, Debug, Eq, PartialEq)]
pub(crate) struct ColdDependencyCounts {
    pub(crate) reads: usize,
    pub(crate) parses: usize,
}

thread_local! {
    static DIAGNOSTIC_IO: RefCell<Option<(PathBuf, ColdDependencyCounts)>> = const { RefCell::new(None) };
}

/// Scoped to the diagnostic subscriber, including its part in shared flights.
pub(crate) struct DiagnosticIo(Option<(PathBuf, ColdDependencyCounts)>);

impl DiagnosticIo {
    pub(crate) fn start(document: &Path) -> Self {
        Self(DIAGNOSTIC_IO.replace(Some((document.to_owned(), ColdDependencyCounts::default()))))
    }

    pub(crate) fn counts(&self) -> ColdDependencyCounts {
        DIAGNOSTIC_IO.with_borrow(|active| {
            active
                .as_ref()
                .map_or(ColdDependencyCounts::default(), |(_, counts)| *counts)
        })
    }
}

impl Drop for DiagnosticIo {
    fn drop(&mut self) {
        DIAGNOSTIC_IO.replace(self.0.take());
    }
}

fn diagnostic_cold_read(key: &Path) {
    DIAGNOSTIC_IO.with_borrow_mut(|active| {
        if let Some((document, counts)) = active
            && document != key
        {
            counts.reads += 1;
        }
    });
}

fn diagnostic_cold_parse(path: &Path) {
    DIAGNOSTIC_IO.with_borrow_mut(|active| {
        if let Some((document, counts)) = active
            && *document != path_key(path)
        {
            counts.parses += 1;
        }
    });
}

type LoadJob = Box<dyn FnOnce(&mut Parser) + Send>;

enum RetiredOverlay {
    Projections {
        _ordinary: Option<(ContentKey, DeclarationProjection)>,
        _large: Option<(ContentKey, DeclarationProjection)>,
        _presentation: Option<(ContentKey, Arc<SharedPresentation>)>,
    },
    Packages {
        _views: package_views::RetiredPackageViews,
    },
    ImplementationPostings {
        index: Arc<super::implementation::TypePostings>,
        queued_at: Option<Instant>,
    },
    #[cfg(test)]
    Fence(Sender<()>),
}

impl RetiredOverlay {
    fn release(self, path: &'static str) {
        if let Self::ImplementationPostings {
            ref index,
            queued_at: Some(queued_at),
        } = self
        {
            let started = Instant::now();
            let readers = Arc::strong_count(index) - 1;
            let generation = index.generation();
            drop(self);
            crate::telemetry::event!("postings_retire", {
                "path": path,
                "generation": generation,
                "readers": readers,
                "queue_ms": crate::telemetry::millis(started.saturating_duration_since(queued_at)),
                "drop_ms": crate::telemetry::elapsed(started),
            });
        }
    }
}

struct OverlayReclaimer {
    worker: Mutex<Option<(Sender<RetiredOverlay>, thread::JoinHandle<()>)>>,
}

impl OverlayReclaimer {
    fn new() -> Self {
        let (sender, receiver) = bounded::<RetiredOverlay>(OVERLAY_RETIREMENT_QUEUE);
        let worker = thread::Builder::new()
            .name("rs-gopls-overlay-reclaimer".into())
            .spawn(move || {
                for retired in receiver {
                    #[cfg(test)]
                    if let RetiredOverlay::Fence(done) = retired {
                        let _ = done.send(());
                        continue;
                    }
                    retired.release("background");
                }
            })
            .ok()
            .map(|worker| (sender, worker));
        Self {
            worker: Mutex::new(worker),
        }
    }

    fn retire(&self, retired: RetiredOverlay) {
        let worker = self.worker.lock().unwrap();
        if let Some((sender, _)) = worker.as_ref() {
            // Normally the receiver frees the revision as soon as it arrives.
            // A burst beyond the queue's capacity frees locally, outside the locks.
            let result = sender.try_send(retired);
            drop(worker);
            match result {
                Ok(()) => {}
                Err(TrySendError::Full(retired)) => retired.release("queue_full"),
                Err(TrySendError::Disconnected(retired)) => retired.release("disconnected"),
            }
        } else {
            drop(worker);
            retired.release("unavailable");
        }
    }

    fn finish(&self) {
        let worker = self.worker.lock().unwrap().take();
        if let Some((sender, worker)) = worker {
            drop(sender);
            let _ = worker.join();
        }
    }

    #[cfg(test)]
    fn wait(&self) {
        let sender = self
            .worker
            .lock()
            .unwrap()
            .as_ref()
            .map(|(sender, _)| sender.clone());
        if let Some(sender) = sender {
            let (done, wait) = bounded(1);
            sender.send(RetiredOverlay::Fence(done)).unwrap();
            wait.recv_timeout(Duration::from_secs(5)).unwrap();
        }
    }
}

impl Drop for OverlayReclaimer {
    fn drop(&mut self) {
        self.finish();
    }
}

#[derive(Clone)]
pub(super) struct SharedDiskCache {
    large_file_memory: LargeFileMemoryOpt,
    files: Arc<CacheLock<Files>>,
    parsed: Arc<CacheLock<Parsed>>,
    diagnostic_outlines: Arc<Mutex<diagnostic_outlines::DiagnosticOutlineCache>>,
    disk_generation: Arc<AtomicU64>,
    persistent_active: Arc<AtomicBool>,
    presentation: Arc<CacheLock<presentation::PresentationCache>>,
    completion_docs: Arc<CacheLock<completion_docs::DocCache>>,
    locators: Arc<Mutex<locators::LocatorCache>>,
    queue_wake: Arc<QueueWake>,
    builtin_paths: Arc<CacheLock<foreground::BuiltinPaths>>,
    package_views: Arc<CacheLock<package_views::PackageViews>>,
    #[cfg(windows)]
    completion_scan_directories: Arc<Mutex<persistent::ScanDirectories>>,
    reference_identifiers: Arc<CacheLock<Lru<ProjectionContentKey, Arc<ReferenceIdentifiers>>>>,
    overlay_reclaimer: Arc<OverlayReclaimer>,
    wake: (Sender<()>, Receiver<()>),
    #[cfg(test)]
    checks: Arc<Mutex<TestChecks>>,
    #[cfg(test)]
    file_store: Option<persistent::PersistentStore>,
}

impl Default for SharedDiskCache {
    fn default() -> Self {
        Self::new(TEXT_ENTRIES, TEXT_BYTES, PARSED_ENTRIES, PARSED_BYTES)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct FileObservation {
    pub(super) stamp: Stamp,
    created: Option<SystemTime>,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

impl FileObservation {
    #[cfg(windows)]
    fn from_windows_times(len: u64, modified: u64, created: u64) -> Self {
        fn time(ticks: u64) -> Option<SystemTime> {
            const EPOCH_OFFSET: Duration = Duration::from_secs(11_644_473_600);
            const TICKS_PER_SECOND: u64 = 10_000_000;
            let seconds = ticks / TICKS_PER_SECOND;
            let nanos = (ticks % TICKS_PER_SECOND) as u32 * 100;
            (SystemTime::UNIX_EPOCH - EPOCH_OFFSET).checked_add(Duration::new(seconds, nanos))
        }
        Self {
            stamp: Stamp::new(time(modified), len),
            created: time(created),
        }
    }

    pub(super) fn read(path: &Path) -> io::Result<Self> {
        telemetry::metadata_path_stat(|| fs::metadata(path)).map(Self::from_metadata)
    }

    pub(super) fn from_metadata(metadata: fs::Metadata) -> Self {
        let created = metadata.created().ok();
        #[cfg(unix)]
        let identity = {
            use std::os::unix::fs::MetadataExt;
            (
                metadata.dev(),
                metadata.ino(),
                metadata.ctime(),
                metadata.ctime_nsec(),
            )
        };
        Self {
            stamp: metadata.into(),
            created,
            #[cfg(unix)]
            identity,
        }
    }
}

struct TextRevision {
    observation: FileObservation,
    text: NavigationText,
    fingerprint: u64,
    scanned: bool,
    proof: Option<persistent::SourceRevision>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TextAdmission {
    Interactive,
    Scan,
}

#[derive(Clone)]
pub(super) struct FileReadTicket {
    key: PathBuf,
    observation: FileObservation,
    fingerprint: u64,
    generation: u64,
    captured: bool,
    scanned: bool,
    persistent_revision: Option<persistent::SourceRevision>,
}

impl TextRevision {
    fn navigation_text(&self, key: &Path, generation: u64) -> NavigationText {
        let mut text = self.text.clone();
        text.read_ticket = Some(FileReadTicket {
            key: key.to_owned(),
            observation: self.observation,
            fingerprint: self.fingerprint,
            generation,
            captured: false,
            scanned: self.scanned,
            persistent_revision: self.proof,
        });
        text
    }
}

impl FileReadTicket {
    pub(super) fn is_captured(&self) -> bool {
        self.captured
    }

    pub(super) fn with_capture(&self, captured: bool) -> Self {
        Self {
            captured,
            ..self.clone()
        }
    }

    pub(super) fn is_scanned(&self) -> bool {
        self.scanned
    }

    pub(super) fn observation(&self) -> FileObservation {
        self.observation
    }

    pub(super) fn source_sha256(&self) -> Option<[u8; 32]> {
        self.persistent_revision
            .map(|revision| revision.source_sha256)
    }

    fn declaration_key(&self) -> Option<DiskDeclarationKey> {
        let revision = self.persistent_revision?;
        Some(DiskDeclarationKey {
            path: self.key.clone(),
            stamp: revision.stamp,
            source_sha256: revision.source_sha256,
        })
    }

    pub(super) fn fingerprint(&self) -> u64 {
        self.fingerprint
    }

    pub(super) fn path_capacity(&self) -> usize {
        self.key.capacity()
    }

    pub(super) fn same_revision(&self, other: &Self) -> bool {
        self.key == other.key
            && self.observation == other.observation
            && self.fingerprint == other.fingerprint
            && self
                .source_sha256()
                .zip(other.source_sha256())
                .is_none_or(|(left, right)| left == right)
    }

    pub(super) fn matches_disk(&self, path: &Path) -> bool {
        FileObservation::read(path).ok() == Some(self.observation)
    }

    fn matches_handle(&self, source: &persistent::SourceProbe<'_>) -> bool {
        source.metadata().ok().map(FileObservation::from_metadata) == Some(self.observation)
    }
}

impl NavigationText {
    /// Keep the verified bytes for this request. The ticket still has to pass
    /// normal validation before it can be published under the path.
    pub(super) fn capture(mut self) -> Self {
        if let Some(ticket) = &mut self.read_ticket {
            ticket.captured = true;
        }
        self
    }
}

struct Files {
    cached: Lru<PathBuf, Arc<TextRevision>>,
    package_names: Lru<PathBuf, PackageNames>,
    large_core: Lru<PathBuf, DiskDeclaration>,
    loading: HashMap<PathBuf, FileLoad>,
    checking: HashMap<foreground::ValidationKey, Arc<Flight<()>>>,
    stubs: persistent::FileStubs,
    generation: u64,
    invalidations: VecDeque<PathBuf>,
}

#[derive(Eq, PartialEq)]
struct DiskDeclarationKey {
    path: PathBuf,
    stamp: persistent::Digest,
    source_sha256: persistent::Digest,
}

struct DiskDeclaration {
    key: DiskDeclarationKey,
    ticket: FileReadTicket,
    core: Arc<SharedDeclarations>,
    bytes: Weak<String>,
    spellings: Option<Arc<super::implementation::interface_probe::InterfaceSpellings>>,
}

impl DiskDeclaration {
    fn weight(&self) -> usize {
        self.core
            .cache_weight()
            .saturating_add(size_of::<(PathBuf, Self)>())
            .saturating_add(self.key.path.capacity().saturating_mul(2))
            .saturating_add(self.ticket.path_capacity())
            .saturating_add(self.spellings.as_ref().map_or(0, |spellings| {
                size_of_val(spellings.as_ref()) + spellings.heap_weight()
            }))
    }
}

impl Files {
    fn publish_large_core(
        &mut self,
        entry: DiskDeclaration,
        hydrated: bool,
    ) -> Retired<PathBuf, DiskDeclaration> {
        let key = &entry.key.path;
        if !self.path_is_current(key, entry.ticket.generation)
            || hydrated && self.stubs.is_disproved(key, entry.ticket.fingerprint)
            || self.large_core.peek(key).is_some_and(|previous| {
                previous.key == entry.key
                    && previous.core.reliable_package_scope == entry.core.reliable_package_scope
                    && previous.core.scalar_elided == entry.core.scalar_elided
                    && (previous.spellings.is_some() || entry.spellings.is_none())
            })
        {
            return Retired::empty();
        }
        let weight = entry.weight();
        self.large_core
            .insert_shared_declarations(entry.key.path.clone(), entry, weight)
    }

    fn path_is_current(&self, key: &Path, generation: u64) -> bool {
        self.path_invalidated_since(key, generation) == Some(false)
    }

    fn path_invalidated_since(&self, key: &Path, generation: u64) -> Option<bool> {
        let delta = usize::try_from(self.generation.checked_sub(generation)?).ok()?;
        let total = self.invalidations.len();
        if self
            .invalidations
            .range(total.saturating_sub(delta)..)
            .any(|path| path == key)
        {
            return Some(true);
        }
        (delta <= total).then_some(false)
    }

    fn holds_text(&self, key: &Path, observation: FileObservation, text: &Arc<String>) -> bool {
        self.cached.peek(key).is_some_and(|current| {
            current.observation == observation && Arc::ptr_eq(&current.text.text, text)
        })
    }
}

struct PackageNames {
    observation: FileObservation,
    fingerprint: u64,
    text: Weak<String>,
}

type ReadFlight = Flight<Option<Arc<TextRevision>>>;

struct FileLoad {
    observation: Option<FileObservation>,
    flight: Arc<ReadFlight>,
    // The starter publishes this handoff before waking text subscribers.
    declarations: Option<foreground::InlineDeclarations>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct OverlayRevision {
    open: u64,
    content: u64,
    syntax: u64,
}

impl OverlayRevision {
    fn new(source: &IndexedSource) -> Self {
        Self {
            open: source.open_generation,
            content: source.content_revision,
            syntax: source.syntax_revision,
        }
    }
}

#[derive(Default)]
// Each projection pool keeps admission and revocation under its own lock.
struct ActiveOverlays(HashMap<Arc<Path>, OverlayRevision>);

impl ActiveOverlays {
    fn update(&mut self, path: &Path, current: Option<&IndexedSource>) -> Option<ContentKey> {
        let Some(source) = current else {
            return self
                .0
                .remove_entry(path)
                .map(|(path, revision)| ContentKey::Overlay { path, revision });
        };
        let source_path = source.overlay_path.as_ref().expect("open document path");
        debug_assert_eq!(source_path.as_ref(), path);
        let revision = OverlayRevision::new(source);
        if let Some(previous) = self.0.get_mut(path) {
            return Some(ContentKey::Overlay {
                path: source_path.clone(),
                revision: std::mem::replace(previous, revision),
            });
        }
        self.0.insert(source_path.clone(), revision);
        None
    }

    fn admits(&self, key: &ContentKey) -> bool {
        match key {
            ContentKey::Disk { .. } => true,
            ContentKey::Overlay { path, revision } => self.0.get(path) == Some(revision),
        }
    }
}

#[derive(Clone)]
enum ContentKey {
    Disk {
        fingerprint: u64,
        text: Arc<String>,
    },
    Overlay {
        path: Arc<Path>,
        revision: OverlayRevision,
    },
}

impl ContentKey {
    fn new(text: &NavigationText) -> Self {
        let fingerprint = text
            .read_ticket
            .as_ref()
            .map_or_else(|| text_fingerprint(&text.text), |ticket| ticket.fingerprint);
        Self::disk(fingerprint, text.text.clone())
    }

    fn disk(fingerprint: u64, text: Arc<String>) -> Self {
        Self::Disk { fingerprint, text }
    }

    fn for_source(source: &IndexedSource) -> Self {
        match &source.overlay_path {
            Some(path) => Self::Overlay {
                path: path.clone(),
                revision: OverlayRevision::new(source),
            },
            None => Self::disk(source.fingerprint(), source.text.clone()),
        }
    }

    fn fingerprint(&self) -> u64 {
        match self {
            Self::Disk { fingerprint, .. } => *fingerprint,
            Self::Overlay { .. } => unreachable!("disk source fingerprint"),
        }
    }

    fn disk_text(&self) -> &Arc<String> {
        match self {
            Self::Disk { text, .. } => text,
            Self::Overlay { .. } => unreachable!("disk source text"),
        }
    }

    fn source_capacity(&self) -> usize {
        match self {
            Self::Disk { text, .. } => text.capacity(),
            Self::Overlay { .. } => 0,
        }
    }
}

impl PartialEq for ContentKey {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Disk { fingerprint, text },
                Self::Disk {
                    fingerprint: other_fingerprint,
                    text: other_text,
                },
            ) => {
                fingerprint == other_fingerprint
                    && (Arc::ptr_eq(text, other_text) || text == other_text)
            }
            (
                Self::Overlay { path, revision },
                Self::Overlay {
                    path: other_path,
                    revision: other_revision,
                },
            ) => {
                revision == other_revision && (Arc::ptr_eq(path, other_path) || path == other_path)
            }
            _ => false,
        }
    }
}

impl Eq for ContentKey {}

impl Hash for ContentKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        std::mem::discriminant(self).hash(state);
        match self {
            Self::Disk { fingerprint, text } => {
                fingerprint.hash(state);
                text.len().hash(state);
            }
            Self::Overlay { revision, .. } => revision.syntax.hash(state),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum ProjectionContentKey {
    Verified {
        path: PathBuf,
        stamp: persistent::Digest,
        source_sha256: persistent::Digest,
    },
    Exact(ContentKey),
}

impl ProjectionContentKey {
    fn verified(text: &NavigationText) -> Option<Self> {
        Self::verified_ticket(text.read_ticket.as_ref()?)
    }

    fn verified_ticket(ticket: &FileReadTicket) -> Option<Self> {
        let revision = ticket.persistent_revision?;
        Some(Self::Verified {
            path: ticket.key.clone(),
            stamp: revision.stamp,
            source_sha256: revision.source_sha256,
        })
    }

    fn source_weight(&self) -> usize {
        match self {
            Self::Verified { path, .. } => path.capacity(),
            Self::Exact(content) => content.source_capacity(),
        }
    }
}

#[derive(Clone)]
pub(super) struct PreparedDeclarations {
    pub(super) declarations: Arc<SharedDeclarations>,
    pub(super) text: Option<NavigationText>,
    pub(super) ticket: Option<FileReadTicket>,
    pub(super) persistent_spellings:
        Option<Arc<super::implementation::interface_probe::InterfaceSpellings>>,
    pub(super) fingerprint: u64,
    pub(super) path: PathBuf,
    pub(super) produced: bool,
}

impl PreparedDeclarations {
    fn from_core(
        path: &Path,
        declarations: Arc<SharedDeclarations>,
        ticket: FileReadTicket,
    ) -> Self {
        Self {
            declarations,
            text: None,
            persistent_spellings: None,
            fingerprint: ticket.fingerprint,
            ticket: Some(ticket),
            path: path.to_owned(),
            produced: false,
        }
    }

    pub(super) fn from_text(
        path: &Path,
        declarations: Arc<SharedDeclarations>,
        text: NavigationText,
        fingerprint: u64,
    ) -> Self {
        Self {
            declarations,
            ticket: text.read_ticket.clone(),
            persistent_spellings: None,
            text: Some(text),
            fingerprint,
            path: path.to_owned(),
            produced: false,
        }
    }

    fn stub_weight(&self) -> usize {
        self.declarations.cache_weight()
            + self.persistent_spellings.as_ref().map_or(0, |spellings| {
                size_of_val(spellings.as_ref()) + spellings.heap_weight()
            })
    }

    fn large_disk_declaration(&self) -> bool {
        self.ticket.as_ref().is_some_and(|ticket| {
            self.declarations.cache_weight().saturating_add(
                usize::try_from(ticket.observation.stamp.revision_parts().1).unwrap_or(usize::MAX),
            ) > DECLARATION_ITEM_BYTES
        })
    }

    pub(super) fn is_captured(&self) -> bool {
        self.ticket
            .as_ref()
            .is_some_and(FileReadTicket::is_captured)
    }
}

struct Parsed {
    cached: Lru<ContentKey, Arc<IndexedSourceRevision>>,
    declarations: DeclarationCache,
    loading: HashMap<ContentKey, SourceFlights>,
    overlays: ActiveOverlays,
}

struct DeclarationCache {
    ordinary: Lru<ContentKey, DeclarationProjection>,
    large: Lru<ContentKey, DeclarationProjection>,
}

impl Default for DeclarationCache {
    fn default() -> Self {
        Self {
            ordinary: Lru::new(DECLARATION_ENTRIES, DECLARATION_BYTES),
            // This tier serves large overlay syntax, whose key has no source bytes.
            large: Lru::new(LARGE_DECLARATION_ENTRIES, LARGE_DECLARATION_ITEM_BYTES),
        }
    }
}

impl DeclarationCache {
    fn get(&mut self, key: &ContentKey) -> Option<&DeclarationProjection> {
        self.ordinary.get(key).or_else(|| self.large.get(key))
    }

    fn peek(&self, key: &ContentKey) -> Option<&DeclarationProjection> {
        self.ordinary.peek(key).or_else(|| self.large.peek(key))
    }

    fn remove_entry(&mut self, key: &ContentKey) -> Option<(ContentKey, DeclarationProjection)> {
        self.ordinary
            .remove_entry(key)
            .or_else(|| self.large.remove_entry(key))
    }

    fn retained_key(&self, key: &ContentKey) -> Option<&ContentKey> {
        self.ordinary
            .get_key_value(key)
            .or_else(|| self.large.get_key_value(key))
            .map(|(retained, _)| retained)
    }
}

enum DeclarationProjection {
    Reliable(Arc<SharedDeclarations>),
    FullRecovery(Arc<SharedDeclarations>),
}

impl DeclarationProjection {
    fn declarations(&self) -> &Arc<SharedDeclarations> {
        match self {
            Self::Reliable(declarations) | Self::FullRecovery(declarations) => declarations,
        }
    }
}

type FullFlight = Flight<Arc<IndexedSourceRevision>>;
type DeclarationFlight = Flight<Arc<SharedDeclarations>>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeclarationProducer {
    Stub,
    Full,
}

#[derive(Default)]
struct SourceFlights {
    full: Option<Arc<FullFlight>>,
    declarations: Option<(DeclarationProducer, Arc<DeclarationFlight>)>,
}

enum SourceRequest<T> {
    Cached(T),
    Join(Arc<Flight<T>>),
    Produce(Arc<Flight<T>>),
    Busy(SharedLoadPending),
}

impl<T> SourceRequest<T> {
    fn trace(&self, artifact: Artifact) {
        let (outcome, flight) = match self {
            Self::Cached(_) => (telemetry::DiskLookup::Hit, None),
            Self::Join(flight) => (telemetry::DiskLookup::Join, flight.trace),
            Self::Produce(flight) => (telemetry::DiskLookup::Produce, flight.trace),
            Self::Busy(_) => return,
        };
        trace::lookup(artifact, outcome, flight);
    }
}

impl Parsed {
    fn busy(&self) -> Option<SharedLoadPending> {
        let active = self
            .loading
            .values()
            .map(|loads| {
                usize::from(loads.active_full().is_some())
                    + usize::from(matches!(
                        loads.declarations,
                        Some((DeclarationProducer::Stub, _))
                    ))
            })
            .sum::<usize>();
        if active < SOURCE_FLIGHTS {
            return None;
        }
        self.loading.values().find_map(|loads| {
            loads
                .active_full()
                .map(|full| full.finished.clone())
                .or_else(|| {
                    loads
                        .declarations
                        .as_ref()
                        .map(|(_, flight)| flight.finished.clone())
                })
                .map(SharedLoadPending::new)
        })
    }

    fn retire_flights(&mut self, key: &ContentKey) -> Option<(ContentKey, SourceFlights)> {
        if self.loading.get(key).is_some_and(|loads| {
            loads.declarations.is_none()
                && loads
                    .full
                    .as_ref()
                    .is_none_or(|full| full.finished.load(Ordering::Acquire))
        }) {
            self.loading.remove_entry(key)
        } else {
            None
        }
    }
}

impl SourceFlights {
    fn active_full(&self) -> Option<&Arc<FullFlight>> {
        self.full
            .as_ref()
            .filter(|full| !full.finished.load(Ordering::Acquire))
    }
}

impl SharedDiskCache {
    pub(super) fn with_large_file_memory(large_file_memory: LargeFileMemoryOpt) -> Self {
        Self {
            large_file_memory,
            ..Self::default()
        }
    }

    pub(super) fn large_file_memory(&self) -> LargeFileMemoryOpt {
        self.large_file_memory
    }

    fn new(
        text_entries: usize,
        text_bytes: usize,
        parse_entries: usize,
        parse_bytes: usize,
    ) -> Self {
        let wake = bounded(1);
        Self {
            large_file_memory: LargeFileMemoryOpt::default(),
            files: Arc::new(CacheLock::new(
                Files {
                    cached: Lru::new(text_entries, text_bytes),
                    package_names: Lru::new(PACKAGE_NAMES_ENTRIES, PACKAGE_NAMES_BYTES),
                    large_core: Lru::new(LARGE_DECLARATION_ENTRIES, LARGE_DECLARATION_BYTES),
                    loading: HashMap::new(),
                    checking: HashMap::new(),
                    stubs: persistent::FileStubs::default(),
                    generation: 0,
                    invalidations: VecDeque::new(),
                },
                &wake.0,
            )),
            parsed: Arc::new(CacheLock::new(
                Parsed {
                    cached: Lru::new(parse_entries, parse_bytes),
                    declarations: DeclarationCache::default(),
                    loading: HashMap::new(),
                    overlays: ActiveOverlays::default(),
                },
                &wake.0,
            )),
            disk_generation: Arc::default(),
            diagnostic_outlines: Arc::default(),
            persistent_active: Arc::default(),
            presentation: Arc::new(CacheLock::new(
                presentation::PresentationCache::default(),
                &wake.0,
            )),
            completion_docs: Arc::new(CacheLock::new(
                completion_docs::DocCache::default(),
                &wake.0,
            )),
            locators: Arc::default(),
            queue_wake: QueueWake::register(&wake.0),
            builtin_paths: Arc::new(CacheLock::new(foreground::BuiltinPaths::default(), &wake.0)),
            package_views: Arc::new(CacheLock::registry(package_views::PackageViews::default())),
            reference_identifiers: Arc::new(CacheLock::registry(Lru::new(
                REFERENCE_INDEX_ENTRIES,
                REFERENCE_INDEX_BYTES,
            ))),
            overlay_reclaimer: Arc::new(OverlayReclaimer::new()),
            #[cfg(windows)]
            completion_scan_directories: Arc::default(),
            wake,
            #[cfg(test)]
            checks: Arc::default(),
            #[cfg(test)]
            file_store: None,
        }
    }

    pub(super) fn read_pending(&self, key: &Path) -> bool {
        self.files
            .try_lock()
            .map_or(true, |files| files.loading.contains_key(key))
    }

    pub(super) fn wake(&self) -> &Receiver<()> {
        &self.wake.1
    }

    pub(super) fn set_overlay(&self, path: &Path, source: Option<&IndexedSource>, closed: bool) {
        let (ordinary, large) = {
            let mut parsed = self.parsed.lock().unwrap();
            if let Some(previous) = parsed.overlays.update(path, source) {
                (
                    parsed.declarations.ordinary.remove_entry(&previous),
                    parsed.declarations.large.remove_entry(&previous),
                )
            } else {
                (None, None)
            }
        };
        let presentation = self.presentation.lock().unwrap().set_overlay(path, source);
        let reason = if closed {
            Removal::Closed
        } else {
            Removal::Modified
        };
        reason.report(CacheKind::Declarations, usize::from(ordinary.is_some()));
        reason.report(CacheKind::LargeDeclarations, usize::from(large.is_some()));
        reason.report(CacheKind::Presentation, usize::from(presentation.is_some()));
        if ordinary.is_some() || large.is_some() || presentation.is_some() {
            self.overlay_reclaimer.retire(RetiredOverlay::Projections {
                _ordinary: ordinary,
                _large: large,
                _presentation: presentation,
            });
        }
    }

    pub(super) fn finish_overlay_retirement(&self) {
        self.overlay_reclaimer.finish();
    }

    pub(super) fn retire_implementation_postings(
        &self,
        postings: Arc<super::implementation::TypePostings>,
    ) {
        self.overlay_reclaimer
            .retire(RetiredOverlay::ImplementationPostings {
                index: postings,
                queued_at: crate::telemetry::verbose().then(Instant::now),
            });
    }

    #[cfg(test)]
    pub(super) fn wait_for_overlay_retirement(&self) {
        self.overlay_reclaimer.wait();
    }

    pub(super) fn invalidate(&self, key: &Path) {
        self.invalidate_key(key, false, Removal::Closed);
    }

    pub(super) fn invalidate_disk_change(&self, key: &Path, watcher: bool) {
        let reason = if watcher {
            Removal::Watcher
        } else {
            Removal::Modified
        };
        self.invalidate_key(key, false, reason);
    }

    fn invalidate_key(&self, key: &Path, known_only: bool, reason: Removal) {
        self.invalidate_key_if(key, known_only, reason, |_| true);
    }

    fn invalidate_key_if(
        &self,
        key: &Path,
        known_only: bool,
        reason: Removal,
        invalidate: impl FnOnce(&Files) -> bool,
    ) {
        let (text, names, core, _loading, _stub, _packages) = {
            let mut files = self.files.lock().unwrap();
            if !invalidate(&files)
                || (known_only
                    && files.cached.peek(key).is_none()
                    && files.package_names.peek(key).is_none()
                    && files.large_core.peek(key).is_none()
                    && files.stubs.ready(key).is_none()
                    && !files.loading.contains_key(key))
            {
                return;
            }
            let stub = files.stubs.invalidate(key);
            files.generation += 1;
            if files.invalidations.len() == INVALIDATION_HISTORY {
                files.invalidations.pop_front();
            }
            files.invalidations.push_back(key.to_owned());
            let packages = self.take_package_path(key, false);
            self.disk_generation
                .store(files.generation, Ordering::Release);
            (
                files.cached.remove(key),
                files.package_names.remove(key),
                files.large_core.remove(key),
                files.loading.remove(key),
                stub,
                packages,
            )
        };
        reason.report(CacheKind::Text, usize::from(text.is_some()));
        reason.report(CacheKind::PackageNames, usize::from(names.is_some()));
        reason.report(CacheKind::LargeDeclarations, usize::from(core.is_some()));
    }

    pub(super) fn generation(&self) -> u64 {
        self.disk_generation.load(Ordering::Acquire)
    }

    pub(super) fn invalidated_since(&self, generation: u64) -> Option<Vec<PathBuf>> {
        let files = self.files.lock().unwrap();
        let count = usize::try_from(files.generation.checked_sub(generation)?).ok()?;
        let start = files.invalidations.len().checked_sub(count)?;
        Some(files.invalidations.range(start..).cloned().collect())
    }

    pub(super) fn cached_revision(
        &self,
        key: &Path,
        stamp: Stamp,
    ) -> Option<Arc<IndexedSourceRevision>> {
        let text = self.files.try_lock().ok()?.cached.peek(key)?.clone();
        if text.observation.stamp != stamp {
            return None;
        }
        let revision = self
            .parsed
            .try_lock()
            .ok()?
            .cached
            .peek(&ContentKey::disk(text.fingerprint, text.text.text.clone()))
            .cloned()?;
        trace::lookup(Artifact::FullAst, telemetry::DiskLookup::Hit, None);
        Some(revision)
    }

    /// Reuse names for the revision in the captured graph without touching
    /// the independent text and parse caches.
    pub(super) fn cached_package_names(
        &self,
        key: &Path,
        stamp: Stamp,
        package: &str,
    ) -> Option<Arc<EditorNames>> {
        let declarations = self.cached_declaration_revision(key, stamp)?;
        (declarations.reliable_package_scope
            && declarations.index.package_name.as_deref() == Some(package))
        .then(|| declarations.editor_names.clone())
    }

    /// Looks up an already verified path binding for a captured graph stamp.
    pub(super) fn cached_declaration_revision(
        &self,
        key: &Path,
        stamp: Stamp,
    ) -> Option<Arc<SharedDeclarations>> {
        let content = {
            let mut files = self.files.try_lock().ok()?;
            if let Some(entry) = files.large_core.get(key)
                && entry.ticket.observation.stamp == stamp
            {
                trace::lookup(Artifact::Declarations, telemetry::DiskLookup::Hit, None);
                Self::note_large_core_hit();
                return Some(entry.core.clone());
            }
            if let Some(prepared) = files.stubs.ready(key)
                && prepared
                    .ticket
                    .as_ref()
                    .is_some_and(|ticket| ticket.observation.stamp == stamp)
            {
                return Some(prepared.declarations);
            }
            let summary = files.package_names.get(key)?;
            if summary.observation.stamp != stamp {
                return None;
            }
            ContentKey::disk(summary.fingerprint, summary.text.upgrade()?)
        };
        let declarations = self
            .parsed
            .try_lock()
            .ok()?
            .declarations
            .get(&content)?
            .declarations()
            .clone();
        trace::lookup(Artifact::Declarations, telemetry::DiskLookup::Hit, None);
        Some(declarations)
    }

    pub(super) fn read(
        &self,
        path: &Path,
        cancelled: Option<&AtomicBool>,
        probe: Option<&NavigationProbe>,
    ) -> Result<NavigationText> {
        self.read_with_status(path, cancelled, probe)
            .map(|(text, _)| text)
    }

    pub(super) fn read_with_status(
        &self,
        path: &Path,
        cancelled: Option<&AtomicBool>,
        probe: Option<&NavigationProbe>,
    ) -> Result<(NavigationText, bool)> {
        self.read_text(path, cancelled, probe, TextAdmission::Interactive)
    }

    #[cfg(test)]
    pub(super) fn read_scan(
        &self,
        path: &Path,
        cancelled: Option<&AtomicBool>,
        probe: Option<&NavigationProbe>,
    ) -> Result<(NavigationText, bool)> {
        self.read_text(path, cancelled, probe, TextAdmission::Scan)
    }

    fn read_text(
        &self,
        path: &Path,
        cancelled: Option<&AtomicBool>,
        probe: Option<&NavigationProbe>,
        admission: TextAdmission,
    ) -> Result<(NavigationText, bool)> {
        let key = path_key(path);
        let (text, generation, produced) =
            self.read_revision(path, &key, cancelled, probe, admission)?;
        Ok((text.navigation_text(&key, generation), produced))
    }

    /// The caller reserved space for this particular observation. A turnover
    /// is retried by the normal consumer, outside the prefilter's byte budget.
    /// The prefilter validates the returned revision after inspecting the bytes.
    pub(super) fn read_for_prefilter(
        &self,
        path: &Path,
        key: &Path,
        observation: FileObservation,
        cancelled: Option<&AtomicBool>,
        metadata_ms: Option<f64>,
        admission: TextAdmission,
    ) -> Result<Option<(NavigationText, bool)>> {
        self.read_observation(
            path,
            key,
            observation,
            cancelled,
            None,
            metadata_ms,
            false,
            admission,
        )
        .map(|product| {
            product.map(|(text, generation, produced)| {
                (text.navigation_text(key, generation), produced)
            })
        })
    }

    pub(super) fn prefetch_implementation_text(
        &self,
        path: &Path,
        ticket: &FileReadTicket,
    ) -> bool {
        let key = &ticket.key;
        let (flight, slot) = {
            let mut files = self.files.lock().unwrap();
            if !files.path_is_current(key, ticket.generation)
                || files.cached.peek(key).is_some()
                || files.loading.contains_key(key)
                || files.stubs.has_pending_or_ready(key)
            {
                return false;
            }
            let Ok(slot) = self.queue_wake.try_reserve() else {
                return false;
            };
            (
                self.register_read(&mut files, key, ticket.observation),
                slot,
            )
        };
        trace::lookup(Artifact::Text, telemetry::DiskLookup::Produce, flight.trace);
        self.start_read(
            path,
            key,
            ticket.observation,
            &flight,
            Some(slot),
            None,
            false,
            TextAdmission::Interactive,
        )
        .is_ok()
    }

    pub(super) fn has_pending_or_ready_file_stub(&self, key: &Path) -> bool {
        self.stub_active() && self.files.lock().unwrap().stubs.has_pending_or_ready(key)
    }

    pub(super) fn cached_read(&self, path: &Path, key: &Path) -> Option<NavigationText> {
        let observation = FileObservation::read(path).ok()?;
        self.cached_read_observed(key, observation, None)
    }

    pub(super) fn cached_read_observed(
        &self,
        key: &Path,
        observation: FileObservation,
        expected_generation: Option<u64>,
    ) -> Option<NavigationText> {
        let text = {
            let mut files = self.files.lock().unwrap();
            let generation = files.generation;
            if expected_generation.is_some_and(|expected| generation != expected) {
                return None;
            }
            let text = files.cached.get(key)?;
            (text.observation == observation).then(|| text.navigation_text(key, generation))
        }?;
        trace::lookup(Artifact::Text, telemetry::DiskLookup::Hit, None);
        Some(text)
    }

    pub(super) fn cached_declaration_read(
        &self,
        path: &Path,
        key: &Path,
        observed: Option<(FileObservation, u64)>,
    ) -> Option<PreparedDeclarations> {
        if let Ok(Some(core)) = self.load_cached_core(path, key, observed, None) {
            return Some(core);
        }
        let (text, generation, bound_package_names) = {
            let mut files = self.files.lock().unwrap();
            let text = files.cached.get(key)?.clone();
            let bound_package_names = files.package_names.peek(key).is_some_and(|bound| {
                bound.observation == text.observation
                    && bound.fingerprint == text.fingerprint
                    && bound.text.strong_count() > 0
            });
            (text, files.generation, bound_package_names)
        };
        let observation = match observed {
            Some((observation, observed_generation)) if observed_generation == generation => {
                observation
            }
            _ => FileObservation::read(path).ok()?,
        };
        if text.observation != observation {
            return None;
        }
        let verified = text.navigation_text(key, generation);
        let declarations = self.cached_declarations(&verified)?;
        if self.generation() != generation {
            return None;
        }
        if !bound_package_names {
            self.remember_package_names(key, &text, generation);
        }
        trace::lookup(Artifact::Text, telemetry::DiskLookup::Hit, None);
        Some(PreparedDeclarations::from_text(
            path,
            declarations,
            verified,
            text.fingerprint,
        ))
    }

    pub(super) fn cached_parse(
        &self,
        path: &Path,
        text: &NavigationText,
    ) -> Option<PreparedReferenceSource> {
        let key = ContentKey::new(text);
        let revision = self.parsed.lock().unwrap().cached.get(&key)?.clone();
        trace::lookup(Artifact::FullAst, telemetry::DiskLookup::Hit, None);
        Some(PreparedReferenceSource::new(
            revision,
            path,
            text.clone(),
            key.fingerprint(),
        ))
    }

    /// Looks up a projection of the supplied bytes. Publication under a path
    /// also requires checking its read ticket.
    pub(super) fn cached_declarations(
        &self,
        text: &NavigationText,
    ) -> Option<Arc<SharedDeclarations>> {
        if let Some(ticket) = text.read_ticket.as_ref()
            && let Some(core) = self.cached_core_for_bytes(
                &ticket.key,
                ticket.fingerprint,
                &text.text,
                Some(ticket),
            )
        {
            return Some(core);
        }
        let declarations = self
            .parsed
            .lock()
            .unwrap()
            .declarations
            .get(&ContentKey::new(text))
            .map(|projection| projection.declarations().clone())?;
        trace::lookup(Artifact::Declarations, telemetry::DiskLookup::Hit, None);
        Some(declarations)
    }

    pub(super) fn captured_large_declarations(
        &self,
        ticket: &FileReadTicket,
        text: &Arc<String>,
    ) -> Option<Arc<SharedDeclarations>> {
        self.cached_core_for_bytes(&ticket.key, ticket.fingerprint, text, Some(ticket))
    }

    fn cached_core_for_bytes(
        &self,
        path: &Path,
        fingerprint: u64,
        text: &Arc<String>,
        ticket: Option<&FileReadTicket>,
    ) -> Option<Arc<SharedDeclarations>> {
        let key = path_key(path);
        let (digest, core, same_bytes) = {
            let mut files = self.files.lock().unwrap();
            let saved = files.large_core.get(&key)?;
            if saved.ticket.fingerprint != fingerprint
                || ticket.is_some_and(|ticket| !ticket.same_revision(&saved.ticket))
            {
                return None;
            }
            (
                saved.key.source_sha256,
                saved.core.clone(),
                saved.bytes.as_ptr() == Arc::as_ptr(text),
            )
        };
        if !same_bytes {
            if digest != persistent::sha256(text.as_bytes()) {
                return None;
            }
            let mut files = self.files.lock().unwrap();
            if let Some(saved) = files.large_core.get_mut(&key)
                && Arc::ptr_eq(&saved.core, &core)
            {
                saved.bytes = Arc::downgrade(text);
            }
        }
        trace::lookup(Artifact::Declarations, telemetry::DiskLookup::Hit, None);
        Self::note_large_core_hit();
        Some(core)
    }

    pub(super) fn load_cached_core(
        &self,
        path: &Path,
        key: &Path,
        observed: Option<(FileObservation, u64)>,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Option<PreparedDeclarations>> {
        check_optional_cancelled(cancelled)?;
        let (mut ticket, core, spellings, generation) = {
            let mut files = self.files.lock().unwrap();
            let generation = files.generation;
            let Some(entry) = files.large_core.get(key) else {
                return Ok(None);
            };
            (
                entry.ticket.clone(),
                entry.core.clone(),
                entry.spellings.clone(),
                generation,
            )
        };
        let Some(revision) = ticket.persistent_revision else {
            return Ok(None);
        };
        let source = persistent::SourceProbe::open(path, key).ok();
        let stable_observation = observed
            .filter(|(_, observed_generation)| *observed_generation == generation)
            .is_none_or(|(observed, _)| observed == ticket.observation);
        let verified = stable_observation
            && source.as_ref().is_some_and(|source| {
                ticket.matches_handle(source)
                    && matches!(
                        source.verify(revision, false),
                        Ok(persistent::Verification::StrongHit | persistent::Verification::WeakHit)
                    )
            });
        check_optional_cancelled(cancelled)?;
        if !verified {
            self.invalidate_key_if(key, true, Removal::Validation, |files| {
                files.path_is_current(key, generation)
                    && files
                        .large_core
                        .peek(key)
                        .is_some_and(|entry| Arc::ptr_eq(&entry.core, &core))
            });
            return Ok(None);
        }
        let mut files = self.files.lock().unwrap();
        if !files.path_is_current(key, generation) {
            return Ok(None);
        }
        let generation = files.generation;
        let Some(entry) = files
            .large_core
            .get_mut(key)
            .filter(|entry| Arc::ptr_eq(&entry.core, &core))
        else {
            return Ok(None);
        };
        ticket.generation = generation;
        entry.ticket.generation = generation;
        drop(files);
        trace::lookup(Artifact::Declarations, telemetry::DiskLookup::Hit, None);
        Self::note_large_core_hit();
        let mut prepared = PreparedDeclarations::from_core(path, core, ticket);
        prepared.persistent_spellings = spellings;
        Ok(Some(prepared))
    }

    fn note_large_core_hit() {
        if let Some(summary) = telemetry::cache_summary() {
            summary.large_core_hit();
        }
    }

    fn remember_large_core(
        &self,
        path: &Path,
        ticket: &FileReadTicket,
        text: Option<&Arc<String>>,
        core: &Arc<SharedDeclarations>,
        spellings: Option<&Arc<super::implementation::interface_probe::InterfaceSpellings>>,
        trace: Option<FlightTrace>,
    ) {
        if let Some(entry) = self.prepare_large_core(path, ticket, text, core, spellings, trace) {
            let retired = self
                .files
                .lock()
                .unwrap()
                .publish_large_core(entry, text.is_none());
            retired.report(CacheKind::LargeDeclarations);
        }
    }

    fn prepare_large_core(
        &self,
        path: &Path,
        ticket: &FileReadTicket,
        text: Option<&Arc<String>>,
        core: &Arc<SharedDeclarations>,
        spellings: Option<&Arc<super::implementation::interface_probe::InterfaceSpellings>>,
        trace: Option<FlightTrace>,
    ) -> Option<DiskDeclaration> {
        let source_len = text.map_or_else(
            || usize::try_from(ticket.observation.stamp.revision_parts().1).unwrap_or(usize::MAX),
            |text| text.capacity(),
        );
        if source_len.saturating_add(core.cache_weight()) <= DECLARATION_ITEM_BYTES
            || ticket.key != path_key(path)
            || !self.ticket_path_is_current(ticket)
        {
            return None;
        }
        let mut ticket = ticket.clone();
        let path_key = ticket.key.clone();
        let source = if ticket.persistent_revision.is_none() {
            let source = persistent::SourceProbe::open(path, &path_key).ok();
            ticket.persistent_revision = source.as_ref().zip(text).and_then(|(file, text)| {
                ticket
                    .matches_handle(file)
                    .then(|| file.verify_bytes(text.as_bytes()).ok().flatten())
                    .flatten()
            });
            source
        } else {
            None
        };
        let key = ticket.declaration_key()?;
        ticket.captured = false;
        let entry = DiskDeclaration {
            key,
            ticket,
            core: core.clone(),
            bytes: text.map_or_else(Weak::new, Arc::downgrade),
            spellings: spellings.cloned(),
        };
        let weight = entry.weight();
        if weight > LARGE_CORE_ITEM_BYTES {
            #[cfg(test)]
            {
                let mut checks = self.checks.lock().unwrap();
                let rejected = checks
                    .large_core_rejections
                    .entry(entry.ticket.key.clone())
                    .or_default();
                rejected.0 += 1;
                rejected.1 = weight;
            }
            Self::report_large_core_rejection(path, core, weight, trace);
            return None;
        }
        drop(source);
        Some(entry)
    }

    #[cfg(test)]
    pub(super) fn cached_core_weight(&self, path: &Path) -> Option<usize> {
        Some(
            self.files
                .lock()
                .unwrap()
                .large_core
                .peek(&path_key(path))?
                .weight(),
        )
    }

    pub(super) fn load(
        &self,
        parser: &mut Parser,
        path: &Path,
        cancelled: Option<&AtomicBool>,
        probe: Option<&NavigationProbe>,
    ) -> Result<PreparedReferenceSource> {
        self.load_prefetched(parser, path, None, cancelled, probe)
    }

    pub(super) fn load_prefetched(
        &self,
        parser: &mut Parser,
        path: &Path,
        prefetched: Option<NavigationText>,
        cancelled: Option<&AtomicBool>,
        probe: Option<&NavigationProbe>,
    ) -> Result<PreparedReferenceSource> {
        self.load_observed(path, prefetched, cancelled, probe, |text| {
            self.parse_snapshot_with(parser, path, text, cancelled, probe)
        })
        .map(|(source, text, generation)| {
            self.remember_package_names(&path_key(path), &text, generation);
            source
        })
    }

    pub(super) fn load_declarations(
        &self,
        parser: &mut Parser,
        path: &Path,
        prefetched: Option<NavigationText>,
        cancelled: Option<&AtomicBool>,
        probe: Option<&NavigationProbe>,
    ) -> Result<PreparedDeclarations> {
        if prefetched.is_none()
            && let Some(prepared) = self.load_cached_core(path, &path_key(path), None, cancelled)?
        {
            record(probe, |counts| counts.declaration_hits += 1);
            return Ok(prepared);
        }
        if prefetched
            .as_ref()
            .and_then(|text| text.read_ticket.as_ref())
            .is_some_and(FileReadTicket::is_captured)
        {
            return self.declarations_snapshot(parser, path, prefetched.unwrap(), cancelled, probe);
        }
        let probe_cold = self.stub_active()
            && prefetched.is_none()
            && self
                .files
                .lock()
                .unwrap()
                .cached
                .peek(&path_key(path))
                .is_none();
        if probe_cold && let Some(source) = self.load_file_stub(path, probe)? {
            return Ok(source);
        }
        let (source, text, generation) =
            self.load_observed(path, prefetched, cancelled, probe, |text| {
                self.declarations_snapshot(parser, path, text, cancelled, probe)
            })?;
        self.remember_package_names(&path_key(path), &text, generation);
        self.enqueue_file_stub(&source);
        Ok(source)
    }

    fn load_observed<T>(
        &self,
        path: &Path,
        prefetched: Option<NavigationText>,
        cancelled: Option<&AtomicBool>,
        probe: Option<&NavigationProbe>,
        mut project: impl FnMut(NavigationText) -> Result<T>,
    ) -> Result<(T, Arc<TextRevision>, u64)> {
        let key = path_key(path);
        let mut prefetched = prefetched.and_then(|text| {
            let ticket = text.read_ticket.as_ref()?;
            let observation = ticket.observation;
            let fingerprint = ticket.fingerprint;
            let generation = ticket.generation;
            if ticket.key != key || !self.current(path, &key, observation, &text.text, generation) {
                return None;
            }
            record(probe, |counts| counts.text_hits += 1);
            Some((
                Arc::new(TextRevision {
                    observation,
                    proof: ticket.persistent_revision,
                    text,
                    fingerprint,
                    scanned: false,
                }),
                generation,
            ))
        });
        for _ in 0..OBSERVATION_RETRIES {
            let (text, generation) = if let Some(prefetched) = prefetched.take() {
                prefetched
            } else {
                let (text, generation, _) =
                    self.read_revision(path, &key, cancelled, probe, TextAdmission::Interactive)?;
                (text, generation)
            };
            let product = project(text.navigation_text(&key, generation))?;
            check_cancelled(cancelled.unwrap_or(&SHARED_LOAD))?;
            if self.current(path, &key, text.observation, &text.text.text, generation) {
                return Ok((product, text, generation));
            }
        }
        Err(changed_source(path))
    }

    pub(super) fn validates_read(&self, path: &Path, text: &NavigationText) -> bool {
        text.read_ticket
            .as_ref()
            .is_some_and(|ticket| self.validates_ticket(path, ticket, Some(&text.text)))
    }

    pub(super) fn ticket_path_is_current(&self, ticket: &FileReadTicket) -> bool {
        self.path_is_current_since(&ticket.key, ticket.generation)
    }

    pub(super) fn path_is_current_since(&self, key: &Path, generation: u64) -> bool {
        self.generation() == generation
            || self.files.lock().unwrap().path_is_current(key, generation)
    }

    pub(super) fn completion_read_is_current(
        &self,
        path: &Path,
        expected: FileObservation,
        ticket: Option<&FileReadTicket>,
    ) -> bool {
        #[cfg(windows)]
        if let Some((ticket, revision)) =
            ticket.and_then(|ticket| Some((ticket, ticket.persistent_revision?)))
        {
            // A path observation on Windows cannot detect a rewrite that
            // restores the modification time. Use the source proof when the
            // declaration read already supplied one.
            return persistent::SourceProbe::open(path, &ticket.key).is_ok_and(|source| {
                ticket.matches_handle(&source)
                    && matches!(
                        source.verify(revision, false),
                        Ok(persistent::Verification::StrongHit | persistent::Verification::WeakHit)
                    )
            }) && self.ticket_path_is_current(ticket);
        }
        FileObservation::read(path).ok() == Some(expected)
            && ticket.is_none_or(|ticket| self.ticket_path_is_current(ticket))
    }

    pub(super) fn validates_ticket(
        &self,
        path: &Path,
        ticket: &FileReadTicket,
        text: Option<&Arc<String>>,
    ) -> bool {
        ticket.key == path_key(path)
            && self.current_observation(
                path,
                &ticket.key,
                ticket.observation,
                text,
                ticket.generation,
            )
    }

    fn remember_package_names(&self, key: &Path, text: &TextRevision, generation: u64) {
        let content = ContentKey::disk(text.fingerprint, text.text.text.clone());
        let weak_text = {
            let parsed = self.parsed.lock().unwrap();
            let Some(retained) = parsed.declarations.retained_key(&content) else {
                return;
            };
            Arc::downgrade(retained.disk_text())
        };
        let weight = key
            .as_os_str()
            .len()
            .saturating_add(size_of::<PackageNames>());
        let retired = {
            let mut files = self.files.lock().unwrap();
            let current = files.generation == generation
                || files.cached.peek(key).is_some_and(|current| {
                    current.observation == text.observation
                        && Arc::ptr_eq(&current.text.text, &text.text.text)
                });
            if !current
                || files.package_names.get(key).is_some_and(|saved| {
                    saved.observation == text.observation
                        && saved.fingerprint == text.fingerprint
                        && Weak::ptr_eq(&saved.text, &weak_text)
                })
            {
                return;
            }
            files.package_names.insert(
                key.to_owned(),
                PackageNames {
                    observation: text.observation,
                    fingerprint: text.fingerprint,
                    text: weak_text,
                },
                weight,
            )
        };
        retired.report(CacheKind::PackageNames);
    }

    pub(super) fn reference_identifiers(
        &self,
        text: &NavigationText,
        cancelled: &AtomicBool,
        admission: TextAdmission,
    ) -> Result<Arc<ReferenceIdentifiers>> {
        check_cancelled(cancelled)?;
        let proven = ProjectionContentKey::verified(text);
        let has_proof = proven.is_some();
        let key = proven.unwrap_or_else(|| ProjectionContentKey::Exact(ContentKey::new(text)));
        let lookup = |cache: &mut Lru<_, _>| match admission {
            TextAdmission::Scan => cache.peek(&key).cloned(),
            TextAdmission::Interactive => cache.get(&key).cloned(),
        };
        if let Some(identifiers) = lookup(&mut self.reference_identifiers.lock().unwrap()) {
            return Ok(identifiers);
        }
        let identifiers = Arc::new(ReferenceIdentifiers::scan(&text.text, cancelled)?);
        if matches!(admission, TextAdmission::Scan) && !has_proof {
            return Ok(identifiers);
        }
        let weight = identifiers.weight().saturating_add(key.source_weight());
        let retired = {
            let mut cached = self.reference_identifiers.lock().unwrap();
            if let Some(existing) = lookup(&mut cached) {
                return Ok(existing);
            }
            cached.insert(key, Arc::clone(&identifiers), weight)
        };
        retired.report(CacheKind::ReferenceIdentifiers);
        Ok(identifiers)
    }

    pub(super) fn cached_reference_identifiers(
        &self,
        text: &NavigationText,
    ) -> Option<Arc<ReferenceIdentifiers>> {
        text.read_ticket.as_ref()?;
        let key = ProjectionContentKey::verified(text)
            .unwrap_or_else(|| ProjectionContentKey::Exact(ContentKey::new(text)));
        self.reference_identifiers
            .lock()
            .unwrap()
            .get(&key)
            .cloned()
    }

    /// Parses the bytes a caller already captured for its own query.
    /// They can populate the content cache without updating the path cache.
    pub(super) fn parse_snapshot(
        &self,
        parser: &mut Parser,
        path: &Path,
        text: NavigationText,
        probe: Option<&NavigationProbe>,
    ) -> Result<PreparedReferenceSource> {
        record(probe, |counts| counts.text_hits += 1);
        self.parse_snapshot_with(parser, path, text, None, probe)
    }

    fn read_revision(
        &self,
        path: &Path,
        key: &Path,
        cancelled: Option<&AtomicBool>,
        probe: Option<&NavigationProbe>,
        admission: TextAdmission,
    ) -> Result<(Arc<TextRevision>, u64, bool)> {
        for _ in 0..OBSERVATION_RETRIES {
            check_cancelled(cancelled.unwrap_or(&SHARED_LOAD))?;
            let started = telemetry::now();
            let observed = FileObservation::read(path);
            let metadata_ms = started.map(telemetry::elapsed);
            let observation = observed
                .map_err(|error| {
                    if error.kind() == io::ErrorKind::NotFound {
                        self.invalidate_key(key, true, Removal::Missing);
                    }
                    error
                })
                .with_context(|| format!("reading {}", path.display()))?;
            if let Some(product) = self.read_observation(
                path,
                key,
                observation,
                cancelled,
                probe,
                metadata_ms,
                true,
                admission,
            )? {
                return Ok(product);
            }
        }
        Err(changed_source(path))
    }

    fn read_observation(
        &self,
        path: &Path,
        key: &Path,
        observation: FileObservation,
        cancelled: Option<&AtomicBool>,
        probe: Option<&NavigationProbe>,
        metadata_ms: Option<f64>,
        validate_after_wait: bool,
        admission: TextAdmission,
    ) -> Result<Option<(Arc<TextRevision>, u64, bool)>> {
        loop {
            check_cancelled(cancelled.unwrap_or(&SHARED_LOAD))?;
            let mut slot = None;
            let (request, generation, on_demand) = {
                let mut files = self.files.lock().unwrap();
                let generation = files.generation;
                let mut on_demand = false;
                let cached = match admission {
                    TextAdmission::Interactive => files.cached.get(key),
                    TextAdmission::Scan => files.cached.peek(key),
                };
                let request = if let Some(text) =
                    cached.filter(|text| text.observation == observation)
                {
                    SourceRequest::Cached(Some(text.clone()))
                } else {
                    match files.loading.get(key) {
                        Some(load)
                            if load
                                .observation
                                .is_none_or(|current| current == observation) =>
                        {
                            SourceRequest::Join(load.flight.clone())
                        }
                        _ if let Err(pending) = self.reserve_for(cancelled, &mut slot) => {
                            SourceRequest::Busy(pending)
                        }
                        _ => {
                            on_demand = telemetry::enabled() && files.stubs.has_ready(key);
                            SourceRequest::Produce(self.register_read(&mut files, key, observation))
                        }
                    }
                };
                (request, generation, on_demand)
            };
            request.trace(Artifact::Text);
            let (flight, producer) = match request {
                SourceRequest::Produce(flight) => (flight, true),
                SourceRequest::Join(flight) => (flight, false),
                SourceRequest::Busy(pending) => {
                    pending.wait_for_slot(cancelled)?;
                    continue;
                }
                SourceRequest::Cached(text) => {
                    record(probe, |counts| counts.text_hits += 1);
                    return Ok(text.map(|text| (text, generation, false)));
                }
            };
            let _read = producer.then(|| sample(probe, |counts| &mut counts.read));
            if producer {
                record(probe, |counts| {
                    counts.text_misses += 1;
                    counts.disk_reads += 1;
                });
                self.start_read(
                    path,
                    key,
                    observation,
                    &flight,
                    slot,
                    metadata_ms,
                    on_demand,
                    admission,
                )?;
            } else {
                record(probe, |counts| counts.text_hits += 1);
                #[cfg(test)]
                self.test_event(key, CacheEvent::WaitRead);
            }
            diagnostic_cold_read(key);
            let Some(text) = flight
                .wait(cancelled)?
                .filter(|text| text.observation == observation)
            else {
                return Ok(None);
            };
            if admission == TextAdmission::Interactive && text.scanned {
                if !self.promote_scanned_text(path, key, &text, generation)? {
                    return Ok(None);
                }
            } else if validate_after_wait
                && !self.current(path, key, text.observation, &text.text.text, generation)
            {
                return Ok(None);
            }
            return Ok(Some((text, generation, producer)));
        }
    }

    fn register_read(
        &self,
        files: &mut Files,
        key: &Path,
        observation: FileObservation,
    ) -> Arc<ReadFlight> {
        let flight = Arc::new(Flight::traced(&self.wake.0, Artifact::Text, key));
        files.loading.insert(
            key.to_owned(),
            FileLoad {
                observation: Some(observation),
                flight: flight.clone(),
                declarations: None,
            },
        );
        flight
    }

    fn reserve_for(
        &self,
        cancelled: Option<&AtomicBool>,
        slot: &mut Option<LoadSlot>,
    ) -> Result<(), SharedLoadPending> {
        if cancelled.is_some() {
            // Admit before publishing the flight. A cancelled waiter waiting
            // for capacity cannot strand or abort a shared producer.
            *slot = Some(self.queue_wake.try_reserve()?);
        }
        Ok(())
    }

    fn start_read(
        &self,
        path: &Path,
        key: &Path,
        observation: FileObservation,
        flight: &Arc<ReadFlight>,
        slot: Option<LoadSlot>,
        metadata_ms: Option<f64>,
        on_demand: bool,
        admission: TextAdmission,
    ) -> Result<()> {
        let abort = self.abort_read(key, flight);
        let cache = self.clone();
        let path = path.to_owned();
        let key = key.to_owned();
        let flight = flight.clone();
        let trace = flight.trace;
        let job = move || {
            let mut abort = abort;
            if let Some((trace, metadata_ms)) = trace.zip(metadata_ms) {
                trace.phase(FlightPhase::Metadata, metadata_ms, None);
            }
            let result =
                cache.read_observed_text(&path, &key, observation, trace, on_demand, admission);
            cache.publish_read(&key, &flight, result, admission);
            #[cfg(test)]
            cache.test_event(&key, CacheEvent::ReadPublished);
            abort.0.take();
        };
        if let Some(slot) = slot {
            slot.submit_traced(trace, Box::new(move |_| job()))
        } else {
            job();
            Ok(())
        }
    }

    fn abort_read(
        &self,
        key: &Path,
        flight: &Arc<ReadFlight>,
    ) -> AbortOnDrop<impl FnOnce() + use<>> {
        AbortOnDrop(Some({
            let files = self.files.clone();
            let key = key.to_owned();
            let flight = flight.clone();
            move || {
                let mut files = files
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if files
                    .loading
                    .get(&key)
                    .is_some_and(|load| Arc::ptr_eq(&load.flight, &flight))
                {
                    files.loading.remove(&key);
                }
                flight.finish(Err(anyhow::anyhow!("shared Go source read aborted")));
            }
        }))
    }

    fn read_observed_text(
        &self,
        path: &Path,
        key: &Path,
        observation: FileObservation,
        trace: Option<FlightTrace>,
        on_demand: bool,
        admission: TextAdmission,
    ) -> Result<Option<Arc<TextRevision>>> {
        #[cfg(test)]
        self.test_event(key, CacheEvent::Read);
        self.note_source_read(key, on_demand);
        let scanned = admission == TextAdmission::Scan;
        let result = trace::measure(trace, FlightPhase::Read, None, || {
            if scanned && let Ok(source) = persistent::SourceProbe::open(path, key) {
                return NavigationText::read_open_file(
                    source.loaded_file(),
                    observation,
                    &SHARED_LOAD,
                )
                .and_then(|text| {
                    text.map(|text| {
                        let proof = source.loaded_revision(text.text.as_bytes())?;
                        Ok((text, Some(proof)))
                    })
                    .transpose()
                })
                .with_context(|| format!("reading {}", path.display()));
            }
            NavigationText::read_observation(path, observation, &SHARED_LOAD)
                .map(|text| text.map(|text| (text, None)))
        });
        #[cfg(test)]
        self.test_event(key, CacheEvent::ReadFinished);
        if let Ok(Some((text, _))) = &result
            && !self.matches_stub_text(key, &text.text)
        {
            return Ok(None);
        }
        result.map(|text| {
            text.filter(|_| {
                trace::measure(trace, FlightPhase::Metadata, None, || {
                    FileObservation::read(path)
                })
                .ok()
                    == Some(observation)
            })
            .map(|(text, proof)| {
                Arc::new(TextRevision {
                    observation,
                    fingerprint: text_fingerprint(&text.text),
                    text,
                    scanned,
                    proof,
                })
            })
        })
    }

    pub(super) fn validates_scan_ticket(&self, path: &Path, ticket: &FileReadTicket) -> bool {
        if ticket.key != path_key(path) || !ticket.matches_disk(path) {
            return false;
        }
        let Some(proof) = ticket.persistent_revision else {
            return false;
        };
        let generation = self.generation();
        let Ok(source) = persistent::SourceProbe::open(path, &ticket.key) else {
            return false;
        };
        let valid = source.verify(proof, false).is_ok_and(|verified| {
            matches!(
                verified,
                persistent::Verification::StrongHit | persistent::Verification::WeakHit
            )
        });
        let files = self.files.lock().unwrap();
        valid
            && files.path_is_current(&ticket.key, ticket.generation)
            && files.path_is_current(&ticket.key, generation)
    }

    pub(super) fn validates_completion_scan(
        &self,
        path: &Path,
        key: &Path,
        ticket: &FileReadTicket,
        validation: &mut ScanValidation,
    ) -> bool {
        if ticket.key != key {
            return false;
        }
        #[cfg(windows)]
        if let Some(proof) = ticket.persistent_revision
            && validation.confirms(path, key, proof, &self.completion_scan_directories)
        {
            return self.generation() == ticket.generation
                || self
                    .files
                    .lock()
                    .unwrap()
                    .path_is_current(key, ticket.generation);
        }
        #[cfg(not(windows))]
        let _ = validation;
        self.validates_scan_ticket(path, ticket)
    }

    pub(super) fn finish_completion_scan(
        &self,
        scan: &mut ScanValidation,
        cancel: Option<&CancelToken>,
    ) -> Result<bool> {
        let cancelled = cancel.map(CancelToken::flag);
        if !scan.finish_export_files(cancelled)? {
            return Ok(false);
        }
        #[cfg(windows)]
        if !scan.finish(&self.completion_scan_directories, &self.queue_wake, cancel)? {
            return Ok(false);
        }
        scan.finish_export_epochs(self, cancelled)
    }

    pub(super) fn promote_scan_read(&self, path: &Path, text: &NavigationText) -> Result<()> {
        let Some(ticket) = text.read_ticket.as_ref() else {
            return Ok(());
        };
        if ticket.key != path_key(path) {
            return Err(changed_source(path));
        }
        let revision = Arc::new(TextRevision {
            observation: ticket.observation,
            fingerprint: ticket.fingerprint,
            scanned: true,
            proof: ticket.persistent_revision,
            text: NavigationText {
                text: text.text.clone(),
                stamp: text.stamp,
                read_ticket: None,
            },
        });
        if !self.promote_scanned_text(path, &ticket.key, &revision, ticket.generation)? {
            return Err(changed_source(path));
        }
        Ok(())
    }

    fn promote_scanned_text(
        &self,
        path: &Path,
        key: &Path,
        text: &Arc<TextRevision>,
        generation: u64,
    ) -> Result<bool> {
        // A current hot hit already satisfied admission, for example when two
        // subscribers to the same cold flight complete close together.
        let hot = {
            let mut files = self.files.lock().unwrap();
            if !files.path_is_current(key, generation) {
                return Ok(false);
            }
            files.cached.get(key).is_some_and(|current| {
                current.observation == text.observation
                    && Arc::ptr_eq(&text.text.text, &current.text.text)
            })
        };
        if hot {
            return Ok(self.current(path, key, text.observation, &text.text.text, generation));
        }

        // Keep the guarded source handle alive through publication on Windows.
        // Unsupported or weak observations fall back to content verification.
        let source = persistent::SourceProbe::open(path, key).ok();
        let started = trace::verbose_now();
        let matches = if let Some(source) = &source {
            if let Some(proof) = text.proof {
                source.verify(proof, false).is_ok_and(|verified| {
                    matches!(
                        verified,
                        persistent::Verification::StrongHit | persistent::Verification::WeakHit
                    )
                })
            } else {
                source
                    .verify_bytes(text.text.text.as_bytes())
                    .is_ok_and(|proof| proof.is_some())
            }
        } else {
            NavigationText::read_observation(path, text.observation, &SHARED_LOAD)?
                .is_some_and(|actual| actual.text == text.text.text)
        };
        if let Some(started) = started {
            telemetry::event!("scan_text_handoff", {
                "path": key, "validated": matches, "duration_ms": telemetry::elapsed(started),
            });
        }
        if !matches || FileObservation::read(path).ok() != Some(text.observation) {
            return Ok(false);
        }
        let retired = {
            let mut files = self.files.lock().unwrap();
            if !files.path_is_current(key, generation)
                || files.loading.get(key).is_some_and(|active| {
                    active
                        .observation
                        .is_none_or(|observed| observed != text.observation)
                })
            {
                return Ok(false);
            }
            if let Some(current) = files.cached.get(key) {
                return Ok(
                    current.observation == text.observation && current.text.text == text.text.text
                );
            }
            files
                .cached
                .insert(key.to_owned(), text.clone(), text.text.text.len())
        };
        drop(source);
        retired.report(CacheKind::Text);
        Ok(true)
    }

    fn publish_read(
        &self,
        key: &Path,
        flight: &Arc<ReadFlight>,
        result: Result<Option<Arc<TextRevision>>>,
        admission: TextAdmission,
    ) {
        let (retired, names_removed, text_removed, _loading, _packages) = {
            let mut files = self.files.lock().unwrap();
            if files
                .loading
                .get(key)
                .is_some_and(|load| Arc::ptr_eq(&load.flight, flight))
            {
                let revision = match &result {
                    Ok(Some(text)) => Some((text.observation, text.fingerprint)),
                    _ => None,
                };
                let known_change = files.cached.peek(key).is_some_and(|previous| {
                    revision != Some((previous.observation, previous.fingerprint))
                });
                let packages = self.observe_package_revision(key, revision, known_change);
                let (retired, names_removed, text_removed) = match &result {
                    Ok(Some(text)) => {
                        let names_changed = files.package_names.peek(key).is_some_and(|cached| {
                            cached.observation != text.observation
                                || cached.fingerprint != text.fingerprint
                        });
                        (
                            (admission == TextAdmission::Interactive).then(|| {
                                files.cached.insert(
                                    key.to_owned(),
                                    text.clone(),
                                    text.text.text.len(),
                                )
                            }),
                            names_changed
                                .then(|| files.package_names.remove_entry(key))
                                .flatten(),
                            (admission == TextAdmission::Scan && known_change)
                                .then(|| files.cached.remove_entry(key))
                                .flatten(),
                        )
                    }
                    _ => (
                        None,
                        files.package_names.remove_entry(key),
                        files.cached.remove_entry(key),
                    ),
                };
                flight.finish(result);
                (
                    retired,
                    names_removed,
                    text_removed,
                    files.loading.remove(key),
                    Some(packages),
                )
            } else {
                // An invalidation or a newer observation replaced this flight.
                flight.finish(Ok(None));
                (None, None, None, None, None)
            }
        };
        if let Some(retired) = retired {
            retired.report(CacheKind::Text);
        }
        Removal::Validation.report(
            CacheKind::PackageNames,
            usize::from(names_removed.is_some()),
        );
        Removal::Validation.report(CacheKind::Text, usize::from(text_removed.is_some()));
    }

    fn current(
        &self,
        path: &Path,
        key: &Path,
        observation: FileObservation,
        text: &Arc<String>,
        generation: u64,
    ) -> bool {
        self.current_observation(path, key, observation, Some(text), generation)
    }

    fn current_observation(
        &self,
        path: &Path,
        key: &Path,
        observation: FileObservation,
        text: Option<&Arc<String>>,
        generation: u64,
    ) -> bool {
        if FileObservation::read(path).ok() != Some(observation) {
            return false;
        }
        if self.generation() == generation {
            return true;
        }
        text.is_some_and(|text| {
            self.files
                .lock()
                .unwrap()
                .holds_text(key, observation, text)
        })
    }
}

struct AbortOnDrop<F: FnOnce()>(Option<F>);

impl<F: FnOnce()> Drop for AbortOnDrop<F> {
    fn drop(&mut self) {
        if let Some(abort) = self.0.take() {
            abort();
        }
    }
}

fn changed_source(path: &Path) -> anyhow::Error {
    io::Error::new(
        io::ErrorKind::Interrupted,
        format!("{} changed while reading Go source", path.display()),
    )
    .into()
}

type FlightResult<T> = std::result::Result<T, Arc<anyhow::Error>>;

#[derive(Clone, Debug)]
pub(crate) struct SharedLoadPending(PendingLoad);

#[derive(Clone, Debug)]
enum PendingLoad {
    Flight(Arc<AtomicBool>),
    Epoch(Arc<AtomicU64>, u64),
    Batch(u64, Arc<[SharedLoadPending]>),
    Unsubmitted,
}

impl SharedLoadPending {
    pub(crate) fn new(finished: Arc<AtomicBool>) -> Self {
        Self(PendingLoad::Flight(finished))
    }

    fn epoch(epoch: Arc<AtomicU64>, observed: u64) -> Self {
        Self(PendingLoad::Epoch(epoch, observed))
    }

    pub(crate) fn batch_id(&self) -> Option<u64> {
        match self.0 {
            PendingLoad::Batch(id, _) => Some(id),
            _ => None,
        }
    }

    pub(crate) fn ready(&self) -> bool {
        match &self.0 {
            PendingLoad::Flight(finished) => finished.load(Ordering::Acquire),
            PendingLoad::Epoch(epoch, observed) => epoch.load(Ordering::Acquire) != *observed,
            PendingLoad::Batch(_, dependencies) => dependencies.iter().any(Self::ready),
            PendingLoad::Unsubmitted => true,
        }
    }

    fn wait_for_slot(self, cancelled: Option<&AtomicBool>) -> Result<()> {
        let Some(cancelled) = cancelled else {
            return Err(self.into());
        };
        while !self.ready() {
            check_cancelled(cancelled)?;
            thread::sleep(CANCELLATION_INTERVAL);
        }
        Ok(())
    }
}

impl std::fmt::Display for SharedLoadPending {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Go source is loading in the background")
    }
}

impl std::error::Error for SharedLoadPending {}

struct Flight<T> {
    result: OnceLock<FlightResult<T>>,
    gate: Mutex<()>,
    ready: Condvar,
    finished: Arc<AtomicBool>,
    wake: Option<Sender<()>>,
    trace: Option<FlightTrace>,
}

impl<T> Flight<T> {
    fn new(wake: Option<Sender<()>>) -> Self {
        Self::with_trace(wake, None)
    }

    fn traced(wake: &Sender<()>, artifact: Artifact, path: &Path) -> Self {
        Self::with_trace(
            Some(wake.clone()),
            FlightTrace::new(artifact, Operation::Source, path),
        )
    }

    fn validation(wake: &Sender<()>, artifact: Artifact, path: &Path) -> Self {
        Self::with_trace(
            Some(wake.clone()),
            FlightTrace::new(artifact, Operation::Validation, path),
        )
    }

    fn with_trace(wake: Option<Sender<()>>, trace: Option<FlightTrace>) -> Self {
        Self {
            result: OnceLock::new(),
            gate: Mutex::new(()),
            ready: Condvar::new(),
            finished: Arc::default(),
            wake,
            trace,
        }
    }
}

impl<T: Clone> Flight<T> {
    fn completed(&self) -> Option<T> {
        self.result.get()?.as_ref().ok().cloned()
    }

    fn finish(&self, result: Result<T>) {
        let success = result.is_ok();
        let published = self
            .gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.result.set(result.map_err(Arc::new)).is_err() {
            return;
        }
        self.finished.store(true, Ordering::Release);
        drop(published);
        if let Some(wake) = &self.wake {
            let _ = wake.try_send(());
        }
        self.ready.notify_all();
        if success && let Some(trace) = self.trace {
            trace.completed();
        }
    }

    fn wait(&self, cancelled: Option<&AtomicBool>) -> Result<T> {
        let start = self.trace.map(|_| Instant::now());
        let result = self.wait_result(cancelled);
        if let Some(trace) = self.trace {
            let outcome = match &result {
                Ok(_) => WaitOutcome::Ready,
                Err(error) if error.is::<SharedLoadPending>() => WaitOutcome::Pending,
                Err(_) if cancelled.is_some_and(|flag| flag.load(Ordering::Relaxed)) => {
                    WaitOutcome::Cancelled
                }
                Err(_) => WaitOutcome::Failed,
            };
            trace.wait(start, outcome);
        }
        result
    }

    fn wait_result(&self, cancelled: Option<&AtomicBool>) -> Result<T> {
        let Some(cancelled) = cancelled else {
            return self.result.get().cloned().map_or_else(
                || Err(SharedLoadPending::new(self.finished.clone()).into()),
                Self::clone_result,
            );
        };
        let mut gate = self.gate.lock().unwrap();
        loop {
            check_cancelled(cancelled)?;
            if let Some(result) = self.result.get() {
                return Self::clone_result(result.clone());
            }
            gate = self
                .ready
                .wait_timeout(gate, CANCELLATION_INTERVAL)
                .unwrap()
                .0;
        }
    }

    fn clone_result(result: FlightResult<T>) -> Result<T> {
        result.map_err(clone_load_error)
    }
}

fn clone_load_error(error: Arc<anyhow::Error>) -> anyhow::Error {
    if let Some(limit) = error.downcast_ref::<QueryReadLimit>() {
        return (*limit).into();
    }
    match error.downcast_ref::<io::Error>() {
        Some(io) => io::Error::new(io.kind(), format!("{error:#}")).into(),
        None => anyhow::anyhow!("{error:#}"),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct LruSlot(NonZeroUsize);

impl LruSlot {
    fn new(index: usize) -> Self {
        Self(NonZeroUsize::new(index + 1).unwrap())
    }

    fn index(self) -> usize {
        self.0.get() - 1
    }
}

struct LruEntry<K, V> {
    key: K,
    value: V,
    bytes: usize,
    hash: u64,
    prev: Option<LruSlot>,
    next: Option<LruSlot>,
}

enum LruCell<K, V> {
    Occupied(LruEntry<K, V>),
    Vacant(Option<LruSlot>),
}

pub(super) struct Lru<K, V> {
    slots: Vec<LruCell<K, V>>,
    buckets: Vec<Option<LruSlot>>,
    hasher: RandomState,
    free: Option<LruSlot>,
    mru: Option<LruSlot>,
    lru: Option<LruSlot>,
    len: usize,
    bytes: usize,
    entry_limit: usize,
    byte_limit: usize,
}

impl<K: Eq + Hash, V> Lru<K, V> {
    pub(super) fn new(entry_limit: usize, byte_limit: usize) -> Self {
        Self {
            slots: Vec::new(),
            buckets: Vec::new(),
            hasher: RandomState::new(),
            free: None,
            mru: None,
            lru: None,
            len: 0,
            bytes: 0,
            entry_limit,
            byte_limit,
        }
    }

    pub(super) fn len(&self) -> usize {
        self.len
    }

    pub(super) fn bytes(&self) -> usize {
        self.bytes
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&K, usize, &V)> + Clone {
        self.slots.iter().filter_map(|slot| match slot {
            LruCell::Occupied(entry) => Some((&entry.key, entry.bytes, &entry.value)),
            LruCell::Vacant(_) => None,
        })
    }

    fn entry(&self, slot: LruSlot) -> &LruEntry<K, V> {
        match &self.slots[slot.index()] {
            LruCell::Occupied(entry) => entry,
            LruCell::Vacant(_) => unreachable!("cache index points to a vacant slot"),
        }
    }

    fn entry_mut(&mut self, slot: LruSlot) -> &mut LruEntry<K, V> {
        match &mut self.slots[slot.index()] {
            LruCell::Occupied(entry) => entry,
            LruCell::Vacant(_) => unreachable!("cache index points to a vacant slot"),
        }
    }

    fn find<Q: Eq + Hash + ?Sized>(&self, key: &Q) -> Option<(usize, LruSlot)>
    where
        K: std::borrow::Borrow<Q>,
    {
        if self.len == 0 {
            return None;
        }
        self.find_hashed(key, self.hasher.hash_one(key))
    }

    fn find_hashed<Q: Eq + Hash + ?Sized>(&self, key: &Q, hash: u64) -> Option<(usize, LruSlot)>
    where
        K: std::borrow::Borrow<Q>,
    {
        let mask = self.buckets.len() - 1;
        let mut bucket = hash as usize & mask;
        while let Some(slot) = self.buckets[bucket] {
            let entry = self.entry(slot);
            if entry.hash == hash && entry.key.borrow() == key {
                return Some((bucket, slot));
            }
            bucket = (bucket + 1) & mask;
        }
        None
    }

    pub(super) fn get_key_value<Q: Eq + Hash + ?Sized>(&self, key: &Q) -> Option<(&K, &V)>
    where
        K: std::borrow::Borrow<Q>,
    {
        let (_, slot) = self.find(key)?;
        let entry = self.entry(slot);
        Some((&entry.key, &entry.value))
    }

    #[cfg(test)]
    pub(super) fn weight<Q: Eq + Hash + ?Sized>(&self, key: &Q) -> Option<usize>
    where
        K: std::borrow::Borrow<Q>,
    {
        let (_, slot) = self.find(key)?;
        Some(self.entry(slot).bytes)
    }

    pub(super) fn peek<Q: Eq + Hash + ?Sized>(&self, key: &Q) -> Option<&V>
    where
        K: std::borrow::Borrow<Q>,
    {
        self.get_key_value(key).map(|(_, value)| value)
    }

    pub(super) fn get<Q: Eq + Hash + ?Sized>(&mut self, key: &Q) -> Option<&V>
    where
        K: std::borrow::Borrow<Q>,
    {
        self.get_mut(key).map(|value| &*value)
    }

    fn get_mut<Q: Eq + Hash + ?Sized>(&mut self, key: &Q) -> Option<&mut V>
    where
        K: std::borrow::Borrow<Q>,
    {
        let (_, slot) = self.find(key)?;
        if self.mru != Some(slot) {
            self.unlink(slot);
            self.link_as_mru(slot);
        }
        Some(&mut self.entry_mut(slot).value)
    }

    fn unlink(&mut self, slot: LruSlot) {
        let entry = self.entry(slot);
        let (prev, next) = (entry.prev, entry.next);
        if let Some(prev) = prev {
            self.entry_mut(prev).next = next;
        } else {
            self.mru = next;
        }
        if let Some(next) = next {
            self.entry_mut(next).prev = prev;
        } else {
            self.lru = prev;
        }
    }

    fn link_as_mru(&mut self, slot: LruSlot) {
        let mru = self.mru.replace(slot);
        let entry = self.entry_mut(slot);
        entry.prev = None;
        entry.next = mru;
        if let Some(mru) = mru {
            self.entry_mut(mru).prev = Some(slot);
        } else {
            self.lru = Some(slot);
        }
    }

    pub(super) fn remove<Q: Eq + Hash + ?Sized>(&mut self, key: &Q) -> Option<V>
    where
        K: std::borrow::Borrow<Q>,
    {
        self.remove_entry(key).map(|(_, value)| value)
    }

    pub(super) fn remove_entry<Q: Eq + Hash + ?Sized>(&mut self, key: &Q) -> Option<(K, V)>
    where
        K: std::borrow::Borrow<Q>,
    {
        let (bucket, slot) = self.find(key)?;
        Some(self.remove_at(bucket, slot))
    }

    pub(super) fn retain(&mut self, mut keep: impl FnMut(&K, &V) -> bool) -> Vec<(K, V)> {
        let mut removed = Vec::new();
        let mut current = self.lru;
        while let Some(slot) = current {
            let entry = self.entry(slot);
            current = entry.prev;
            if !keep(&entry.key, &entry.value) {
                let bucket = self.bucket_for_slot(slot, entry.hash);
                removed.push(self.remove_at(bucket, slot));
            }
        }
        removed
    }

    fn remove_at(&mut self, bucket: usize, slot: LruSlot) -> (K, V) {
        // Shift any entries whose probe sequence crossed the gap. With no
        // tombstones, misses and insertions stay cheap after many replacements.
        let mask = self.buckets.len() - 1;
        let mut gap = bucket;
        let mut probe = (gap + 1) & mask;
        while let Some(neighbor) = self.buckets[probe] {
            let home = self.entry(neighbor).hash as usize & mask;
            let gap_distance = gap.wrapping_sub(home) & mask;
            let probe_distance = probe.wrapping_sub(home) & mask;
            if gap_distance < probe_distance {
                self.buckets[gap] = Some(neighbor);
                gap = probe;
            }
            probe = (probe + 1) & mask;
        }
        self.buckets[gap] = None;

        self.unlink(slot);
        let LruCell::Occupied(entry) =
            std::mem::replace(&mut self.slots[slot.index()], LruCell::Vacant(self.free))
        else {
            unreachable!("cache index points to a vacant slot");
        };
        self.free = Some(slot);
        self.len -= 1;
        self.bytes -= entry.bytes;
        (entry.key, entry.value)
    }

    fn bucket_for_slot(&self, slot: LruSlot, hash: u64) -> usize {
        let mask = self.buckets.len() - 1;
        let mut bucket = hash as usize & mask;
        while self.buckets[bucket] != Some(slot) {
            debug_assert!(self.buckets[bucket].is_some());
            bucket = (bucket + 1) & mask;
        }
        bucket
    }

    fn remove_oldest(&mut self) -> (K, V) {
        let slot = self.lru.expect("cache is over capacity");
        self.remove_at(self.bucket_for_slot(slot, self.entry(slot).hash), slot)
    }

    fn insert_bucket(buckets: &mut [Option<LruSlot>], hash: u64, slot: LruSlot) {
        let mask = buckets.len() - 1;
        let mut bucket = hash as usize & mask;
        while buckets[bucket].is_some() {
            bucket = (bucket + 1) & mask;
        }
        buckets[bucket] = Some(slot);
    }

    fn grow_buckets(&mut self) {
        let mut buckets = vec![None; (self.buckets.len() * 2).max(4)];
        for slot in self.buckets.iter().flatten().copied() {
            Self::insert_bucket(&mut buckets, self.entry(slot).hash, slot);
        }
        self.buckets = buckets;
    }

    fn insert(&mut self, key: K, value: V, bytes: usize) -> Retired<K, V> {
        self.insert_with_counts(key, value, bytes, telemetry::enabled())
    }

    fn insert_shared_declarations(&mut self, key: K, value: V, bytes: usize) -> Retired<K, V> {
        let count = telemetry::enabled() || telemetry::completion_stats_active();
        let retired = self.insert_with_counts(key, value, bytes, count);
        telemetry::completion_shared_declarations(|stats| {
            stats.record_peak(self.len, self.bytes);
            retired.record_completion_cache_removals(stats);
        });
        retired
    }

    pub(super) fn insert_untracked(&mut self, key: K, value: V, bytes: usize) -> Retired<K, V> {
        self.insert_with_counts(key, value, bytes, false)
    }

    pub(super) fn insert_with_counts(
        &mut self,
        key: K,
        value: V,
        bytes: usize,
        count: bool,
    ) -> Retired<K, V> {
        let mut retired = Retired::empty();
        let hash = self.hasher.hash_one(&key);
        if self.len != 0
            && let Some((bucket, slot)) = self.find_hashed(&key, hash)
        {
            retired.entries.push(self.remove_at(bucket, slot));
            if count {
                retired.record(Removal::Replacement, 1);
            }
        }
        if self.entry_limit == 0 || bytes > self.byte_limit {
            retired.entries.push((key, value));
            if count {
                let reason = if bytes > self.byte_limit {
                    Removal::OversizedReject
                } else {
                    Removal::Entries
                };
                retired.record(reason, 1);
            }
            return retired;
        }
        while self.len() >= self.entry_limit || self.bytes > self.byte_limit - bytes {
            if count {
                let entries = self.len() >= self.entry_limit;
                let bytes = self.bytes > self.byte_limit - bytes;
                let reason = match (entries, bytes) {
                    (true, true) => Removal::Both,
                    (true, false) => Removal::Entries,
                    (false, _) => Removal::Bytes,
                };
                retired.record(reason, 1);
            }
            retired.entries.push(self.remove_oldest());
        }
        // Leave at least one empty bucket and grow above a 75% load factor.
        if self.len() >= self.buckets.len() - self.buckets.len() / 4 {
            self.grow_buckets();
        }
        let entry = LruCell::Occupied(LruEntry {
            key,
            value,
            bytes,
            hash,
            prev: None,
            next: None,
        });
        let slot = if let Some(slot) = self.free {
            let LruCell::Vacant(next) = std::mem::replace(&mut self.slots[slot.index()], entry)
            else {
                unreachable!("free cache slot is occupied");
            };
            self.free = next;
            slot
        } else {
            let slot = LruSlot::new(self.slots.len());
            self.slots.push(entry);
            slot
        };
        Self::insert_bucket(&mut self.buckets, hash, slot);
        self.link_as_mru(slot);
        self.len += 1;
        self.bytes += bytes;
        retired
    }
}

#[cfg(test)]
type TestHook = Arc<dyn Fn(&Path, CacheEvent) + Send + Sync>;

#[cfg(test)]
#[derive(Default)]
struct TestChecks {
    slice_exports: Option<bool>,
    locator_builds: HashMap<PathBuf, usize>,
    locator_imports: HashMap<PathBuf, usize>,
    locator_refs: HashMap<PathBuf, Weak<super::completion::exports::Locator>>,
    counts: HashMap<PathBuf, (usize, usize)>,
    projections: HashMap<PathBuf, (usize, usize)>,
    presentations: HashMap<PathBuf, usize>,
    doc_counts: HashMap<PathBuf, (usize, usize)>,
    large_core_rejections: HashMap<PathBuf, (usize, usize)>,
    hook: Option<TestHook>,
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CacheEvent {
    Read,
    ReadFinished,
    ReadPublished,
    WaitRead,
    Parse,
    WaitParse,
    Declarations,
    WaitDeclarations,
    DeclarationBuild,
    PresentationBuild,
    DocParse,
    DocBuild,
    LocatorQueued,
    LocatorBuild,
    LocatorJoin,
    PackageIndexCollected,
}

#[cfg(test)]
impl SharedDiskCache {
    pub(super) fn counts(&self, path: &Path) -> (usize, usize) {
        self.checks
            .lock()
            .unwrap()
            .counts
            .get(&path_key(path))
            .copied()
            .unwrap_or_default()
    }

    pub(super) fn projection_counts(&self, path: &Path) -> (usize, usize) {
        self.checks
            .lock()
            .unwrap()
            .projections
            .get(&path_key(path))
            .copied()
            .unwrap_or_default()
    }

    pub(super) fn presentation_builds(&self, path: &Path) -> usize {
        self.checks
            .lock()
            .unwrap()
            .presentations
            .get(&path_key(path))
            .copied()
            .unwrap_or_default()
    }

    pub(in crate::semantic) fn doc_counts(&self, path: &Path) -> (usize, usize) {
        self.checks
            .lock()
            .unwrap()
            .doc_counts
            .get(&path_key(path))
            .copied()
            .unwrap_or_default()
    }

    pub(super) fn large_core_rejections(&self, path: &Path) -> (usize, usize) {
        self.checks
            .lock()
            .unwrap()
            .large_core_rejections
            .get(&path_key(path))
            .copied()
            .unwrap_or_default()
    }

    pub(super) fn clear_full_cache(&self) {
        let retired = {
            let mut parsed = self.parsed.lock().unwrap();
            let empty = Lru::new(parsed.cached.entry_limit, parsed.cached.byte_limit);
            std::mem::replace(&mut parsed.cached, empty)
        };
        drop(retired);
    }

    pub(super) fn clear_declaration_cache(&self) {
        let retired = {
            let mut parsed = self.parsed.lock().unwrap();
            std::mem::take(&mut parsed.declarations)
        };
        let disk = {
            let mut files = self.files.lock().unwrap();
            std::mem::replace(
                &mut files.large_core,
                Lru::new(LARGE_DECLARATION_ENTRIES, LARGE_DECLARATION_BYTES),
            )
        };
        drop((retired, disk));
    }

    pub(super) fn set_hook(&self, hook: Option<TestHook>) {
        self.checks.lock().unwrap().hook = hook;
    }

    fn test_event(&self, key: &Path, event: CacheEvent) {
        let hook = {
            let mut checks = self.checks.lock().unwrap();
            if matches!(
                event,
                CacheEvent::Read | CacheEvent::Parse | CacheEvent::Declarations
            ) {
                let counts = checks.counts.entry(key.to_owned()).or_default();
                if event == CacheEvent::Read {
                    counts.0 += 1;
                } else {
                    counts.1 += 1;
                }
            }
            if matches!(event, CacheEvent::Parse | CacheEvent::DeclarationBuild) {
                let counts = checks.projections.entry(key.to_owned()).or_default();
                if event == CacheEvent::Parse {
                    counts.0 += 1;
                } else {
                    counts.1 += 1;
                }
            }
            if event == CacheEvent::PresentationBuild {
                *checks.presentations.entry(key.to_owned()).or_default() += 1;
            }
            if matches!(event, CacheEvent::DocParse | CacheEvent::DocBuild) {
                let counts = checks.doc_counts.entry(key.to_owned()).or_default();
                counts.0 += usize::from(event == CacheEvent::DocParse);
                counts.1 += usize::from(event == CacheEvent::DocBuild);
            }
            checks.hook.clone()
        };
        if let Some(hook) = hook {
            hook(key, event);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestProject;
    use std::process::Command;
    use std::sync::Barrier;
    use std::sync::atomic::Ordering::Relaxed;
    use std::thread;

    pub(super) fn parser() -> Parser {
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_go::LANGUAGE.into())
            .unwrap();
        parser
    }

    #[test]
    fn detached_large_declaration_cache_admits_by_core_weight() {
        let project = TestProject::new();
        let text = "package sample\ntype T struct{}\n";
        let cache = SharedDiskCache::default();
        for (filename, weight, retained) in [
            ("accepted.go", 4_935_129, true),
            ("rejected.go", LARGE_CORE_ITEM_BYTES, false),
        ] {
            let path = project.write(filename, text);
            let read = cache.read(&path, None, None).unwrap().capture();
            let ticket = read.read_ticket.as_ref().unwrap();
            let source = Source::parse(&mut parser(), path.clone(), text.to_owned(), None).unwrap();
            let mut declarations =
                SharedDeclarations::collect(&IndexedSource::new(source, None), &SHARED_LOAD)
                    .unwrap();
            declarations.cache_weight = weight;
            let declarations = Arc::new(declarations);
            cache.remember_large_core(&path, ticket, Some(&read.text), &declarations, None, None);
            let hit = cache
                .load_cached_core(&path, &path_key(&path), None, None)
                .unwrap();
            assert_eq!(hit.is_some(), retained);
            if let Some(hit) = hit {
                assert!(hit.text.is_none());
                assert!(Arc::ptr_eq(&declarations, &hit.declarations));
            }
        }
    }

    #[test]
    fn lru_reports_capacity_rejection_and_replacement_counts() {
        let cases = [
            (1, 10, 5, 5, Removal::Entries),
            (2, 9, 5, 5, Removal::Bytes),
            (1, 9, 5, 5, Removal::Both),
            (1, 9, 5, 10, Removal::OversizedReject),
        ];
        for (entries, budget, first, second, reason) in cases {
            let mut lru = Lru::new(entries, budget);
            assert_eq!(
                lru.insert_with_counts(1, "first", first, true).counts,
                [0; 5]
            );
            let mut expected = [0; 5];
            expected[reason as usize] = 1;
            assert_eq!(
                lru.insert_with_counts(2, "second", second, true).counts,
                expected
            );
        }
        let mut lru = Lru::new(1, 9);
        lru.insert_with_counts(1, "original", 5, true);
        let replaced = lru.insert_with_counts(1, "newer", 5, true);
        assert_eq!(replaced.counts, [0, 0, 0, 0, 1]);
        assert_eq!(replaced.entries, [(1, "original")]);
        let rejected = lru.insert_with_counts(1, "too large", 10, true);
        assert_eq!(rejected.counts, [0, 0, 0, 1, 1]);
        assert_eq!(rejected.entries, [(1, "newer"), (1, "too large")]);
        lru.insert_with_counts(1, "unobserved", 5, false);
        assert_eq!(lru.insert_with_counts(2, "second", 5, false).counts, [0; 5]);
    }

    #[test]
    fn lru_holds_one_key_and_reuses_vacant_slots() {
        #[derive(PartialEq, Eq, Hash)]
        struct Key(Arc<usize>);

        let mut lru = Lru::new(4, 4);
        let key = Arc::new(4);
        lru.insert_untracked(Key(key.clone()), (), 1);
        assert_eq!(Arc::strong_count(&key), 2);
        let id = lru.mru.unwrap().index();
        let (removed, ()) = lru.remove_entry(&Key(key.clone())).unwrap();
        assert_eq!(Arc::strong_count(&key), 2);
        drop(removed);
        assert_eq!(Arc::strong_count(&key), 1);
        for next in 5..1000 {
            let key = Key(Arc::new(next));
            lru.insert_untracked(key, (), 1);
            assert_eq!(lru.mru.unwrap().index(), id);
            assert_eq!(lru.remove(&Key(Arc::new(next))), Some(()));
        }
        assert_eq!((lru.slots.len(), lru.buckets.len()), (1, 4));
        assert_eq!((lru.len(), lru.bytes), (0, 0));
    }

    #[test]
    fn lru_matches_weighted_eviction_with_collisions_and_replacements() {
        #[derive(PartialEq, Eq)]
        struct Key(u64);

        impl Hash for Key {
            fn hash<H: Hasher>(&self, state: &mut H) {
                (self.0 % 3).hash(state);
            }
        }

        let (entry_limit, byte_limit) = (9, 25);
        let mut lru = Lru::new(entry_limit, byte_limit);
        let mut model = Vec::<(u64, usize, u64)>::new();
        let mut seed = 36_u64;
        for step in 0..1500 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let key = (seed >> 32) % 17;
            let found = model.iter().position(|entry| entry.0 == key);
            match (seed >> 16) % 5 {
                0 => {
                    let expected = found.map(|index| model[index].2);
                    assert_eq!(lru.peek(&Key(key)).copied(), expected);
                }
                1 => {
                    let expected = found.map(|index| {
                        let entry = model.remove(index);
                        model.push(entry);
                        entry.2
                    });
                    assert_eq!(lru.get(&Key(key)).copied(), expected);
                }
                2 => {
                    let expected = found.map(|index| model.remove(index).2);
                    assert_eq!(lru.remove(&Key(key)), expected);
                }
                _ => {
                    let weight = ((seed >> 48) % 29) as usize;
                    let mut expected = Vec::new();
                    if let Some(index) = found {
                        expected.push((key, model.remove(index).2));
                    }
                    if weight > byte_limit {
                        expected.push((key, step));
                    } else {
                        while model.len() == entry_limit
                            || model.iter().map(|entry| entry.1).sum::<usize>() + weight
                                > byte_limit
                        {
                            let (key, _, value) = model.remove(0);
                            expected.push((key, value));
                        }
                        model.push((key, weight, step));
                    }
                    let retired = lru.insert_untracked(Key(key), step, weight);
                    assert_eq!(retired.counts, [0; 5]);
                    assert_eq!(
                        retired
                            .entries
                            .into_iter()
                            .map(|(key, value)| (key.0, value))
                            .collect::<Vec<_>>(),
                        expected
                    );
                }
            }
            assert_eq!(lru.len(), model.len());
            assert_eq!(lru.bytes, model.iter().map(|entry| entry.1).sum::<usize>());
            let mut oldest = lru.lru;
            for &(key, weight, value) in &model {
                let entry = lru.entry(oldest.unwrap());
                assert_eq!(
                    (entry.key.0, entry.bytes, entry.value),
                    (key, weight, value)
                );
                oldest = entry.prev;
            }
            assert!(oldest.is_none());
        }
    }

    #[test]
    fn lru_honors_zero_budget_and_large_weights() {
        let mut no_entries = Lru::new(0, 0);
        assert_eq!(no_entries.insert_untracked(1, 0, 0).entries, [(1, 0)]);
        assert_eq!(no_entries.len(), 0);
        let mut no_bytes = Lru::new(1, 0);
        assert!(no_bytes.insert_untracked(1, 0, 0).entries.is_empty());
        assert_eq!(no_bytes.insert_untracked(1, 1, 1).entries, [(1, 0), (1, 1)]);
        assert_eq!(no_bytes.len(), 0);
        let mut huge = Lru::new(2, usize::MAX);
        assert!(huge.insert_untracked(1, 0, usize::MAX).entries.is_empty());
        assert_eq!(huge.insert_untracked(2, 0, 1).entries, [(1, 0)]);
    }

    #[test]
    fn lru_retirements_keep_keys_and_values_alive_until_unlock() {
        struct Value {
            id: usize,
            cache: Weak<CacheLock<Lru<Arc<str>, Value>>>,
            dropped: Arc<Mutex<Vec<usize>>>,
        }

        impl Drop for Value {
            fn drop(&mut self) {
                if let Some(cache) = self.cache.upgrade() {
                    assert!(cache.try_lock().is_ok());
                }
                self.dropped.lock().unwrap().push(self.id);
            }
        }

        let cache = Arc::new(CacheLock::registry(Lru::new(2, 10)));
        let dropped = Arc::new(Mutex::new(Vec::new()));
        let value = |id| Value {
            id,
            cache: Arc::downgrade(&cache),
            dropped: dropped.clone(),
        };
        let key: Arc<str> = "first".into();
        let retired = {
            let mut cache = cache.lock().unwrap();
            cache.insert_untracked(key.clone(), value(1), 5);
            cache.insert_untracked("second".into(), value(2), 5);
            assert_eq!(cache.peek("first").map(|value| value.id), Some(1));
            let retired = cache.insert_untracked("third".into(), value(3), 5);
            assert_eq!(Arc::strong_count(&key), 2);
            assert!(dropped.lock().unwrap().is_empty());
            retired
        };
        drop(retired);
        assert_eq!(Arc::strong_count(&key), 1);
        assert_eq!(*dropped.lock().unwrap(), [1]);
        let removed = {
            let mut cache = cache.lock().unwrap();
            assert_eq!(cache.get("second").map(|value| value.id), Some(2));
            cache.retain(|_, _| false)
        };
        assert_eq!(*dropped.lock().unwrap(), [1]);
        drop(removed);
        assert_eq!(*dropped.lock().unwrap(), [1, 3, 2]);
    }

    #[test]
    fn telemetry_distinguishes_producer_join_and_hit() {
        const FIXTURE: &str = "RS_GOPLS_TEST_SHARED_DISK_TELEMETRY_SOURCE";
        if let Some(path) = std::env::var_os(FIXTURE) {
            let _session = telemetry::Session::start();
            assert!(telemetry::enabled());
            let path = PathBuf::from(path);
            let cache = SharedDiskCache::default();
            let (started, reading) = bounded(1);
            let (joined, waiting) = bounded(1);
            let (release, blocked) = bounded(1);
            let timeout = Duration::from_secs(5);
            cache.set_hook(Some(Arc::new(move |_, event| match event {
                CacheEvent::Read => {
                    started.send(()).unwrap();
                    blocked.recv_timeout(timeout).unwrap();
                }
                CacheEvent::WaitRead => joined.send(()).unwrap(),
                _ => {}
            })));
            let read = || cache.read(&path, Some(&SHARED_LOAD), None).unwrap();
            let raw = thread::scope(|scope| {
                let producer = scope.spawn(read);
                reading.recv_timeout(timeout).unwrap();
                let subscriber = scope.spawn(read);
                let observed_join = waiting.recv_timeout(timeout);
                release.send(()).unwrap();
                observed_join.unwrap();
                let produced = producer.join().unwrap();
                let subscribed = subscriber.join().unwrap();
                assert!(Arc::ptr_eq(&produced.text, &subscribed.text));
                produced
            });
            cache.set_hook(None);
            let request = lsp_server::RequestId::from(42);
            telemetry::with_context(Some(telemetry::Context::request(&request)), || {
                for _ in 0..100 {
                    read();
                }
            });
            let mut parser = parser();
            let source = Source::parse(
                &mut parser,
                path.clone(),
                raw.text.as_str().to_owned(),
                None,
            )
            .unwrap();
            let mut core =
                SharedDeclarations::collect(&IndexedSource::new(source, None), &SHARED_LOAD)
                    .unwrap();
            core.cache_weight = LARGE_CORE_ITEM_BYTES;
            cache.remember_large_core(
                &path,
                raw.read_ticket.as_ref().unwrap(),
                Some(&raw.text),
                &Arc::new(core),
                None,
                None,
            );
            cache.invalidate_disk_change(&path_key(&path), true);
            let malformed = NavigationText {
                text: Arc::new("package p\nvar Broken = (\n".to_owned()),
                stamp: None,
                read_ticket: None,
            };
            cache
                .declarations_snapshot(&mut parser, &path, malformed, None, None)
                .unwrap();
            let oversized = NavigationText {
                text: Arc::new(format!(
                    "package p\nfunc Oversized() {{/*{}*/}}\n",
                    " ".repeat(LARGE_DECLARATION_ITEM_BYTES)
                )),
                stamp: None,
                read_ticket: None,
            };
            let oversized = cache
                .declarations_snapshot(&mut parser, &path, oversized, None, None)
                .unwrap();
            assert!(
                oversized
                    .declarations
                    .index
                    .symbols
                    .declaration("Oversized")
                    .is_some()
            );
            assert!(
                cache
                    .cached_declarations(oversized.text.as_ref().unwrap())
                    .is_none()
            );
            return;
        }

        let project = TestProject::new();
        let path = project.write(
            "private-shared-disk-source.go",
            "package p\nvar PrivateTelemetryFixture int\n",
        );
        let log = project.root.join("shared-disk.jsonl");
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "semantic::shared_disk::tests::telemetry_distinguishes_producer_join_and_hit",
            ])
            .env(FIXTURE, path)
            .env(telemetry::FILE_ENV, &log)
            .env(telemetry::VERBOSE_ENV, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        let raw = fs::read_to_string(log).unwrap();
        assert!(!raw.contains("private-shared-disk-source"));
        assert!(!raw.contains("PrivateTelemetryFixture"));
        let rows = raw
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .collect::<Vec<_>>();
        let lookups = rows
            .iter()
            .filter(|row| row["event"] == "shared_disk_lookup" && row["artifact"] == "text")
            .collect::<Vec<_>>();
        let outcomes = lookups
            .iter()
            .map(|row| row["outcome"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(outcomes, ["producer_requested", "join"]);
        let flight_id = lookups[0]["flight_id"].as_u64().unwrap();
        assert_eq!(lookups[1]["flight_id"], flight_id);
        let summaries = rows
            .iter()
            .filter(|row| row["event"] == "shared_disk_summary" && row["req_id"] == 42)
            .collect::<Vec<_>>();
        assert_eq!(summaries.len(), 1);
        let stats = &summaries[0]["shared_disk"];
        assert_eq!(stats["cache_hits"], 100);
        assert_eq!(stats["artifacts"]["text"]["cache_hits"], 100);
        assert_eq!(stats["producer_requested"], 0);
        assert_eq!(stats["joins"], 0);
        assert_eq!(stats["mutex_acquired"], 100);
        assert!(!rows.iter().any(|row| row["event"] == "shared_disk_mutex"));
        for (phase, expected) in [("metadata", 2), ("pool_queue", 1), ("read", 1)] {
            let samples = rows.iter().filter(|row| {
                row["event"] == "shared_disk_flight"
                    && row["flight_id"] == flight_id
                    && row["phase"] == phase
            });
            assert_eq!(samples.count(), expected, "{phase}");
        }
        assert_eq!(
            rows.iter()
                .filter(|row| {
                    row["event"] == "shared_disk_wait"
                        && row["flight_id"] == flight_id
                        && row["outcome"] == "ready"
                })
                .count(),
            2
        );
        assert!(rows.iter().any(|row| {
            row["event"] == "shared_disk_lru"
                && row["cache"] == "text"
                && row["reason"] == "watcher"
                && row["count"] == 1
        }));
        let declarations = rows
            .iter()
            .find(|row| {
                row["event"] == "shared_disk_lookup"
                    && row["artifact"] == "declarations"
                    && row["outcome"] == "producer_requested"
            })
            .unwrap();
        let full = rows
            .iter()
            .find(|row| {
                row["event"] == "shared_disk_flight"
                    && row["artifact"] == "full_ast"
                    && row["phase"] == "parse"
                    && row["parse_mode"] == "fallback_full"
            })
            .unwrap();
        assert_ne!(declarations["flight_id"], full["flight_id"]);
        assert!(rows.iter().any(|row| {
            row["event"] == "shared_disk_flight"
                && row["artifact"] == "declarations"
                && row["phase"] == "handoff"
                && row["flight_id"] == declarations["flight_id"]
                && row["producer_flight_id"] == full["flight_id"]
        }));
        let oversized = rows
            .iter()
            .find(|row| {
                row["event"] == "shared_disk_lru"
                    && row["cache"] == "large_declarations"
                    && row["reason"] == "oversized_reject"
            })
            .unwrap();
        assert!(oversized["document"].as_str().unwrap().starts_with("h:"));
        let weight = oversized["weight_bytes"].as_u64().unwrap();
        assert_eq!(oversized["limit_bytes"], LARGE_CORE_ITEM_BYTES);
        assert!(weight > LARGE_CORE_ITEM_BYTES as u64);
        let parts = oversized["weight_parts"].as_object().unwrap();
        assert_eq!(parts.len(), 8);
        assert_eq!(parts["source_capacity"], 0);
        let sum = |keys: &[&str]| {
            keys.iter()
                .map(|key| parts[*key].as_u64().unwrap())
                .sum::<u64>()
        };
        assert!(parts["symbols"].as_u64().unwrap() > 0);
        assert_eq!(
            sum(&[
                "symbols",
                "completion_metadata",
                "export_names",
                "other_index"
            ]),
            parts["file_index"]
        );
        assert_eq!(
            sum(&[
                "source_capacity",
                "file_index",
                "other_declarations",
                "cache_key"
            ]),
            weight
        );
    }

    #[test]
    fn missing_sources_invalidate_only_a_known_revision() {
        let project = TestProject::new();
        let path = project.root.join("missing.go");
        let key = path_key(&path);
        let cache = SharedDiskCache::default();
        let initial = cache.generation();
        assert!(cache.read(&path, Some(&SHARED_LOAD), None).is_err());
        assert_eq!(cache.generation(), initial);

        project.write("missing.go", "package p\n");
        cache.read(&path, Some(&SHARED_LOAD), None).unwrap();
        fs::remove_file(&path).unwrap();
        assert!(cache.read(&path, Some(&SHARED_LOAD), None).is_err());
        assert_eq!(cache.invalidated_since(initial), Some(vec![key.clone()]));
        assert!(cache.read(&path, Some(&SHARED_LOAD), None).is_err());
        assert_eq!(cache.generation(), initial + 1);

        for _ in 0..INVALIDATION_HISTORY {
            cache.invalidate(&key);
        }
        assert_eq!(cache.invalidated_since(initial), None);
        assert_eq!(
            cache.invalidated_since(initial + 1),
            Some(vec![key; INVALIDATION_HISTORY])
        );
    }

    #[test]
    fn body_elided_dependency_index_is_cached_separately_from_full_source() {
        let project = TestProject::new();
        let mut text = "package p\nvar Inferred = func() int { return 1 }()\n".to_owned();
        text.push_str("func Body(n int) {");
        text.push_str("println(\"𐐀\", n + 1)");
        text.push_str("}\n");
        let file = project.write("body.go", &text);
        let cache = SharedDiskCache::default();
        let cancelled = AtomicBool::new(false);
        let text = cache.read(&file, None, None).unwrap();
        let mut parser = parser();
        let dependency = cache
            .load_declarations(
                &mut parser,
                &file,
                Some(text.clone()),
                Some(&cancelled),
                None,
            )
            .unwrap();
        assert!(
            dependency
                .declarations
                .index
                .symbols
                .declaration("Body")
                .is_some()
        );
        assert!(matches!(
            dependency
                .declarations
                .index
                .symbols
                .declaration("Inferred")
                .unwrap()
                .kind,
            crate::symbols::SymbolKind::InferredValue { .. }
        ));
        assert!(cache.cached_parse(&file, &text).is_none());
        assert_eq!(cache.projection_counts(&file), (0, 1));
        let complete = cache
            .load_prefetched(&mut parser, &file, Some(text.clone()), None, None)
            .unwrap();
        let source = complete.into_indexed();
        let body = source
            .tree
            .root_node()
            .named_child(2)
            .unwrap()
            .child_by_field_name("body")
            .unwrap();
        assert!(source.text[body.byte_range()].contains("println"));
        assert!(Arc::ptr_eq(
            &dependency.declarations,
            &cache
                .source_declarations(&source, Some(&cancelled))
                .unwrap()
        ));
        assert_eq!(cache.projection_counts(&file), (1, 1));

        let retired = cache
            .parsed
            .lock()
            .unwrap()
            .declarations
            .remove_entry(&ContentKey::new(&text));
        drop(retired);
        assert!(cache.cached_declarations(&text).is_none());
        let refilled = cache
            .source_declarations(&source, Some(&cancelled))
            .unwrap();
        cache.clear_full_cache();
        assert!(cache.cached_parse(&file, &text).is_none());
        assert!(Arc::ptr_eq(
            &refilled,
            &cache.cached_declarations(&text).unwrap()
        ));
        assert_eq!(cache.projection_counts(&file), (1, 2));
    }

    #[test]
    fn lexical_postings_reuse_content_across_paths_without_reusing_changed_text() {
        let project = TestProject::new();
        let old_text = "package p\nvar Before int\n";
        let first = project.write("first.go", old_text);
        let second = project.write("second.go", old_text);
        let cache = SharedDiskCache::default();
        let cancelled = AtomicBool::new(false);
        let first_text = cache.read(&first, None, None).unwrap();
        let second_text = cache.read(&second, None, None).unwrap();
        let original = cache
            .reference_identifiers(&first_text, &cancelled, TextAdmission::Interactive)
            .unwrap();
        assert!(Arc::ptr_eq(
            &original,
            &cache
                .reference_identifiers(&second_text, &cancelled, TextAdmission::Interactive)
                .unwrap(),
        ));

        project.write("first.go", "package p\nvar Changed int\n");
        cache.invalidate(&path_key(&first));
        let first_text = cache.read(&first, None, None).unwrap();
        let changed = cache
            .reference_identifiers(&first_text, &cancelled, TextAdmission::Interactive)
            .unwrap();
        assert!(!Arc::ptr_eq(&original, &changed));
        assert_eq!(original.offsets("Before").unwrap().len(), 1);
        assert!(changed.offsets("Before").unwrap().is_empty());
        assert_eq!(changed.offsets("Changed").unwrap().len(), 1);
        assert_eq!(cache.counts(&first), (2, 0));
        assert_eq!(cache.counts(&second), (1, 0));
    }

    #[test]
    fn scan_reference_identifiers_outlive_the_bytes_but_not_the_revision() {
        let project = TestProject::new();
        let path = project.write("p.go", "package p\nvar Before int\n");
        let cache = SharedDiskCache::default();
        let (text, _) = cache.read_scan(&path, None, None).unwrap();
        let weak = Arc::downgrade(&text.text);
        let original = cache
            .reference_identifiers(&text, &SHARED_LOAD, TextAdmission::Scan)
            .unwrap();
        drop(text);
        assert!(weak.upgrade().is_none());

        let (same, _) = cache.read_scan(&path, None, None).unwrap();
        assert!(Arc::ptr_eq(
            &original,
            &cache.cached_reference_identifiers(&same).unwrap()
        ));
        drop(same);
        project.write("p.go", "package p\nvar Update int\n");
        let (updated, _) = cache.read_scan(&path, None, None).unwrap();
        assert!(cache.cached_reference_identifiers(&updated).is_none());
        let changed = cache
            .reference_identifiers(&updated, &SHARED_LOAD, TextAdmission::Scan)
            .unwrap();
        assert!(changed.offsets("Before").unwrap().is_empty());
        assert_eq!(changed.offsets("Update").unwrap().len(), 1);
    }

    #[test]
    fn cold_read_and_parse_are_each_shared_across_consumers() {
        let project = TestProject::new();
        let path = project.write("p.go", "package p\nvar Value = 1\n");
        let document = path_key(&project.write("document.go", "package p\n"));
        let cache = SharedDiskCache::default();
        let read = Arc::new(Barrier::new(2));
        let parse = Arc::new(Barrier::new(2));
        cache.set_hook(Some(Arc::new(move |_, event| {
            match event {
                CacheEvent::Read | CacheEvent::WaitRead => read.wait(),
                CacheEvent::Parse | CacheEvent::WaitParse => parse.wait(),
                _ => return,
            };
        })));
        thread::scope(|scope| {
            let load = || {
                let trace = DiagnosticIo::start(&document);
                let source = cache
                    .load(&mut parser(), &path, Some(&SHARED_LOAD), None)
                    .unwrap();
                assert_eq!(
                    trace.counts(),
                    ColdDependencyCounts {
                        reads: 1,
                        parses: 1
                    }
                );
                source
            };
            let first = scope.spawn(load);
            let second = scope.spawn(load);
            let first = first.join().unwrap();
            let second = second.join().unwrap();
            assert!(Arc::ptr_eq(&first.revision, &second.revision));
            assert_eq!(first.into_indexed().path, path);
        });
        cache.set_hook(None);
        assert_eq!(cache.counts(&path), (1, 1));
        let trace = DiagnosticIo::start(&document);
        cache.load(&mut parser(), &path, None, None).unwrap();
        cache.load(&mut parser(), &document, None, None).unwrap();
        assert_eq!(cache.counts(&path), (1, 1));
        assert_eq!(cache.counts(&document), (1, 1));
        assert_eq!(trace.counts(), ColdDependencyCounts::default());
    }

    #[test]
    fn cold_scan_releases_source_and_borrows_hot_source_without_touching_lru() {
        let project = TestProject::new();
        let first = project.write("first.go", "package p\nvar A int\n");
        let second = project.write("second.go", "package p\nvar B int\n");
        let cold = project.write("cold.go", "package p\nvar C int\n");
        let cache = SharedDiskCache::new(2, TEXT_BYTES, 1, PARSED_BYTES);
        let first_hot = cache.read(&first, None, None).unwrap();
        cache.read(&second, None, None).unwrap();

        let (borrowed, produced) = cache.read_scan(&first, None, None).unwrap();
        assert!(!produced);
        assert!(Arc::ptr_eq(&first_hot.text, &borrowed.text));

        let (scanned, produced) = cache.read_scan(&cold, None, None).unwrap();
        assert!(produced);
        let weak = Arc::downgrade(&scanned.text);
        drop(scanned);
        assert!(weak.upgrade().is_none());
        assert!(
            cache
                .files
                .lock()
                .unwrap()
                .cached
                .peek(&path_key(&cold))
                .is_none()
        );

        cache.read(&cold, None, None).unwrap();
        let files = cache.files.lock().unwrap();
        assert!(files.cached.peek(&path_key(&first)).is_none());
        assert!(files.cached.peek(&path_key(&second)).is_some());
    }

    #[test]
    fn foreground_subscriber_promotes_the_shared_scan_read() {
        let project = TestProject::new();
        let path = project.write("scan.go", "package p\nvar Value int\n");
        let cache = SharedDiskCache::default();
        let memo = QueryReadMemo::default();
        let (entered, reading) = bounded(1);
        let (release, blocked) = bounded(1);
        let limit = Duration::from_secs(5);
        cache.set_hook(Some(Arc::new(move |_, event| {
            if event == CacheEvent::Read {
                entered.send(()).unwrap();
                blocked.recv_timeout(limit).unwrap();
            }
        })));
        let scanned = thread::scope(|scope| {
            let scan = scope.spawn(|| cache.read_scan(&path, None, None).unwrap().0);
            reading.recv_timeout(limit).unwrap();
            let joined = cache.read_foreground(&path, &memo, None);
            release.send(()).unwrap();
            assert!(joined.err().unwrap().is::<SharedLoadPending>());
            scan.join().unwrap()
        });
        let promoted = loop {
            match cache.read_foreground(&path, &memo, None) {
                Err(error) if error.is::<SharedLoadPending>() => {
                    assert!(cache.wake().recv_timeout(limit).is_ok());
                }
                result => break result.unwrap(),
            }
        };
        assert!(Arc::ptr_eq(&scanned.text, &promoted.text));
        let warm = cache.cached_read(&path, &path_key(&path)).unwrap();
        assert!(Arc::ptr_eq(&scanned.text, &warm.text));
        assert_eq!(cache.counts(&path), (1, 0));
    }

    #[test]
    fn scan_promotion_preserves_captured_bytes_and_rejects_same_size_rewrites() {
        let project = TestProject::new();
        let old = "package p\nvar Old int\n";
        let new = "package p\nvar New int\n";
        let path = project.write("scan.go", old);
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        let cache = SharedDiskCache::default();
        let captured = cache.read_scan(&path, None, None).unwrap().0.capture();
        let ticket = captured.read_ticket.as_ref().unwrap();
        assert!(cache.validates_scan_ticket(&path, ticket));

        project.write("scan.go", new);
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(modified))
            .unwrap();
        assert!(!cache.validates_scan_ticket(&path, ticket));
        assert!(cache.promote_scan_read(&path, &captured).is_err());
        assert_eq!(captured.text.as_str(), old);
        assert!(
            cache
                .files
                .lock()
                .unwrap()
                .cached
                .peek(&path_key(&path))
                .is_none()
        );
        assert_eq!(cache.read(&path, None, None).unwrap().text.as_str(), new);
    }

    #[test]
    fn weak_scan_proof_requires_a_matching_body_and_invalid_utf8_stays_cold() {
        let project = TestProject::new();
        let path = project.write("scan.go", "package p\nvar A int\n");
        let cache = SharedDiskCache::default();
        let (mut text, _) = cache.read_scan(&path, None, None).unwrap();
        // Simulate a filesystem without a usable journal on every platform.
        text.read_ticket
            .as_mut()
            .unwrap()
            .persistent_revision
            .as_mut()
            .unwrap()
            .journal = None;
        assert!(cache.validates_scan_ticket(&path, text.read_ticket.as_ref().unwrap()));
        let mut wrong = text.read_ticket.as_ref().unwrap().clone();
        wrong.persistent_revision.as_mut().unwrap().source_sha256 = [0; 32];
        assert!(!cache.validates_scan_ticket(&path, &wrong));
        cache.promote_scan_read(&path, &text).unwrap();
        let key = path_key(&path);
        cache.invalidate(&key);
        fs::write(&path, [0xff]).unwrap();
        assert!(
            cache
                .read_scan(&path, None, None)
                .err()
                .unwrap()
                .is::<io::Error>()
        );
        let files = cache.files.lock().unwrap();
        assert!(files.cached.peek(&key).is_none());
        assert!(!files.loading.contains_key(&key));
    }

    #[test]
    fn cancelled_scan_and_late_publication_cannot_replace_new_hot_text() {
        let project = TestProject::new();
        let path = project.write("scan.go", "package p\nvar Old int\n");
        let cache = SharedDiskCache::default();
        let (entered, reading) = bounded(1);
        let (release, blocked) = bounded(1);
        let (published, finished) = bounded(2);
        let limit = Duration::from_secs(5);
        let first = AtomicBool::new(true);
        cache.set_hook(Some(Arc::new(move |_, event| {
            if event == CacheEvent::ReadFinished && first.swap(false, Relaxed) {
                entered.send(()).unwrap();
                blocked.recv_timeout(limit).unwrap();
            }
            if event == CacheEvent::ReadPublished {
                published.send(()).unwrap();
            }
        })));
        let cancelled = AtomicBool::new(false);
        let key = path_key(&path);
        thread::scope(|scope| {
            let scan = scope.spawn(|| cache.read_scan(&path, Some(&cancelled), None));
            reading.recv_timeout(limit).unwrap();
            cancelled.store(true, Relaxed);
            assert!(scan.join().unwrap().is_err());
            project.write("scan.go", "package p\nvar New int\n");
            cache.invalidate(&key);
            let current = cache.read(&path, None, None).unwrap();
            release.send(()).unwrap();
            finished.recv_timeout(limit).unwrap();
            finished.recv_timeout(limit).unwrap();
            let warm = cache.cached_read(&path, &key).unwrap();
            assert!(Arc::ptr_eq(&current.text, &warm.text));
            assert!(warm.text.contains("New"));
        });
        assert_eq!(cache.counts(&path), (2, 0));
    }

    #[test]
    fn cancelled_producer_preserves_waiters_and_the_warm_artifact() {
        let project = TestProject::new();
        let path = project.write("p.go", "package p\nvar Value = 1\n");
        let cache = SharedDiskCache::default();
        let (entered, parsing) = crossbeam_channel::bounded(1);
        let (joined, waiting) = crossbeam_channel::bounded(1);
        let producer_release = Arc::new(Barrier::new(2));
        cache.set_hook(Some(Arc::new({
            let release = producer_release.clone();
            move |_, event| match event {
                CacheEvent::Parse => {
                    entered.send(()).unwrap();
                    release.wait();
                }
                CacheEvent::WaitParse => joined.send(()).unwrap(),
                _ => {}
            }
        })));
        let cancelled = AtomicBool::new(false);
        thread::scope(|scope| {
            let producer = scope.spawn(|| cache.load(&mut parser(), &path, Some(&cancelled), None));
            parsing.recv().unwrap();
            let waiter = scope.spawn(|| cache.load(&mut parser(), &path, Some(&SHARED_LOAD), None));
            waiting.recv().unwrap();
            cancelled.store(true, Relaxed);
            assert!(producer.join().unwrap().is_err());
            producer_release.wait();
            assert!(waiter.join().unwrap().is_ok());
        });
        cache.set_hook(None);
        assert_eq!(cache.counts(&path), (1, 1));
        cache.load(&mut parser(), &path, None, None).unwrap();
        assert_eq!(cache.counts(&path), (1, 1));
    }

    #[test]
    fn producer_panics_wake_every_subscriber_and_allow_retry() {
        for (producing, subscribing, expected) in [
            (CacheEvent::Read, CacheEvent::WaitRead, (2, 1)),
            (CacheEvent::Parse, CacheEvent::WaitParse, (1, 2)),
        ] {
            let project = TestProject::new();
            let path = project.write("p.go", "package p\nvar Value int\n");
            let cache = SharedDiskCache::default();
            let (entered, started) = bounded(1);
            let (joined, subscribed) = bounded(1);
            let (release, blocked) = bounded(1);
            cache.set_hook(Some(Arc::new(move |_, event| {
                if event == producing {
                    entered.send(()).unwrap();
                    blocked.recv_timeout(Duration::from_secs(5)).unwrap();
                    panic!("injected Go source producer panic at {producing:?}");
                }
                if event == subscribing {
                    joined.send(()).unwrap();
                }
            })));
            let cancelled = AtomicBool::new(false);
            thread::scope(|scope| {
                let (done, result) = bounded(2);
                let limit = Duration::from_secs(5);
                let load = |done: Sender<_>| {
                    let result = cache
                        .load(&mut parser(), &path, Some(&cancelled), None)
                        .map(|_| ());
                    let _ = done.send(result);
                };
                let producer_done = done.clone();
                scope.spawn(move || load(producer_done));
                let started = started.recv_timeout(limit);
                scope.spawn(move || load(done));
                let subscribed = subscribed.recv_timeout(limit);
                let _ = release.send_timeout((), limit);
                let outcomes = [result.recv_timeout(limit), result.recv_timeout(limit)];
                cancelled.store(true, Relaxed);
                started.unwrap();
                subscribed.unwrap();
                for outcome in outcomes {
                    assert!(
                        outcome
                            .unwrap()
                            .unwrap_err()
                            .to_string()
                            .contains("aborted")
                    );
                }
            });
            cache.set_hook(None);
            assert!(
                cache
                    .load(&mut parser(), &path, Some(&SHARED_LOAD), None)
                    .is_ok()
            );
            assert_eq!(cache.counts(&path), expected);
        }
    }

    #[test]
    fn synchronous_consumers_defer_competing_reads_and_parses() {
        for event in [CacheEvent::Read, CacheEvent::Parse] {
            let project = TestProject::new();
            let path = project.write("p.go", "package p\nvar Value int\n");
            let cache = SharedDiskCache::default();
            let (entered, started) = bounded(1);
            let (release, blocked) = bounded(1);
            cache.set_hook(Some(Arc::new(move |_, observed| {
                if observed == event {
                    entered.send(()).unwrap();
                    blocked.recv_timeout(Duration::from_secs(5)).unwrap();
                }
            })));
            thread::scope(|scope| {
                let producer =
                    scope.spawn(|| cache.load(&mut parser(), &path, Some(&SHARED_LOAD), None));
                started.recv_timeout(Duration::from_secs(5)).unwrap();
                let (done, response) = bounded(1);
                let cache = &cache;
                let path = &path;
                scope.spawn(move || {
                    let result = cache.load(&mut parser(), path, None, None);
                    let _ = done.send(result);
                });
                let result = response.recv_timeout(Duration::from_millis(250));
                let pending = result
                    .ok()
                    .and_then(Result::err)
                    .and_then(|error| error.downcast::<SharedLoadPending>().ok());
                let premature = pending.as_ref().is_some_and(SharedLoadPending::ready);
                release.send(()).unwrap();
                assert!(producer.join().unwrap().is_ok());
                assert!(!premature);
                assert!(
                    pending
                        .expect("a synchronous competitor must defer")
                        .ready()
                );
            });
            cache.set_hook(None);
            assert_eq!(cache.counts(&path), (1, 1));
        }
    }

    #[test]
    fn watched_replacement_prevents_an_older_read_from_installing() {
        let project = TestProject::new();
        let path = project.write("p.go", "package p\nvar Old = 1\n");
        let cache = SharedDiskCache::default();
        let (read_done, read) = crossbeam_channel::bounded(1);
        let resume = Arc::new(Barrier::new(2));
        let first = AtomicBool::new(true);
        cache.set_hook(Some(Arc::new({
            let resume = resume.clone();
            move |_, event| {
                if event == CacheEvent::ReadFinished && first.swap(false, Relaxed) {
                    read_done.send(()).unwrap();
                    resume.wait();
                }
            }
        })));
        thread::scope(|scope| {
            let loading = scope.spawn(|| {
                cache
                    .load(&mut parser(), &path, Some(&SHARED_LOAD), None)
                    .unwrap()
            });
            read.recv().unwrap();
            fs::remove_file(&path).unwrap();
            project.write("p.go", "package p\nvar New = 2\n");
            cache.invalidate(&path_key(&path));
            let replaced = cache.load(&mut parser(), &path, None, None).unwrap();
            resume.wait();
            let concurrent = loading.join().unwrap();
            assert!(Arc::ptr_eq(&replaced.revision, &concurrent.revision));
            assert!(replaced.into_indexed().text.contains("New"));
        });
        assert_eq!(cache.counts(&path), (2, 1));
    }

    #[test]
    fn content_reuse_preserves_path_and_eviction_preserves_the_lru() {
        let project = TestProject::new();
        let original = "package p\nvar Value = 1\n";
        let a = project.write("a.go", original);
        let b = project.write("b_test.go", original);
        let c = project.write("c.go", "package p\nvar Other string\n");
        let cache = SharedDiskCache::new(2, TEXT_BYTES, 1, PARSED_BYTES);
        let mut parser = parser();
        let first = cache.load(&mut parser, &a, None, None).unwrap();
        let alias = cache.load(&mut parser, &b, None, None).unwrap();
        assert!(Arc::ptr_eq(&first.revision, &alias.revision));
        assert_eq!(alias.into_indexed().path, b);
        assert_eq!(first.into_indexed().path, a);
        assert_eq!(cache.counts(&b), (1, 0));

        cache.read(&a, None, None).unwrap();
        cache.load(&mut parser, &c, None, None).unwrap();
        cache.load(&mut parser, &a, None, None).unwrap();
        assert_eq!(cache.counts(&a), (1, 2));
        cache.load(&mut parser, &b, None, None).unwrap();
        assert_eq!(cache.counts(&b), (2, 0));

        fs::remove_file(&a).unwrap();
        assert!(cache.read(&a, None, None).is_err());
        project.write("a.go", original);
        cache.load(&mut parser, &a, None, None).unwrap();
        assert_eq!(cache.counts(&a), (2, 2));
    }

    #[test]
    fn package_names_outlive_evicted_text_and_parse_artifacts() {
        let project = TestProject::new();
        let small = project.write("small.go", "package sample\nvar Old int\n");
        let replacement = project.write("replacement.go", "package sample\nvar Large string\n");
        let cache = SharedDiskCache::new(1, TEXT_BYTES, 1, PARSED_BYTES);
        let loaded = cache.load(&mut parser(), &small, None, None).unwrap();
        let stamp = loaded.text.stamp.unwrap();
        let text = Arc::downgrade(&loaded.text.text);
        let revision = Arc::downgrade(&loaded.revision);
        drop(loaded);
        cache.load(&mut parser(), &replacement, None, None).unwrap();

        assert!(cache.cached_read(&small, &path_key(&small)).is_none());
        assert!(text.upgrade().is_some()); // The declaration key retains its verified bytes.
        assert!(revision.upgrade().is_none());
        let names = cache
            .cached_package_names(&path_key(&small), stamp, "sample")
            .unwrap();
        assert_eq!(names.file_declarations().collect::<Vec<_>>(), ["Old"]);
        cache.invalidate(&path_key(&small));
        assert!(
            cache
                .cached_package_names(&path_key(&small), stamp, "sample")
                .is_none()
        );
    }

    #[test]
    fn prefetched_oversized_text_stays_reusable_until_invalidated() {
        let project = TestProject::new();
        let path = project.write("p.go", "package p\nvar Original = 1\n");
        let cache = SharedDiskCache::new(TEXT_ENTRIES, 1, PARSED_ENTRIES, PARSED_BYTES);
        let prefetched = cache.read(&path, None, None).unwrap();
        let mut parser = parser();
        let source = cache
            .load_prefetched(&mut parser, &path, Some(prefetched.clone()), None, None)
            .unwrap();
        assert!(source.into_indexed().text.contains("Original"));
        assert_eq!(cache.counts(&path), (1, 1));

        project.write("p.go", "package p\nvar Updated = 2\n");
        cache.invalidate(&path_key(&path));
        let source = cache
            .load_prefetched(&mut parser, &path, Some(prefetched), None, None)
            .unwrap();
        assert!(source.into_indexed().text.contains("Updated"));
        assert_eq!(cache.counts(&path), (2, 2));
    }
}
