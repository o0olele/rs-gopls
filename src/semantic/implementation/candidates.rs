use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::thread;
use std::time::Instant;

use crossbeam_channel::{Receiver, Select, Sender, TryRecvError, TrySendError, bounded};

use crate::semantic::index::CachedNavigationText;

use super::super::completion::prefilter::Stamp;
use super::super::*;
use super::{
    interface_probe::{Arity, InterfaceSpellings},
    method_sets::MethodShape,
    stats::IndexStats,
};

mod probe;
mod storage;
#[cfg(test)]
use probe::PROBE_BATCH_FILES;
use probe::{PendingProbe, ProbeBatch, ProbeJob};
use storage::{BuildError, DensePostings, IndexWidth};

#[cfg(test)]
mod tests;

#[cfg(test)]
impl Engine {
    pub(crate) fn panic_next_implementation_probe(&mut self) -> thread::JoinHandle<()> {
        let (queue, jobs) = bounded::<ProbeJob>(1);
        self.implementation_sources.worker.probe_queue = Some(queue);
        thread::spawn(move || {
            let _job = jobs.recv_timeout(Duration::from_secs(10)).unwrap();
            drop(jobs);
            panic!("injected Go type spellings worker panic");
        })
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) enum PackageProbeKey {
    Implementations(Vec<MethodShape>),
    InterfaceMethod(String),
    Interface(Vec<MethodShape>),
    InterfaceContract {
        shape: MethodShape,
        private_owner: Option<String>,
    },
}

type FileSpellings = HashMap<PathBuf, Option<Arc<InterfaceSpellings>>>;
type PackageSummaries = HashMap<String, Arc<PackageSpellings>>;

static NEXT_POSTINGS_GENERATION: AtomicU64 = AtomicU64::new(1);
const POSTINGS_EDIT_QUIET_PERIOD: Duration = Duration::from_millis(400);

pub(in crate::semantic) struct TypePostings {
    pub(super) disk_proofs: Arc<HashMap<PathBuf, CachedNavigationText>>,
    generation: u64,
    index: PostingsIndex,
}

enum PostingsIndex {
    Compact(DensePostings<u32>),
    Wide(DensePostings<usize>),
}

#[derive(Default)]
pub(in crate::semantic) struct InterfaceSources {
    files: Arc<FileSpellings>,
    disk_proofs: Arc<HashMap<PathBuf, CachedNavigationText>>,
    disk_stamps: HashMap<PathBuf, Option<Stamp>>,
    packages: Arc<PackageSummaries>,
    owners: HashMap<PathBuf, Vec<String>>,
    directories: HashMap<PathBuf, Vec<String>>,
    pending: VecDeque<String>,
    partial: Option<PackageSpellings>,
    postings: Option<Arc<TypePostings>>,
    build: Option<PendingPostings>,
    probe: Option<PendingProbe>,
    idle_after_edit: Option<Instant>,
    edited_overlays: HashMap<PathBuf, OverlayPostingsRevision>,
    pub(super) idle_failure: Option<anyhow::Error>,
    worker: PostingsWorker,
    stats: IndexStats,
    #[cfg(test)]
    pub(super) file_probes: usize,
    #[cfg(test)]
    sync_file_probes: usize,
    #[cfg(test)]
    background_file_probes: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OverlayPostingsState {
    Pending,
    Malformed,
    Parsed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::semantic) struct OverlayPostingsRevision {
    open: u64,
    content: u64,
    state: OverlayPostingsState,
}

impl OverlayPostingsRevision {
    pub(in crate::semantic) fn pending(open: u64, content: u64) -> Self {
        Self {
            open,
            content,
            state: OverlayPostingsState::Pending,
        }
    }

    pub(in crate::semantic) fn parsed(source: &IndexedSource) -> Self {
        Self {
            open: source.open_generation,
            content: source.content_revision,
            state: if source.tree.root_node().has_error() {
                OverlayPostingsState::Malformed
            } else {
                OverlayPostingsState::Parsed
            },
        }
    }
}

#[derive(Clone)]
struct PackageSpellings {
    files: Arc<[PathBuf]>,
    next: usize,
    load_error: bool,
}

impl InterfaceSources {
    pub(in crate::semantic) fn same_overlay_spellings(&self, key: &Path, source: &Source) -> bool {
        self.files
            .get(key)
            .and_then(Option::as_deref)
            .is_some_and(|before| InterfaceSpellings::for_overlay(source).as_ref() == Some(before))
    }

    pub(in crate::semantic) fn invalidate(&mut self, key: &Path) {
        self.invalidate_with(key, None);
    }

    pub(in crate::semantic) fn invalidate_after_edit(
        &mut self,
        key: &Path,
        cache: &SharedDiskCache,
        revision: OverlayPostingsRevision,
        now: Instant,
    ) {
        if self.invalidate_with(key, Some(cache)) || self.owners.is_empty() {
            self.defer_edited_overlay(key, revision, now);
        }
    }

    pub(in crate::semantic) fn replace_overlay(
        &mut self,
        key: &Path,
        revision: OverlayPostingsRevision,
        now: Instant,
    ) {
        // A pending edit owns the idle hold until its replacement syntax is installed.
        if let Some(edited) = self.edited_overlays.get(key) {
            if (revision.open, revision.content) < (edited.open, edited.content) {
                return;
            }
            self.defer_edited_overlay(key, revision, now);
        }
        self.invalidate(key);
    }

    pub(in crate::semantic) fn update_equivalent_overlay(
        &mut self,
        key: &Path,
        revision: OverlayPostingsRevision,
    ) {
        if let Some(edited) = self.edited_overlays.get_mut(key) {
            *edited = revision;
        }
    }

    pub(in crate::semantic) fn close_overlay(&mut self, key: &Path) {
        self.edited_overlays.remove(key);
        if self.edited_overlays.is_empty() {
            self.idle_after_edit = None;
        }
        self.invalidate(key);
    }

    fn defer_edited_overlay(
        &mut self,
        key: &Path,
        revision: OverlayPostingsRevision,
        now: Instant,
    ) {
        self.idle_after_edit = Some(now + POSTINGS_EDIT_QUIET_PERIOD);
        self.edited_overlays.insert(key.to_owned(), revision);
    }

    pub(super) fn idle_edit_deadline(&self, now: Instant) -> Option<Instant> {
        self.idle_after_edit
            .filter(|deadline| *deadline > now && !self.has_unparsed_edits())
    }

    pub(super) fn idle_deferred(&self, now: Instant) -> bool {
        self.idle_after_edit.is_some_and(|deadline| deadline > now) || self.has_unparsed_edits()
    }

    fn has_unparsed_edits(&self) -> bool {
        self.edited_overlays
            .values()
            .any(|revision| revision.state != OverlayPostingsState::Parsed)
    }

    fn invalidate_with(&mut self, key: &Path, reclaimer: Option<&SharedDiskCache>) -> bool {
        let owners = self
            .owners
            .get(key)
            .or_else(|| key.parent().and_then(|dir| self.directories.get(dir)));
        let affected = owners.is_some();
        if affected {
            self.build = None;
            self.probe = None;
            if let Some(mut retired) = self.postings.take() {
                let readers = Arc::strong_count(&retired) - 1;
                let background = reclaimer.is_some() && readers == 0;
                telemetry::event!("postings_generation", {
                    "phase": "invalidated", "generation": retired.generation(),
                    "readers": readers, "background": background,
                });
                if let Some(cache) = reclaimer
                    && background
                {
                    // The current proof map can stay uniquely owned through the edit.
                    if let Some(postings) = Arc::get_mut(&mut retired)
                        && Arc::ptr_eq(&postings.disk_proofs, &self.disk_proofs)
                    {
                        postings.disk_proofs = Arc::default();
                    }
                    cache.retire_implementation_postings(retired);
                }
            }
            self.idle_failure = None;
        }
        if self.files.contains_key(key) {
            Arc::make_mut(&mut self.files).remove(key);
        }
        if self.disk_proofs.contains_key(key) {
            Arc::make_mut(&mut self.disk_proofs).remove(key);
        }
        self.disk_stamps.remove(key);
        for id in owners.into_iter().flatten() {
            if self.pending.front() == Some(id) {
                self.partial = None;
            } else if self.packages.contains_key(id) {
                Arc::make_mut(&mut self.packages).remove(id);
                self.pending.push_back(id.clone());
            }
        }
        affected
    }

    pub(in crate::semantic) fn retain_workspace(&mut self, workspace: &Workspace) {
        self.idle_failure = None;
        let stale: Vec<_> = self
            .disk_stamps
            .iter()
            .filter(|(path, stamp)| workspace.selected_file_stamp(path) != Some(**stamp))
            .map(|(path, _)| path.clone())
            .collect();
        for path in stale {
            self.invalidate(&path);
        }
        self.owners.clear();
        self.directories.clear();
        self.pending.clear();
        self.partial = None;
        if let Some(retired) = self.postings.take() {
            telemetry::event!("postings_generation", {
                "phase": "workspace_replaced", "generation": retired.generation(),
                "readers": Arc::strong_count(&retired) - 1,
            });
        }
        self.stats = IndexStats::new();
        Arc::make_mut(&mut self.packages).retain(|id, summary| {
            workspace.package(id).is_some_and(|package| {
                workspace
                    .package_files(package)
                    .eq(summary.files.iter().map(PathBuf::as_path))
                    && package.load_error == summary.load_error
            })
        });
        for package in workspace.navigation_packages() {
            if !self.packages.contains_key(package.id()) {
                self.pending.push_back(package.id().to_owned());
            }
            for &file in package.file_ids() {
                self.owners
                    .entry(workspace.file_key_arc(file).to_path_buf())
                    .or_default()
                    .push(package.id().to_owned());
            }
            self.directories
                .entry(path_key(package.directory_and_name().0))
                .or_default()
                .push(package.id().to_owned());
        }
        Arc::make_mut(&mut self.files).retain(|key, _| self.owners.contains_key(key));
        Arc::make_mut(&mut self.disk_proofs).retain(|key, _| self.owners.contains_key(key));
        self.disk_stamps
            .retain(|key, _| self.owners.contains_key(key));
        self.edited_overlays.retain(|key, _| {
            self.owners.contains_key(key)
                || key
                    .parent()
                    .is_some_and(|dir| self.directories.contains_key(dir))
        });
        if self.edited_overlays.is_empty() {
            self.idle_after_edit = None;
        }
    }

    pub(in crate::semantic) fn pending(&self) -> bool {
        self.postings.is_none()
    }

    pub(in crate::semantic) fn ready(&self) -> bool {
        self.idle_failure.is_some()
            || self
                .build
                .as_ref()
                .is_none_or(|build| build.ready(&self.worker))
    }

    pub(in crate::semantic) fn idle_ready(&self) -> bool {
        self.idle_failure.is_some()
            || self.ready()
                && self.probe.as_ref().map_or_else(
                    || self.worker.probe_queue.as_ref().is_none_or(send_ready),
                    PendingProbe::ready,
                )
    }

    pub(super) fn postings(&self) -> Option<Arc<TypePostings>> {
        self.postings.clone()
    }

    pub(super) fn signal(&self) -> Sender<()> {
        self.worker.signal.clone()
    }

    pub(in crate::semantic) fn wake(&self) -> &Receiver<()> {
        &self.worker.wake
    }

    pub(in crate::semantic) fn cancel_build(&mut self) {
        // Each job has its own result channel. Dropping it prevents a previous
        // source revision or package view from publishing, even if it finished.
        self.build = None;
        self.cancel_probe();
    }

    pub(in crate::semantic) fn cancel_probe(&mut self) {
        self.probe = None;
    }

    pub(in crate::semantic) fn advance(
        &mut self,
        workspace: &Arc<Workspace>,
        resolver: &mut Resolver<'_, '_>,
    ) -> Result<bool> {
        if let Some(error) = self.idle_failure.take() {
            return Err(error);
        }
        self.cancel_probe();
        if !self.pending() {
            return Ok(true);
        }
        if self.pending.is_empty() {
            return self.advance_build(workspace);
        }
        let started = Instant::now();
        self.stats.begin();
        for _ in 0..32 {
            let Some(id) = self.pending.front() else {
                break;
            };
            let package = resolver.workspace.package(id).expect("active package");
            let summary = self.partial.get_or_insert_with(|| PackageSpellings {
                files: resolver
                    .indexes
                    .files(package)
                    .iter()
                    .map(Path::to_owned)
                    .collect(),
                next: 0,
                load_error: package.load_error,
            });
            if let Some(file) = summary.files.get(summary.next) {
                let key = path_key(file);
                #[cfg(test)]
                if !resolver.indexes.documents.contains_key(&key) {
                    self.file_probes += 1;
                }
                let probed = if !self.files.contains_key(&key) {
                    #[cfg(test)]
                    {
                        self.sync_file_probes += 1;
                    }
                    Some(probe::scan_file(file, key, package, resolver)?)
                } else {
                    None
                };
                summary.next += 1;
                if let Some(probed) = probed {
                    self.install_probed_file(probed);
                }
            } else {
                let id = self.pending.pop_front().expect("completed package probe");
                Arc::make_mut(&mut self.packages)
                    .insert(id, Arc::new(self.partial.take().unwrap()));
            }
            if started.elapsed() >= Duration::from_millis(2) {
                break;
            }
        }
        self.stats.add_build(started);
        Ok(false)
    }

    pub(in crate::semantic) fn advance_idle(
        &mut self,
        workspace: &Arc<Workspace>,
        graph_generation: u64,
        resolver: &Resolver<'_, '_>,
    ) -> Result<bool> {
        if let Some(error) = self.idle_failure.take() {
            return Err(error);
        }
        if !self.pending() || !self.idle_ready() {
            return Ok(!self.pending());
        }
        if self.pending.is_empty() {
            return self.advance_build(workspace);
        }
        self.stats.begin();
        if let Some(mut probe) = self.probe.take() {
            match probe.consume(self, workspace, graph_generation, resolver) {
                Ok(true) => {}
                Ok(false) => self.probe = Some(probe),
                Err(error) => {
                    self.worker.probe_queue = None;
                    return Err(error);
                }
            }
        } else {
            ProbeBatch::capture(self, workspace, graph_generation, resolver).submit(self)?;
        }
        Ok(false)
    }

    fn advance_build(&mut self, workspace: &Arc<Workspace>) -> Result<bool> {
        if !self.ready() {
            return Ok(false);
        }
        let started = telemetry::now();
        self.stats.begin();
        if let Some(build) = &self.build
            && !Arc::ptr_eq(&build.workspace, workspace)
        {
            self.cancel_build();
        }
        let build = self.build.get_or_insert_with(|| {
            PendingPostings::new(
                workspace.clone(),
                self.packages.clone(),
                self.files.clone(),
                self.worker.signal.clone(),
            )
        });
        let phase = if build.job.is_some() {
            "submit"
        } else {
            "publish"
        };
        let result = match build.poll(&mut self.worker) {
            Ok(result) => result,
            Err(error) => {
                self.cancel_build();
                self.worker.queue = None;
                return Err(error);
            }
        };
        if let Some(result) = &result {
            self.stats.add_duration(result.duration);
            self.stats.ready(self.packages.len(), self.files.len());
        }
        let measurement = result.map(|mut result| {
            result.index.disk_proofs = self.disk_proofs.clone();
            if telemetry::verbose() {
                result.index.report_layout(workspace.includes_tests());
                telemetry::event!("postings_generation", {
                    "phase": "published", "generation": result.index.generation(),
                });
            }
            self.postings = Some(Arc::new(result.index));
            self.build = None;
            // Non-equivalent edits drop the producer before it can publish. A
            // newer equivalent overlay still has the spellings in this table.
            self.edited_overlays
                .retain(|_, revision| revision.state != OverlayPostingsState::Parsed);
            if self.edited_overlays.is_empty() {
                self.idle_after_edit = None;
            }
            (result.duration, result.finished)
        });
        if let Some(started) = started {
            telemetry::event!("postings_step", {
                "phase": phase, "step_ms": telemetry::elapsed(started),
            });
            if let Some((duration, finished)) = measurement {
                telemetry::event!("postings_build", {
                    "build_ms": telemetry::millis(duration),
                    "publish_wait_ms": telemetry::millis(started.saturating_duration_since(finished)),
                    "packages": self.packages.len(), "files": self.files.len(),
                    "include_tests": workspace.includes_tests(),
                });
            }
        }
        Ok(self.postings.is_some())
    }

    pub(in crate::semantic) fn embedding_files(
        &self,
        file: &Path,
        name: &str,
        local_only: bool,
    ) -> Option<HashSet<PathBuf>> {
        let postings = self.postings.as_ref()?;
        Some(match &postings.index {
            PostingsIndex::Compact(index) => {
                self.collect_embedding_files(index, file, name, local_only)
            }
            PostingsIndex::Wide(index) => {
                self.collect_embedding_files(index, file, name, local_only)
            }
        })
    }

    fn collect_embedding_files<W: IndexWidth>(
        &self,
        postings: &DensePostings<W>,
        file: &Path,
        name: &str,
        local_only: bool,
    ) -> HashSet<PathBuf> {
        let types = if local_only {
            HashSet::new()
        } else {
            let ids = self.owners.get(&path_key(file)).or_else(|| {
                let directory = path_key(file.parent()?);
                self.directories.get(&directory)
            });
            let seeds = ids
                .into_iter()
                .flatten()
                .filter_map(|id| postings.type_id(id, name));
            postings.inherited(seeds.chain(postings.unknown_seeds()))
        };
        types
            .into_iter()
            .flat_map(|ty| postings.files(ty))
            .chain(
                postings
                    .uncertain
                    .iter()
                    .filter_map(|&number| self.packages.get(postings.package_id(number)))
                    .flat_map(|p| p.files.iter().map(PathBuf::as_path)),
            )
            .chain(postings.local_types())
            .map(path_key)
            .collect()
    }
}

struct PostingsWorker {
    queue: Option<Sender<PostingsJob>>,
    probe_queue: Option<Sender<ProbeJob>>,
    signal: Sender<()>,
    wake: Receiver<()>,
}

pub(super) fn recv_ready<T>(receiver: &Receiver<T>) -> bool {
    let mut select = Select::new();
    select.recv(receiver);
    select.try_ready().is_ok()
}

pub(super) fn send_ready<T>(sender: &Sender<T>) -> bool {
    let mut select = Select::new();
    select.send(sender);
    select.try_ready().is_ok()
}

pub(super) struct JobResponse<T> {
    result: Option<Sender<T>>,
    wake: Sender<()>,
}

impl<T> JobResponse<T> {
    pub(super) fn new(wake: Sender<()>) -> (Self, Receiver<T>) {
        let (sender, receiver) = bounded(1);
        (
            Self {
                result: Some(sender),
                wake,
            },
            receiver,
        )
    }

    pub(super) fn send(&mut self, result: T) {
        if let Some(sender) = self.result.take() {
            let _ = sender.try_send(result);
        }
    }
}

impl<T> Drop for JobResponse<T> {
    fn drop(&mut self) {
        // Publish the result or disconnect before waking the event loop.
        drop(self.result.take());
        let _ = self.wake.try_send(());
    }
}

impl Default for PostingsWorker {
    fn default() -> Self {
        let (signal, wake) = bounded(1);
        Self {
            queue: None,
            probe_queue: None,
            signal,
            wake,
        }
    }
}

impl PostingsWorker {
    fn queue(&mut self) -> Result<&Sender<PostingsJob>> {
        if self.queue.is_none() {
            let (queue, jobs) = bounded::<PostingsJob>(1);
            let signal = self.signal.clone();
            thread::Builder::new()
                .name("go-type-postings".into())
                .spawn(move || {
                    while let Ok(job) = jobs.recv() {
                        let _ = signal.try_send(());
                        let _ = catch_unwind(AssertUnwindSafe(|| job.run()));
                    }
                })
                .context("starting Go type postings worker")?;
            self.queue = Some(queue);
        }
        Ok(self.queue.as_ref().unwrap())
    }

    fn probe_queue(&mut self) -> Result<&Sender<ProbeJob>> {
        if self.probe_queue.is_none() {
            let (queue, jobs) = bounded::<ProbeJob>(1);
            let signal = self.signal.clone();
            thread::Builder::new()
                .name("go-type-spellings".into())
                .spawn(move || {
                    while let Ok(job) = jobs.recv() {
                        let _ = signal.try_send(());
                        let _ = catch_unwind(AssertUnwindSafe(|| job.run()));
                    }
                })
                .context("starting Go type spellings worker")?;
            self.probe_queue = Some(queue);
        }
        Ok(self.probe_queue.as_ref().unwrap())
    }
}

struct PostingsJob {
    workspace: Arc<Workspace>,
    packages: Arc<PackageSummaries>,
    files: Arc<FileSpellings>,
    cancelled: Arc<AtomicBool>,
    done: JobResponse<PostingsResult>,
}

struct PostingsResult {
    index: TypePostings,
    duration: Duration,
    finished: Instant,
}

impl PostingsJob {
    fn run(mut self) {
        let started = Instant::now();
        let index = TypePostings::build(
            &self.workspace,
            &self.packages,
            &self.files,
            &self.cancelled,
        );
        let duration = started.elapsed();
        // Release the read-only snapshots before the main loop resumes writing.
        drop(self.packages);
        drop(self.files);
        if let Some(index) = index
            && !self.cancelled.load(Relaxed)
        {
            self.done.send(PostingsResult {
                index,
                duration,
                finished: Instant::now(),
            });
        }
    }
}

struct PendingPostings {
    workspace: Arc<Workspace>,
    job: Option<PostingsJob>,
    result: Receiver<PostingsResult>,
    cancelled: Arc<AtomicBool>,
}

impl PendingPostings {
    fn new(
        workspace: Arc<Workspace>,
        packages: Arc<PackageSummaries>,
        files: Arc<FileSpellings>,
        wake: Sender<()>,
    ) -> Self {
        let (done, result) = JobResponse::new(wake);
        let cancelled = Arc::new(AtomicBool::new(false));
        Self {
            job: Some(PostingsJob {
                workspace: workspace.clone(),
                packages,
                files,
                cancelled: cancelled.clone(),
                done,
            }),
            workspace,
            result,
            cancelled,
        }
    }

    fn ready(&self, worker: &PostingsWorker) -> bool {
        if self.job.is_some() {
            return worker.queue.as_ref().is_none_or(send_ready);
        }
        recv_ready(&self.result)
    }

    fn poll(&mut self, worker: &mut PostingsWorker) -> Result<Option<PostingsResult>> {
        if let Some(job) = self.job.take() {
            match worker.queue()?.try_send(job) {
                Ok(()) => {}
                Err(TrySendError::Full(job)) => self.job = Some(job),
                Err(TrySendError::Disconnected(_)) => {
                    anyhow::bail!("Go type postings worker exited")
                }
            }
            return Ok(None);
        }
        match self.result.try_recv() {
            Ok(result) => Ok(Some(result)),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => {
                anyhow::bail!("Go type postings worker dropped its result")
            }
        }
    }
}

impl Drop for PendingPostings {
    fn drop(&mut self) {
        self.cancelled.store(true, Relaxed);
    }
}

impl TypePostings {
    fn build(
        workspace: &Workspace,
        packages: &PackageSummaries,
        files: &FileSpellings,
        cancelled: &AtomicBool,
    ) -> Option<Self> {
        let index = match DensePostings::build(workspace, packages, files, cancelled) {
            Ok(index) => PostingsIndex::Compact(index),
            Err(BuildError::Width) => PostingsIndex::Wide(
                DensePostings::build(workspace, packages, files, cancelled).ok()?,
            ),
            Err(BuildError::Cancelled) => return None,
        };
        Some(Self {
            disk_proofs: Arc::default(),
            generation: 0,
            index,
        })
    }

    pub(in crate::semantic) fn generation(&self) -> u64 {
        self.generation
    }

    fn report_layout(&mut self, include_tests: bool) {
        self.generation = NEXT_POSTINGS_GENERATION.fetch_add(1, Relaxed);
        let owner_bytes = size_of::<Self>() + 2 * size_of::<usize>();
        match &self.index {
            PostingsIndex::Compact(index) => {
                index.report_layout(self.generation, include_tests, owner_bytes)
            }
            PostingsIndex::Wide(index) => {
                index.report_layout(self.generation, include_tests, owner_bytes)
            }
        }
    }

    #[cfg(test)]
    fn has_receiver_method(&self, name: &str) -> bool {
        match &self.index {
            PostingsIndex::Compact(index) => index
                .matching(&index.receivers, name, None)
                .next()
                .is_some(),
            PostingsIndex::Wide(index) => index
                .matching(&index.receivers, name, None)
                .next()
                .is_some(),
        }
    }
}

#[derive(Default)]
pub(super) struct CandidateTypes {
    pub(super) names: HashSet<String>,
    pub(super) files: HashSet<PathBuf>,
}

pub(super) struct CandidatePackages {
    pub(super) key: PackageProbeKey,
    pub(super) eligible: HashSet<String>,
    pub(super) types: HashMap<String, CandidateTypes>,
}

impl CandidatePackages {
    pub(super) fn new(key: PackageProbeKey) -> Self {
        Self {
            key,
            eligible: HashSet::new(),
            types: HashMap::new(),
        }
    }

    pub(super) fn collect(
        &mut self,
        workspace: &Workspace,
        index: &TypePostings,
        groups: &[usize],
    ) {
        match &index.index {
            PostingsIndex::Compact(index) => self.collect_index(workspace, index, groups),
            PostingsIndex::Wide(index) => self.collect_index(workspace, index, groups),
        }
    }

    fn collect_index<W: IndexWidth>(
        &mut self,
        workspace: &Workspace,
        index: &DensePostings<W>,
        groups: &[usize],
    ) {
        let in_group = |number| {
            workspace
                .package(index.package_id(number))
                .is_some_and(|p| groups.iter().any(|group| p.groups().contains(group)))
        };
        let in_scope = |number| {
            in_group(number)
                && match &self.key {
                    PackageProbeKey::InterfaceContract {
                        private_owner: Some(owner),
                        ..
                    } => workspace
                        .package(index.package_id(number))
                        .is_some_and(|p| p.private_name_owner() == owner),
                    _ => true,
                }
        };
        self.eligible = index
            .uncertain
            .iter()
            .copied()
            .filter(|&number| in_scope(number))
            .map(|number| index.package_id(number).to_owned())
            .collect();
        let mut seeds = Vec::new();
        match &self.key {
            PackageProbeKey::Implementations(shapes) => {
                // Select the rarest required shape among this group's packages.
                let anchor = match shapes.as_slice() {
                    [shape] => Some(shape),
                    _ => shapes.iter().min_by_key(|shape| {
                        let mut seen = HashSet::new();
                        index
                            .shape_matches(shape)
                            .map(|ty| index.type_package(ty))
                            .filter(|&package| seen.insert(package) && in_group(package))
                            .count()
                    }),
                };
                if let Some(anchor) = anchor {
                    seeds.extend(index.shape_matches(anchor));
                }
            }
            PackageProbeKey::Interface(shapes) => {
                for shape in shapes {
                    seeds.extend(index.interface_shape_matches(shape));
                }
            }
            PackageProbeKey::InterfaceMethod(name) => {
                seeds.extend(index.matching(&index.interfaces, name, None));
                if name == "Error" {
                    seeds.extend(index.implicit_error.iter().copied());
                }
            }
            PackageProbeKey::InterfaceContract { shape, .. } => {
                seeds.extend(index.interface_shape_matches(shape));
            }
        }
        seeds.extend(index.unknown_seeds());
        let filter_types = matches!(
            self.key,
            PackageProbeKey::Implementations(_) | PackageProbeKey::InterfaceContract { .. }
        );
        for ty in index.inherited(
            seeds
                .into_iter()
                .filter(|&ty| in_group(index.type_package(ty))),
        ) {
            let package = index.type_package(ty);
            if !in_scope(package) {
                continue;
            }
            let id = index.package_id(package);
            if filter_types {
                let mut files = index.files(ty);
                if let Some(first) = files.next() {
                    let types = self.types.entry(id.to_owned()).or_default();
                    types.names.insert(index.type_name(ty).to_owned());
                    types.files.insert(first.to_owned());
                    types.files.extend(files.map(Path::to_owned));
                }
            } else {
                self.eligible.insert(id.to_owned());
            }
        }
        for id in &self.eligible {
            self.types.remove(id);
        }
        self.eligible.extend(self.types.keys().cloned());
    }
}
