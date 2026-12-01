use std::sync::atomic::AtomicU64;

use tree_sitter::Tree;

use super::super::interface_probe::interface_spellings_cancellable;
use super::*;
use crate::semantic::{
    index::overlay_revision,
    shared_disk::{FileObservation, TextAdmission},
    source::check_cancelled,
};

pub(super) const PROBE_BATCH_FILES: usize = 16;
static NEXT_BATCH_ID: AtomicU64 = AtomicU64::new(1);

pub(super) struct ProbeBatch {
    workspace: Arc<Workspace>,
    graph_generation: u64,
    disk_generation: u64,
    packages: Vec<(String, PackageSpellings)>,
    files: Vec<ProbeInput>,
    shared_disk: Arc<SharedDiskCache>,
}

struct ProbeInput {
    path: PathBuf,
    key: PathBuf,
    source: ProbeSource,
}

enum ProbeSource {
    Disk {
        fingerprint: Option<u64>,
        admission: TextAdmission,
    },
    Overlay {
        revision: (u64, u64),
        text: Arc<String>,
        tree: Tree,
    },
    PendingOverlay((u64, u64)),
}

pub(super) struct ProbeJob {
    batch_id: u64,
    files: Vec<ProbeInput>,
    shared_disk: Arc<SharedDiskCache>,
    pub(super) cancelled: Arc<AtomicBool>,
    queued: Instant,
    done: JobResponse<ProbeResult>,
}

struct ProbeResult {
    files: Vec<ProbedFile>,
    duration: Duration,
    finished: Instant,
}

pub(super) struct ProbedFile {
    path: PathBuf,
    key: PathBuf,
    revision: ProbeRevision,
    spellings: Option<Arc<InterfaceSpellings>>,
    disk_bytes: Option<usize>,
    disk_proof: Option<CachedNavigationText>,
}

pub(super) fn scan_file(
    path: &Path,
    key: PathBuf,
    package: &Package,
    resolver: &Resolver<'_, '_>,
) -> Result<ProbedFile> {
    let cancelled = resolver.indexes.cancelled;
    let input = ProbeInput {
        path: path.to_owned(),
        source: ProbeSource::capture(&key, package, resolver),
        key,
    };
    let cache = resolver.indexes.shared_disk;
    let generation = cache.generation();
    let mut file = input.extract(cache, cancelled);
    if let Some(cancelled) = cancelled {
        check_cancelled(cancelled)?;
    }
    let invalidated = if cache.generation() == generation {
        Some(Vec::new())
    } else {
        cache.invalidated_since(generation)
    };
    if !file.current(resolver, invalidated.as_deref()) {
        // Uncertain files stay eligible for exact verification.
        file.spellings = None;
        file.disk_proof = None;
    }
    Ok(file)
}

enum ProbeRevision {
    Disk {
        fingerprint: Option<u64>,
        observation: Option<FileObservation>,
    },
    Overlay((u64, u64)),
}

pub(super) struct PendingProbe {
    batch_id: u64,
    workspace: Arc<Workspace>,
    graph_generation: u64,
    disk_generation: u64,
    packages: Vec<(String, PackageSpellings)>,
    cancelled: Arc<AtomicBool>,
    result: Receiver<ProbeResult>,
}

impl ProbeBatch {
    pub(super) fn capture(
        sources: &InterfaceSources,
        workspace: &Arc<Workspace>,
        graph_generation: u64,
        resolver: &Resolver<'_, '_>,
    ) -> Self {
        let disk_generation = resolver.indexes.shared_disk.generation();
        let mut packages = Vec::new();
        let mut files = Vec::new();
        let mut captured = HashSet::new();
        let mut remaining = PROBE_BATCH_FILES;
        for (i, id) in sources.pending.iter().enumerate() {
            let package = workspace.package(id).expect("active package");
            let partial = if i == 0 {
                sources.partial.as_ref()
            } else {
                None
            };
            let mut summary = partial.cloned().unwrap_or_else(|| PackageSpellings {
                files: resolver
                    .indexes
                    .files(package)
                    .iter()
                    .map(Path::to_owned)
                    .collect(),
                next: 0,
                load_error: package.load_error,
            });
            let end = (summary.next + remaining).min(summary.files.len());
            for path in &summary.files[summary.next..end] {
                let key = path_key(path);
                if !sources.files.contains_key(&key) && captured.insert(key.clone()) {
                    let source = ProbeSource::capture(&key, package, resolver);
                    files.push(ProbeInput {
                        path: path.clone(),
                        key,
                        source,
                    });
                }
            }
            remaining -= (end - summary.next).max(1);
            summary.next = end;
            packages.push((id.clone(), summary));
            if remaining == 0 {
                break;
            }
        }
        Self {
            workspace: workspace.clone(),
            graph_generation,
            disk_generation,
            packages,
            files,
            shared_disk: resolver.indexes.shared_disk.clone(),
        }
    }

    pub(super) fn submit(self, sources: &mut InterfaceSources) -> Result<()> {
        if self.files.is_empty() {
            sources.commit_probe_packages(self.packages);
            return Ok(());
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        let (done, result) = JobResponse::new(sources.signal());
        let batch_id = NEXT_BATCH_ID.fetch_add(1, Relaxed);
        let files = self.files.len();
        let queue = sources.worker.probe_queue()?;
        let job = ProbeJob {
            batch_id,
            files: self.files,
            shared_disk: self.shared_disk,
            cancelled: cancelled.clone(),
            queued: Instant::now(),
            done,
        };
        match queue.try_send(job) {
            Ok(()) => {
                telemetry::event!("postings_probe", {
                    "phase": "queued", "batch_id": batch_id, "files": files,
                    "packages": self.packages.len(), "include_tests": self.workspace.includes_tests(),
                });
                sources.probe = Some(PendingProbe {
                    batch_id,
                    workspace: self.workspace,
                    graph_generation: self.graph_generation,
                    disk_generation: self.disk_generation,
                    packages: self.packages,
                    cancelled,
                    result,
                });
            }
            Err(TrySendError::Full(_)) => {}
            Err(TrySendError::Disconnected(_)) => {
                sources.worker.probe_queue = None;
                anyhow::bail!("Go type spellings worker exited")
            }
        }
        Ok(())
    }
}

impl ProbeSource {
    fn capture(key: &Path, package: &Package, resolver: &Resolver<'_, '_>) -> Self {
        let indexes = &resolver.indexes;
        if let Some(open) = indexes.pending_documents.and_then(|docs| docs.get(key)) {
            return Self::PendingOverlay((open.open_generation, open.content_revision));
        }
        if let Some(document) = indexes.documents.get(key) {
            return Self::Overlay {
                revision: (document.open_generation, document.content_revision),
                text: document.text.clone(),
                tree: document.tree.clone(),
            };
        }
        // Exact navigation commonly follows a project scan. Keep those reads
        // under the usual text budget and let dependency scans borrow hot text.
        let admission = if resolver.workspace.is_project_source(package, key) {
            TextAdmission::Interactive
        } else {
            TextAdmission::Scan
        };
        Self::Disk {
            fingerprint: indexes.disk_index.get(key).map(|index| index.fingerprint),
            admission,
        }
    }
}

impl ProbeJob {
    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.files.len()
    }

    pub(super) fn run(mut self) {
        let started = Instant::now();
        let mut files = Vec::with_capacity(self.files.len());
        for input in self.files {
            if self.cancelled.load(Relaxed) {
                return;
            }
            files.push(input.extract(&self.shared_disk, Some(&self.cancelled)));
        }
        if self.cancelled.load(Relaxed) {
            return;
        }
        let finished = Instant::now();
        let duration = finished.duration_since(started);
        telemetry::event!("postings_probe", {
            "phase": "extracted", "batch_id": self.batch_id, "files": files.len(),
            "disk_reads": files.iter().filter(|file| file.disk_bytes.is_some()).count(),
            "queue_ms": telemetry::millis(started.duration_since(self.queued)),
            "extract_ms": telemetry::millis(duration),
        });
        self.done.send(ProbeResult {
            files,
            duration,
            finished,
        });
    }
}

impl ProbeInput {
    fn extract(self, shared_disk: &SharedDiskCache, cancelled: Option<&AtomicBool>) -> ProbedFile {
        let Self { path, key, source } = self;
        let uncancelled = AtomicBool::new(false);
        let scan_cancelled = cancelled.unwrap_or(&uncancelled);
        let mut disk_bytes = None;
        let mut disk_proof = None;
        let (revision, spellings) = match source {
            ProbeSource::Overlay {
                revision,
                text,
                tree,
            } => (
                ProbeRevision::Overlay(revision),
                InterfaceSpellings::for_overlay_cancellable(&text, &tree, scan_cancelled),
            ),
            // The open parser owns this syntax. Until it publishes, keep this
            // file on the uncertain candidate path for its captured revision.
            ProbeSource::PendingOverlay(revision) => (ProbeRevision::Overlay(revision), None),
            ProbeSource::Disk {
                fingerprint,
                admission,
            } => {
                if let Ok(Some(stub)) = shared_disk.load_file_stub(&path, None)
                    && let Some(ticket) = stub.ticket
                    && fingerprint.is_none_or(|expected| expected == stub.fingerprint)
                {
                    return ProbedFile {
                        path,
                        key,
                        revision: ProbeRevision::Disk {
                            fingerprint,
                            observation: Some(ticket.observation()),
                        },
                        spellings: stub.persistent_spellings,
                        disk_bytes: None,
                        disk_proof: Some(CachedNavigationText::from_ticket(ticket)),
                    };
                }
                let observation = FileObservation::read(&path).ok();
                let spellings = observation.and_then(|observation| {
                    let (text, produced) = shared_disk
                        .read_for_prefilter(
                            &path,
                            &key,
                            observation,
                            cancelled,
                            None,
                            admission,
                        )
                        .ok()??;
                    if produced {
                        disk_bytes = Some(text.text.len());
                    }
                    if fingerprint.is_some_and(|expected| {
                        text.read_ticket.as_ref().map(|ticket| ticket.fingerprint())
                            != Some(expected)
                    }) {
                        return None;
                    }
                    disk_proof = Some(text.downgrade());
                    interface_spellings_cancellable(&text.text, scan_cancelled)
                });
                (
                    ProbeRevision::Disk {
                        fingerprint,
                        observation,
                    },
                    spellings,
                )
            }
        };
        ProbedFile {
            path,
            key,
            revision,
            spellings: spellings.map(Arc::new),
            disk_bytes,
            disk_proof,
        }
    }
}

impl PendingProbe {
    pub(super) fn ready(&self) -> bool {
        recv_ready(&self.result)
    }

    pub(super) fn consume(
        &mut self,
        sources: &mut InterfaceSources,
        workspace: &Arc<Workspace>,
        graph_generation: u64,
        resolver: &Resolver<'_, '_>,
    ) -> Result<bool> {
        let result = match self.result.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return Ok(false),
            Err(TryRecvError::Disconnected) => {
                anyhow::bail!("Go type spellings worker dropped its result")
            }
        };
        let started = Instant::now();
        let shared_disk = resolver.indexes.shared_disk;
        let invalidated = if shared_disk.generation() == self.disk_generation {
            Some(Vec::new())
        } else {
            shared_disk.invalidated_since(self.disk_generation)
        };
        let current = self.graph_generation == graph_generation
            && Arc::ptr_eq(&self.workspace, workspace)
            && self.packages.iter().all(|(id, summary)| {
                let package = workspace.package(id).expect("captured package");
                // Graph identity covers disk selection. Only the draft suffix can
                // differ for the same selected package in the same graph.
                let captured = &summary.files[package.file_count()..];
                let drafts = resolver.indexes.drafts.get(&package.directory_and_name());
                captured.iter().eq(drafts.into_iter().flatten().copied())
            })
            && result
                .files
                .iter()
                .all(|file| file.current(resolver, invalidated.as_deref()));
        if !current {
            telemetry::event!("postings_probe", {
                "phase": "discarded", "batch_id": self.batch_id, "files": result.files.len(),
                "publish_wait_ms": telemetry::millis(started.duration_since(result.finished)),
            });
            return Ok(true);
        }

        let files = result.files.len();
        let mut disk_files = 0;
        sources.stats.add_duration(result.duration);
        for file in result.files {
            if matches!(file.revision, ProbeRevision::Disk { .. }) {
                disk_files += 1;
            }
            sources.install_probed_file(file);
        }
        #[cfg(test)]
        {
            sources.background_file_probes += files;
            sources.file_probes += disk_files;
        }
        let packages = self.packages.len();
        sources.commit_probe_packages(std::mem::take(&mut self.packages));
        telemetry::event!("postings_probe", {
            "phase": "published", "batch_id": self.batch_id, "files": files, "packages": packages,
            "disk_files": disk_files, "sync_files": 0,
            "include_tests": workspace.includes_tests(),
            "publish_wait_ms": telemetry::millis(started.duration_since(result.finished)),
            "publish_ms": telemetry::millis(started.elapsed()),
        });
        Ok(true)
    }
}

impl Drop for PendingProbe {
    fn drop(&mut self) {
        self.cancelled.store(true, Relaxed);
    }
}

impl ProbedFile {
    fn current(&self, resolver: &Resolver<'_, '_>, invalidated: Option<&[PathBuf]>) -> bool {
        let indexes = &resolver.indexes;
        let overlay = overlay_revision(&self.key, indexes.documents, indexes.pending_documents);
        match self.revision {
            ProbeRevision::Overlay(revision) => overlay == Some(revision),
            ProbeRevision::Disk {
                fingerprint,
                observation,
            } => {
                overlay.is_none()
                    && invalidated.is_some_and(|paths| !paths.contains(&self.key))
                    && fingerprint == indexes.disk_index.get(&self.key).map(|index| index.fingerprint)
                    // Recheck metadata only. Source bytes and spellings are produced
                    // by the worker, even when the shared disk cache already has them.
                    && observation == FileObservation::read(&self.path).ok()
            }
        }
    }
}

impl InterfaceSources {
    pub(super) fn install_probed_file(&mut self, file: ProbedFile) {
        if let ProbeRevision::Disk { observation, .. } = file.revision {
            self.disk_stamps
                .insert(file.key.clone(), observation.map(|value| value.stamp));
        }
        if let Some(bytes) = file.disk_bytes {
            self.stats.read(bytes);
        }
        if let Some(proof) = file.disk_proof {
            Arc::make_mut(&mut self.disk_proofs).insert(file.key.clone(), proof);
        }
        Arc::make_mut(&mut self.files).insert(file.key, file.spellings);
    }

    fn commit_probe_packages(&mut self, packages: Vec<(String, PackageSpellings)>) {
        for (id, summary) in packages {
            if summary.next == summary.files.len() {
                let completed = self.pending.pop_front();
                debug_assert_eq!(completed.as_ref(), Some(&id));
                Arc::make_mut(&mut self.packages).insert(id, Arc::new(summary));
                self.partial = None;
            } else {
                self.partial = Some(summary);
            }
        }
    }
}
