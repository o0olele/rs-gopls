use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Context, Result, ensure};
use lsp_types::{Position, Range};
use tree_sitter::Node;

use super::implementation::{InterfaceContractRequest, InterfaceContracts};
use super::index::{
    CachedNavigationText, DiagnosticObservations, IndexReader, NavigationText, active_package,
    draft_package,
};
use super::navigation_trace::{
    NavigationKind, NavigationProbe, active, file_sample, record, sample, verification,
};
use super::package_index::PackageLookup;
use super::query::{QueryProgress, SemanticTask};
use super::resolver::{Resolver, is_exported};
use super::shared_disk::{PreparedDeclarations, SharedDiskCache};
use super::source::{ReferenceQuery, Source, is_declaration_name, node_text};
use super::{Engine, StaleImplementation};
use crate::scope::{is_interface_method_name, reference_binding};
use crate::workspace::{Package, Workspace, path_key};

mod candidates;
mod large_file;
#[cfg(test)]
mod tests;
mod worker;

use candidates::{CandidateInput, CandidateList, OverlayTopology, ReferenceScope};
pub(super) use large_file::contains_spelling;
use large_file::{AnchorWork, CandidateDiscovery, CandidateWork, ReferenceWorkerSnapshot};
use worker::{BATCH_SIZE, DISCOVERY_FILES_PER_JOB, PendingWork, Work, WorkOutput};
pub(super) use worker::{DependencySource, ReferenceDependencies, ReferenceWorker};

const PREFILTER_CHUNK_BYTES: usize = 32 * 1024;
const LARGE_FILE_BYTES: usize = 128 * 1024;

pub(crate) struct ReferenceSearch {
    origin: ReferenceAnchor,
    anchor: Option<ReferenceAnchor>,
    plan: Option<ReferencePlan>,
    target: Option<Arc<ReferenceTarget>>,
    files: Vec<Arc<ReferenceCandidate>>,
    next_file: usize,
    deferred: VecDeque<Arc<ReferenceCandidate>>,
    processing_deferred: bool,
    matches: Vec<(PathBuf, Range)>,
    verified: BTreeMap<PathBuf, (PathBuf, Vec<Range>)>,
    verified_count: usize,
    work: Option<PendingWork>,
    contracts: Option<(usize, InterfaceContractRequest)>,
    searched_contracts: bool,
    source_revision: u64,
    observations: Arc<ReferenceObservations>,
    snapshot: Option<Arc<ReferenceWorkerSnapshot>>,
    disk_retries: usize,
}

#[derive(Default)]
pub(super) struct ReferenceObservations {
    files: Mutex<ObservedFiles>,
    package_lookups: Mutex<ReferencePackageLookups>,
}

type ReferencePackageLookups =
    HashMap<String, HashMap<PackageLookup<String>, Arc<Mutex<ReferencePackageMatch>>>>;

#[derive(Default)]
pub(super) enum ReferencePackageMatch {
    #[default]
    Pending,
    Missing,
    Found(PathBuf),
}

#[derive(Default)]
struct ObservedFiles {
    files: HashMap<PathBuf, Option<CachedNavigationText>>,
    directories: DiagnosticObservations,
    changed: HashSet<PathBuf>,
}

impl ReferenceObservations {
    pub(super) fn package_lookup(
        &self,
        package: &Package,
        lookup: PackageLookup<&str>,
    ) -> Arc<Mutex<ReferencePackageMatch>> {
        self.package_lookups
            .lock()
            .unwrap()
            .entry(package.id().to_owned())
            .or_default()
            .entry(lookup.into_owned())
            .or_default()
            .clone()
    }

    pub(super) fn remember(&self, key: &Path, text: Option<&NavigationText>) {
        self.remember_proof(key, text.map(NavigationText::downgrade));
    }

    pub(super) fn remember_declarations(&self, key: &Path, source: &PreparedDeclarations) {
        let proof = source
            .text
            .as_ref()
            .map(NavigationText::downgrade)
            .or_else(|| source.ticket.clone().map(CachedNavigationText::from_ticket));
        self.remember_proof(key, proof);
    }

    fn remember_proof(&self, key: &Path, text: Option<CachedNavigationText>) {
        let mut observed = self.files.lock().unwrap();
        if let Some(previous) = observed.files.get(key) {
            let matches = match (previous, &text) {
                (Some(previous), Some(text)) => previous
                    .read_ticket()
                    .zip(text.read_ticket())
                    .is_some_and(|(previous, text)| previous.same_revision(text)),
                (None, None) => true,
                _ => false,
            };
            if !matches {
                observed.changed.insert(key.to_owned());
            }
        } else {
            observed.files.insert(key.to_owned(), text);
        }
    }

    fn remember_contracts(&self, proofs: &HashMap<PathBuf, CachedNavigationText>) {
        let mut observed = self.files.lock().unwrap();
        for (key, proof) in proofs {
            if let Some(previous) = observed.files.get(key) {
                let same = previous.as_ref().is_some_and(|previous| {
                    previous
                        .read_ticket()
                        .zip(proof.read_ticket())
                        .is_some_and(|(previous, proof)| previous.same_revision(proof))
                });
                if !same {
                    observed.changed.insert(key.clone());
                }
            } else {
                observed.files.insert(key.clone(), Some(proof.clone()));
            }
        }
    }

    pub(super) fn cached_text(
        &self,
        cache: &SharedDiskCache,
        path: &Path,
        key: &Path,
    ) -> Option<NavigationText> {
        let observed = {
            let mut observed = self.files.lock().unwrap();
            if let Some(text) = observed
                .files
                .get(key)
                .and_then(Option::as_ref)
                .and_then(CachedNavigationText::upgrade)
            {
                return Some(text);
            }
            observed
                .directories
                .observe(path, cache.generation(), false)
        };
        let text = match observed {
            Some((observation, generation)) => {
                cache.cached_read_observed(key, observation, Some(generation))
            }
            None => cache.cached_read(path, key),
        }?;
        self.remember(key, Some(&text));
        Some(text)
    }

    fn changed(&self) -> bool {
        !self.files.lock().unwrap().changed.is_empty()
    }

    pub(super) fn mark_changed(&self, key: &Path) {
        self.files.lock().unwrap().changed.insert(key.to_owned());
    }

    fn changed_paths(&self) -> Vec<PathBuf> {
        let observed = self.files.lock().unwrap();
        let mut current = DiagnosticObservations::default();
        let mut changed = observed.changed.clone();
        for (key, text) in &observed.files {
            if !text.as_ref().map_or_else(
                || {
                    std::fs::metadata(key)
                        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
                },
                |text| {
                    text.matches_disk(
                        key,
                        current
                            .observe(key, 0, false)
                            .map(|(observation, _)| observation),
                    )
                },
            ) {
                changed.insert(key.clone());
            }
        }
        changed.into_iter().collect()
    }
}

#[derive(Clone)]
struct ReferenceAnchor {
    key: PathBuf,
    path: PathBuf,
    position: Position,
    include_declaration: bool,
}

#[derive(Clone)]
struct ReferenceTarget {
    spelling: String,
    path: PathBuf,
    range: Range,
    related: HashMap<PathBuf, HashSet<Range>>,
    include_declaration: bool,
    direct_import: Option<String>,
    container: Option<String>,
}

struct ReferencePlan {
    target: ReferenceTarget,
    scopes: Vec<ReferenceScope>,
    declaration: PathBuf,
    contract_group: Option<usize>,
}

fn package_in_reference_group<'w>(
    workspace: &'w Workspace,
    package: &'w Package,
    key: &Path,
    group: usize,
) -> Option<&'w Package> {
    if workspace.package_in_group(package, group) {
        return Some(package);
    }
    workspace
        .package_in_group_by_import(group, package.import_path())
        .filter(|view| {
            workspace
                .package_files(view)
                .any(|file| path_key(file) == key)
        })
}

#[derive(Default)]
struct ReferenceOwner {
    member: bool,
    top_level: bool,
    container: Option<String>,
    concrete_method: bool,
}

#[derive(Default)]
pub(super) struct ReferenceCandidates {
    revisions: Option<(u64, u64)>,
    overlays: Arc<OverlayTopology>,
    scopes: HashMap<Vec<ReferenceScope>, CandidateList>,
    total_files: usize,
}

impl ReferenceCandidates {
    fn refresh(
        &mut self,
        graph_revision: u64,
        declaration_revision: u64,
        indexes: &IndexReader<'_>,
        new_documents: &HashSet<PathBuf>,
    ) {
        let revisions = (graph_revision, declaration_revision);
        if self.revisions == Some(revisions) {
            return;
        }
        let next = OverlayTopology::capture(indexes.workspace, indexes.documents, new_documents);
        if self
            .revisions
            .is_some_and(|(graph, _)| graph == graph_revision)
        {
            self.scopes
                .retain(|_, list| list.same_scope_inputs(&self.overlays, &next));
        } else {
            self.scopes.clear();
        }
        self.total_files = self.scopes.values().map(|list| list.files.len()).sum();
        self.overlays = Arc::new(next);
        self.revisions = Some(revisions);
    }

    fn get(&self, scopes: &[ReferenceScope]) -> Option<CandidateList> {
        self.scopes.get(scopes).cloned()
    }

    fn insert(&mut self, scopes: &[ReferenceScope], candidates: CandidateList) {
        const MAX_CACHED_FILES: usize = 8192;
        const MAX_CACHED_SCOPES: usize = 16;
        if candidates.files.len() > MAX_CACHED_FILES || self.scopes.contains_key(scopes) {
            return;
        }
        if self.total_files + candidates.files.len() > MAX_CACHED_FILES
            || self.scopes.len() >= MAX_CACHED_SCOPES
        {
            self.scopes.clear();
            self.total_files = 0;
        }
        self.total_files += candidates.files.len();
        self.scopes.insert(scopes.to_vec(), candidates);
    }
}

#[derive(Clone)]
struct ReferenceCandidate {
    key: PathBuf,
    path: PathBuf,
    package_id: String,
    priority: u8,
}

impl Engine {
    pub(crate) fn references(
        &mut self,
        path: &Path,
        position: Position,
        include_declaration: bool,
    ) -> Result<QueryProgress<Vec<(PathBuf, Range)>, ReferenceSearch>> {
        let probe = active(NavigationKind::References);
        let probe = probe.as_deref();
        let _exec = sample(probe, |counts| &mut counts.exec);
        let key = path_key(path);
        let source_revision = self.state.completion_source_generation;
        let mut snapshot = self.state.snapshot(self.include_tests);
        let load = match snapshot.active_graph(true) {
            QueryProgress::Ready(_) => None,
            QueryProgress::Pending(load) => Some(load),
            QueryProgress::Searching(task) => match task {},
        };
        if let Some(source) = snapshot.docs().get(&key) {
            if source.text.len() < LARGE_FILE_BYTES || load.is_some() {
                let Some(reference) = source.reference_at(position) else {
                    return Ok(QueryProgress::Ready(Vec::new()));
                };
                if let Some(locations) =
                    local_references(source, reference, include_declaration, probe, None)
                {
                    return Ok(QueryProgress::Ready(locations));
                }
            }
        } else {
            if path.extension().is_none_or(|extension| extension != "go") {
                return Ok(QueryProgress::Ready(Vec::new()));
            }
            // A small local search can succeed even before a graph is installed.
            if load.is_some()
                && std::fs::metadata(path)
                    .is_ok_and(|metadata| metadata.len() < LARGE_FILE_BYTES as u64)
                && let Some(document) = snapshot.navigation_document(path, probe)?
            {
                let source = document.indexed();
                let Some(reference) = source.reference_at(position) else {
                    return Ok(QueryProgress::Ready(Vec::new()));
                };
                if let Some(locations) =
                    local_references(source, reference, include_declaration, probe, None)
                {
                    return Ok(QueryProgress::Ready(locations));
                }
            }
        }

        self.include_tests = true;
        if let Some(load) = load {
            record(probe, |counts| counts.workspace_wait());
            return Ok(QueryProgress::Pending(load));
        }
        Ok(QueryProgress::Searching(ReferenceSearch::new(
            ReferenceAnchor {
                key,
                path: path.to_owned(),
                position,
                include_declaration,
            },
            source_revision,
            0,
        )))
    }
}

impl ReferenceSearch {
    fn new(origin: ReferenceAnchor, source_revision: u64, disk_retries: usize) -> Self {
        Self {
            anchor: Some(origin.clone()),
            origin,
            plan: None,
            target: None,
            files: Vec::new(),
            next_file: 0,
            deferred: VecDeque::new(),
            processing_deferred: false,
            matches: Vec::new(),
            verified: BTreeMap::new(),
            verified_count: 0,
            work: None,
            contracts: None,
            searched_contracts: false,
            source_revision,
            observations: Arc::default(),
            snapshot: None,
            disk_retries,
        }
    }
}

impl SemanticTask<Vec<(PathBuf, Range)>> for ReferenceSearch {
    fn ready(&self, engine: &Engine) -> bool {
        if self.source_revision != engine.state.completion_source_generation {
            return true;
        }
        if let Some((_, contracts)) = &self.contracts {
            return contracts.ready(engine);
        }
        if self
            .plan
            .as_ref()
            .is_some_and(|plan| plan.contract_group.is_some())
            && engine.has_pending_open_parses()
        {
            return false;
        }
        self.work
            .as_ref()
            .is_none_or(|work| work.ready(&engine.reference_worker))
    }

    fn requires_current_graph(&self) -> bool {
        true
    }

    fn discard(&mut self, _code: lsp_server::ErrorCode) {
        self.work = None;
        self.contracts = None;
    }

    fn advance(&mut self, engine: &mut Engine) -> Result<bool> {
        let probe = active(NavigationKind::References);
        let probe = probe.as_deref();
        let _exec = sample(probe, |counts| &mut counts.exec);
        let started = Instant::now();
        record(probe, |counts| counts.batches += 1);
        let result = match self.step(engine, probe) {
            Ok(false) => Ok(false),
            Ok(true) => {
                let changed = self.observations.changed_paths();
                if changed.is_empty() {
                    Ok(true)
                } else {
                    self.retry_changed_sources(engine, &changed)
                }
            }
            Err(error)
                if error.is::<StaleImplementation>()
                    && self.searched_contracts
                    && self.source_revision == engine.state.completion_source_generation =>
            {
                // The contract worker already invalidated the changed file.
                self.retry_changed_sources(engine, &[])
            }
            Err(error) => Err(error),
        };
        record(probe, |counts| {
            counts.matches_count = self.matches.len() + self.verified_count;
            counts.reference_max_step = counts.reference_max_step.max(started.elapsed());
        });
        result
    }

    fn finish(mut self) -> Vec<(PathBuf, Range)> {
        self.matches.reserve(self.verified_count);
        for (path, ranges) in self.verified.into_values() {
            self.matches
                .extend(ranges.into_iter().map(|range| (path.clone(), range)));
        }
        self.matches
    }
}

impl ReferenceSearch {
    fn retry_changed_sources(&mut self, engine: &mut Engine, changed: &[PathBuf]) -> Result<bool> {
        ensure!(
            self.disk_retries < 2,
            "disk sources kept changing during reference search"
        );
        if self.searched_contracts {
            engine.invalidate_interface_contracts(changed);
        }
        *self = Self::new(
            self.origin.clone(),
            self.source_revision,
            self.disk_retries + 1,
        );
        Ok(false)
    }

    fn step(&mut self, engine: &mut Engine, probe: Option<&NavigationProbe>) -> Result<bool> {
        ensure!(
            self.source_revision == engine.state.completion_source_generation,
            "sources changed during reference search"
        );
        if let Some((_, contracts)) = &mut self.contracts {
            let done = contracts.advance(engine)?;
            if !done {
                return Ok(false);
            }
            let (group, contracts) = self.contracts.take().unwrap();
            self.install_contracts(engine, group, contracts.finish())?;
            return Ok(self.observations.changed());
        }
        if let Some(plan) = &mut self.plan
            && let Some(group) = plan.contract_group
        {
            if engine.has_pending_open_parses() {
                return Ok(false);
            }
            plan.contract_group = None;
            self.searched_contracts = true;
            // The anchor can have run while an unrelated contract overlay was
            // still parsing. Capture verification inputs after it is ready.
            self.snapshot = None;
            match engine.interface_contract_request(
                &plan.declaration,
                plan.target.range.start,
                group,
            )? {
                QueryProgress::Ready(contracts) => {
                    self.install_contracts(engine, group, contracts)?
                }
                QueryProgress::Searching(contracts) => self.contracts = Some((group, contracts)),
                QueryProgress::Pending(_) => {
                    anyhow::bail!("workspace changed during interface contract discovery")
                }
            }
            return Ok(self.observations.changed());
        }
        let outputs = if let Some(work) = &mut self.work {
            let Some(outputs) = work.poll(&mut engine.reference_worker)? else {
                return Ok(false);
            };
            self.work = None;
            Some(outputs)
        } else {
            None
        };
        let cache = &mut engine.reference_candidates;
        let graph_revision = engine.state.completion_graph_generation;
        let declaration_revision = engine.state.declaration_generation;
        let graph = engine
            .state
            .workspace
            .as_ref()
            .context("reference search needs a workspace")?
            .clone();
        let mut snapshot = engine.state.snapshot(engine.include_tests);
        let new_documents = snapshot.new_documents();
        let workspace = snapshot
            .workspace()
            .context("reference search needs a workspace")?;
        ensure!(
            matches!(snapshot.active_graph(false), QueryProgress::Ready(_)),
            "workspace changed during reference search"
        );
        let root = snapshot.root();
        let mut resolver = snapshot.resolver(workspace);
        resolver.indexes.navigation = probe;
        let worker_snapshot = self
            .snapshot
            .get_or_insert_with(|| {
                ReferenceWorkerSnapshot::capture(
                    graph.clone(),
                    &resolver.indexes,
                    new_documents,
                    root,
                    self.observations.clone(),
                )
            })
            .clone();
        if let Some(outputs) = outputs {
            let verifies = self.install_work(&mut resolver, cache, outputs)?;
            if self.observations.changed() {
                return Ok(true);
            }
            if !verifies.is_empty() {
                self.work = Some(PendingWork::new(verifies));
                return Ok(false);
            }
        }
        if let Some(anchor) = self.anchor.clone() {
            self.work = Some(PendingWork::new([Work::Anchor(AnchorWork {
                snapshot: worker_snapshot,
                anchor,
            })]));
            return Ok(false);
        }
        if let Some(plan) = &self.plan {
            if plan.contract_group.is_some() {
                return Ok(false);
            }
            cache.refresh(
                graph_revision,
                declaration_revision,
                &resolver.indexes,
                new_documents,
            );
            if let Some(candidates) = cache.get(&plan.scopes) {
                self.install_candidates(candidates, probe);
                record(probe, |counts| counts.reference_scope_cache_hit = true);
            } else {
                let input = CandidateInput::new(graph, cache.overlays.clone(), plan.scopes.clone());
                self.work = Some(PendingWork::new([Work::Candidates(input)]));
                return Ok(false);
            }
        }
        let Some(target) = &self.target else {
            return Ok(true);
        };

        let batch = if self.next_file == self.files.len() {
            self.processing_deferred = true;
            self.deferred
                .drain(..self.deferred.len().min(BATCH_SIZE))
                .collect()
        } else {
            let end = (self.next_file + BATCH_SIZE).min(self.files.len());
            let batch = &self.files[self.next_file..end];
            let same_priority =
                batch.partition_point(|candidate| candidate.priority == batch[0].priority);
            self.next_file += same_priority;
            record(probe, |counts| counts.processed_files += same_priority);
            batch[..same_priority].to_vec()
        };
        if batch.is_empty() {
            return Ok(true);
        }
        let work = batch.chunks(DISCOVERY_FILES_PER_JOB).map(|candidates| {
            Work::Discover(
                candidates
                    .iter()
                    .map(|candidate| CandidateDiscovery {
                        snapshot: worker_snapshot.clone(),
                        candidate: candidate.clone(),
                        target: target.clone(),
                    })
                    .collect(),
            )
        });
        self.work = Some(PendingWork::new(work));
        Ok(false)
    }

    fn install_work(
        &mut self,
        resolver: &mut Resolver<'_, '_>,
        cache: &mut ReferenceCandidates,
        outputs: Vec<WorkOutput>,
    ) -> Result<Vec<Work>> {
        let probe = resolver.indexes.navigation;
        let mut discovered = Vec::new();
        for output in outputs {
            match output {
                WorkOutput::Candidates(candidates) => {
                    let plan = self.plan.as_ref().expect("prepared reference scope");
                    cache.insert(&plan.scopes, candidates.clone());
                    self.install_candidates(candidates, probe);
                }
                WorkOutput::Discovered(scans) => {
                    for scan in scans {
                        record(probe, |counts| {
                            counts.add_reference_verification(scan.counts.clone())
                        });
                        // Skipped files are observed by discovery and revalidated
                        // before completion. Only publish text for verified files.
                        if !scan.should_verify {
                            continue;
                        }
                        let candidate = &scan.input.candidate;
                        if scan.text.as_ref().is_some_and(|text| {
                            !resolver
                                .indexes
                                .shared_disk
                                .validates_read(&candidate.path, text)
                        }) {
                            self.observations.mark_changed(&candidate.key);
                            continue;
                        }
                        if let Some(text) = &scan.text {
                            resolver
                                .indexes
                                .navigation_texts
                                .insert(candidate.key.clone(), text.downgrade());
                        }
                        if !self.processing_deferred
                            && candidate.priority == 2
                            && scan.input.target.container.is_some()
                            && !scan.has_container
                        {
                            // Retain only the file identity while later container
                            // hits run. The second pass checks the current ticket
                            // and reuses resident text and token postings.
                            self.deferred.push_back(candidate.clone());
                        } else {
                            discovered.push(scan);
                        }
                    }
                }
                WorkOutput::Verified(result) => {
                    record(probe, |counts| {
                        counts.add_reference_verification(result.counts)
                    });
                    let key = &result.candidate.key;
                    let prepared = result.source;
                    let source = prepared
                        .as_ref()
                        .map(|source| source.clone().into_indexed());
                    if result.changed
                        || (result.missing && result.candidate.path.is_file())
                        || prepared.is_some_and(|source| {
                            !resolver
                                .indexes
                                .install_reference_source(key.clone(), source)
                        })
                    {
                        self.observations.mark_changed(key);
                    } else if !result.matches.is_empty() {
                        let source = source
                            .as_ref()
                            .or_else(|| resolver.indexes.documents.get(key))
                            .context("missing verified reference source")?;
                        let mut ranges: Vec<_> = result
                            .matches
                            .into_iter()
                            .map(|range| source.byte_range(range))
                            .collect();
                        ranges.sort_unstable_by_key(|range| (range.start, range.end));
                        ranges.dedup();
                        self.verified_count += ranges.len();
                        self.verified
                            .insert(key.clone(), (source.path.clone(), ranges));
                    }
                }
                WorkOutput::Anchor(result) => {
                    record(probe, |counts| {
                        counts.reference_target = result.counts.reference_target;
                        counts.add_reference_verification(result.counts);
                    });
                    let anchor = self.anchor.as_ref().expect("reference anchor");
                    if (result.missing && anchor.path.is_file())
                        || result.source.is_some_and(|source| {
                            !resolver
                                .indexes
                                .install_reference_source(anchor.key.clone(), source)
                        })
                    {
                        self.observations.mark_changed(&anchor.key);
                        continue;
                    }
                    self.install_anchor(result.anchor);
                }
            }
        }
        Ok(discovered
            .into_iter()
            .map(|discovery| Work::Verify(CandidateWork { discovery }))
            .collect())
    }

    fn install_anchor(&mut self, result: AnchorResult) {
        self.anchor = None;
        match result {
            AnchorResult::Local(locations) => self.matches = locations,
            AnchorResult::Plan(plan) => self.plan = Some(plan),
        }
    }

    fn install_contracts(
        &mut self,
        engine: &Engine,
        group: usize,
        contracts: InterfaceContracts,
    ) -> Result<()> {
        let Some(workspace) = engine.state.workspace.as_ref() else {
            anyhow::bail!("workspace changed during interface contract discovery");
        };
        let plan = self.plan.as_mut().expect("prepared reference target");
        self.observations.remember_contracts(&contracts.observed);
        let exported = is_exported(&plan.target.spelling);
        for (file, range) in contracts.methods {
            let key = path_key(&file);
            if key == plan.target.path && range == plan.target.range {
                continue;
            }
            let Some(package) = workspace
                .package_of_file(&file)
                .or_else(|| {
                    engine
                        .state
                        .documents
                        .get(&key)
                        .and_then(|source| draft_package(workspace, source))
                })
                .and_then(|package| package_in_reference_group(workspace, package, &key, group))
            else {
                continue;
            };
            plan.target.related.entry(key).or_default().insert(range);
            plan.scopes.push(ReferenceScope {
                owner: package.id().to_owned(),
                exported,
                transitive: exported,
                group: Some(group),
            });
        }
        plan.scopes.sort_unstable();
        plan.scopes.dedup();
        if !plan.target.related.is_empty() {
            // A caller can mention any related interface, so the original
            // receiver name no longer predicts where verification will hit.
            plan.target.container = None;
        }
        Ok(())
    }

    fn install_candidates(&mut self, candidates: CandidateList, probe: Option<&NavigationProbe>) {
        let plan = self.plan.take().expect("prepared reference scope");
        record(probe, |counts| {
            counts.candidate_packages = candidates.package_count;
            counts.candidate_files = candidates.files.len();
        });
        if plan.target.include_declaration
            && candidates
                .files
                .binary_search_by(|candidate| candidate.key.cmp(&plan.target.path))
                .is_err()
        {
            self.matches
                .push((plan.declaration.clone(), plan.target.range));
        }
        let mut declaration_directories: HashSet<_> = plan
            .target
            .related
            .keys()
            .filter_map(|path| path.parent())
            .collect();
        declaration_directories.extend(plan.target.path.parent());
        let owners: HashSet<_> = plan
            .scopes
            .iter()
            .map(|scope| scope.owner.as_str())
            .collect();
        self.files = candidates
            .files
            .iter()
            .map(|candidate| {
                let priority = if candidate.key == plan.target.path {
                    0
                } else if owners.contains(candidate.package_id.as_str())
                    || candidate
                        .key
                        .parent()
                        .is_some_and(|dir| declaration_directories.contains(dir))
                {
                    1
                } else {
                    2
                };
                Arc::new(ReferenceCandidate {
                    priority,
                    ..candidate.as_ref().clone()
                })
            })
            .collect();
        self.files.sort_by_key(|candidate| candidate.priority);
        self.target = Some(Arc::new(plan.target));
    }
}

enum AnchorResult {
    Local(Vec<(PathBuf, Range)>),
    Plan(ReferencePlan),
}

impl ReferenceAnchor {
    fn plan(
        &self,
        resolver: &mut Resolver<'_, '_>,
        source: &Source,
        root: &Path,
        new_documents: &HashSet<PathBuf>,
    ) -> Result<AnchorResult> {
        let Some(reference) = source.reference_at(self.position) else {
            return Ok(AnchorResult::Local(Vec::new()));
        };
        let probe = resolver.indexes.navigation;
        if let Some(locations) = local_references(
            source,
            reference,
            self.include_declaration,
            probe,
            resolver.indexes.cancelled,
        ) {
            return Ok(AnchorResult::Local(locations));
        }
        let Some(from) = active_package(resolver.workspace, source, new_documents) else {
            return Ok(AnchorResult::Local(Vec::new()));
        };
        Ok(
            match resolver.reference_search(
                from,
                source,
                reference,
                root,
                self.include_declaration,
            )? {
                Some(plan) => AnchorResult::Plan(plan),
                None => AnchorResult::Local(Vec::new()),
            },
        )
    }
}

fn local_references(
    source: &Source,
    reference: ReferenceQuery<'_>,
    include_declaration: bool,
    probe: Option<&NavigationProbe>,
    cancelled: Option<&AtomicBool>,
) -> Option<Vec<(PathBuf, Range)>> {
    let ReferenceQuery::Name(name) = reference else {
        return None;
    };
    if is_interface_method_name(name) {
        return None;
    }
    let declaration = reference_binding(name, &source.text)?;
    let scope = local_reference_scope(declaration)?;
    let _file = file_sample(probe, &source.path);
    let _verify = verification(probe);
    let mut locations = Vec::new();
    let mut offsets_checked = 0;
    source.for_each_name_cancellable(scope, node_text(declaration, &source.text), cancelled, |candidate| {
        offsets_checked += 1;
        if (include_declaration || candidate != declaration)
            && matches!(source.reference_from_leaf(candidate, candidate.start_byte()), Some(ReferenceQuery::Name(node)) if node == candidate)
            && reference_binding(candidate, &source.text) == Some(declaration)
        {
            locations.push((source.path.clone(), source.range(candidate)));
        }
    });
    record(probe, |counts| {
        counts.reference_target = "local";
        counts.candidate_files = 1;
        counts.ident_offsets_checked += offsets_checked;
        counts.matches_count = locations.len();
    });
    Some(locations)
}

fn local_reference_scope(declaration: Node<'_>) -> Option<Node<'_>> {
    let type_parameter = declaration
        .parent()
        .is_some_and(|node| node.kind() == "type_parameter_declaration");
    let mut cursor = declaration.parent();
    while let Some(node) = cursor {
        match node.kind() {
            "function_declaration" | "method_declaration" | "func_literal" => return Some(node),
            "type_spec" | "type_alias" if type_parameter => return Some(node),
            _ => cursor = node.parent(),
        }
    }
    None
}

impl<'w> Resolver<'w, '_> {
    fn reference_search(
        &mut self,
        from: &'w Package,
        source: &Source,
        reference: ReferenceQuery<'_>,
        root: &Path,
        include_declaration: bool,
    ) -> Result<Option<ReferencePlan>> {
        let spelling = node_text(reference.name(), &source.text);
        // The file scan used to enumerate only identifier nodes with this
        // exact spelling. Resolve implicit names here as before: their
        // canonical declaration may be an import path with different text.
        if spelling == "_"
            || !spelling
                .chars()
                .next()
                .is_some_and(|ch| ch.is_alphabetic() || ch == '_')
        {
            return Ok(None);
        }
        let Some((target, target_range)) =
            self.reference_location(from, source, reference, root)?
        else {
            return Ok(None);
        };
        let probe = self.indexes.navigation;
        record(probe, |counts| {
            counts.reference_target = match counts.definition_route {
                "builtin" => "builtin",
                "member" => "member",
                _ if reference.name().parent().is_some_and(|parent| {
                    matches!(
                        parent.kind(),
                        "method_declaration" | "method_elem" | "field_declaration"
                    )
                }) && is_declaration_name(reference.name()) =>
                {
                    "member"
                }
                _ => "package_symbol",
            };
        });
        let target_key = path_key(&target);
        let Some(owner) = self.workspace.package_of_file(&target).or_else(|| {
            self.indexes
                .documents
                .get(&target_key)
                .and_then(|source| draft_package(self.workspace, source))
        }) else {
            return Ok(None);
        };
        let reference_owner = self.reference_owner(&target, target_range)?;
        let contract_group = reference_owner.concrete_method.then(|| {
            self.workspace
                .group_for_path(&source.path)
                .unwrap_or_else(|| from.group_id())
        });
        let owner = contract_group
            .and_then(|group| package_in_reference_group(self.workspace, owner, &target_key, group))
            .unwrap_or(owner);
        let transitive = is_exported(spelling) && reference_owner.member;
        let direct_import = (is_exported(spelling) && reference_owner.top_level)
            .then(|| owner.import_path().to_owned());
        record(probe, |counts| {
            if transitive {
                counts.reference_target = "member";
            }
        });
        Ok(Some(ReferencePlan {
            target: ReferenceTarget {
                spelling: spelling.to_owned(),
                path: target_key,
                range: target_range,
                related: HashMap::new(),
                include_declaration,
                direct_import,
                container: reference_owner
                    .container
                    .or_else(|| (!owner.name().is_empty()).then(|| owner.name().to_owned())),
            },
            scopes: vec![ReferenceScope {
                owner: owner.id().to_owned(),
                exported: is_exported(spelling),
                transitive,
                group: None,
            }],
            declaration: target,
            contract_group,
        }))
    }

    fn reference_owner(&mut self, path: &Path, range: Range) -> Result<ReferenceOwner> {
        let Some(source) = self.indexes.reference_source(path)? else {
            return Ok(ReferenceOwner::default());
        };
        let source = source.as_ref();
        let Some(mut node) = source.reference_at(range.start).map(ReferenceQuery::name) else {
            return Ok(ReferenceOwner::default());
        };
        let concrete_method = node.parent().is_some_and(|parent| {
            parent.kind() == "method_declaration"
                && parent.child_by_field_name("name") == Some(node)
                && source.range(node) == range
        });
        let mut declaration = is_declaration_name(node);
        let mut member = false;
        while let Some(owner) = node.parent() {
            match owner.kind() {
                "method_declaration" => {
                    let container = owner
                        .child_by_field_name("receiver")
                        .and_then(|receiver| receiver.named_child(0))
                        .and_then(|parameter| parameter.child_by_field_name("type"))
                        .and_then(|receiver| {
                            let mut cursor = receiver;
                            loop {
                                match cursor.kind() {
                                    "type_identifier" => {
                                        return Some(node_text(cursor, &source.text).to_owned());
                                    }
                                    "pointer_type" | "generic_type" => {
                                        cursor = cursor.named_child(0)?
                                    }
                                    _ => return None,
                                }
                            }
                        });
                    return Ok(ReferenceOwner {
                        member: true,
                        container,
                        concrete_method,
                        ..ReferenceOwner::default()
                    });
                }
                "method_elem" | "field_declaration" => member = true,
                "function_declaration" | "var_spec" | "const_spec" => {
                    return Ok(ReferenceOwner {
                        member,
                        top_level: declaration && !member,
                        ..ReferenceOwner::default()
                    });
                }
                "type_spec" | "type_alias" => {
                    let container = member
                        .then(|| owner.child_by_field_name("name"))
                        .flatten()
                        .map(|name| node_text(name, &source.text).to_owned());
                    return Ok(ReferenceOwner {
                        member,
                        top_level: declaration && !member,
                        container,
                        ..ReferenceOwner::default()
                    });
                }
                "function_type" | "func_literal" | "import_spec" => declaration = false,
                "source_file" => break,
                _ => {}
            }
            node = owner;
        }
        Ok(ReferenceOwner {
            member,
            ..ReferenceOwner::default()
        })
    }
}
