use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use anyhow::{Context, Result};

use super::ReferenceCandidate;
use crate::semantic::index::{IndexedSource, draft_package};
use crate::semantic::source::check_cancelled;
use crate::workspace::{Package, Workspace, path_key};

#[derive(Clone, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct ReferenceScope {
    pub(super) owner: String,
    pub(super) exported: bool,
    pub(super) transitive: bool,
    pub(super) group: Option<usize>,
}

pub(super) struct CandidateInput {
    workspace: Arc<Workspace>,
    overlays: Arc<OverlayTopology>,
    scopes: Vec<ReferenceScope>,
}

type DraftGroup = (PathBuf, String);

#[derive(Default)]
pub(super) struct OverlayTopology {
    importers: HashMap<String, Vec<String>>,
    drafts: HashMap<DraftGroup, Vec<PathBuf>>,
}

#[derive(Clone)]
pub(super) struct CandidateList {
    pub(super) files: Arc<[Arc<ReferenceCandidate>]>,
    pub(super) package_count: usize,
    dependencies: Arc<CandidateDependencies>,
}

#[derive(Default)]
struct CandidateDependencies {
    importer_targets: HashSet<String>,
    draft_groups: HashSet<DraftGroup>,
}

impl OverlayTopology {
    pub(super) fn capture(
        workspace: &Workspace,
        documents: &HashMap<PathBuf, IndexedSource>,
        new_documents: &HashSet<PathBuf>,
    ) -> Self {
        let mut topology = Self::default();
        for (key, source) in documents {
            let from = if let Some(from) = workspace.package_of_file(&source.path) {
                from
            } else if new_documents.contains(key)
                && let Some(from) = draft_package(workspace, source)
            {
                topology
                    .drafts
                    .entry(draft_group(from))
                    .or_default()
                    .push(source.path.clone());
                from
            } else {
                continue;
            };
            if !workspace.is_project_package(from) {
                continue;
            }
            for import in source.imports.iter() {
                // Installed edges already take part in the candidate walk.
                if let Some(target) = workspace.resolve_import(from, &import.path)
                    && !workspace
                        .direct_importers(target)
                        .any(|package| package.id() == from.id())
                {
                    topology
                        .importers
                        .entry(target.id().to_owned())
                        .or_default()
                        .push(from.id().to_owned());
                }
            }
        }
        for importers in topology.importers.values_mut() {
            importers.sort_unstable();
            importers.dedup();
        }
        for files in topology.drafts.values_mut() {
            files.sort_unstable();
        }
        topology
    }
}

impl CandidateList {
    pub(super) fn same_scope_inputs(
        &self,
        previous: &OverlayTopology,
        next: &OverlayTopology,
    ) -> bool {
        // An edge to a target outside the walk cannot grow its frontier.
        self.dependencies
            .importer_targets
            .iter()
            .all(|target| previous.importers.get(target) == next.importers.get(target))
            && self
                .dependencies
                .draft_groups
                .iter()
                .all(|group| previous.drafts.get(group) == next.drafts.get(group))
    }
}

fn draft_group(package: &Package) -> DraftGroup {
    let (directory, name) = package.directory_and_name();
    (directory.to_owned(), name.to_owned())
}

impl CandidateInput {
    pub(super) fn new(
        workspace: Arc<Workspace>,
        overlays: Arc<OverlayTopology>,
        scopes: Vec<ReferenceScope>,
    ) -> Self {
        Self {
            workspace,
            overlays,
            scopes,
        }
    }

    pub(super) fn run(self, cancelled: &AtomicBool) -> Result<CandidateList> {
        check_cancelled(cancelled)?;
        let workspace = &self.workspace;
        let mut dependencies = CandidateDependencies::default();
        let mut walks = BTreeMap::<_, Vec<_>>::new();
        for scope in &self.scopes {
            walks
                .entry((scope.exported, scope.transitive, scope.group))
                .or_default()
                .push(scope.owner.as_str());
        }
        let mut packages = BTreeMap::new();
        for ((exported, transitive, group), owners) in walks {
            for package in self.packages(
                &owners,
                exported,
                transitive,
                group,
                &mut dependencies,
                cancelled,
            )? {
                packages.insert(package.id(), package);
            }
        }
        let package_count = packages.len();
        let group = self.scopes.iter().find_map(|scope| scope.group);
        let mut candidates = BTreeMap::new();
        for view in packages.into_values() {
            let draft = draft_group(view);
            let extra = self
                .overlays
                .drafts
                .get(&draft)
                .into_iter()
                .flatten()
                .map(PathBuf::as_path);
            for path in workspace.package_files(view).chain(extra) {
                check_cancelled(cancelled)?;
                let package = workspace
                    .package_of_file(path)
                    .filter(|package| {
                        group.is_none_or(|group| workspace.package_in_group(package, group))
                    })
                    .unwrap_or(view);
                candidates
                    .entry(path_key(path))
                    .and_modify(|entry: &mut (&Path, &Package)| {
                        if group.is_some_and(|group| {
                            workspace.package_in_group(package, group)
                                && !workspace.package_in_group(entry.1, group)
                        }) {
                            *entry = (path, package);
                        }
                    })
                    .or_insert((path, package));
            }
            dependencies.draft_groups.insert(draft);
        }
        let mut files = Vec::with_capacity(candidates.len());
        for (key, (path, package)) in candidates {
            check_cancelled(cancelled)?;
            files.push(Arc::new(ReferenceCandidate {
                key,
                path: path.to_owned(),
                package_id: package.id().to_owned(),
                priority: 2,
            }));
        }
        Ok(CandidateList {
            files: files.into(),
            package_count,
            dependencies: Arc::new(dependencies),
        })
    }

    fn packages<'w>(
        &'w self,
        owners: &[&str],
        exported: bool,
        transitive: bool,
        group: Option<usize>,
        dependencies: &mut CandidateDependencies,
        cancelled: &AtomicBool,
    ) -> Result<Vec<&'w Package>> {
        let workspace = &self.workspace;
        let in_group = |package: &Package| {
            group.is_none_or(|group| workspace.package_in_group(package, group))
        };
        let mut queue = Vec::new();
        let mut seen = HashSet::new();
        for owner in owners {
            check_cancelled(cancelled)?;
            let owner = workspace
                .package(owner)
                .context("reference owner package is unavailable")?;
            for package in std::iter::once(owner).chain(workspace.same_package_variants(owner)) {
                if in_group(package) && seen.insert(package.id()) {
                    queue.push(package);
                }
            }
        }
        if exported {
            let seeds = queue.len();
            let mut next = 0;
            while next < if transitive { queue.len() } else { seeds } {
                check_cancelled(cancelled)?;
                let package = queue[next];
                next += 1;
                dependencies
                    .importer_targets
                    .insert(package.id().to_owned());
                for importer in workspace.direct_importers(package).chain(
                    self.overlays
                        .importers
                        .get(package.id())
                        .into_iter()
                        .flatten()
                        .filter_map(|id| workspace.package(id)),
                ) {
                    check_cancelled(cancelled)?;
                    if in_group(importer) && seen.insert(importer.id()) {
                        queue.push(importer);
                    }
                }
            }
        }
        queue.retain(|package| workspace.is_project_package(package));
        Ok(queue)
    }
}
