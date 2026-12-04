use std::collections::{HashMap, HashSet};
use std::mem;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::thread;
use std::time::Instant;

use anyhow::{Context, Result, anyhow, ensure};
use crossbeam_channel::{Receiver, Sender, TryRecvError, TrySendError, bounded};
use lsp_types::Position;

use super::candidates::{JobResponse, TypePostings, recv_ready, send_ready};
use super::{
    ChangedImplementationFile, ImplementationCache, ImplementationSearch, Location, QueryKey,
};
use crate::go_environment::GoEnvironment;
use crate::semantic::index::{CachedNavigationText, ImplementationRead, IndexedSourceRevision};
use crate::semantic::shared_disk::{SharedDiskCache, defer_stub_writes};
use crate::semantic::source::check_cancelled;
use crate::semantic::{Engine, EngineState, GraphChanges, QueryProgress, SemanticTask};
use crate::telemetry;
use crate::workspace::{Workspace, path_key};

#[cfg(test)]
mod tests;

#[derive(Default)]
pub(in crate::semantic) struct ImplementationWorker {
    queue: Option<Sender<Job>>,
    postings_revision: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct ImplementationRevision {
    pub(in crate::semantic) graph_and_source: (u64, u64),
    postings: u64,
}

struct Job {
    input: WorkerInput,
    cancelled: Arc<AtomicBool>,
    needs_postings: Arc<AtomicBool>,
    postings: Receiver<Arc<TypePostings>>,
    result: JobResponse<Result<WorkerOutput>>,
    wake: Sender<()>,
    context: Option<telemetry::Context>,
}

struct WorkerInput {
    path: PathBuf,
    key: QueryKey,
    contract_group: Option<usize>,
    roots: Vec<PathBuf>,
    environment: GoEnvironment,
    workspace: Arc<Workspace>,
    shared_disk: Arc<SharedDiskCache>,
    documents: HashMap<PathBuf, IndexedSourceRevision>,
    new_documents: HashSet<PathBuf>,
    cache: ImplementationCache,
    graph_revision: u64,
}

struct WorkerOutput {
    matches: Vec<Location>,
    observed: Arc<HashMap<PathBuf, CachedNavigationText>>,
    complete: bool,
    cache: ImplementationCache,
    disk_stats: telemetry::SharedDiskStats,
}

pub(crate) struct ImplementationRequest {
    path: PathBuf,
    key: QueryKey,
    contract_group: Option<usize>,
    revision: ImplementationRevision,
    cancelled: Arc<AtomicBool>,
    needs_postings: Arc<AtomicBool>,
    postings: Option<Sender<Arc<TypePostings>>>,
    result: Option<Receiver<Result<WorkerOutput>>>,
    matches: Vec<Location>,
    observed: Arc<HashMap<PathBuf, CachedNavigationText>>,
}

#[derive(Clone)]
pub(in crate::semantic) struct InterfaceContracts {
    pub(in crate::semantic) methods: Vec<Location>,
    pub(in crate::semantic) observed: Arc<HashMap<PathBuf, CachedNavigationText>>,
}

pub(in crate::semantic) struct InterfaceContractRequest(ImplementationRequest);

impl Engine {
    pub(crate) fn implementation_revision(&self) -> ImplementationRevision {
        ImplementationRevision {
            graph_and_source: (
                self.state.completion_graph_generation,
                self.state.completion_source_generation,
            ),
            postings: self.implementation_worker.postings_revision,
        }
    }

    pub(crate) fn implementation_request(
        &mut self,
        path: &Path,
        position: Position,
    ) -> Result<QueryProgress<Vec<Location>, ImplementationRequest>> {
        if path.extension().is_none_or(|extension| extension != "go") {
            return Ok(QueryProgress::Ready(Vec::new()));
        }
        self.include_tests = true;
        match self.state.snapshot(true).active_graph(true) {
            QueryProgress::Ready(_) => {}
            QueryProgress::Pending(load) => return Ok(QueryProgress::Pending(load)),
            QueryProgress::Searching(task) => match task {},
        }
        let key = (path_key(path), position, None);
        if let Some(cached) = self.implementation_cache.results.get(&key) {
            return Ok(QueryProgress::Ready(cached.clone()));
        }

        Ok(QueryProgress::Searching(
            self.implementation_task(path, key, None),
        ))
    }

    pub(in crate::semantic) fn interface_contract_request(
        &self,
        path: &Path,
        position: Position,
        group: usize,
    ) -> Result<QueryProgress<InterfaceContracts, InterfaceContractRequest>> {
        match self.state.workspace.as_ref() {
            Some(workspace)
                if workspace.includes_tests()
                    && workspace.total_load_failure().is_none()
                    && matches!(self.state.graph_changes, GraphChanges::Clean) => {}
            _ => return Ok(QueryProgress::Pending(self.workspace_load())),
        }
        let key = (path_key(path), position, group);
        if let Some(cached) = self.implementation_cache.contracts.get(&key) {
            return Ok(QueryProgress::Ready(cached.clone()));
        }
        Ok(QueryProgress::Searching(InterfaceContractRequest(
            self.implementation_task(path, (key.0, position, None), Some(group)),
        )))
    }

    pub(in crate::semantic) fn invalidate_interface_contracts(&mut self, changed: &[PathBuf]) {
        if changed.is_empty() {
            self.implementation_cache.contracts.clear();
            return;
        }
        // An in-flight job can still hold these postings after the cache is cleared.
        self.implementation_worker.postings_revision += 1;
        self.implementation_cache.clear();
        for key in changed {
            self.state.disk_index.remove(key);
            self.state.navigation_texts.remove(key);
            self.implementation_sources.invalidate(key);
        }
    }

    fn implementation_task(
        &self,
        path: &Path,
        key: QueryKey,
        contract_group: Option<usize>,
    ) -> ImplementationRequest {
        ImplementationRequest {
            path: path.to_owned(),
            key,
            contract_group,
            revision: self.implementation_revision(),
            cancelled: Arc::default(),
            needs_postings: Arc::default(),
            postings: None,
            result: None,
            matches: Vec::new(),
            observed: Arc::default(),
        }
    }
}

impl ImplementationWorker {
    fn available(&self) -> bool {
        self.queue.as_ref().is_none_or(send_ready)
    }

    fn submit(&mut self, job: Job) -> Result<()> {
        if self.queue.is_none() {
            let (queue, jobs) = bounded::<Job>(2);
            thread::Builder::new()
                .name("go-implementation".into())
                .spawn(move || {
                    while let Ok(mut job) = jobs.recv() {
                        // The main loop may have another request waiting for a queue slot.
                        let _ = job.wake.try_send(());
                        let result = telemetry::with_context(job.context, || {
                            catch_unwind(AssertUnwindSafe(|| {
                                job.input.run(&job.cancelled, || {
                                    if job.postings.is_empty() {
                                        job.needs_postings.store(true, Relaxed);
                                        let _ = job.wake.try_send(());
                                    }
                                    Ok(job.postings.recv()?)
                                })
                            }))
                            .unwrap_or_else(|_| Err(anyhow!("Go implementation worker panicked")))
                        });
                        job.result.send(result);
                    }
                })
                .context("starting Go implementation worker")?;
            self.queue = Some(queue);
        }
        match self.queue.as_ref().unwrap().try_send(job) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => {
                Err(anyhow!("Go implementation worker queue unavailable"))
            }
            Err(TrySendError::Disconnected(_)) => {
                self.queue = None;
                Err(anyhow!("Go implementation worker exited"))
            }
        }
    }
}

impl SemanticTask<Vec<Location>> for ImplementationRequest {
    fn ready(&self, engine: &Engine) -> bool {
        if self.revision != engine.implementation_revision() {
            return true;
        }
        if let Some(result) = &self.result {
            return recv_ready(result)
                || (self.postings.is_some()
                    && self.needs_postings.load(Relaxed)
                    && engine.implementation_sources.idle_ready());
        }
        engine.implementation_worker.available()
    }

    fn requires_current_graph(&self) -> bool {
        true
    }

    fn advance(&mut self, engine: &mut Engine) -> Result<bool> {
        ensure!(
            self.revision == engine.implementation_revision(),
            super::StaleImplementation
        );
        if let Some(result) = &self.result {
            let output = match result.try_recv() {
                Ok(Ok(output)) => output,
                Ok(Err(error)) => {
                    if let Some(changed) = error.downcast_ref::<ChangedImplementationFile>() {
                        engine.invalidate_interface_contracts(std::slice::from_ref(&changed.0));
                    }
                    return Err(error);
                }
                Err(TryRecvError::Empty) => {
                    if self.postings.is_some() && self.needs_postings.load(Relaxed) {
                        if let Some(postings) = engine.implementation_sources.postings() {
                            let _ = self.postings.take().unwrap().try_send(postings);
                        } else {
                            engine.advance_implementation_index()?;
                        }
                    }
                    return Ok(false);
                }
                Err(TryRecvError::Disconnected) => {
                    engine.implementation_worker.queue = None;
                    return Err(anyhow!("Go implementation worker dropped a result"));
                }
            };
            self.matches = output.matches;
            self.observed = output.observed;
            telemetry::merge_shared_disk_stats(output.disk_stats);
            // A file can become readable again without a watcher event.
            if !output.complete {
                return Ok(true);
            }
            let cache = &mut engine.implementation_cache;
            if cache.packages.len() + output.cache.packages.len() > 32 {
                cache.packages.clear();
            }
            cache.packages.extend(output.cache.packages);
            cache.interfaces.extend(output.cache.interfaces);
            if let Some(group) = self.contract_group {
                // Avoid retaining a large dependency proof across requests.
                if self.observed.len() <= 4096 {
                    if cache.contracts.len() >= 32 {
                        cache.contracts.clear();
                    }
                    cache.contracts.insert(
                        (self.key.0.clone(), self.key.1, group),
                        InterfaceContracts {
                            methods: self.matches.clone(),
                            observed: self.observed.clone(),
                        },
                    );
                }
            } else {
                cache.remember(self.key.clone(), self.matches.clone());
            }
            return Ok(true);
        }

        let state = &engine.state;
        let input = WorkerInput {
            path: self.path.clone(),
            key: self.key.clone(),
            contract_group: self.contract_group,
            roots: state.roots.clone(),
            environment: state.environment.clone(),
            workspace: state
                .workspace
                .clone()
                .context("implementation needs a workspace")?,
            shared_disk: state.shared_disk.clone(),
            documents: state
                .documents
                .iter()
                .map(|(key, source)| (key.clone(), source.revision()))
                .collect(),
            new_documents: state.new_documents.clone(),
            cache: ImplementationCache {
                results: HashMap::new(),
                packages: engine.implementation_cache.packages.clone(),
                interfaces: engine.implementation_cache.interfaces.clone(),
                contracts: HashMap::new(),
            },
            graph_revision: self.revision.graph_and_source.0,
        };
        let wake = engine.implementation_sources.signal();
        let (sender, receiver) = JobResponse::new(wake.clone());
        let (postings_sender, postings_receiver) = bounded(1);
        if let Some(postings) = engine.implementation_sources.postings() {
            let _ = postings_sender.try_send(postings);
        } else {
            self.postings = Some(postings_sender);
        }
        engine.implementation_worker.submit(Job {
            input,
            cancelled: self.cancelled.clone(),
            needs_postings: self.needs_postings.clone(),
            postings: postings_receiver,
            result: sender,
            wake,
            context: telemetry::context(),
        })?;
        self.result = Some(receiver);
        Ok(false)
    }

    fn finish(mut self) -> Vec<Location> {
        mem::take(&mut self.matches)
    }
}

impl Drop for ImplementationRequest {
    fn drop(&mut self) {
        self.cancelled.store(true, Relaxed);
    }
}

impl SemanticTask<InterfaceContracts> for InterfaceContractRequest {
    fn ready(&self, engine: &Engine) -> bool {
        self.0.ready(engine)
    }

    fn requires_current_graph(&self) -> bool {
        true
    }

    fn advance(&mut self, engine: &mut Engine) -> Result<bool> {
        self.0.advance(engine)
    }

    fn finish(mut self) -> InterfaceContracts {
        InterfaceContracts {
            methods: mem::take(&mut self.0.matches),
            observed: mem::take(&mut self.0.observed),
        }
    }
}

impl WorkerInput {
    fn run(
        mut self,
        cancelled: &AtomicBool,
        postings: impl FnOnce() -> Result<Arc<TypePostings>>,
    ) -> Result<WorkerOutput> {
        check_cancelled(cancelled)?;
        let _deferred_writes = defer_stub_writes();
        let mut state = EngineState::new(self.roots, self.environment, self.shared_disk);
        state.workspace = Some(self.workspace.clone());
        state.graph_changes = GraphChanges::Clean;
        state.completion_graph_generation = self.graph_revision;
        state.documents = self
            .documents
            .into_iter()
            .map(|(key, revision)| (key, revision.into_indexed()))
            .collect();
        state.new_documents = self.new_documents;
        let mut snapshot = state.snapshot(true).with_completion_cancelled(cancelled);
        let root = snapshot.root();
        let new_documents = snapshot.new_documents();
        let mut resolver = snapshot.resolver(&self.workspace);
        resolver.memoize_implementation();
        let mut read = ImplementationRead::default();
        if self.contract_group.is_some() {
            read.track_disk_observations();
        }
        resolver.indexes.attach_implementation_read(&mut read);
        let start = Instant::now();
        let prepared = if let Some(group) = self.contract_group {
            ImplementationSearch::prepare_interface_contract(
                &self.path,
                self.key,
                group,
                new_documents,
                &mut resolver,
            )?
            .map(QueryProgress::Searching)
        } else {
            ImplementationSearch::prepare(
                &self.path,
                self.key,
                root,
                new_documents,
                &mut resolver,
                &self.cache,
            )?
        }
        .unwrap_or_else(|| QueryProgress::Ready(Vec::new()));
        let matches = match prepared {
            QueryProgress::Ready(matches) => {
                resolver.indexes.detach_implementation_read(&mut read);
                matches
            }
            QueryProgress::Pending(_) => unreachable!("worker has the test package view"),
            QueryProgress::Searching(mut search) => {
                search.record_preparation(start.elapsed());
                if search.package_filter.is_some() {
                    let postings = postings()?;
                    resolver
                        .indexes
                        .set_implementation_probe_sources(postings.disk_proofs.clone())?;
                    search.select_packages(&self.workspace, &postings, &mut self.cache);
                }
                while !search.advance_exact(&mut resolver, &mut self.cache)? {
                    check_cancelled(cancelled)?;
                }
                resolver.indexes.detach_implementation_read(&mut read);
                search.report(&read);
                search.matches
            }
        };
        check_cancelled(cancelled)?;
        Ok(WorkerOutput {
            matches,
            observed: self
                .contract_group
                .map_or_else(Arc::default, |_| Arc::new(read.disk_observations())),
            complete: read.is_complete(),
            cache: self.cache,
            disk_stats: telemetry::take_shared_disk_stats(),
        })
    }
}
