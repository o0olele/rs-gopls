#[cfg(test)]
use std::collections::BTreeMap;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, Metadata};
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, OnceLock, atomic::AtomicBool};
use std::time::{Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::Deserialize;

use crate::go_environment::GoEnvironment;
use crate::workspace_roots::{folder_groups, use_module_auto};

mod capacity;
mod graph;
mod inputs;
mod load_trace;
mod process;
mod stub_context;
use capacity::RetainedGraphCapacity;
pub(crate) use capacity::{StorageCapacity, trace_storage_capacity};
use graph::{Directories, FileBuilder, Files, NameId, Names, PackageId};
pub(crate) use graph::{FileId, PackageFiles};
use inputs::PackageInputs;
pub(crate) use load_trace::{CommandTrace, LoadTrace};
pub(crate) use process::{CancelToken, check_load_cancelled, command_output};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WorkspaceLoad {
    pub generation: u64,
    pub include_tests: bool,
}

impl WorkspaceLoad {
    pub(crate) fn covers(self, other: Self) -> bool {
        self.generation == other.generation && (self.include_tests || !other.include_tests)
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) enum PackageErrorKind {
    Direct,
    Dependency,
    Group,
}

/// Source positions use Go's one-based lines and byte columns.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) struct PackageLoadError {
    pub group_id: usize,
    pub import_path: String,
    pub package_id: Option<String>,
    pub package_dir: Option<PathBuf>,
    pub package_name: String,
    pub for_test: String,
    pub kind: PackageErrorKind,
    pub message: String,
    pub import_stack: Vec<String>,
    pub path: Option<PathBuf>,
    pub line: Option<u32>,
    pub column: Option<u32>,
}

pub struct Package {
    number: PackageId,
    id: Arc<str>,
    raw_import_path: Arc<str>,
    raw_for_test: Option<Arc<str>>,
    import_path: Arc<str>,
    name: Arc<str>,
    files: Box<[FileId]>,
    pub(crate) load_error: bool,
    directory: Arc<Path>,
    import_map: Box<[(NameId, Option<PackageId>)]>,
    for_test: Option<Arc<str>>,
    external: bool,
    groups: Vec<usize>,
    standard: bool,
    module_path: Option<Arc<str>>,
    direct_dependency: bool,
}

pub struct Workspace {
    environment: GoEnvironment,
    rename_inputs: Option<Result<PackageInputs, String>>,
    roots: Vec<PathBuf>,
    module_paths: Vec<String>,
    package_errors: Vec<PackageLoadError>,
    group_scopes: Vec<GroupScope>,
    group_imports: Vec<Box<[(NameId, PackageId)]>>,
    stub_contexts: Vec<Option<stub_context::Context>>,
    packages: Vec<Package>,
    package_order: Box<[PackageId]>,
    names: Names,
    files: Files,
    importers: Vec<Box<[PackageId]>>,
    diagnostic_observed_at: Instant,
    load_started_at: SystemTime,
    includes_tests: bool,
    sdk_root: OnceLock<PathBuf>,
    builtin_source: OnceLock<Result<PathBuf, String>>,
    retained_capacity: RetainedGraphCapacity,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct DiagnosticFileStamp {
    modified: Option<SystemTime>,
    len: u64,
}

impl DiagnosticFileStamp {
    pub(crate) fn new(modified: Option<SystemTime>, len: u64) -> Self {
        Self { modified, len }
    }

    pub(crate) fn revision_parts(&self) -> (Option<SystemTime>, u64) {
        (self.modified, self.len)
    }
}

#[derive(Clone)]
pub(crate) struct DiagnosticFileObservation {
    pub(crate) epoch: u64,
    observed_at: Instant,
    pub(crate) stamp: Option<DiagnosticFileStamp>,
    semantic: (Option<DiagnosticFileStamp>, u64),
}

impl DiagnosticFileObservation {
    pub(crate) fn new(stamp: Option<DiagnosticFileStamp>, epoch: u64) -> Self {
        Self {
            epoch,
            observed_at: Instant::now(),
            stamp,
            semantic: (stamp, epoch),
        }
    }

    pub(crate) fn retain_semantics(&mut self, previous: (Option<DiagnosticFileStamp>, u64)) {
        self.semantic = previous;
    }
}

impl From<Metadata> for DiagnosticFileStamp {
    fn from(metadata: Metadata) -> Self {
        Self::new(metadata.modified().ok(), metadata.len())
    }
}

struct GroupScope {
    folders: Vec<PathBuf>,
    roots: Vec<PathBuf>,
}

impl Workspace {
    #[cfg(test)]
    pub fn load(root: &Path, include_tests: bool) -> Result<Self> {
        Self::load_roots(&[root.to_owned()], include_tests)
    }

    #[cfg(test)]
    pub(crate) fn load_roots(folders: &[PathBuf], include_tests: bool) -> Result<Self> {
        Self::load_roots_in_environment(folders, include_tests, &GoEnvironment::capture())
    }

    #[cfg(test)]
    pub(crate) fn load_roots_in_environment(
        folders: &[PathBuf],
        include_tests: bool,
        environment: &GoEnvironment,
    ) -> Result<Self> {
        Self::load_graph(folders, include_tests, false, environment, None)
    }

    #[cfg(test)]
    pub(crate) fn load_roots_for_rename(
        folders: &[PathBuf],
        include_tests: bool,
        environment: &GoEnvironment,
    ) -> Result<Self> {
        Self::load_graph(folders, include_tests, true, environment, None)
    }

    pub(crate) fn load_cancellable(
        folders: &[PathBuf],
        include_tests: bool,
        track_inputs: bool,
        environment: &GoEnvironment,
        cancel: &CancelToken,
    ) -> Result<Self> {
        Self::load_graph(
            folders,
            include_tests,
            track_inputs,
            environment,
            Some(cancel.flag()),
        )
    }

    fn load_graph(
        folders: &[PathBuf],
        include_tests: bool,
        track_inputs: bool,
        environment: &GoEnvironment,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Self> {
        check_load_cancelled(cancelled)?;
        let load_started_at = SystemTime::now();
        let configuration =
            track_inputs.then(|| PackageInputs::configuration(folders, environment, cancelled));
        let groups = folder_groups(folders, environment, cancelled)?;
        load_trace::groups_discovered(groups.len());
        let inputs = configuration.map(|config| {
            let roots: Vec<_> = groups
                .iter()
                .filter_map(|group| group.roots.as_ref().ok())
                .flatten()
                .map(|dir| path_key(&dir.canonicalize().unwrap_or_else(|_| dir.clone())))
                .collect();
            config
                .and_then(|inputs| inputs.with_sources(&roots, cancelled))
                .map_err(|err| err.to_string())
        });
        let mut roots = BTreeSet::new();
        let mut scopes = Vec::with_capacity(groups.len());
        let mut listing = PackageListing::default();
        let mut listing_ms = 0.0;
        let mut stub_contexts = Vec::with_capacity(groups.len());
        for group in groups {
            check_load_cancelled(cancelled)?;
            let _trace = LoadTrace::group(scopes.len());
            let folder = &group.folders[0];
            let mut scope = GroupScope {
                folders: group.folders.iter().map(|dir| path_key(dir)).collect(),
                roots: group
                    .member_scopes
                    .iter()
                    .map(|dir| path_key(dir))
                    .collect(),
            };
            scope.folders.sort_unstable();
            let mut stub_context = None;
            let packages = group.roots.and_then(|directories| {
                let keys: Vec<_> = directories
                    .iter()
                    .map(|dir| path_key(&dir.canonicalize().unwrap_or_else(|_| dir.clone())))
                    .collect();
                scope.roots.extend(keys.iter().cloned());
                let module_auto = use_module_auto(folder, environment, cancelled)?;
                if crate::semantic::stub_cache_enabled() {
                    stub_context = stub_context::capture(
                        folder,
                        &directories,
                        include_tests,
                        environment,
                        module_auto,
                        cancelled,
                    );
                }
                let packages = list_packages(
                    folder,
                    &directories,
                    include_tests,
                    environment,
                    module_auto,
                    cancelled,
                )?;
                roots.extend(keys);
                Ok(packages)
            });
            let listing_started = crate::telemetry::now();
            match packages {
                Ok(packages) => listing.add_group(folder, packages, cancelled)?,
                Err(error) => listing.add_failed_group(error),
            }
            if let Some(started) = listing_started {
                listing_ms += crate::telemetry::elapsed(started);
            }
            scope.roots.sort_unstable();
            scope.roots.dedup();
            scopes.push(scope);
            stub_contexts.push(stub_context);
        }
        check_load_cancelled(cancelled)?;
        if trace_storage_capacity() {
            load_trace::graph_staging(&listing);
        }
        let graph_started = crate::telemetry::now();
        let mut workspace = Self::from_listing(
            roots.into_iter().collect(),
            scopes,
            listing,
            include_tests,
            environment,
            load_started_at,
            cancelled,
        )?;
        workspace.rename_inputs = inputs;
        workspace.stub_contexts = stub_contexts;
        check_load_cancelled(cancelled)?;
        let finish_ms = graph_started.map(crate::telemetry::elapsed);
        load_trace::graph_built(&mut workspace, listing_ms, finish_ms);
        Ok(workspace)
    }

    fn from_listing(
        roots: Vec<PathBuf>,
        group_scopes: Vec<GroupScope>,
        listing: PackageListing,
        includes_tests: bool,
        environment: &GoEnvironment,
        load_started_at: SystemTime,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Self> {
        let PackageListing {
            packages: staged,
            importers,
            sdk_root,
            module_paths,
            mut errors,
            group_imports,
            names,
            files: FileBuilder { mut files, .. },
            ..
        } = listing;
        errors.sort_unstable();
        errors.dedup();
        let packages: Vec<_> = staged
            .into_iter()
            .map(|staged| staged.finish(&names))
            .collect();
        let mut package_order: Vec<_> = packages.iter().map(|package| package.number).collect();
        package_order.sort_unstable_by_key(|number| packages[number.index()].id());
        let mut importers = importers;
        let importers = packages
            .iter()
            .map(|package| {
                let mut edges = importers
                    .remove(&names.ids[package.id()])
                    .unwrap_or_default();
                edges.sort_unstable_by_key(|number| packages[number.index()].id());
                edges.dedup();
                edges.into_boxed_slice()
            })
            .collect();
        let group_imports = group_imports
            .into_iter()
            .map(|aliases| {
                let mut edges: Vec<_> = aliases
                    .into_iter()
                    .filter_map(|(name, target)| Some((name, names.package(target)?)))
                    .collect();
                edges.sort_unstable_by_key(|&(name, _)| name);
                edges.into_boxed_slice()
            })
            .collect();
        // Ordinary files belong to their normal package, even when the Go
        // command also reports an in-package test compilation of those files.
        let ordered = package_order.iter().map(|id| &packages[id.index()]);
        let ordinary = ordered.clone().filter(|package| package.is_production());
        let testing = ordered.filter(|package| !package.is_production());
        for package in ordinary.chain(testing) {
            check_load_cancelled(cancelled)?;
            for &file in &package.files {
                let key = &mut files.keys[files.paths[file.index()].key.index()];
                if key.owner.is_none_or(|owner| {
                    let previous = &packages[owner.index()];
                    package.is_production() == previous.is_production()
                        && package.groups != previous.groups
                        && scoped_group(&group_scopes, &key.path, None).is_some_and(|group| {
                            package.groups.contains(&group) && !previous.groups.contains(&group)
                        })
                }) {
                    key.owner = Some(package.number);
                }
            }
        }
        let diagnostic_observed_at = Instant::now();
        for id in files.by_key.values() {
            check_load_cancelled(cancelled)?;
            let key = &mut files.keys[id.index()];
            if key.owner.is_some() {
                key.stamp = fs::metadata(&key.path).ok().map(Into::into);
            }
        }
        Ok(Self {
            environment: environment.clone(),
            rename_inputs: None,
            roots,
            module_paths: module_paths.into_iter().collect(),
            package_errors: errors,
            group_scopes,
            group_imports,
            stub_contexts: Vec::new(),
            packages,
            package_order: package_order.into_boxed_slice(),
            names,
            files,
            importers,
            diagnostic_observed_at,
            load_started_at,
            includes_tests,
            sdk_root: sdk_root.map_or_else(OnceLock::new, OnceLock::from),
            builtin_source: OnceLock::new(),
            retained_capacity: RetainedGraphCapacity::default(),
        })
    }

    #[cfg(test)]
    pub(crate) fn from_test_listing(
        roots: &[PathBuf],
        listing: &str,
        includes_tests: bool,
    ) -> Self {
        let mut packages = PackageListing::default();
        packages
            .add_group(
                roots.first().map_or(Path::new("."), PathBuf::as_path),
                read_packages(listing.as_bytes()).unwrap(),
                None,
            )
            .unwrap();
        let keys: Vec<_> = roots.iter().map(|root| path_key(root)).collect();
        let mut folders = keys.clone();
        folders.sort_unstable();
        let scopes = vec![GroupScope {
            folders,
            roots: Vec::new(),
        }];
        let environment = GoEnvironment::capture();
        let mut workspace = Self::from_listing(
            keys,
            scopes,
            packages,
            includes_tests,
            &environment,
            SystemTime::now(),
            None,
        )
        .unwrap();
        workspace.rename_inputs = Some(
            PackageInputs::configuration(roots, &environment, None)
                .and_then(|inputs| inputs.with_sources(roots, None))
                .map_err(|err| err.to_string()),
        );
        workspace
    }

    pub(crate) fn rename_inputs_current(&self, environment: &GoEnvironment) -> Result<bool> {
        if self.environment != *environment {
            return Ok(false);
        }
        if let Some(error) = self
            .package_errors
            .iter()
            .find(|error| error.kind == PackageErrorKind::Group)
        {
            bail!("cannot verify a complete package graph: {}", error.message);
        }
        match &self.rename_inputs {
            None => Ok(false),
            Some(Ok(inputs)) => inputs.current(&self.roots, environment),
            Some(Err(reason)) => bail!("cannot verify the package inputs: {reason}"),
        }
    }

    pub(crate) fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    pub(crate) fn module_paths(&self) -> &[String] {
        &self.module_paths
    }

    pub(crate) fn package_errors(&self) -> &[PackageLoadError] {
        &self.package_errors
    }

    pub(crate) fn diagnostic_group_inputs(&self, group: usize) -> Option<(&[PathBuf], &[PathBuf])> {
        let scope = self.group_scopes.get(group)?;
        Some((&scope.folders, &scope.roots))
    }

    pub(crate) fn diagnostic_disk_input(
        &self,
        key: &Path,
        change: Option<&DiagnosticFileObservation>,
    ) -> (Option<DiagnosticFileStamp>, u64) {
        let stamp = self.diagnostic_disk_stamp(key, change);
        change
            .filter(|change| change.stamp == stamp)
            .map_or((stamp, 0), |change| change.semantic)
    }

    pub(crate) fn diagnostic_disk_stamp(
        &self,
        key: &Path,
        change: Option<&DiagnosticFileObservation>,
    ) -> Option<DiagnosticFileStamp> {
        match change {
            Some(change) if change.observed_at >= self.diagnostic_observed_at => change.stamp,
            _ => self.files.key(key).and_then(|file| file.stamp),
        }
    }

    pub(crate) fn selection_baseline_stamp(&self, key: &Path) -> Option<DiagnosticFileStamp> {
        let stamp = self.files.key(key)?.stamp?;
        // Package discovery may have read a previous revision before the
        // post-listing metadata scan sampled this file.
        (stamp.modified? <= self.load_started_at).then_some(stamp)
    }

    pub(crate) fn verified_selection_stamp(
        &self,
        key: &Path,
        change: Option<&DiagnosticFileObservation>,
    ) -> Option<DiagnosticFileStamp> {
        match change {
            Some(change) if change.observed_at >= self.diagnostic_observed_at => change.stamp,
            _ => self.selection_baseline_stamp(key),
        }
    }

    pub(crate) fn total_load_failure(&self) -> Option<&str> {
        let first = self.package_errors.first()?;
        (self.roots.is_empty() && first.kind == PackageErrorKind::Group)
            .then_some(first.message.as_str())
    }

    pub(crate) fn covers_production_groups(&self, previous: &Self) -> bool {
        if self
            .package_errors
            .iter()
            .any(|error| error.kind == PackageErrorKind::Group)
        {
            return false;
        }
        previous
            .group_scopes
            .iter()
            .enumerate()
            .all(|(index, scope)| {
                if previous
                    .package_errors
                    .iter()
                    .any(|error| error.group_id == index && error.kind == PackageErrorKind::Group)
                {
                    return true;
                }
                let Some(group) = self.group_scopes.iter().position(|candidate| {
                    candidate.folders == scope.folders
                        && scope
                            .roots
                            .iter()
                            .all(|root| candidate.roots.contains(root))
                }) else {
                    return false;
                };
                previous.group_imports[index].iter().all(|&(import, id)| {
                    let old = &previous.packages[id.index()];
                    !old.is_production()
                        || old.load_error
                        || self
                            .package_in_group_by_import(group, previous.names.value(import))
                            .is_some_and(|new| {
                                new.is_production()
                                    && !new.load_error
                                    && new.directory == old.directory
                                    && self.package_files(new).eq(previous.package_files(old))
                            })
                })
            })
    }

    pub(crate) fn group_for_path(&self, path: &Path) -> Option<usize> {
        let key = path_key(path);
        let package = self.package_of_key(&key);
        scoped_group(
            &self.group_scopes,
            &key,
            package.map(|package| package.groups.as_slice()),
        )
        .or_else(|| package.map(Package::group_id))
    }

    pub(crate) fn group_scope_for_path(&self, path: &Path) -> Option<usize> {
        scoped_group(&self.group_scopes, &path_key(path), None)
    }

    pub(crate) fn package_in_group(&self, package: &Package, group: usize) -> bool {
        package.groups.contains(&group)
    }

    pub(crate) fn package_in_group_by_import(
        &self,
        group: usize,
        import_path: &str,
    ) -> Option<&Package> {
        let name = self.names.ids.get(import_path)?;
        let id = self.group_import_by_id(group, *name)?;
        Some(&self.packages[id.index()])
    }

    fn group_import_by_id(&self, group: usize, name: NameId) -> Option<PackageId> {
        let aliases = self.group_imports.get(group)?;
        let pos = aliases
            .binary_search_by_key(&name, |&(name, _)| name)
            .ok()?;
        Some(aliases[pos].1)
    }

    pub(crate) fn diagnostic_import_paths<'w>(
        &'w self,
        package: &'w Package,
    ) -> impl Iterator<Item = &'w str> {
        package
            .import_map
            .iter()
            .map(|&(name, _)| self.names.value(name).as_ref())
    }

    pub(crate) fn builtin_source(&self, root: &Path) -> Result<&Path> {
        self.builtin_source
            .get_or_init(|| {
                if let Some(sdk) = self.sdk_root() {
                    Ok(sdk.join("src").join("builtin").join("builtin.go"))
                } else {
                    find_builtin_source(root, &self.environment)
                        .map_err(|error| format!("{error:#}"))
                }
            })
            .as_ref()
            .map(PathBuf::as_path)
            .map_err(|error| anyhow!("{error}"))
    }

    pub(crate) fn known_builtin_source(&self) -> Option<Result<PathBuf>> {
        if let Some(source) = self.builtin_source.get() {
            return Some(source.clone().map_err(|error| anyhow!("{error}")));
        }
        self.sdk_root()
            .map(|sdk| Ok(sdk.join("src").join("builtin").join("builtin.go")))
    }

    pub(crate) fn remember_builtin_source(&self, path: PathBuf) {
        let _ = self.builtin_source.set(Ok(path));
    }

    pub(crate) fn environment(&self) -> &GoEnvironment {
        &self.environment
    }

    pub(crate) fn sdk_root(&self) -> Option<&Path> {
        self.sdk_root.get().map(PathBuf::as_path)
    }

    pub(crate) fn share_sdk_root(&self, root: &Path) {
        let _ = self.sdk_root.set(root.to_owned());
    }

    pub fn includes_tests(&self) -> bool {
        self.includes_tests
    }

    pub(crate) fn stub_toolchain(&self) -> Option<[u8; 32]> {
        let mut toolchains = self
            .stub_contexts
            .iter()
            .map(|context| context.as_ref().map(|context| context.toolchain));
        let toolchain = toolchains.next()??;
        toolchains
            .all(|other| other == Some(toolchain))
            .then_some(toolchain)
    }

    pub(crate) fn stub_package_key(&self, package: &Package) -> Option<[u8; 32]> {
        self.stub_toolchain()?;
        let context = self.stub_contexts.get(*package.groups.first()?)?.as_ref()?;
        Some(context.package_key(self, package))
    }

    pub(crate) fn build_environment(&self) -> &GoEnvironment {
        &self.environment
    }

    pub(crate) fn selected_file_stamp(&self, key: &Path) -> Option<Option<DiagnosticFileStamp>> {
        let file = self.files.key(key)?;
        file.owner.map(|_| file.stamp)
    }

    pub(crate) fn package_files<'w>(&'w self, package: &'w Package) -> PackageFiles<'w> {
        PackageFiles::new(package.file_ids(), &self.files)
    }

    #[cfg(test)]
    pub(crate) fn file_id(&self, path: &Path) -> Option<FileId> {
        self.file_id_at(&path_key(path), path)
    }

    pub(crate) fn file_id_at(&self, key: &Path, path: &Path) -> Option<FileId> {
        self.files.original_id_at(key, path)
    }

    pub(crate) fn file_path(&self, id: FileId) -> &Path {
        self.file_path_arc(id)
    }

    pub(crate) fn file_path_arc(&self, id: FileId) -> &Arc<Path> {
        self.files.path(id)
    }

    pub(crate) fn file_key_arc(&self, id: FileId) -> &Arc<Path> {
        &self.files.key_of_file(id).path
    }

    pub fn package_of_file(&self, path: &Path) -> Option<&Package> {
        self.package_of_key(&path_key(path))
    }

    fn package_of_key(&self, key: &Path) -> Option<&Package> {
        let owner = self.files.key(key)?.owner?;
        Some(&self.packages[owner.index()])
    }

    pub fn package(&self, import_path: &str) -> Option<&Package> {
        let name = self.names.ids.get(import_path)?;
        let id = self.names.package(*name)?;
        Some(&self.packages[id.index()])
    }

    pub(crate) fn navigation_packages(&self) -> impl Iterator<Item = &Package> {
        self.package_order
            .iter()
            .map(|id| &self.packages[id.index()])
    }

    pub fn resolve_import(&self, from: &Package, import_path: &str) -> Option<&Package> {
        let name = *self.names.ids.get(import_path)?;
        if let Some(target) = from.import_target(name) {
            return Some(&self.packages[target?.index()]);
        }
        // A shared package can resolve a new import when its groups agree on the target.
        let (first, others) = from.groups.split_first()?;
        let id = self.group_import_by_id(*first, name)?;
        if others
            .iter()
            .all(|&group| self.group_import_by_id(group, name) == Some(id))
        {
            return Some(&self.packages[id.index()]);
        }
        None
    }

    pub(crate) fn resolve_import_in_group(
        &self,
        from: &Package,
        group: usize,
        import_path: &str,
    ) -> Option<&Package> {
        if !self.package_in_group(from, group) {
            return None;
        }
        let name = *self.names.ids.get(import_path)?;
        let id = from
            .import_target(name)
            .unwrap_or_else(|| self.group_import_by_id(group, name))?;
        Some(&self.packages[id.index()])
    }

    pub(crate) fn matches_import_variant(
        &self,
        from: &Package,
        import_path: &str,
        id: &str,
    ) -> bool {
        let name = self.names.ids.get(import_path);
        from.groups.iter().any(|&group| {
            match name.and_then(|&name| self.group_import_by_id(group, name)) {
                Some(selected) => self.packages[selected.index()].id() == id,
                None => self
                    .package(id)
                    .is_some_and(|package| self.package_in_group(package, group)),
            }
        })
    }

    pub(crate) fn package_of_draft(&self, path: &Path, name: &str) -> Option<&Package> {
        let directory = path_key(path.parent()?);
        let mut packages = self.navigation_packages().filter(|package| {
            package.is_production() && *package.directory == directory && package.name() == name
        });
        let package = packages.next()?;
        packages.next().is_none().then_some(package)
    }

    pub(crate) fn same_package_variants<'w>(
        &'w self,
        owner: &'w Package,
    ) -> impl Iterator<Item = &'w Package> {
        let id = owner.for_test.as_deref().unwrap_or(owner.id());
        self.navigation_packages().filter(move |package| {
            package.directory == owner.directory
                && (package.id() == id || package.for_test.as_deref() == Some(id))
        })
    }

    pub(crate) fn is_project_package(&self, package: &Package) -> bool {
        self.contains_project_path(&package.directory)
    }

    pub(crate) fn is_project_source(&self, package: &Package, key: &Path) -> bool {
        !package.external && self.contains_project_path(key)
    }

    pub(crate) fn contains_project_path(&self, key: &Path) -> bool {
        self.roots().iter().any(|root| key.starts_with(root))
    }

    pub(crate) fn contains_external_symbol_path(&self, key: &Path) -> bool {
        self.navigation_packages()
            .any(|package| package.external && key.starts_with(&package.directory))
    }

    pub(crate) fn project_symbol_packages(&self) -> impl Iterator<Item = &Package> {
        self.navigation_packages()
            .filter(|package| !package.external && self.is_project_package(package))
    }

    pub(crate) fn project_symbol_files(&self) -> HashMap<PathBuf, PathBuf> {
        let mut files = HashMap::new();
        for package in self.project_symbol_packages() {
            for &id in package.file_ids() {
                let key = self.file_key_arc(id);
                // The synthetic test main may have an absolute Go build-cache
                // path in GoFiles. A package's source files share its directory.
                if key.parent() == Some(package.directory.as_ref()) && is_symbol_source(key) {
                    files
                        .entry(key.to_path_buf())
                        .or_insert_with(|| self.file_path(id).to_path_buf());
                }
            }
        }
        files
    }

    pub(crate) fn direct_importers<'a>(
        &'a self,
        package: &Package,
    ) -> impl Iterator<Item = &'a Package> {
        self.importers[package.number.index()]
            .iter()
            .map(|id| &self.packages[id.index()])
    }

    pub(crate) fn affected_packages(&self, path: &Path) -> Option<HashSet<String>> {
        self.affected_packages_cancellable(path, None)
            .expect("uncancelled package lookup")
    }

    pub(crate) fn affected_packages_cancellable(
        &self,
        path: &Path,
        cancel: Option<&CancelToken>,
    ) -> Result<Option<HashSet<String>>> {
        let Some(parent) = path.parent() else {
            return Ok(None);
        };
        let directory = path_key(parent);
        // A known test file can change the in-package or external test
        // compilation in this directory. The production selection excludes it.
        let only_tests = path
            .file_stem()
            .is_some_and(|name| name.to_string_lossy().ends_with("_test"));
        let mut queue = Vec::new();
        for package in self.navigation_packages() {
            if let Some(cancel) = cancel {
                cancel.check()?;
            }
            if *package.directory == directory && (!only_tests || !package.is_production()) {
                queue.push(package.number);
            }
        }
        if queue.is_empty() && !only_tests {
            return Ok(None);
        }

        let mut dirty = HashSet::new();
        while let Some(id) = queue.pop() {
            if let Some(cancel) = cancel {
                cancel.check()?;
            }
            if dirty.insert(id) {
                queue.extend(self.importers[id.index()].iter().copied());
            }
        }
        Ok(Some(
            dirty
                .into_iter()
                .map(|id| self.packages[id.index()].id().to_owned())
                .collect(),
        ))
    }
}

fn scoped_group(scopes: &[GroupScope], key: &Path, groups: Option<&[usize]>) -> Option<usize> {
    scopes
        .iter()
        .enumerate()
        .filter(|(group, _)| groups.is_none_or(|groups| groups.contains(group)))
        .flat_map(|(group, scope)| {
            scope
                .folders
                .iter()
                .map(|path| (path, true))
                .chain(scope.roots.iter().map(|path| (path, false)))
                .map(move |(path, explicit)| (group, path, explicit))
        })
        .filter(|(_, scope, _)| key.starts_with(scope))
        .max_by_key(|(_, scope, explicit)| (scope.components().count(), *explicit))
        .map(|(group, _, _)| group)
}

impl Package {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn file_count(&self) -> usize {
        self.files.len()
    }

    pub(crate) fn file_ids(&self) -> &[FileId] {
        &self.files
    }

    pub(crate) fn shared_id(&self) -> &Arc<str> {
        &self.id
    }

    pub(crate) fn shared_name(&self) -> &Arc<str> {
        &self.name
    }

    pub(crate) fn shared_import_path(&self) -> &Arc<str> {
        &self.import_path
    }

    pub(crate) fn shared_directory(&self) -> &Arc<Path> {
        &self.directory
    }

    fn import_target(&self, name: NameId) -> Option<Option<PackageId>> {
        let pos = self
            .import_map
            .binary_search_by_key(&name, |&(name, _)| name)
            .ok()?;
        Some(self.import_map[pos].1)
    }

    pub(crate) fn directory_and_name(&self) -> (&Path, &str) {
        (&self.directory, self.name())
    }

    pub(crate) fn import_path(&self) -> &str {
        &self.import_path
    }

    pub(crate) fn private_name_owner(&self) -> &str {
        // An in-package test view shares the regular package's private names.
        // Its own display ID may lack the build-group prefix when only this
        // module has tests; ForTest retains the remapped production ID.
        if let Some(for_test) = self.for_test.as_deref()
            && self.test_of() == Some(self.import_path())
        {
            return for_test;
        }
        self.id()
    }

    pub(crate) fn is_production(&self) -> bool {
        self.for_test.is_none()
    }

    pub(crate) fn test_of(&self) -> Option<&str> {
        let for_test = self.for_test.as_deref()?;
        Some(for_test.split_once(':').map_or(for_test, |(_, path)| path))
    }

    pub(crate) fn group_id(&self) -> usize {
        self.groups[0]
    }

    pub(crate) fn groups(&self) -> &[usize] {
        &self.groups
    }

    pub(crate) fn is_standard(&self) -> bool {
        self.standard
    }

    pub(crate) fn module_path(&self) -> Option<&str> {
        self.module_path.as_deref()
    }

    pub(crate) fn is_direct_dependency(&self) -> bool {
        self.direct_dependency
    }
}

fn import_path(id: &str) -> &str {
    let path = id.split_once(':').map_or(id, |(_, path)| path);
    path.split_once(" [").map_or(path, |(path, _)| path)
}

pub(crate) fn find_builtin_source(root: &Path, environment: &GoEnvironment) -> Result<PathBuf> {
    let starting_go = || format!("starting go env GOROOT in {}", root.display());
    let mut trace = CommandTrace::new("go env", root);
    let mut command = environment.command("go").with_context(starting_go)?;
    command
        .args(["env", "GOROOT"])
        .current_dir(root)
        .stdin(Stdio::null());
    let output = CommandTrace::output(&mut command, trace.as_mut()).with_context(starting_go)?;
    ensure!(
        output.status.success(),
        "go env GOROOT failed in {} ({}): {}",
        root.display(),
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let goroot = std::str::from_utf8(&output.stdout).context("decoding go env GOROOT")?;
    let goroot = Path::new(goroot.trim_end_matches(['\r', '\n']));
    ensure!(
        goroot.is_absolute(),
        "go env GOROOT did not return an absolute path"
    );
    if let Some(trace) = &mut trace {
        trace.parsed(0, 0, 0);
    }
    Ok(goroot.join("src").join("builtin").join("builtin.go"))
}

fn list_packages(
    root: &Path,
    directories: &[PathBuf],
    include_tests: bool,
    environment: &GoEnvironment,
    module_auto: bool,
    cancelled: Option<&AtomicBool>,
) -> Result<Vec<ListedPackage>> {
    check_load_cancelled(cancelled)?;
    let patterns = directories.iter().map(|directory| {
        if directory == root {
            "./...".to_owned()
        } else {
            directory.join("...").to_string_lossy().replace('\\', "/")
        }
    });
    let starting_go = || format!("starting go list in {}", root.display());
    let mut command = environment.command("go").with_context(starting_go)?;
    if module_auto {
        command.env("GO111MODULE", "auto");
    }
    let mut trace = CommandTrace::new("go list", root);
    command
        .args([
            "list",
            "-e",
            "-json=Dir,ImportPath,Name,GoFiles,CgoFiles,Imports,ImportMap,Error,DepsErrors,ForTest,Goroot,Module",
            "-deps",
        ])
        .args(include_tests.then_some("-test"))
        .args(patterns)
        .current_dir(root)
        .stdin(Stdio::null());
    let (status, packages, stderr) =
        process::read_command(&mut command, trace.as_mut(), cancelled, |stdout| {
            read_packages(BufReader::new(stdout))
        })
        .with_context(starting_go)?;
    if let (Some(trace), Ok(packages)) = (&mut trace, &packages) {
        trace_listed_packages(trace, packages, directories);
    }
    if !status.success() {
        bail!(
            "go list failed in {} ({status}): {}",
            root.display(),
            String::from_utf8_lossy(&stderr).trim()
        );
    }
    packages.with_context(|| format!("reading Go packages in {}", root.display()))
}

fn trace_listed_packages(trace: &mut CommandTrace, packages: &[ListedPackage], roots: &[PathBuf]) {
    let roots: Vec<_> = roots.iter().map(|root| path_key(root)).collect();
    let mut project_files = HashSet::new();
    let mut errors = 0;
    for package in packages {
        errors +=
            usize::from(package.error.is_some()) + package.deps_errors.as_ref().map_or(0, Vec::len);
        if !package.has_sources() || package.is_external() {
            continue;
        }
        let directory = path_key(&package.dir);
        if roots.iter().any(|root| directory.starts_with(root)) {
            for path in package.go_files.iter().chain(&package.cgo_files) {
                let key = path_key(&directory.join(path));
                if key.parent() == Some(directory.as_path()) && is_symbol_source(&key) {
                    project_files.insert(key);
                }
            }
        }
    }
    trace.parsed(packages.len(), project_files.len(), errors);
}

fn read_packages(reader: impl Read) -> Result<Vec<ListedPackage>> {
    serde_json::Deserializer::from_reader(reader)
        .into_iter::<ListedPackage>()
        .collect::<serde_json::Result<_>>()
        .context("decoding go list package metadata")
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
struct ListedPackage {
    dir: PathBuf,
    import_path: String,
    for_test: String,
    name: String,
    go_files: Vec<PathBuf>,
    cgo_files: Vec<PathBuf>,
    imports: Vec<String>,
    import_map: HashMap<String, String>,
    error: Option<ListedError>,
    deps_errors: Option<Vec<ListedError>>,
    goroot: bool,
    module: Option<ListedModule>,
}

impl ListedPackage {
    fn has_sources(&self) -> bool {
        !self.dir.as_os_str().is_empty()
            && !self.import_path.is_empty()
            && !self.name.is_empty()
            && !(self.go_files.is_empty() && self.cgo_files.is_empty())
    }

    fn is_external(&self) -> bool {
        self.goroot
            || self
                .module
                .as_ref()
                .is_some_and(ListedModule::in_module_cache)
    }
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
struct ListedModule {
    path: String,
    main: bool,
    indirect: bool,
    version: String,
    replace: Option<Box<ListedModule>>,
}

impl ListedModule {
    fn in_module_cache(&self) -> bool {
        !self.main && !self.replace.as_deref().unwrap_or(self).version.is_empty()
    }
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
struct ListedError {
    import_stack: Option<Vec<String>>,
    pos: String,
    err: String,
}

impl ListedError {
    fn resolve(
        self,
        group_id: usize,
        kind: PackageErrorKind,
        package: &ListedPackage,
        root: &Path,
    ) -> PackageLoadError {
        let (path, line, column) = error_position(&self.pos, root, &package.dir);
        PackageLoadError {
            group_id,
            import_path: package.import_path.clone(),
            package_id: None,
            package_dir: (!package.dir.as_os_str().is_empty()).then(|| root.join(&package.dir)),
            package_name: package.name.clone(),
            for_test: package.for_test.clone(),
            kind,
            message: self.err,
            import_stack: self.import_stack.unwrap_or_default(),
            path,
            line,
            column,
        }
    }
}

fn error_position(
    pos: &str,
    root: &Path,
    dir: &Path,
) -> (Option<PathBuf>, Option<u32>, Option<u32>) {
    fn split_number(value: &str) -> Option<(&str, u32)> {
        let (prefix, number) = value.rsplit_once(':')?;
        Some((prefix, number.parse().ok()?))
    }
    let (file, line, column) = match split_number(pos) {
        Some((prefix, last)) => match split_number(prefix) {
            Some((file, line)) => (file, Some(line), Some(last)),
            None => (prefix, Some(last), None),
        },
        None => (pos, None, None),
    };
    (
        error_path(file, root, dir),
        line.filter(|&n| n > 0),
        column.filter(|&n| n > 0),
    )
}

fn error_path(file: &str, root: &Path, dir: &Path) -> Option<PathBuf> {
    if file.is_empty() || file == "-" {
        return None;
    }
    let path = Path::new(file);
    let windows_absolute = matches!(file.as_bytes(), [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic())
        || file.starts_with(r"\\");
    if file.starts_with('/') || path.is_absolute() || windows_absolute {
        return Some(path.to_owned());
    }
    // cmd/go can shorten a dependency's position relative to its working directory.
    let from_root = root.join(path);
    let absolute = if dir.as_os_str().is_empty() || from_root.is_file() {
        from_root
    } else {
        root.join(dir).join(path)
    };
    if path
        .components()
        .any(|part| part == std::path::Component::ParentDir)
    {
        return Some(absolute.canonicalize().unwrap_or(absolute));
    }
    Some(absolute)
}

#[derive(Default)]
struct PackageListing {
    packages: Vec<StagedPackage>,
    names: Names,
    files: FileBuilder,
    directories: Directories,
    sdk_root: Option<PathBuf>,
    group_imports: Vec<HashMap<NameId, NameId>>,
    alternate_ids: HashMap<NameId, Vec<PackageId>>,
    importers: HashMap<NameId, Vec<PackageId>>,
    module_paths: BTreeSet<String>,
    errors: Vec<PackageLoadError>,
}

struct StagedPackage {
    data: Package,
    imports: HashMap<NameId, Option<NameId>>,
    tested: Option<NameId>,
}

impl StagedPackage {
    fn finish(mut self, names: &Names) -> Package {
        let mut imports: Vec<_> = self
            .imports
            .into_iter()
            .map(|(name, target)| (name, target.and_then(|target| names.package(target))))
            .collect();
        imports.sort_unstable_by_key(|&(name, _)| name);
        self.data.import_map = imports.into_boxed_slice();
        self.data.for_test = self.tested.map(|id| Arc::clone(names.value(id)));
        self.data
    }

    fn remap_imports(&mut self, aliases: &HashMap<NameId, NameId>) {
        if let Some(target) = &mut self.tested
            && let Some(&id) = aliases.get(target)
        {
            *target = id;
        }
        for target in self.imports.values_mut().flatten() {
            if let Some(&id) = aliases.get(target) {
                *target = id;
            }
        }
    }

    fn same_build(&self, other: &Self, files: &Files) -> bool {
        let a = &self.data;
        let b = &other.data;
        a.directory == b.directory
            && (a.files == b.files
                || PackageFiles::new(&a.files, files).eq(PackageFiles::new(&b.files, files)))
            && self.imports == other.imports
            && self.tested == other.tested
            && a.name == b.name
            && a.load_error == b.load_error
            && a.external == b.external
            && a.standard == b.standard
            && a.module_path == b.module_path
    }
}

impl PackageListing {
    fn add_failed_group(&mut self, error: anyhow::Error) {
        self.errors.push(PackageLoadError {
            group_id: self.group_imports.len(),
            import_path: String::new(),
            package_id: None,
            package_dir: None,
            package_name: String::new(),
            for_test: String::new(),
            kind: PackageErrorKind::Group,
            message: format!("{error:#}"),
            import_stack: Vec::new(),
            path: None,
            line: None,
            column: None,
        });
        self.group_imports.push(HashMap::new());
    }

    fn add_group(
        &mut self,
        root: &Path,
        packages: Vec<ListedPackage>,
        cancelled: Option<&AtomicBool>,
    ) -> Result<()> {
        let group = self.group_imports.len();
        let mut aliases = HashMap::new();
        for package in packages.iter().filter(|package| package.has_sources()) {
            let raw = self.names.intern(&package.import_path)?;
            let id = if self.names.package(raw).is_some() {
                self.names
                    .intern(&format!("{group}:{}", package.import_path))?
            } else {
                raw
            };
            aliases.insert(raw, id);
        }
        let first_error = self.errors.len();
        let mut reused = HashMap::new();
        let mut added = Vec::new();
        let mut seen = HashSet::new();
        // go list -deps normally emits dependencies first. Provisional aliases keep
        // forward edges (such as import cycles) inside the group during insertion.
        for mut package in packages {
            check_load_cancelled(cancelled)?;
            if package.goroot && self.sdk_root.is_none() {
                let import = package.import_path.split(" [").next().unwrap_or_default();
                let relative = Path::new(import);
                if !import.is_empty()
                    && package.dir.is_absolute()
                    && package.dir.ends_with(relative)
                {
                    self.sdk_root = package
                        .dir
                        .ancestors()
                        .nth(relative.components().count())
                        .filter(|src| src.file_name().is_some_and(|name| name == "src"))
                        .and_then(Path::parent)
                        .map(Path::to_owned);
                }
            }
            let load_error = package.error.is_some();
            if let Some(error) = package.error.take() {
                self.errors
                    .push(error.resolve(group, PackageErrorKind::Direct, &package, root));
            }
            for error in package.deps_errors.take().unwrap_or_default() {
                self.errors.push(error.resolve(
                    group,
                    PackageErrorKind::Dependency,
                    &package,
                    root,
                ));
            }
            if let Some(module) = &package.module
                && module.main
                && !module.path.is_empty()
            {
                self.module_paths.insert(module.path.clone());
            }
            if !package.has_sources() {
                continue;
            }
            let raw = self.names.ids[package.import_path.as_str()];
            if !seen.insert(raw) {
                continue;
            }

            let external = package.is_external();
            let mut files: Vec<_> = package
                .go_files
                .into_iter()
                .chain(package.cgo_files)
                .map(|file| package.dir.join(file))
                .collect();
            files.sort_unstable();
            files.dedup();
            let files = files
                .into_iter()
                .map(|file| self.files.intern(file))
                .collect::<Result<Box<_>>>()?;
            let mut import_map = HashMap::new();
            for (path, id) in package.import_map {
                let target = self
                    .names
                    .ids
                    .get(id.as_str())
                    .and_then(|id| aliases.get(id))
                    .copied();
                import_map.insert(self.names.intern(&path)?, target);
            }
            let mut imports = Vec::with_capacity(package.imports.len());
            for import in package.imports {
                let import = self.names.intern(&import)?;
                import_map
                    .entry(import)
                    .or_insert_with(|| aliases.get(&import).copied());
                imports.push(import);
            }
            let (raw_for_test, tested) = if package.for_test.is_empty() {
                (None, None)
            } else {
                // A test-only directory can omit its production graph node.
                // Its private names still belong to this build group.
                let raw = self.names.intern(&package.for_test)?;
                let id = match aliases.get(&raw) {
                    Some(&id) => id,
                    None => self
                        .names
                        .intern(&format!("{group}:{}", package.for_test))?,
                };
                (Some(Arc::clone(self.names.value(raw))), Some(id))
            };
            // Persisted package proofs use these exact normalized bytes.
            let directory = self.directories.intern(path_key(&package.dir));
            let id = aliases[&raw];
            let canonical_path = import_path(self.names.value(id));
            let canonical = match self.names.ids.get(canonical_path) {
                Some(&name) => name,
                None => {
                    let path = canonical_path.to_owned();
                    self.names.intern(&path)?
                }
            };
            let name = self.names.intern(&package.name)?;
            let module_path = package
                .module
                .as_ref()
                .filter(|module| !module.path.is_empty())
                .map(|module| self.names.intern(&module.path))
                .transpose()?;
            let number = PackageId::new(self.packages.len())?;
            let owner = StagedPackage {
                data: Package {
                    number,
                    id: Arc::clone(self.names.value(id)),
                    raw_import_path: Arc::clone(self.names.value(raw)),
                    raw_for_test,
                    import_path: Arc::clone(self.names.value(canonical)),
                    name: Arc::clone(self.names.value(name)),
                    files,
                    load_error,
                    directory,
                    import_map: Box::default(),
                    for_test: None,
                    external,
                    groups: vec![group],
                    standard: package.goroot,
                    direct_dependency: package
                        .module
                        .as_ref()
                        .is_some_and(|m| !m.main && !m.indirect),
                    module_path: module_path.map(|path| Arc::clone(self.names.value(path))),
                },
                imports: import_map,
                tested,
            };
            if let Some(selected) = self.reuse_package(raw, id, &owner, group) {
                let selected = self.names.ids[self.packages[selected.index()].data.id()];
                reused.insert(id, selected);
                aliases.insert(raw, selected);
            } else {
                added.push((number, imports));
                self.names.set_package(id, number);
                self.packages.push(owner);
            }
        }
        for (id, imports) in added {
            check_load_cancelled(cancelled)?;
            let owner = &mut self.packages[id.index()];
            owner.remap_imports(&reused);
            for import in &imports {
                let selected = owner.imports.get(import).and_then(Option::as_ref);
                // Keep reverse edges both to the selected test variant and to
                // the ordinary imported package used by project-wide searches.
                for dependency in selected.into_iter().chain(aliases.get(import)) {
                    self.importers.entry(*dependency).or_default().push(id);
                }
            }
        }
        for error in &mut self.errors[first_error..] {
            error.package_id = self
                .names
                .ids
                .get(error.import_path.as_str())
                .and_then(|raw| aliases.get(raw))
                .map(|&id| self.names.value(id).to_string());
        }
        self.group_imports.push(aliases);
        Ok(())
    }

    fn reuse_package(
        &mut self,
        raw: NameId,
        id: NameId,
        owner: &StagedPackage,
        group: usize,
    ) -> Option<PackageId> {
        if raw == id {
            return None;
        }
        // Independent modules may bind the same Go import path to different sources.
        let variants = self.alternate_ids.entry(raw).or_default();
        let selected = self
            .names
            .package(raw)
            .into_iter()
            .chain(variants.iter().copied())
            .find(|id| self.packages[id.index()].same_build(owner, &self.files.files));
        if let Some(id) = selected {
            let existing = &mut self.packages[id.index()].data;
            existing.direct_dependency |= owner.data.direct_dependency;
            existing.groups.push(group);
            return Some(id);
        }
        variants.push(owner.data.number);
        None
    }
}

pub(crate) fn is_symbol_source(key: &Path) -> bool {
    key.extension().is_some_and(|extension| extension == "go")
        && key
            .file_name()
            .is_some_and(|name| !name.to_string_lossy().starts_with(['.', '_']))
        && !key
            .components()
            .any(|component| component.as_os_str() == "vendor")
}

pub(crate) fn is_go_manifest(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| matches!(name, "go.mod" | "go.sum" | "go.work" | "go.work.sum"))
}

pub(crate) fn is_watched_go_file(path: &Path) -> bool {
    path.extension().is_some_and(|extension| extension == "go") || is_go_manifest(path)
}

pub(crate) fn path_key(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let path = path.to_string_lossy().replace('/', "\\").to_lowercase();
        if let Some(unc) = path.strip_prefix("\\\\?\\unc\\") {
            return PathBuf::from(format!("\\\\{unc}"));
        }
        if let Some(disk) = path.strip_prefix("\\\\?\\") {
            return PathBuf::from(disk);
        }
        PathBuf::from(path)
    }
    #[cfg(not(windows))]
    path.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::semantic::{DefinitionKind, Engine, QueryProgress};
    use crate::test_support::TestProject;
    use lsp_types::{Position, Range};
    use serde_json::json;

    #[cfg(windows)]
    #[test]
    fn file_pool_preserves_windows_spellings_and_merges_disk_and_unc_keys() {
        let mut pool = FileBuilder::default();
        for (first, second, expected) in [
            (r"C:\SRC\File.go", r"\\?\C:\src\FILE.go", r"c:\src\file.go"),
            (
                r"\\Server\Share\File.go",
                r"\\?\UNC\SERVER\SHARE\FILE.go",
                r"\\server\share\file.go",
            ),
            (
                r"C:/mixed/File.go",
                r"c:\mixed\file.go",
                r"c:\mixed\file.go",
            ),
        ] {
            let a = pool.intern(first.into()).unwrap();
            let b = pool.intern(second.into()).unwrap();
            assert_ne!(a, b);
            assert_eq!(pool.intern(first.into()).unwrap(), a);
            assert_eq!(pool.files.path(a).as_os_str(), first);
            assert_eq!(pool.files.path(b).as_os_str(), second);
            assert_eq!(
                pool.files
                    .original_id_at(Path::new(expected), Path::new(first)),
                Some(a)
            );
            assert_eq!(
                pool.files
                    .original_id_at(Path::new(expected), Path::new(second)),
                Some(b)
            );
            let key = &pool.files.key_of_file(a).path;
            assert_eq!(key.as_os_str(), expected);
            assert!(Arc::ptr_eq(key, &pool.files.key_of_file(b).path));
        }
    }

    #[test]
    fn promoted_graph_retains_variant_ownership_edges_and_stable_spelling() {
        let project = TestProject::new();
        let file = project.write("primary.go", "package sample\n");
        let dir = &project.root;
        let missing = dir.join("missing_test.go");
        let main = dir.join("generated").join("main.go");
        let base = json!({
            "Dir": dir, "ImportPath": "example.test/sample", "Name": "sample",
            "GoFiles": ["primary.go"], "CgoFiles": ["z_cgo.go"],
            "Imports": ["example.test/unresolved"],
            "ImportMap": {"example.test/unresolved": "absent"}
        });
        let internal = json!({
            "Dir": dir, "ImportPath": "example.test/sample [example.test/sample.test]",
            "Name": "sample", "ForTest": "example.test/sample",
            "GoFiles": ["primary.go", "missing_test.go"], "CgoFiles": ["z_cgo.go"]
        });
        let external = json!({
            "Dir": dir, "ImportPath": "example.test/sample_test [example.test/sample.test]",
            "Name": "sample_test", "ForTest": "example.test/sample",
            "GoFiles": ["external_test.go"], "Imports": ["example.test/sample"],
            "ImportMap": {"example.test/sample": "example.test/sample [example.test/sample.test]"}
        });
        let generated = json!({
            "Dir": dir, "ImportPath": "example.test/sample.test", "Name": "main",
            "GoFiles": [&main]
        });
        let unresolved = json!({
            "Dir": dir.join("unresolved"), "ImportPath": "example.test/unresolved",
            "Name": "unresolved", "GoFiles": ["dep.go"]
        });
        let root = std::slice::from_ref(dir);
        let previous = Arc::new(Workspace::from_test_listing(root, &base.to_string(), false));
        let listing = format!("{generated}\n{external}\n{internal}\n{base}\n{unresolved}");
        let promoted = Workspace::from_test_listing(root, &listing, true);
        assert!(promoted.covers_production_groups(&previous));
        assert!(!previous.covers_production_groups(&promoted));
        assert_eq!(
            promoted
                .selected_file_stamp(&path_key(&file))
                .flatten()
                .unwrap()
                .len,
            15
        );
        assert_eq!(
            promoted.selected_file_stamp(&path_key(&missing)),
            Some(None)
        );
        assert_eq!(previous.selected_file_stamp(&path_key(&missing)), None);
        assert_eq!(
            promoted.selected_file_stamp(&path_key(&dir.join("outside.go"))),
            None
        );
        let base = promoted.package_of_file(&file).unwrap();
        let internal = promoted.package_of_file(&missing).unwrap();
        let external = promoted
            .package_of_file(&dir.join("external_test.go"))
            .unwrap();
        let generated = promoted.package_of_file(&main).unwrap();
        assert!(base.is_production());
        assert_eq!(internal.private_name_owner(), base.id());
        assert_ne!(external.private_name_owner(), base.id());
        assert_eq!(generated.id(), "example.test/sample.test");
        assert_eq!(
            promoted
                .same_package_variants(internal)
                .map(Package::id)
                .collect::<Vec<_>>(),
            [base.id(), internal.id(), external.id()]
        );
        assert_eq!(
            promoted.package_files(internal).collect::<Vec<_>>(),
            [&missing, &file, &dir.join("z_cgo.go")]
        );
        let raw = promoted.file_id(&file).unwrap();
        assert!(base.file_ids().contains(&raw) && internal.file_ids().contains(&raw));
        assert!(
            promoted
                .resolve_import(base, "example.test/unresolved")
                .is_none()
        );
        assert!(
            promoted
                .package_in_group_by_import(0, "example.test/unresolved")
                .is_some()
        );
        assert_eq!(
            promoted
                .resolve_import(external, base.import_path())
                .unwrap()
                .id(),
            internal.id()
        );
        for target in [base, internal] {
            assert_eq!(
                promoted
                    .direct_importers(target)
                    .map(Package::id)
                    .collect::<Vec<_>>(),
                [external.id()]
            );
        }

        let old_package = previous.package(base.id()).unwrap();
        let old_id = Arc::downgrade(old_package.shared_id());
        let old_path = Arc::downgrade(previous.file_path_arc(previous.file_id(&file).unwrap()));
        let snapshot = Arc::clone(&previous);
        drop(previous);
        assert!(old_id.upgrade().is_some());
        assert!(old_path.upgrade().is_some());
        drop(snapshot);
        assert!(old_id.upgrade().is_none());
        assert!(old_path.upgrade().is_none());
        assert_eq!(promoted.file_path(raw).as_os_str(), file.as_os_str());
    }

    #[test]
    fn workspace_graph_keeps_vendor_selection_and_build_tags() {
        let project = TestProject::new();
        project.write(
            "go.mod",
            "module example.test/app\n\ngo 1.22\n\nrequire example.test/dep v1.0.0\n",
        );
        project.write(
            "vendor/modules.txt",
            "# example.test/dep v1.0.0\n## explicit; go 1.22\nexample.test/dep\n",
        );
        let dep = project.write("vendor/example.test/dep/dep.go", "package dep\n");
        let baseline = project.write("default.go", "package app\nimport _ \"example.test/dep\"\n");
        let tagged = project.write("tagged.go", "//go:build sampletag\n\npackage app\n");
        let environment = GoEnvironment::capture().with_overrides(BTreeMap::from([
            ("GOWORK".into(), "off".into()),
            ("GOFLAGS".into(), "-mod=vendor".into()),
        ]));
        let folders = std::slice::from_ref(&project.root);
        let graph = Workspace::load_roots_in_environment(folders, false, &environment).unwrap();
        let app = graph.package_of_file(&baseline).unwrap();
        assert!(graph.package_of_file(&tagged).is_none());
        let vendor = graph.resolve_import(app, "example.test/dep").unwrap();
        assert_eq!(graph.package_files(vendor).collect::<Vec<_>>(), [&dep]);
        let tagged_environment = environment.with_overrides(BTreeMap::from([
            ("GOWORK".into(), "off".into()),
            ("GOFLAGS".into(), "-mod=vendor -tags=sampletag".into()),
        ]));
        let tagged_graph =
            Workspace::load_roots_in_environment(folders, false, &tagged_environment).unwrap();
        assert_eq!(
            tagged_graph.package_of_file(&tagged).unwrap().id(),
            app.id()
        );
        assert!(graph.package_of_file(&tagged).is_none());
    }

    #[test]
    fn rename_detects_parent_module_changes_for_each_independent_folder() {
        let project = TestProject::new();
        for name in ["left", "right"] {
            project.write(
                &format!("{name}/go.mod"),
                &format!("module example.test/{name}\n\ngo 1.22\n"),
            );
            project.write(
                &format!("{name}/pkg/source.go"),
                "package pkg\nconst Value = 1\n",
            );
        }
        let folders = ["left/pkg", "right/pkg"].map(|name| project.root.join(name));
        let environment = GoEnvironment::capture();
        let workspace = Workspace::load_roots_for_rename(&folders, false, &environment).unwrap();
        assert!(workspace.rename_inputs_current(&environment).unwrap());
        assert!(workspace.package("example.test/right/pkg").is_some());
        project.write("right/go.mod", "module example.test/renamed\n\ngo 1.22\n");
        assert!(
            !workspace.rename_inputs_current(&environment).unwrap(),
            "the second folder's parent go.mod changed"
        );
    }

    #[test]
    fn workspace_rename_tracks_external_work_file_in_the_session_environment() {
        let project = TestProject::new();
        let folder = project.root.join("folder");
        project.write("folder/go.mod", "module example.test/folder\n\ngo 1.22\n");
        project.write("folder/example.go", "package folder\n");
        let work = "outside/custom.work";
        let work_file = project.write(work, "go 1.22\n\nuse ../folder\n");
        let startup = GoEnvironment::capture();
        let overrides = BTreeMap::from([
            ("GO111MODULE".into(), "on".into()),
            ("GOWORK".into(), work_file.to_str().unwrap().into()),
        ]);
        let environment = startup.with_overrides(overrides.clone());
        let folders = [folder];
        let workspace = Workspace::load_roots_for_rename(&folders, false, &environment).unwrap();
        assert!(workspace.package("example.test/folder").is_some());
        assert!(workspace.rename_inputs_current(&environment).unwrap());

        let mut changed = overrides;
        changed.insert("GOFLAGS".into(), "-tags=changed".into());
        let changed = startup.with_overrides(changed);
        assert!(!workspace.rename_inputs_current(&changed).unwrap());

        project.write(work, "go 1.22\n\nuse ../folder\n\n// changed\n");
        assert!(!workspace.rename_inputs_current(&environment).unwrap());
    }

    #[test]
    fn workspace_loads_canonical_imports_from_two_session_gopath_entries() {
        let project = TestProject::new();
        let server = project.root.join("server");
        let base = project.root.join("serverbase");
        let caller = project.write(
            "server/src/example.test/server/caller.go",
            "package server\nimport \"example.test/serverbase\"\nconst Use = serverbase.Value\n",
        );
        project.write(
            "serverbase/src/example.test/serverbase/base.go",
            "package serverbase\nconst Value = 1\n",
        );
        let environment = GoEnvironment::capture().with_overrides(BTreeMap::from([
            ("GO111MODULE".into(), String::new()),
            ("GOENV".into(), "off".into()),
            ("GOWORK".into(), String::new()),
            (
                "GOPATH".into(),
                std::env::join_paths([&server, &base])
                    .unwrap()
                    .into_string()
                    .unwrap(),
            ),
        ]));
        let single_package = caller.parent().unwrap().to_path_buf();
        for folders in [
            vec![single_package],
            vec![server.clone()],
            vec![server, base],
            vec![project.root.clone()],
        ] {
            let workspace =
                Workspace::load_roots_in_environment(&folders, false, &environment).unwrap();
            assert!(workspace.package_errors().is_empty(), "{folders:?}");
            let owner = workspace.package_of_file(&caller).unwrap();
            assert_eq!(owner.id(), "example.test/server");
            assert_eq!(
                workspace
                    .resolve_import(owner, "example.test/serverbase")
                    .unwrap()
                    .id(),
                "example.test/serverbase"
            );
        }
    }

    #[test]
    fn parses_package_error_positions_from_the_right() {
        let project = TestProject::new();
        let dir = project.root.join("pkg");
        for (pos, file, line, column) in [
            (r"C:\src\broken.go:12:5", r"C:\src\broken.go", 12, Some(5)),
            (r"C:\src\broken.go:12", r"C:\src\broken.go", 12, None),
            ("/src/broken.go:7:2", "/src/broken.go", 7, Some(2)),
            ("/src/broken.go:7", "/src/broken.go", 7, None),
        ] {
            assert_eq!(
                error_position(pos, &project.root, &dir),
                (Some(PathBuf::from(file)), Some(line), column)
            );
        }
        assert_eq!(
            error_position("broken.go:12", &project.root, &dir),
            (Some(dir.join("broken.go")), Some(12), None)
        );
        assert_eq!(
            error_position("go.mod", &project.root, Path::new("")),
            (Some(project.root.join("go.mod")), None, None)
        );
        let file = project.write("other/broken.go", "package broken\n");
        assert_eq!(
            error_position("other/broken.go:3:1", &project.root, &dir),
            (Some(file), Some(3), Some(1))
        );
        assert_eq!(error_position("", &project.root, &dir), (None, None, None));
    }

    #[test]
    fn retains_direct_and_dependency_errors_even_without_navigable_files() {
        let project = TestProject::new();
        let id = "example.test/pkg [example.test/pkg.test]";
        let dep = json!({"ImportStack": ["example.test/pkg", "missing"], "Err": "unknown import"});
        let broken = json!({
            "Dir": project.root.join("pkg"), "ImportPath": id, "ForTest": "example.test/pkg",
            "GoFiles": [], "Error": {"Pos": "broken_test.go:8:3", "Err": "parse failed"},
            "DepsErrors": [dep, dep], "Module": {"Main": true, "Path": "example.test/pkg"},
        });
        let missing = json!({
            "ImportPath": "missing", "Name": "missing", "Error": {
                "ImportStack": null, "Pos": "go.mod:2", "Err": "unknown module"
            }
        });
        let healthy = json!({
            "Dir": project.root, "ImportPath": "example.test/importer", "Name": "importer",
            "GoFiles": ["ok.go"], "DepsErrors": [dep],
        });
        let empty = json!({
            "Dir": project.root.join("empty"), "ImportPath": "z.test/empty", "Name": "empty",
            "GoFiles": [], "Error": { "Err": "no Go files" }
        });
        let records = [&missing, &broken, &healthy, &broken, &empty];
        let load = |records: &[&serde_json::Value]| {
            let listing = records
                .iter()
                .map(|record| record.to_string())
                .collect::<Vec<_>>()
                .join("\n");
            Workspace::from_test_listing(std::slice::from_ref(&project.root), &listing, true)
        };
        let workspace = load(&records);
        assert_eq!(
            workspace.package_errors(),
            load(&[&empty, &healthy, &broken, &missing]).package_errors()
        );
        assert_eq!(workspace.package_errors().len(), 5);
        assert!(workspace.package(id).is_none());
        assert!(
            !workspace
                .package("example.test/importer")
                .unwrap()
                .load_error
        );
        assert_eq!(workspace.module_paths(), ["example.test/pkg"]);
        let errors = workspace.package_errors();
        assert_eq!(
            errors[1],
            PackageLoadError {
                group_id: 0,
                import_path: id.into(),
                package_id: None,
                package_dir: Some(project.root.join("pkg")),
                package_name: String::new(),
                for_test: "example.test/pkg".into(),
                kind: PackageErrorKind::Direct,
                message: "parse failed".into(),
                import_stack: Vec::new(),
                path: Some(project.root.join("pkg/broken_test.go")),
                line: Some(8),
                column: Some(3),
            }
        );
        assert_eq!(
            errors[2],
            PackageLoadError {
                group_id: 0,
                import_path: id.into(),
                package_id: None,
                package_dir: Some(project.root.join("pkg")),
                package_name: String::new(),
                for_test: "example.test/pkg".into(),
                kind: PackageErrorKind::Dependency,
                message: "unknown import".into(),
                import_stack: vec!["example.test/pkg".into(), "missing".into()],
                path: None,
                line: None,
                column: None,
            }
        );
        assert_eq!(errors[3].path, Some(project.root.join("go.mod")));
        assert_eq!((errors[3].line, errors[3].column), (Some(2), None));
        assert_eq!(errors[4].message, "no Go files");
    }

    #[test]
    fn merges_independent_module_graphs_and_resolves_each_folders_replacements() {
        let project = TestProject::new();
        project.write("common/go.mod", "module example.test/common\n\ngo 1.22\n");
        let common = project.write("common/common.go", "package common\n");
        for folder in ["one", "two"] {
            project.write(&format!("{folder}/go.mod"), &format!(
                "module example.test/{folder}\n\ngo 1.22\n\nrequire (\nexample.test/common v0.0.0\nexample.test/dep v0.0.0\n)\nreplace example.test/common => ../common\nreplace example.test/dep => ../dep-{folder}\n"
            ));
            project.write(&format!("{folder}/app.go"), &format!(
                "package {folder}\nimport (\n_ \"example.test/common\"\n_ \"example.test/dep\"\n_ \"example.test/{folder}/missing\"\n)\n"
            ));
            project.write(
                &format!("dep-{folder}/go.mod"),
                "module example.test/dep\n\ngo 1.22\n",
            );
            project.write(&format!("dep-{folder}/dep.go"), "package dep\n");
        }
        let folders = [project.root.join("two"), project.root.join("one")];
        let workspace = Workspace::load_roots(&folders, false).unwrap();
        assert_eq!(
            workspace.roots(),
            [
                path_key(&folders[1].canonicalize().unwrap()),
                path_key(&folders[0].canonicalize().unwrap())
            ]
        );
        assert_eq!(
            workspace.module_paths(),
            ["example.test/one", "example.test/two"]
        );
        let common = workspace.package_of_file(&common).unwrap();
        assert_eq!(
            workspace
                .direct_importers(common)
                .map(Package::id)
                .collect::<Vec<_>>(),
            ["example.test/one", "example.test/two"]
        );
        for folder in ["one", "two"] {
            let file = project.root.join(folder).join("app.go");
            let owner = workspace.package_of_file(&file).unwrap();
            let dep = workspace.resolve_import(owner, "example.test/dep").unwrap();
            assert_eq!(dep.import_path(), "example.test/dep");
            assert_eq!(dep.module_path(), Some("example.test/dep"));
            assert!(dep.is_direct_dependency());
            let dep_file = project.root.join(format!("dep-{folder}/dep.go"));
            assert_eq!(dep.id(), workspace.package_of_file(&dep_file).unwrap().id());
            assert_eq!(
                workspace
                    .direct_importers(dep)
                    .map(Package::id)
                    .collect::<Vec<_>>(),
                [owner.id()]
            );
            assert_eq!(
                workspace
                    .resolve_import(owner, "example.test/common")
                    .unwrap()
                    .id(),
                common.id()
            );
            assert!(
                workspace
                    .package_errors()
                    .iter()
                    .any(|error| error.package_id.as_deref() == Some(owner.id())
                        && error.kind == PackageErrorKind::Dependency
                        && error.path.as_ref() == Some(&file)
                        && error.line == Some(5))
            );
        }
    }

    #[test]
    fn groups_selected_go_work_members_without_loading_unselected_siblings() {
        let project = TestProject::new();
        project.write("go.work", "go 1.22\n\nuse (\n./one\n./two\n./three\n)\n");
        for name in ["one", "two", "three"] {
            project.write(
                &format!("{name}/go.mod"),
                &format!("module example.test/{name}\n\ngo 1.22\n"),
            );
            project.write(&format!("{name}/pkg.go"), &format!("package {name}\n"));
        }
        let folders = [project.root.join("one"), project.root.join("two")];
        project.write("one/pkg.go", "package one\nimport _ \"example.test/two\"\n");
        project.write(
            "two/pkg.go",
            "package two\nimport _ \"example.test/two/missing\"\n",
        );
        let environment = GoEnvironment::capture();
        let groups = folder_groups(&folders, &environment, None).unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].folders, folders);
        let workspace = Workspace::load_roots(&folders, false).unwrap();
        assert_eq!(
            workspace.module_paths(),
            ["example.test/one", "example.test/two"]
        );
        assert!(workspace.package("example.test/three").is_none());
        let error = workspace
            .package_errors()
            .iter()
            .find(|error| error.package_id.as_deref() == Some("example.test/one"))
            .unwrap();
        let path = error.path.as_deref().unwrap();
        let owner = workspace.package_of_file(path).unwrap();
        assert_eq!(owner.id(), "example.test/two");
        assert_eq!(
            crate::protocol::path_uri(path).unwrap(),
            crate::protocol::path_uri(workspace.package_files(owner).next().unwrap()).unwrap()
        );

        let overlapping = [project.root.clone(), folders[0].clone()];
        let groups = folder_groups(&overlapping, &environment, None).unwrap();
        assert_eq!(groups[0].roots.as_ref().unwrap().len(), 3);
        let workspace = Workspace::load_roots(&overlapping, false).unwrap();
        assert_eq!(workspace.roots().len(), 3);
        assert_eq!(workspace.navigation_packages().count(), 3);
    }

    #[test]
    fn workspace_group_failures_preserve_definition_and_block_rename() {
        let project = TestProject::new();
        project.write("healthy/go.mod", "module example.test/healthy\n\ngo 1.22\n");
        let target = project.write("healthy/lib/lib.go", "package lib\nconst Value = 1\n");
        let source = project.write(
            "healthy/app.go",
            "package app\nimport \"example.test/healthy/lib\"\nconst Use = lib.Value\n",
        );
        project.write(
            "broken/go.mod",
            "module example.test/healthy\n\ninvalid directive\n",
        );
        let broken = project.write("broken/app.go", "package app\nconst Use = 2\n");
        let folders = ["healthy", "absent", "broken"].map(|folder| project.root.join(folder));
        let workspace =
            Workspace::load_roots_for_rename(&folders, true, &GoEnvironment::capture()).unwrap();
        assert_eq!(workspace.navigation_packages().count(), 2);
        assert_eq!(workspace.package_errors().len(), 2);
        assert!(workspace.package_of_file(&broken).is_none());
        for (path, command) in [(&folders[1], "go env"), (&folders[2], "go list")] {
            let group = workspace.group_for_path(&path.join("app.go")).unwrap();
            assert_ne!(Some(group), workspace.group_for_path(&source));
            let error = workspace
                .package_errors()
                .iter()
                .find(|error| error.group_id == group)
                .unwrap();
            assert_eq!(error.kind, PackageErrorKind::Group);
            assert!(error.package_id.is_none());
            assert!(error.message.contains(command), "{error:?}");
        }
        let mut engine = Engine::new(folders[0].clone());
        assert!(engine.install_workspace(engine.workspace_load(), workspace));
        let cursor = Position::new(2, 17);
        let QueryProgress::Ready(Some((path, range))) = engine
            .definition(&source, cursor, DefinitionKind::Declaration)
            .unwrap()
        else {
            panic!("definition should resolve in the healthy group");
        };
        assert_eq!(path_key(&path), path_key(&target));
        assert_eq!(range, Range::new(Position::new(1, 6), Position::new(1, 11)));
        let failure = engine.prepare_rename(&source, cursor).err().unwrap();
        assert!(failure.to_string().contains("complete package graph"));
    }

    #[test]
    fn workspace_group_errors_use_canonical_ids_and_deduplicate_within_each_group() {
        let project = TestProject::new();
        let roots: Vec<_> = ["first", "second"]
            .map(|folder| project.root.join(folder))
            .into();
        let raw = "example.test/app";
        let mut listing = PackageListing::default();
        for root in &roots {
            let error =
                json!({"ImportStack": [raw, "example.test/missing"], "Err": "missing package"});
            let owner = json!({
                "Dir": root, "ImportPath": raw, "Name": "app", "GoFiles": ["app.go"],
                "DepsErrors": [error, error],
            });
            let missing = json!({"ImportPath": "example.test/missing", "Error": error});
            let records = format!("{owner}\n{missing}");
            listing
                .add_group(root, read_packages(records.as_bytes()).unwrap(), None)
                .unwrap();
        }
        let scopes = roots
            .iter()
            .map(|root| GroupScope {
                folders: vec![path_key(root)],
                roots: Vec::new(),
            })
            .collect();
        let workspace = Workspace::from_listing(
            roots.clone(),
            scopes,
            listing,
            false,
            &GoEnvironment::capture(),
            SystemTime::now(),
            None,
        )
        .unwrap();
        assert_eq!(workspace.package_errors().len(), 4);
        for (group, root) in roots.iter().enumerate() {
            let package = workspace.package_of_file(&root.join("app.go")).unwrap();
            let mut errors = workspace
                .package_errors()
                .iter()
                .filter(|error| error.group_id == group);
            let attributed = errors.next().unwrap();
            assert_eq!(attributed.package_id.as_deref(), Some(package.id()));
            assert_eq!(attributed.import_path, raw);
            assert_eq!(attributed.import_stack, [raw, "example.test/missing"]);
            let missing = errors.next().unwrap();
            assert!(missing.package_id.is_none());
            assert_eq!(missing.import_path, "example.test/missing");
            assert_eq!(missing.kind, PackageErrorKind::Direct);
        }
        assert!(workspace.package(&format!("1:{raw}")).is_some());
    }

    #[test]
    fn workspace_test_only_package_has_group_local_private_names() {
        let project = TestProject::new();
        let module = "module example.test/same\n\ngo 1.22\n";
        project.write("first/go.mod", module);
        project.write("second/go.mod", module);
        let production = project.write("first/sample.go", "package sample\nfunc private() {}\n");
        let test_only = project.write(
            "second/sample_test.go",
            "package sample\nfunc private() {}\n",
        );
        let folders = ["first", "second"].map(|folder| project.root.join(folder));
        let workspace = Workspace::load_roots(&folders, true).unwrap();
        let production = workspace.package_of_file(&production).unwrap();
        let test_only = workspace.package_of_file(&test_only).unwrap();
        assert_eq!(test_only.test_of(), Some("example.test/same"));
        assert_ne!(
            test_only.private_name_owner(),
            production.private_name_owner()
        );
        assert!(
            workspace
                .package_in_group_by_import(test_only.group_id(), "example.test/same")
                .is_none()
        );
    }

    #[test]
    fn workspace_does_not_discover_unregistered_nested_modules() {
        let project = TestProject::new();
        project.write("go.mod", "module example.test/outer\n\ngo 1.22\n");
        project.write("outer.go", "package outer\n");
        project.write("nested/go.mod", "module example.test/nested\n\ngo 1.22\n");
        let nested = project.write("nested/nested.go", "package nested\n");
        let workspace = Workspace::load(&project.root, false).unwrap();
        assert!(workspace.package("example.test/outer").is_some());
        assert!(workspace.package("example.test/nested").is_none());
        assert!(workspace.package_of_file(&nested).is_none());
        let workspace =
            Workspace::load_roots(&[project.root.clone(), project.root.join("nested")], false)
                .unwrap();
        assert!(workspace.package_of_file(&nested).is_some());
        let outer = workspace.package("example.test/outer").unwrap();
        assert!(
            workspace
                .resolve_import(outer, "example.test/nested")
                .is_none()
        );
    }
}
