use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Weak,
    atomic::{AtomicBool, Ordering},
};

use anyhow::Result;
use lsp_types::CompletionItemKind as Kind;

use crate::go_environment::GoEnvironment;
use crate::semantic::{
    SharedLoadPending,
    index::{
        CachedNavigationText, CompletionRead, ExportNames, ExportNamesRead, FileIndex, IndexReader,
    },
    resolver::{ResolvedSymbol, Resolver},
    shared_disk::Lru,
    snapshot::{DocumentSnapshot, EngineSnapshot},
    source::{check_optional_cancelled, is_test_source},
};
use crate::symbols::{Container, Symbol, SymbolKind, TypeRef, TypeRefKind};
use crate::telemetry::{self, DeclarationOrigin};
use crate::workspace::{Package, Workspace, path_key};

use super::candidates::{export_fallback, export_kind, resolved_export_candidate};
use super::cursor::{Edit, identifier_char, identifier_start};
use super::expected::{Expected, named_key};
use super::exports::{CompletionExport, ExportFile, SliceTypes, Unproven};
use super::prefilter::{Batch, Decision, FileNames, Input, SOURCE_LIMIT, Scanner};
use super::profile::Phase;
use super::ranking::{
    AUTO_IMPORT, Candidate, Insert, Match, SYMBOL, Weight, match_member_hump, match_name,
    match_start, package_priority,
};
use super::render::{
    CompletionEdits, Description, PendingImport, SourceRev, Target, describe, package_name,
};
use super::sdk::{Catalog, Inventory};
use super::{CompletionClientCapabilities, StaleCompletion, Trace, stale_presentation};
use crate::telemetry::ExportRoute as Route;

mod capacity;

const BATCH_SIZE: usize = SOURCE_LIMIT;
const COMPLETION_LIMIT: usize = 1000;
const MATCH_PACKAGE_LIMIT: usize = 2048;
const MATCH_BYTES: usize = 8 * 1024 * 1024;

pub(super) struct FileImport {
    pub(super) path: String,
    pub(super) qualifier: String,
    pub(super) in_graph: bool,
}

pub(super) enum Selection {
    Name { auto_import: bool },
    Qualifier { name: String, start: usize },
}

pub(super) struct SymbolSearch {
    pub(super) selection: Selection,
    pub(super) types_only: bool,
    pub(super) address_of: bool,
    pub(super) literal: bool,
    pub(super) declared: HashSet<String>,
    pub(super) skipped_package_names: HashSet<String>,
    pub(super) imports: Vec<FileImport>,
    pub(super) expected: Option<Expected>,
}

pub(super) enum SearchKind {
    Path { close: Option<char> },
    Symbols(SymbolSearch),
}

pub(in crate::semantic) struct ImportCache {
    generation: Option<u64>,
    graph: Vec<Arc<Importable>>,
    prewarm: ImportPrewarm,
    sdk: Option<Arc<Catalog>>,
    sdk_indexes: HashMap<Arc<Path>, CachedSdkIndex>,
    sdk_matches: HashMap<Arc<str>, SdkMatches>,
    package_matches: Lru<Arc<str>, PackageMatches>,
    #[cfg(test)]
    summary_refinements: usize,
    scanner: Scanner,
}

#[derive(Clone)]
pub(super) struct ImportPrewarm {
    inventory: Inventory,
    signal: crossbeam_channel::Sender<()>,
    wake: crossbeam_channel::Receiver<()>,
    #[cfg(test)]
    empty_sdk: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Importable {
    pub(super) path: Arc<str>,
    name: Arc<str>,
    directory: Arc<Path>,
    vendor_parent: Option<Arc<Path>>,
    prefilter_disk: bool,
    project: bool,
    package_id: Option<Arc<str>>,
    pub(super) files: Arc<[ImportFile]>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct ImportFile {
    pub(super) path: Arc<Path>,
    pub(super) key: Arc<Path>,
}

struct SdkMatches {
    matcher: SymbolMatcher<'static>,
    binding: Binding,
    generation: u64,
    parent: Arc<Importable>,
    files: SelectedFiles,
    names_validated: bool,
}

#[derive(Clone)]
enum SelectedFiles {
    All,
    Subset(Arc<[u32]>),
    WithDrafts(Arc<[ImportFile]>),
}

impl SelectedFiles {
    fn len(&self, entry: &Importable) -> usize {
        match self {
            Self::All => entry.files.len(),
            Self::Subset(indices) => indices.len(),
            Self::WithDrafts(files) => files.len(),
        }
    }

    fn get<'a>(&'a self, entry: &'a Importable, index: usize) -> &'a ImportFile {
        match self {
            Self::All => &entry.files[index],
            Self::Subset(indices) => &entry.files[indices[index] as usize],
            Self::WithDrafts(files) => &files[index],
        }
    }

    fn ordinal(&self, index: usize) -> usize {
        match self {
            Self::Subset(indices) => indices[index] as usize,
            Self::All | Self::WithDrafts(_) => index,
        }
    }

    fn draft_view(&self) -> Option<&Arc<[ImportFile]>> {
        match self {
            Self::WithDrafts(files) => Some(files),
            Self::All | Self::Subset(_) => None,
        }
    }
}

struct PackageMatches {
    parent: Arc<Importable>,
    drafts: Option<Arc<[ImportFile]>>,
    binding: Binding,
    matcher: SymbolMatcher<'static>,
    sdk_generation: Option<u64>,
    files: HashMap<Arc<Path>, CachedFileMatches>,
    bytes: usize,
}

struct CachedFileMatches {
    names: Weak<ExportNames>,
    hits: Arc<[ExportHit]>,
}

impl CachedFileMatches {
    fn for_summary(&self, names: &Arc<ExportNames>) -> Option<&Arc<[ExportHit]>> {
        let old_names = self.names.upgrade()?;
        (Arc::ptr_eq(&old_names, names) || old_names == *names).then_some(&self.hits)
    }
}

struct PackageMatchBuild {
    previous: Option<PackageMatches>,
    current: PackageMatches,
}

impl PackageMatchBuild {
    fn new(
        cache: &mut ImportCache,
        parent: &Arc<Importable>,
        files: &SelectedFiles,
        binding: &Binding,
        matcher: &SymbolMatcher<'_>,
        sdk_generation: Option<u64>,
    ) -> Self {
        let drafts = files.draft_view();
        let previous = cache
            .package_matches
            .remove(parent.path.as_ref())
            .filter(|cached| {
                Arc::ptr_eq(&cached.parent, parent)
                    && cached.drafts.as_ref() == drafts
                    && &cached.binding == binding
                    && cached.sdk_generation == sdk_generation
                    && matcher.can_refine(&cached.matcher)
            });
        Self {
            previous,
            current: PackageMatches {
                parent: parent.clone(),
                drafts: drafts.cloned(),
                binding: binding.clone(),
                matcher: matcher.owned(),
                sdk_generation,
                files: HashMap::new(),
                bytes: size_of::<PackageMatches>()
                    + parent.path.len()
                    + binding.heap_weight()
                    + matcher.heap_weight()
                    + drafts.map_or(0, |files| {
                        std::mem::size_of_val(&**files)
                            + files
                                .iter()
                                .map(|file| {
                                    file.path.as_os_str().len() + file.key.as_os_str().len()
                                })
                                .sum::<usize>()
                    }),
            },
        }
    }

    fn match_file(
        &mut self,
        file: &ImportFile,
        names: Arc<ExportNames>,
        cancelled: Option<&AtomicBool>,
    ) -> Result<(MatchedExports, bool)> {
        let matcher = &self.current.matcher;
        let previous = self.previous.as_ref().and_then(|cached| {
            // Lookups revalidate all source proofs. A replaced summary must
            // start from its full name set even when the prefix narrowed.
            Some((
                &cached.matcher,
                cached.files.get(&file.key)?.for_summary(&names)?,
            ))
        });
        let reused = previous.is_some();
        let hits = match previous {
            Some((old, hits)) if old == matcher => hits.clone(),
            Some((_, hits)) => collect_export_hits(
                &names,
                matcher,
                hits.iter().map(|hit| hit.ordinal as usize),
                cancelled,
            )?,
            None => collect_export_hits(&names, matcher, 0..names.len(), cancelled)?,
        };
        let bytes = 2 * size_of::<(Arc<Path>, CachedFileMatches)>()
            + size_of::<[usize; 2]>()
            + std::mem::size_of_val(&*hits);
        if self.current.bytes + bytes <= MATCH_BYTES {
            self.current.bytes += bytes;
            self.current.files.insert(
                file.key.clone(),
                CachedFileMatches {
                    names: Arc::downgrade(&names),
                    hits: hits.clone(),
                },
            );
        }
        Ok((MatchedExports { names, hits }, reused))
    }

    fn publish(self, cache: &mut ImportCache) {
        // Reuse only complete per-file name matches. Candidate admission
        // uses a separate budget and can stop before reaching these hits.
        let current = self.current;
        if !current.files.is_empty() {
            let bytes = current.bytes;
            cache
                .package_matches
                .insert_untracked(current.parent.path.clone(), current, bytes);
        }
    }
}

fn collect_export_hits(
    names: &ExportNames,
    matcher: &SymbolMatcher<'_>,
    ordinals: impl Iterator<Item = usize>,
    cancelled: Option<&AtomicBool>,
) -> Result<Arc<[ExportHit]>> {
    let mut matched_names = Vec::new();
    for ordinal in ordinals {
        check_optional_cancelled(cancelled)?;
        let (name, is_type) = names.entry(ordinal);
        if (!matcher.types_only || is_type)
            && let Some(matched) = matcher.match_symbol(name)
        {
            matched_names.push(ExportHit {
                ordinal: u32::try_from(ordinal).expect("export name ordinal"),
                matched,
            });
        }
    }
    Ok(matched_names.into())
}

struct MatchedExports {
    names: Arc<ExportNames>,
    hits: Arc<[ExportHit]>,
}

#[derive(Clone, Copy)]
struct ExportHit {
    ordinal: u32,
    matched: Match,
}

struct CachedSdkIndex {
    text: CachedNavigationText,
    index: Weak<FileIndex>,
    sdk_generation: Option<u64>,
}

impl ImportFile {
    pub(super) fn new(path: &Path) -> Self {
        let key = path_key(path);
        let path: Arc<Path> = path.into();
        let key = if key.as_os_str() == path.as_os_str() {
            Arc::clone(&path)
        } else {
            key.into()
        };
        Self { path, key }
    }
}

impl Default for ImportCache {
    fn default() -> Self {
        let (signal, wake) = crossbeam_channel::bounded(1);
        ImportPrewarm {
            inventory: Inventory::new(signal.clone()),
            signal,
            wake,
            #[cfg(test)]
            empty_sdk: None,
        }
        .cache()
    }
}

impl ImportPrewarm {
    pub(super) fn cache(self) -> ImportCache {
        ImportCache {
            generation: None,
            graph: Vec::new(),
            scanner: Scanner::new(self.signal.clone()),
            prewarm: self,
            sdk: None,
            sdk_indexes: HashMap::new(),
            sdk_matches: HashMap::new(),
            package_matches: Lru::new(MATCH_PACKAGE_LIMIT, MATCH_BYTES),
            #[cfg(test)]
            summary_refinements: 0,
        }
    }
}

impl ImportCache {
    pub(super) fn prewarm_snapshot(&self) -> ImportPrewarm {
        self.prewarm.clone()
    }

    pub(super) fn update_prewarm(&mut self, prewarm: ImportPrewarm) -> bool {
        if !self.prewarm.signal.same_channel(&prewarm.signal) {
            *self = prewarm.cache();
            true
        } else {
            self.prewarm = prewarm;
            false
        }
    }

    pub(super) fn clear_sdk_sources(&mut self) {
        self.sdk = None;
        self.sdk_indexes.clear();
        self.sdk_matches.clear();
        self.package_matches = Lru::new(MATCH_PACKAGE_LIMIT, MATCH_BYTES);
    }

    pub(in crate::semantic) fn prewarm(
        &self,
        root: &Path,
        environment: &GoEnvironment,
        refresh: bool,
    ) {
        self.prewarm.inventory.start(root, environment, refresh);
    }

    pub(in crate::semantic) fn sdk_root(&self) -> Option<PathBuf> {
        self.prewarm.inventory.root()
    }

    pub(super) fn has_sdk_catalog(&self, root: Option<&Path>) -> bool {
        self.sdk
            .as_ref()
            .is_some_and(|catalog| catalog.watch.is_some() && catalog.root_key() == root)
    }

    pub(in crate::semantic) fn wake(&self) -> &crossbeam_channel::Receiver<()> {
        &self.prewarm.wake
    }

    fn prepare(
        &mut self,
        generation: u64,
        workspace: &Workspace,
        cancelled: Option<&AtomicBool>,
    ) -> Result<()> {
        if self.generation == Some(generation) {
            return Ok(());
        }
        let previous: HashMap<_, _> = self
            .graph
            .iter()
            .filter_map(|entry| Some((entry.package_id.as_deref()?, entry)))
            .collect();
        let mut graph = Vec::new();
        for package in workspace
            .navigation_packages()
            .filter(|package| package.is_production())
        {
            check_optional_cancelled(cancelled)?;
            if let Some(entry) = previous.get(package.id())
                && entry.matches_selected_files(workspace, package)
            {
                graph.push(Arc::clone(entry));
            } else if let Some(entry) = Importable::from_graph(workspace, package, cancelled)? {
                graph.push(Arc::new(entry));
            }
        }
        self.graph = graph;
        self.generation = Some(generation);
        self.package_matches
            .retain(|_, cached| cached.parent.package_id.is_none());
        Ok(())
    }

    fn sdk(
        &mut self,
        workspace: &Workspace,
        root: &Path,
        environment: &GoEnvironment,
        trace: Option<&Trace>,
        indexes: &mut IndexReader<'_>,
    ) -> Result<Option<Arc<[Arc<Importable>]>>> {
        let cancelled = indexes.cancelled;
        check_optional_cancelled(cancelled)?;
        #[cfg(test)]
        if self.prewarm.empty_sdk.is_some() && self.prewarm.empty_sdk == self.generation {
            return Ok(Some(Arc::from([])));
        }
        self.prewarm.inventory.start(root, environment, false);
        let Some(catalog) = self.prewarm.inventory.ready() else {
            if self.prewarm.inventory.is_loading() {
                if let Some(trace) = trace {
                    trace.sdk("loading", None);
                }
                return Ok(None);
            }
            return Ok(Some(Arc::from([])));
        };
        if let Some(root) = self.prewarm.inventory.root() {
            workspace.share_sdk_root(&root);
            if let Some(graph_root) = workspace.sdk_root()
                && path_key(&root) != path_key(graph_root)
                && root.canonicalize().ok().map(|root| path_key(&root))
                    != graph_root.canonicalize().ok().map(|root| path_key(&root))
            {
                if let Some(trace) = trace {
                    trace.sdk("different graph SDK", Some(catalog.stats.clone()));
                }
                return Ok(Some(Arc::from([])));
            }
        }
        let cached = self.sdk.as_ref().filter(|old| Arc::ptr_eq(old, &catalog));
        if let Some(request) = &mut indexes.completion {
            let generation = request.observe_completion_sdk(catalog.watch.as_ref());
            if crate::telemetry::verbose() {
                crate::telemetry::event!("completion_sdk_watch", {
                    "present": catalog.watch.is_some(),
                    "generation": generation,
                    "catalog_reused": cached.is_some(),
                });
            }
            if catalog.watch.is_some() && generation != Some(0) {
                // Only the inventory can prove newly observed names. Keep
                // the fallback for this request while it rebuilds the snapshot.
                self.prewarm.inventory.start(root, environment, true);
            }
        }
        if let Some(trace) = trace {
            let mut stats = catalog.stats.clone();
            stats.reused = cached.is_some();
            trace.sdk(
                if stats.method == "unavailable" {
                    "unavailable"
                } else {
                    "ready"
                },
                Some(stats),
            );
        }
        if cached.is_some() {
            return Ok(Some(catalog.entries()));
        }
        if let Some(previous) = &self.sdk
            && let Some(root) = previous.root_key()
        {
            indexes.disk_names.retain(|path, _| !path.starts_with(root));
            if !previous.same_sdk(&catalog) {
                indexes.disk_index.retain(|path, _| !path.starts_with(root));
            }
        }
        let entries = catalog.attach(workspace, |path, names| {
            check_optional_cancelled(cancelled)?;
            indexes.disk_names.insert(Arc::clone(path), names.clone());
            Ok(())
        })?;
        if self.sdk.as_ref().is_some_and(|old| old.same_sdk(&catalog)) {
            // A new watch starts again at zero. Cached indexes must validate
            // their source before acquiring the new watch's proof.
            for cached in self.sdk_indexes.values_mut() {
                cached.sdk_generation = None;
            }
        } else {
            self.sdk_indexes.clear();
        }
        self.sdk_matches.clear();
        self.package_matches.retain(|_, cached| {
            cached.sdk_generation.is_none() && cached.parent.package_id.is_some()
        });
        self.sdk = Some(catalog);
        Ok(Some(entries))
    }

    fn cached_sdk_export(
        &mut self,
        indexes: &mut IndexReader<'_>,
        file: &Path,
        key: &Arc<Path>,
        sdk_generation: Option<u64>,
    ) -> Option<(Option<SourceRev>, Arc<FileIndex>)> {
        if !indexes.has_overlay(key)
            && let Some(cached) = self.sdk_indexes.get_mut(key)
            && let Some(index) = cached.index.upgrade()
        {
            let observed = watched_sdk_export(indexes, key, &cached.text, sdk_generation);
            // A verified catalogue-origin export can reuse the same watched
            // contents as the name prefilter. The request polls the watch
            // again before handing any candidate back.
            let trusted = observed.is_some() && observed == cached.sdk_generation;
            let proved = cached
                .text
                .read_ticket()
                .is_some_and(|ticket| ticket.source_sha256().is_some());
            if trusted
                || (cached.sdk_generation == sdk_generation || proved)
                    && indexes.completion_cached_text_is_current(file, key, &cached.text)
            {
                cached.sdk_generation = observed;
                let revision = cached
                    .text
                    .read_ticket()
                    .map(|ticket| SourceRev::Disk(ticket.source_revision()));
                return Some((revision, index));
            }
        }
        self.sdk_indexes.remove(key);
        None
    }

    fn export_index(
        &mut self,
        indexes: &mut IndexReader<'_>,
        file: &Path,
        key: &Arc<Path>,
        sdk_generation: Option<u64>,
    ) -> Result<Option<(Option<SourceRev>, Arc<FileIndex>)>> {
        let cancelled = indexes.cancelled;
        check_optional_cancelled(cancelled)?;
        indexes.observe_completion_path(key);
        if let Some(overlay) = indexes.documents.get(key.as_ref()) {
            return Ok(Some((
                SourceRev::overlay(overlay),
                overlay.declaration_index(cancelled.unwrap_or(&AtomicBool::new(false)))?,
            )));
        }
        let source = match indexes.declaration_source(file) {
            Ok(Some(source)) => source,
            Err(error) if error.is::<SharedLoadPending>() || stale_presentation(&error) => {
                return Err(error);
            }
            _ => {
                check_optional_cancelled(cancelled)?;
                return Ok(None);
            }
        };
        indexes.validate_completion_declaration(file, key)?;
        if let Some(text) = indexes.verified_declaration_text(key) {
            let sdk_generation = watched_sdk_export(indexes, key, &text, sdk_generation);
            self.sdk_indexes.insert(
                Arc::clone(key),
                CachedSdkIndex {
                    text,
                    index: Arc::downgrade(&source.index),
                    sdk_generation,
                },
            );
        }
        Ok(Some((
            indexes.completion_revision(file),
            Arc::clone(&source.index),
        )))
    }

    pub(in crate::semantic) fn source_changed(&mut self, key: &Path) {
        self.sdk_indexes.remove(key);
        self.package_matches
            .retain(|_, cached| !cached.files.contains_key(key));
        if self
            .sdk
            .as_ref()
            .and_then(|catalog| catalog.root_key())
            .is_some_and(|root| key.starts_with(root))
        {
            self.sdk_matches.clear();
        }
    }

    fn matching_sdk_files(
        &mut self,
        entry: &Arc<Importable>,
        indexes: &IndexReader<'_>,
        binding: &Binding,
        matcher: &SymbolMatcher<'_>,
        generation: u64,
    ) -> Result<(SelectedFiles, bool)> {
        let previous = self.sdk_matches.get(&entry.path).filter(|cached| {
            cached.generation == generation
                && Arc::ptr_eq(&cached.parent, entry)
                && &cached.binding == binding
        });
        if let Some(cached) = previous.filter(|cached| &cached.matcher == matcher) {
            return Ok((cached.files.clone(), cached.names_validated));
        }
        // Each file omitted by the old matcher was rejected by a watched
        // summary. Unknown files stayed in the subset and still need checking.
        let input = previous
            .filter(|cached| matcher.can_refine(&cached.matcher))
            .map_or(&SelectedFiles::All, |cached| &cached.files);
        let mut matching = Vec::new();
        let mut names_validated = true;
        let mut select = |catalog_names: &HashMap<Arc<Path>, FileNames>| -> Result<()> {
            for index in 0..input.len(entry) {
                check_optional_cancelled(indexes.cancelled)?;
                let ordinal = input.ordinal(index);
                let file = &entry.files[ordinal];
                // A demand scan can replace a generic FileNames entry. The
                // inventory still owns the watched snapshot it observed.
                let matches = catalog_names.get(&file.key).and_then(|names| {
                    names.matches_watched(generation, matcher, indexes.cancelled)
                });
                if matches.is_none() {
                    names_validated = false;
                }
                if matches != Some(false) {
                    matching.push(u32::try_from(ordinal).expect("SDK package file index"));
                }
            }
            Ok(())
        };
        if let Some(catalog) = &self.sdk {
            catalog.with_data(|_, names| select(names))?;
        } else {
            select(indexes.disk_names)?;
        }
        let files = if matching.len() == entry.files.len() {
            SelectedFiles::All
        } else {
            SelectedFiles::Subset(matching.into())
        };
        self.sdk_matches.insert(
            Arc::clone(&entry.path),
            SdkMatches {
                matcher: matcher.owned(),
                binding: binding.clone(),
                generation,
                parent: Arc::clone(entry),
                files: files.clone(),
                names_validated,
            },
        );
        Ok((files, names_validated))
    }

    #[cfg(test)]
    pub(super) fn use_empty_sdk(&mut self, generation: u64, workspace: &Workspace) {
        self.prepare(generation, workspace, None).unwrap();
        self.prewarm.empty_sdk = Some(generation);
    }

    #[cfg(test)]
    pub(super) fn sdk_files(&self) -> impl Iterator<Item = &Path> {
        self.sdk_indexes.keys().map(AsRef::as_ref)
    }

    #[cfg(test)]
    pub(super) fn summary_refinements(&self) -> usize {
        self.summary_refinements
    }
}

fn watched_sdk_export(
    indexes: &IndexReader<'_>,
    key: &Path,
    text: &CachedNavigationText,
    sdk_generation: Option<u64>,
) -> Option<u64> {
    let generation = sdk_generation?;
    let names = indexes.disk_names.get(key)?;
    let ticket = text.read_ticket()?;
    (names.watched_exports(generation).is_some()
        && names.fingerprint() == ticket.fingerprint()
        && names.matches_observation(Some(ticket.observation())))
    .then_some(generation)
}

impl Importable {
    pub(super) fn catalog(
        path: Arc<str>,
        name: Arc<str>,
        directory: Arc<Path>,
        files: Vec<ImportFile>,
    ) -> Self {
        Self {
            name: if name == path {
                Arc::clone(&path)
            } else {
                name
            },
            path,
            directory,
            vendor_parent: None,
            prefilter_disk: true,
            project: false,
            package_id: None,
            files: files.into(),
        }
    }

    pub(super) fn share_workspace_files(
        &mut self,
        workspace: &Workspace,
        package: &Package,
        names: &mut HashMap<Arc<Path>, super::prefilter::FileNames>,
    ) {
        let (directory, name) = package.directory_and_name();
        if self.directory.as_os_str() != directory.as_os_str() || self.name.as_ref() != name {
            return;
        }
        self.directory = Arc::clone(package.shared_directory());
        self.path = Arc::clone(package.shared_import_path());
        self.name = Arc::clone(package.shared_name());
        for file in Arc::make_mut(&mut self.files) {
            if let Some(id) = workspace.file_id_at(&file.key, &file.path) {
                let path = workspace.file_path_arc(id);
                let key = workspace.file_key_arc(id);
                if path.as_os_str() == file.path.as_os_str()
                    && key.as_os_str() == file.key.as_os_str()
                {
                    if !Arc::ptr_eq(key, &file.key)
                        && let Some(names_for_file) = names.remove(file.key.as_ref())
                    {
                        names.insert(Arc::clone(key), names_for_file);
                    }
                    file.path = Arc::clone(path);
                    file.key = Arc::clone(key);
                }
            }
        }
    }

    fn matches_selected_files(&self, workspace: &Workspace, package: &Package) -> bool {
        let (directory, name) = package.directory_and_name();
        self.name.as_ref() == name
            && self.directory.as_ref() == directory
            && self.prefilter_disk == !package.load_error
            && self.project
                == (workspace.is_project_package(package) || self.vendor_parent.is_some())
            && self
                .files
                .iter()
                .map(|file| file.path.as_os_str())
                .eq(workspace
                    .package_files(package)
                    .filter(|file| !is_test_source(file))
                    .map(Path::as_os_str))
    }

    fn from_graph(
        workspace: &Workspace,
        package: &Package,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Option<Self>> {
        let (directory, name) = package.directory_and_name();
        let vendor = directory
            .ancestors()
            .find(|part| part.file_name().is_some_and(|name| name == "vendor"));
        let path = package.import_path();
        let path = path
            .rsplit_once("/vendor/")
            .map_or(path, |(_, suffix)| suffix);
        let path = path.strip_prefix("vendor/").unwrap_or(path);
        if !valid_package(path, name) {
            return Ok(None);
        }
        let mut files = Vec::new();
        for &id in package.file_ids() {
            check_optional_cancelled(cancelled)?;
            let file = workspace.file_path_arc(id);
            if !is_test_source(file) {
                files.push(ImportFile {
                    path: Arc::clone(file),
                    key: Arc::clone(workspace.file_key_arc(id)),
                });
            }
        }
        Ok(Some(Self {
            path: if path == package.import_path() {
                Arc::clone(package.shared_import_path())
            } else {
                path.into()
            },
            name: Arc::clone(package.shared_name()),
            directory: Arc::clone(package.shared_directory()),
            vendor_parent: vendor.and_then(Path::parent).map(Arc::from),
            prefilter_disk: !package.load_error,
            project: workspace.is_project_package(package) || vendor.is_some(),
            package_id: Some(Arc::clone(package.shared_id())),
            files: files.into(),
        }))
    }

    fn weight(&self, workspace: &Workspace, caller: Option<&Package>, weight: &mut Weight) {
        if let Some(id) = &self.package_id {
            if let Some(package) = workspace.package(id) {
                package_weight(workspace, caller, package, weight);
            }
        } else {
            weight.vgo = 1;
        }
    }
}

pub(super) fn package_weight(
    workspace: &Workspace,
    caller: Option<&Package>,
    target: &Package,
    weight: &mut Weight,
) {
    weight.usage = workspace
        .direct_importers(target)
        .filter(|package| package.is_production() && workspace.is_project_package(package))
        .map(Package::id)
        .collect::<HashSet<_>>()
        .len();
    weight.vgo = if target.module_path().is_some()
        && caller.and_then(Package::module_path) == target.module_path()
    {
        3
    } else if workspace.is_project_package(target) || target.is_direct_dependency() {
        2
    } else if target.is_standard() {
        1
    } else {
        0
    };
}

pub(super) fn valid_package(path: &str, name: &str) -> bool {
    !matches!(name, "" | "_" | "main" | "documentation")
        && path != "builtin"
        && path.split('/').all(|part| {
            !part.is_empty()
                && !matches!(part, "testdata" | "vendor")
                && !part.starts_with(['_', '.'])
        })
}

fn can_import(
    entry: &Importable,
    caller: Option<&Package>,
    directory: &Path,
    test_package: Option<&str>,
) -> bool {
    let external_test = entry.directory.as_ref() == directory
        && test_package.and_then(|name| name.strip_suffix("_test")) == Some(entry.name.as_ref());
    if !external_test
        && (entry.directory.as_ref() == directory
            || caller.is_some_and(|package| package.import_path() == entry.path.as_ref()))
    {
        return false;
    }
    if entry
        .vendor_parent
        .as_ref()
        .is_some_and(|parent| !directory.starts_with(parent))
    {
        return false;
    }
    let Some(internal) = entry
        .path
        .split('/')
        .enumerate()
        .filter_map(|(index, part)| (part == "internal").then_some(index))
        .last()
    else {
        return true;
    };
    let parent = entry
        .path
        .split('/')
        .take(internal)
        .collect::<Vec<_>>()
        .join("/");
    if !parent.is_empty()
        && caller.is_some_and(|package| {
            let path = package.import_path();
            path == parent
                || path
                    .strip_prefix(&parent)
                    .is_some_and(|rest| rest.starts_with('/'))
        })
    {
        return true;
    }
    entry
        .directory
        .ancestors()
        .find(|path| path.file_name().is_some_and(|name| name == "internal"))
        .and_then(Path::parent)
        .is_some_and(|parent| directory.starts_with(parent))
}

pub(super) fn assumed_package_name(path: &str) -> String {
    let mut parts = path.rsplit('/');
    let tail = parts.next().unwrap_or("");
    let tail = if tail.strip_prefix('v').is_some_and(|digits| {
        !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
    }) {
        parts.next().unwrap_or(tail)
    } else {
        tail
    };
    let name = tail.strip_prefix("go-").unwrap_or(tail);
    let mut clean: String = name
        .chars()
        .map(|ch| if identifier_char(ch) { ch } else { '_' })
        .collect();
    if clean.is_empty() || clean == "_" {
        return "pkg".into();
    }
    if clean.chars().next().is_some_and(|ch| !identifier_start(ch)) {
        clean.insert(0, '_');
    }
    clean
}

pub(super) struct Search {
    kind: SearchKind,
    caller: Option<Arc<str>>,
    graph_prepared: bool,
    sdk_prepared: bool,
    sdk_match_generation: Option<u64>,
    seen_paths: HashSet<Arc<str>>,
    protected_queue: VecDeque<Arc<Importable>>,
    queue: VecDeque<Arc<Importable>>,
    auto_imports: Option<AutoImports>,
    auto_import_omission: Option<bool>,
    jobs: Vec<Job>,
    files: VecDeque<FileWork>,
    scans: Vec<Input>,
    pending: Option<Batch>,
    prefilter_time: Option<Phase>,
    waiting_sdk: bool,
    waiting_scanner: bool,
    checked_shadows: HashMap<String, bool>,
}

pub(super) enum SearchProgress {
    Pending,
    Finished { omitted: bool },
}

struct AutoImports {
    remaining: usize,
    protected: HashMap<String, HashSet<String>>,
    // Keep names and their match grades until packages can be ordered.
    // A planned file does not pin its declaration index.
    files: Vec<PlannedImportFile>,
}

struct PlannedImportFile {
    job: usize,
    index: usize,
    matched: MatchedExports,
}

struct FileWork {
    job: usize,
    index: usize,
    skip: bool,
    scan_may_skip: bool,
    matched: Option<MatchedExports>,
}

struct Job {
    entry: Arc<Importable>,
    files: SelectedFiles,
    next_file: usize,
    names_validated: bool,
    sdk: bool,
    names: HashSet<String>,
    binding: Binding,
    weight: Weight,
    edits_valid: Option<bool>,
    matches: Option<Box<PackageMatchBuild>>,
}

impl Job {
    fn allows_edit(
        &mut self,
        query: &SymbolSearch,
        indexes: &IndexReader<'_>,
        document: &DocumentSnapshot<'_>,
        edit: &Edit,
        edits: &mut CompletionEdits,
    ) -> Result<bool> {
        if let Some(valid) = self.edits_valid {
            return Ok(valid);
        }
        let Binding::New { import, .. } = &self.binding else {
            unreachable!();
        };
        let replace_start = match query.selection {
            Selection::Qualifier { start, .. } => Some(start),
            Selection::Name { .. } => None,
        };
        #[cfg(test)]
        if let Some(trace) = indexes.trace() {
            trace.checkpoint("import_edit", indexes.cancelled);
        }
        let valid = edits.allows(
            document,
            edit,
            replace_start,
            Some(import),
            indexes.cancelled,
        )?;
        self.edits_valid = Some(valid);
        Ok(valid)
    }
}

#[derive(PartialEq, Eq)]
pub(super) struct SymbolMatcher<'a> {
    prefix: Cow<'a, str>,
    qualified_prefix: Option<Cow<'a, str>>,
    allow_substring: bool,
    qualified_member: bool,
    pub(super) types_only: bool,
}

impl SymbolMatcher<'_> {
    #[cfg(test)]
    pub(super) fn for_test(prefix: &'static str) -> SymbolMatcher<'static> {
        SymbolMatcher {
            prefix: Cow::Borrowed(prefix),
            qualified_prefix: None,
            allow_substring: false,
            qualified_member: false,
            types_only: false,
        }
    }

    pub(super) fn match_symbol(&self, name: &str) -> Option<Match> {
        let prefix = self.prefix.as_ref();
        if self.allow_substring {
            return match_name(prefix, name);
        }
        if self.qualified_member {
            return match_member_hump(prefix, name);
        }
        let member = match_start(prefix, name);
        let qualified = self.qualified_prefix.as_deref().and_then(|qualifier| {
            if qualifier.starts_with(prefix) {
                Some(Match::Prefix)
            } else if prefix
                .as_bytes()
                .first()
                .zip(qualifier.as_bytes().first())
                .is_some_and(|(left, right)| {
                    left.is_ascii() && right.is_ascii() && !left.eq_ignore_ascii_case(right)
                })
            {
                // Prefix and anchored camel-hump matching both require the
                // same initial character. Most qualifiers can skip allocation.
                None
            } else {
                match_start(prefix, &format!("{qualifier}.{name}"))
            }
        });
        match (member, qualified) {
            (Some(a), Some(b)) => Some(a.min(b)),
            _ => member.or(qualified),
        }
    }

    fn owned(&self) -> SymbolMatcher<'static> {
        SymbolMatcher {
            prefix: Cow::Owned(self.prefix.to_string()),
            qualified_prefix: self
                .qualified_prefix
                .as_ref()
                .map(|qualifier| Cow::Owned(qualifier.to_string())),
            allow_substring: self.allow_substring,
            qualified_member: self.qualified_member,
            types_only: self.types_only,
        }
    }

    fn heap_weight(&self) -> usize {
        self.prefix.len()
            + self
                .qualified_prefix
                .as_ref()
                .map_or(0, |qualifier| qualifier.len())
    }

    pub(super) fn can_refine(&self, previous: &Self) -> bool {
        if self == previous {
            return true;
        }
        self.qualified_prefix == previous.qualified_prefix
            && self.types_only == previous.types_only
            && self.allow_substring == previous.allow_substring
            && self.qualified_member == previous.qualified_member
            // Unicode folding can depend on characters beyond the prefix.
            // Restrict reuse to ASCII, where matching a longer hump sequence
            // implies the shorter sequence matched too. Adding lowercase
            // can only tighten how earlier uppercase letters are matched.
            && previous.prefix.is_ascii()
            && self.prefix.is_ascii()
            && self.prefix.starts_with(previous.prefix.as_ref())
            // The empty prefix already matches all names. A single letter
            // does not have the substring alternatives enabled at length two.
            && !(self.allow_substring && previous.prefix.len() == 1 && self.prefix.len() > 1)
    }
}

#[derive(Clone, Eq, PartialEq)]
enum Binding {
    Dot,
    Existing(String),
    New {
        qualifier: String,
        import: PendingImport,
    },
}

impl Binding {
    fn heap_weight(&self) -> usize {
        self.qualifier().map_or(0, str::len)
            + match self {
                Self::New { import, .. } => {
                    import.path.capacity() + import.alias.as_ref().map_or(0, String::capacity)
                }
                _ => 0,
            }
    }

    fn qualifier(&self) -> Option<&str> {
        match self {
            Self::Dot => None,
            Self::Existing(qualifier) | Self::New { qualifier, .. } => Some(qualifier),
        }
    }
}

impl Search {
    pub(super) fn new(kind: SearchKind, caller: Option<&Package>) -> Self {
        Self {
            kind,
            caller: caller.map(|package| Arc::clone(package.shared_id())),
            graph_prepared: false,
            sdk_prepared: false,
            sdk_match_generation: None,
            seen_paths: HashSet::new(),
            protected_queue: VecDeque::new(),
            queue: VecDeque::new(),
            auto_imports: None,
            auto_import_omission: None,
            jobs: Vec::new(),
            files: VecDeque::new(),
            scans: Vec::new(),
            pending: None,
            prefilter_time: None,
            waiting_sdk: false,
            waiting_scanner: false,
            checked_shadows: HashMap::new(),
        }
    }

    pub(super) fn is_ready(&self, cache: &ImportCache) -> bool {
        self.pending.as_ref().is_none_or(Batch::is_ready)
            && (!self.waiting_sdk || !cache.prewarm.inventory.is_loading())
            && (!self.waiting_scanner || !cache.scanner.busy())
    }

    pub(super) fn advance(
        &mut self,
        cache: &mut ImportCache,
        snapshot: &mut EngineSnapshot<'_>,
        document: &DocumentSnapshot<'_>,
        generation: u64,
        prefix: &str,
        edit: &Edit,
        candidates: &mut Vec<Candidate>,
        caps: &CompletionClientCapabilities,
        request: &mut CompletionRead,
        edits: &mut CompletionEdits,
    ) -> Result<SearchProgress> {
        let cancelled = snapshot.completion_cancelled();
        check_optional_cancelled(cancelled)?;
        let workspace = snapshot
            .workspace()
            .expect("import search requires an active graph");
        let caller = self.caller.as_deref().and_then(|id| workspace.package(id));
        let root = snapshot.root();
        let environment = snapshot.environment();
        let mut resolver = snapshot.completion_resolver(workspace, request);
        {
            let trace = resolver.indexes.trace().cloned();
            let _phase = trace.as_ref().map(|trace| trace.phase("import_catalog"));
            cache.prepare(generation, workspace, cancelled)?;
            if !self.graph_prepared {
                self.enqueue(&cache.graph, &resolver.indexes, caller, document, cancelled)?;
                self.graph_prepared = true;
            }
            if !self.sdk_prepared
                && let Some(sdk) = cache.sdk(
                    workspace,
                    root,
                    environment,
                    trace.as_ref(),
                    &mut resolver.indexes,
                )?
            {
                self.enqueue(&sdk, &resolver.indexes, caller, document, cancelled)?;
                if matches!(self.kind, SearchKind::Symbols(_))
                    && let Some(root) = cache.sdk.as_ref().and_then(|catalog| catalog.root_key())
                {
                    // Shared SDK name filtering can skip a file because no
                    // overlay was captured anywhere in the SDK root.
                    resolver.indexes.observe_completion_tree(root);
                }
                if matches!(self.kind, SearchKind::Symbols(_))
                    && let Some(root) = cache.sdk.as_ref().and_then(|catalog| catalog.root_key())
                    && !resolver
                        .indexes
                        .documents
                        .keys()
                        .chain(
                            resolver
                                .indexes
                                .pending_documents
                                .into_iter()
                                .flat_map(|docs| docs.keys()),
                        )
                        .any(|key| key.starts_with(root))
                {
                    self.sdk_match_generation = resolver
                        .indexes
                        .completion
                        .as_mut()
                        .and_then(|request| request.trust_completion_sdk_names());
                }
                self.sdk_prepared = true;
            }
        }
        if let SearchKind::Path { close } = self.kind {
            for _ in 0..BATCH_SIZE {
                check_optional_cancelled(cancelled)?;
                let Some(entry) = self.queue.pop_front() else {
                    break;
                };
                let mut weight = Weight::default();
                entry.weight(workspace, caller, &mut weight);
                candidates.extend(path_candidate(&entry, caller, prefix, close, weight));
            }
            self.waiting_sdk = self.queue.is_empty() && !self.sdk_prepared;
            let complete = self.queue.is_empty() && self.sdk_prepared;
            if complete {
                cache.report_storage_capacity(workspace, resolver.indexes.disk_names);
            }
            return Ok(if complete {
                SearchProgress::Finished { omitted: false }
            } else {
                SearchProgress::Pending
            });
        }
        if let Some(omitted) = self.auto_import_omission {
            cache.report_storage_capacity(workspace, resolver.indexes.disk_names);
            return Ok(SearchProgress::Finished { omitted });
        }
        while self.files.is_empty() {
            debug_assert!(self.pending.is_none());
            let _phase = resolver
                .indexes
                .trace()
                .map(|trace| trace.phase("plan_batch"));
            self.plan_batch(
                cache,
                &mut resolver,
                caller,
                is_test_source(document.path()),
                prefix,
            )?;
            drop(_phase);
            if self.files.is_empty() {
                self.waiting_sdk = !self.sdk_prepared;
                if !self.sdk_prepared {
                    return Ok(SearchProgress::Pending);
                }
                if self.auto_imports.is_none() && !self.queue.is_empty() {
                    let protected = edits.protected_keys(document, edit, candidates, cancelled)?;
                    let remaining = COMPLETION_LIMIT.saturating_sub(protected.len());
                    let mut by_import = HashMap::<String, HashSet<String>>::new();
                    for (name, path) in protected {
                        if let Some(path) = path {
                            by_import.entry(path).or_default().insert(name);
                        }
                    }
                    self.auto_imports = Some(AutoImports {
                        remaining,
                        protected: by_import,
                        files: Vec::new(),
                    });
                    continue;
                }
                if self
                    .auto_imports
                    .as_ref()
                    .is_some_and(|auto| !auto.files.is_empty())
                {
                    self.auto_import_omission = Some(self.expand_auto_imports(
                        cache,
                        &mut resolver,
                        document,
                        caller,
                        prefix,
                        edit,
                        candidates,
                        caps,
                        edits,
                    )?);
                    return Ok(SearchProgress::Pending);
                }
                cache.report_storage_capacity(workspace, resolver.indexes.disk_names);
                return Ok(SearchProgress::Finished { omitted: false });
            }
        }
        self.waiting_sdk = false;
        if !self.scans.is_empty() {
            self.waiting_scanner = cache.scanner.busy();
            if self.waiting_scanner {
                return Ok(SearchProgress::Pending);
            }
            self.prefilter_time = resolver
                .indexes
                .trace()
                .map(|trace| trace.phase("prefilter_batch"));
            self.pending = cache.scanner.submit(
                std::mem::take(&mut self.scans),
                Arc::clone(resolver.indexes.shared_disk),
            );
        }
        if let Some(batch) = &self.pending {
            if !batch.is_ready() {
                return Ok(SearchProgress::Pending);
            }
            let batch = self.pending.take().unwrap();
            self.prefilter_time.take();
            for result in batch.results() {
                check_optional_cancelled(cancelled)?;
                if let Some(trace) = resolver.indexes.trace()
                    && result.read
                {
                    trace.read(&result.key, true, result.project, false);
                }
                if let Some(names) = result.names {
                    resolver
                        .indexes
                        .disk_names
                        .insert(result.key.clone(), names);
                }
                match result.decision {
                    Decision::Text(text) => {
                        resolver
                            .indexes
                            .completion
                            .as_mut()
                            .unwrap()
                            .prefetched
                            .insert(result.key.to_path_buf(), text);
                    }
                    Decision::Skip => {
                        for file in &mut self.files {
                            let job = &self.jobs[file.job];
                            file.skip |= file.scan_may_skip
                                && job.files.get(&job.entry, file.index).key == result.key;
                        }
                    }
                    Decision::Deferred => {}
                }
            }
        }
        while let Some(file) = self.files.pop_front() {
            check_optional_cancelled(cancelled)?;
            if file.skip {
                continue;
            }
            if self.auto_imports.is_some() {
                self.plan_auto_import_file(
                    cache,
                    &mut resolver,
                    prefix,
                    file,
                    document,
                    edit,
                    edits,
                )?;
                if self
                    .auto_imports
                    .as_ref()
                    .is_some_and(|auto| auto.remaining == 0 && !auto.files.is_empty())
                    && self.expand_auto_imports(
                        cache,
                        &mut resolver,
                        document,
                        caller,
                        prefix,
                        edit,
                        candidates,
                        caps,
                        edits,
                    )?
                {
                    // With no quota, a single positive file is sufficient.
                    self.auto_import_omission = Some(true);
                    break;
                }
            } else {
                self.consume_file(
                    cache,
                    &mut resolver,
                    document,
                    caller,
                    prefix,
                    candidates,
                    caps,
                    &file,
                )?;
            }
        }
        resolver
            .indexes
            .completion
            .as_mut()
            .unwrap()
            .prefetched
            .clear();
        Ok(SearchProgress::Pending)
    }

    fn plan_batch<'w>(
        &mut self,
        cache: &mut ImportCache,
        resolver: &mut Resolver<'w, '_>,
        caller: Option<&'w Package>,
        include_tests: bool,
        prefix: &str,
    ) -> Result<()> {
        let SearchKind::Symbols(query) = &self.kind else {
            unreachable!();
        };
        let cancelled = resolver.indexes.cancelled;
        let only_names = self.auto_imports.is_some();
        let mut scanning = HashSet::new();
        while self.files.len() < BATCH_SIZE {
            resolver.check_cancelled()?;
            if let Some(job) = self.jobs.last_mut()
                && job.next_file == job.files.len(&job.entry)
                && let Some(matches) = job.matches.take()
            {
                matches.publish(cache);
            }
            let Some(job) = self
                .jobs
                .last_mut()
                .filter(|job| job.next_file < job.files.len(&job.entry))
            else {
                let queue = if self.auto_imports.is_some() {
                    &mut self.queue
                } else {
                    &mut self.protected_queue
                };
                let Some(entry) = queue.pop_front() else {
                    break;
                };
                let binding = query.binding(&entry, |name| {
                    resolver.check_cancelled()?;
                    if query.declared.contains(name) {
                        return Ok(true);
                    }
                    let Some(caller) =
                        caller.filter(|_| query.skipped_package_names.contains(name))
                    else {
                        return Ok(false);
                    };
                    if let Some(&shadowed) = self.checked_shadows.get(name) {
                        return Ok(shadowed);
                    }
                    // A skipped declaration only matters when its name
                    // would be used as an import qualifier. Verify it here.
                    let shadowed = resolver
                        .find_symbol(caller, name, None)?
                        .is_some_and(|decl| include_tests || !is_test_source(&decl.file));
                    self.checked_shadows.insert(name.to_owned(), shadowed);
                    Ok(shadowed)
                })?;
                let Some(binding) = binding else {
                    continue;
                };
                if entry.package_id.is_some() && caller.is_none() {
                    continue;
                }
                let drafts = entry
                    .package_id
                    .as_deref()
                    .and_then(|id| resolver.indexes.drafts.owned_by(id));
                let sdk = entry.package_id.is_none()
                    || cache
                        .sdk
                        .as_ref()
                        .and_then(|catalog| catalog.root_key())
                        .is_some_and(|root| entry.directory.starts_with(root));
                let sdk_generation = self.sdk_match_generation.filter(|_| sdk);
                let matcher = query.matcher(&binding, prefix);
                let (files, names_validated) = if let Some(generation) = sdk_generation
                    && entry.prefilter_disk
                    && drafts.is_none()
                {
                    let _phase = resolver
                        .indexes
                        .trace()
                        .map(|trace| trace.phase("matching_sdk_files"));
                    cache.matching_sdk_files(
                        &entry,
                        &resolver.indexes,
                        &binding,
                        &matcher,
                        generation,
                    )?
                } else {
                    (
                        drafts.map_or_else(
                            || SelectedFiles::All,
                            |drafts| {
                                SelectedFiles::WithDrafts(
                                    entry
                                        .files
                                        .iter()
                                        .cloned()
                                        .chain(
                                            drafts
                                                .iter()
                                                .filter(|file| !is_test_source(file))
                                                .map(|file| ImportFile::new(file)),
                                        )
                                        .collect(),
                                )
                            },
                        ),
                        false,
                    )
                };
                if files.len(&entry) == 0 {
                    continue;
                }
                let matches = entry.prefilter_disk.then(|| {
                    Box::new(PackageMatchBuild::new(
                        cache,
                        &entry,
                        &files,
                        &binding,
                        &matcher,
                        sdk_generation,
                    ))
                });
                let mut weight = Weight::default();
                entry.weight(resolver.workspace, caller, &mut weight);
                self.jobs.push(Job {
                    entry,
                    binding,
                    weight,
                    files,
                    next_file: 0,
                    names_validated,
                    sdk,
                    names: HashSet::new(),
                    edits_valid: None,
                    matches,
                });
                continue;
            };
            let index = job.next_file;
            job.next_file += 1;
            let file = job.files.get(&job.entry, index);
            let ImportFile { path, key } = file;
            let mut sdk_names =
                self.sdk_match_generation
                    .filter(|_| job.sdk)
                    .and_then(|generation| {
                        cache
                            .sdk
                            .as_ref()?
                            .with_data(|_, names| names.get(key)?.watched_exports(generation))
                    });
            if sdk_names.is_none()
                && job.sdk
                && !job.names_validated
                && job.entry.prefilter_disk
                && !resolver.indexes.has_overlay(key)
                && let Some(names) = resolver.indexes.cached_completion_names(path, key)
            {
                // Keep common negative SDK lookups out of the package match
                // cache and away from the persistent reader.
                let matched = names.matches(&query.matcher(&job.binding, prefix), cancelled);
                sdk_names = matched.then(|| names.complete_exports()).flatten();
                if !matched || sdk_names.is_some() {
                    resolver.indexes.track_sdk_name_prune(path, key);
                }
                if !matched {
                    continue;
                }
            }
            let matched = if let Some(matches) = &mut job.matches
                && let ExportNamesRead::Verified(names) = match sdk_names {
                    Some(names) => ExportNamesRead::Verified(names),
                    None => resolver.indexes.completion_export_names(path, key)?,
                } {
                let (matched, _reused) = matches.match_file(file, names, cancelled)?;
                telemetry::verified_export_names();
                #[cfg(test)]
                {
                    cache.summary_refinements += usize::from(_reused);
                }
                if matched.hits.is_empty() {
                    continue;
                }
                Some(matched)
            } else {
                None
            };
            let mut scan_may_skip = false;
            if matched.is_none() && job.entry.prefilter_disk && !resolver.indexes.has_overlay(key) {
                let matcher = if job.names_validated && !only_names {
                    None
                } else {
                    let matcher = query.matcher(&job.binding, prefix);
                    if let Some(names) = resolver.indexes.cached_completion_names(path, key) {
                        if !names.matches(&matcher, cancelled) {
                            if job.sdk {
                                resolver.indexes.track_sdk_name_prune(path, key);
                            }
                            continue;
                        }
                        only_names.then_some(matcher)
                    } else {
                        Some(matcher)
                    }
                };
                if !resolver.indexes.disk_index.contains_key(key.as_ref())
                    && !cache
                        .sdk_indexes
                        .get(key)
                        .is_some_and(|cached| cached.index.strong_count() != 0)
                    && scanning.insert(key.clone())
                {
                    scan_may_skip = matcher.is_some();
                    let observation =
                        if matcher.is_some() && job.files.len(&job.entry) >= BATCH_SIZE {
                            resolver.indexes.listed_completion_observation(path)
                        } else {
                            None
                        };
                    self.scans.push(Input {
                        key: key.clone(),
                        path: path.clone(),
                        project: job.entry.project,
                        observation,
                        matcher: matcher.map(|matcher| matcher.owned()),
                    });
                }
            }
            self.files.push_back(FileWork {
                job: self.jobs.len() - 1,
                index,
                skip: false,
                scan_may_skip,
                matched,
            });
        }
        Ok(())
    }

    fn plan_auto_import_file(
        &mut self,
        cache: &mut ImportCache,
        resolver: &mut Resolver<'_, '_>,
        prefix: &str,
        work: FileWork,
        document: &DocumentSnapshot<'_>,
        edit: &Edit,
        edits: &mut CompletionEdits,
    ) -> Result<()> {
        let cancelled = resolver.indexes.cancelled;
        let job = &mut self.jobs[work.job];
        let mut planned_revision = None;
        let matched = if let Some(matched) = work.matched {
            matched
        } else {
            let SearchKind::Symbols(query) = &self.kind else {
                unreachable!();
            };
            // The prefilter may have obtained a complete, verified summary
            // during this batch. Only unknown files need the declaration fallback.
            let file = job.files.get(&job.entry, work.index);
            let names = match resolver
                .indexes
                .completion_export_names(&file.path, &file.key)?
            {
                ExportNamesRead::Verified(names) => {
                    telemetry::verified_export_names();
                    names
                }
                ExportNamesRead::Unknown => {
                    // Name planning can itself force the full index for a
                    // recovered file. Reject an unusable edit before that read.
                    if !job.allows_edit(query, &resolver.indexes, document, edit, edits)? {
                        return Ok(());
                    }
                    let file = job.files.get(&job.entry, work.index);
                    let _origin = telemetry::declaration_scope(
                        DeclarationOrigin::AutoImportUnknownNames,
                        false,
                    );
                    let Some(index) = candidate_index(
                        cache,
                        &mut resolver.indexes,
                        job,
                        file,
                        self.sdk_match_generation,
                    )?
                    else {
                        return Ok(());
                    };
                    if let CandidateFile::Sliced(slice, ..) = &index
                        && let SourceRev::Disk(rev) = &slice.revision
                    {
                        planned_revision = Some(rev.clone());
                    }
                    let names = index.names(cancelled)?;
                    let Some(names) = names else {
                        return Ok(());
                    };
                    names
                }
            };
            let matcher = query.matcher(&job.binding, prefix);
            let hits = collect_export_hits(&names, &matcher, 0..names.len(), cancelled)?;
            MatchedExports { names, hits }
        };
        if !matched.hits.is_empty() {
            let file = job.files.get(&job.entry, work.index);
            resolver
                .indexes
                .completion
                .as_mut()
                .unwrap()
                .retain_scanned_text(&file.key);
            self.auto_imports
                .as_mut()
                .unwrap()
                .files
                .push(PlannedImportFile {
                    job: work.job,
                    index: work.index,
                    matched,
                });
        } else if let Some(rev) = planned_revision {
            resolver
                .indexes
                .completion
                .as_mut()
                .unwrap()
                .export_locators
                .take(&rev);
        }
        Ok(())
    }

    fn expand_auto_imports<'w>(
        &mut self,
        cache: &mut ImportCache,
        resolver: &mut Resolver<'w, '_>,
        document: &DocumentSnapshot<'_>,
        caller: Option<&'w Package>,
        prefix: &str,
        edit: &Edit,
        candidates: &mut Vec<Candidate>,
        caps: &CompletionClientCapabilities,
        edits: &mut CompletionEdits,
    ) -> Result<bool> {
        let Some(auto) = &mut self.auto_imports else {
            return Ok(false);
        };
        let SearchKind::Symbols(query) = &self.kind else {
            unreachable!();
        };
        let cancelled = resolver.indexes.cancelled;
        let trace = resolver.indexes.trace().cloned();
        let _phase = trace
            .as_ref()
            .map(|trace| trace.phase("candidate_expansion"));
        let mut files = std::mem::take(&mut auto.files);
        files.sort_unstable_by(|left, right| {
            let a = &self.jobs[left.job];
            let b = &self.jobs[right.job];
            (
                Reverse(a.weight.usage),
                Reverse(a.weight.vgo),
                &a.entry.path,
                left.index,
            )
                .cmp(&(
                    Reverse(b.weight.usage),
                    Reverse(b.weight.vgo),
                    &b.entry.path,
                    right.index,
                ))
        });
        for grade in [
            Match::Exact,
            Match::Prefix,
            Match::FoldedPrefix,
            Match::CamelHump,
            Match::Substring,
        ] {
            for work in &files {
                check_optional_cancelled(cancelled)?;
                let job = &mut self.jobs[work.job];
                let Binding::New { import, .. } = &job.binding else {
                    unreachable!();
                };
                // The name plan comes from a verified summary or this revision's
                // declarations. Reject a whole grade before opening the file.
                let mut hits = work
                    .matched
                    .hits
                    .iter()
                    .filter(|hit| hit.matched == grade)
                    .map(|hit| work.matched.names.entry(hit.ordinal as usize))
                    .peekable();
                if hits.peek().is_none() {
                    continue;
                }
                let protected = auto.protected.get(&import.path);
                let eligible = |name: &str, is_type: bool, seen: &HashSet<String>| {
                    (is_type || !(query.types_only || query.address_of))
                        && !seen.contains(name)
                        && !protected.is_some_and(|names| names.contains(name))
                };
                while let Some(&(name, is_type)) = hits.peek() {
                    check_optional_cancelled(cancelled)?;
                    if eligible(name, is_type, &job.names) {
                        break;
                    }
                    hits.next();
                }
                if hits.peek().is_none() {
                    continue;
                }
                if !job.allows_edit(query, &resolver.indexes, document, edit, edits)? {
                    continue;
                }
                let package = if let Some(id) = &job.entry.package_id {
                    let Some(packages) = caller.zip(resolver.workspace.package(id)) else {
                        continue;
                    };
                    Some(packages)
                } else {
                    None
                };
                let file = job.files.get(&job.entry, work.index);
                #[cfg(test)]
                if let Some(trace) = &trace {
                    trace.checkpoint("expand_file", cancelled);
                    trace.checkpoint("expand_auto_import_file", cancelled);
                }
                check_optional_cancelled(cancelled)?;
                let _origin =
                    telemetry::declaration_scope(DeclarationOrigin::AutoImportCandidate, false);
                let Some(mut index) = candidate_index(
                    cache,
                    &mut resolver.indexes,
                    job,
                    file,
                    self.sdk_match_generation,
                )?
                else {
                    continue;
                };
                index.prepare_groups(
                    &mut resolver.indexes,
                    file,
                    !caps.resolve_documentation || document.version().is_none(),
                    hits.clone()
                        .filter(|&(name, is_type)| eligible(name, is_type, &job.names))
                        .take(auto.remaining)
                        .map(|(name, _)| name),
                )?;
                for (name, is_type) in hits {
                    check_optional_cancelled(cancelled)?;
                    if !eligible(name, is_type, &job.names) {
                        continue;
                    }
                    let candidate = match index.expand(
                        cache,
                        resolver,
                        job,
                        file,
                        self.sdk_match_generation,
                        name,
                        package,
                        query,
                        document,
                        grade,
                        caps,
                        auto.remaining == 0,
                    )? {
                        Delivery::Skip => continue,
                        Delivery::Omitted => return Ok(true),
                        Delivery::Item(candidate) => candidate,
                    };
                    job.names.insert(name.to_owned());
                    candidates.push(job.binding.decorate(
                        &job.entry,
                        &job.weight,
                        query,
                        prefix,
                        candidate,
                    ));
                    auto.remaining -= 1;
                }
                if caps.resolve_documentation
                    && document.version().is_some()
                    && !work.matched.hits.iter().any(|hit| hit.matched > grade)
                    && let CandidateFile::Sliced(slice, ..) = &index
                    && let SourceRev::Disk(rev) = &slice.revision
                {
                    resolver
                        .indexes
                        .completion
                        .as_mut()
                        .unwrap()
                        .export_locators
                        .take(rev);
                }
            }
        }
        Ok(false)
    }

    fn consume_file<'w>(
        &mut self,
        cache: &mut ImportCache,
        resolver: &mut Resolver<'w, '_>,
        document: &DocumentSnapshot<'_>,
        caller: Option<&'w Package>,
        prefix: &str,
        candidates: &mut Vec<Candidate>,
        caps: &CompletionClientCapabilities,
        work: &FileWork,
    ) -> Result<()> {
        let cancelled = resolver.indexes.cancelled;
        let _phase = resolver
            .indexes
            .trace()
            .map(|trace| trace.phase("candidate_expansion"));
        #[cfg(test)]
        if let Some(trace) = resolver.indexes.trace() {
            trace.checkpoint("expand_file", cancelled);
        }
        check_optional_cancelled(cancelled)?;
        let SearchKind::Symbols(query) = &self.kind else {
            unreachable!();
        };
        let job = &mut self.jobs[work.job];
        let file = job.files.get(&job.entry, work.index);
        let matcher = query.matcher(&job.binding, prefix);
        let dot = matches!(job.binding, Binding::Dot);
        let eligible = |name: &str, is_type: bool, seen: &HashSet<String>| {
            (is_type || !matcher.types_only)
                && !seen.contains(name)
                && !(dot && query.shadows_dot_name(name))
        };
        if let Some(known) = &work.matched {
            let mut any = false;
            for hit in &*known.hits {
                check_optional_cancelled(cancelled)?;
                let (name, is_type) = known.names.entry(hit.ordinal as usize);
                if eligible(name, is_type, &job.names) {
                    any = true;
                    break;
                }
            }
            if !any {
                return Ok(());
            }
        }
        let _origin = telemetry::declaration_scope(DeclarationOrigin::ExistingImport, false);
        let package = if let Some(id) = &job.entry.package_id {
            let Some(pair) = caller.zip(resolver.workspace.package(id)) else {
                return Ok(());
            };
            Some(pair)
        } else {
            None
        };
        let Some(mut index) = candidate_index(
            cache,
            &mut resolver.indexes,
            job,
            file,
            self.sdk_match_generation,
        )?
        else {
            return Ok(());
        };
        let planned;
        let matched = if let Some(known) = &work.matched {
            known
        } else {
            let Some(names) = index.names(cancelled)? else {
                return Ok(());
            };
            let hits = collect_export_hits(&names, &matcher, 0..names.len(), cancelled)?;
            planned = MatchedExports { names, hits };
            &planned
        };
        index.prepare_groups(
            &mut resolver.indexes,
            file,
            !caps.resolve_documentation || document.version().is_none(),
            matched
                .hits
                .iter()
                .map(|hit| matched.names.entry(hit.ordinal as usize))
                .filter(|&(name, is_type)| eligible(name, is_type, &job.names))
                .take(COMPLETION_LIMIT)
                .map(|(name, _)| name),
        )?;
        for hit in &*matched.hits {
            check_optional_cancelled(cancelled)?;
            let (name, is_type) = matched.names.entry(hit.ordinal as usize);
            if !eligible(name, is_type, &job.names) {
                continue;
            }
            let Delivery::Item(candidate) = index.expand(
                cache,
                resolver,
                job,
                file,
                self.sdk_match_generation,
                name,
                package,
                query,
                document,
                hit.matched,
                caps,
                false,
            )?
            else {
                continue;
            };
            job.names.insert(name.to_owned());
            candidates.push(job.binding.decorate(
                &job.entry,
                &job.weight,
                query,
                prefix,
                candidate,
            ));
        }
        Ok(())
    }

    fn enqueue(
        &mut self,
        entries: &[Arc<Importable>],
        indexes: &IndexReader<'_>,
        caller: Option<&Package>,
        document: &DocumentSnapshot<'_>,
        cancelled: Option<&AtomicBool>,
    ) -> Result<()> {
        let workspace = indexes.workspace;
        let mut visible = BTreeMap::<&str, &Arc<Importable>>::new();
        let directory = path_key(document.path().parent().unwrap_or_else(|| Path::new("")));
        let test = is_test_source(document.path())
            .then(|| package_name(document.indexed()))
            .flatten();
        for entry in entries {
            check_optional_cancelled(cancelled)?;
            if !can_import(entry, caller, &directory, test) {
                continue;
            }
            if let (Some(caller), Some(id)) = (caller, &entry.package_id)
                && !workspace.matches_import_variant(caller, &entry.path, id)
            {
                continue;
            }
            if matches!(&self.kind, SearchKind::Symbols(query) if !query.matches_package(entry)) {
                continue;
            }
            match visible.entry(entry.path.as_ref()) {
                std::collections::btree_map::Entry::Vacant(slot) => {
                    slot.insert(entry);
                }
                std::collections::btree_map::Entry::Occupied(mut slot) => {
                    let depth = |package: &Importable| {
                        package
                            .vendor_parent
                            .as_ref()
                            .map_or(0, |path| path.components().count())
                    };
                    if depth(entry) > depth(slot.get()) {
                        slot.insert(entry);
                    }
                }
            }
        }
        for entry in visible.into_values() {
            check_optional_cancelled(cancelled)?;
            if self.seen_paths.insert(entry.path.clone()) {
                if matches!(self.kind, SearchKind::Symbols(_)) {
                    // Include draft membership and files filtered out by a
                    // name summary or matched-prefix cache.
                    let directory = path_key(&entry.directory);
                    indexes.observe_completion_directory(&directory);
                    for file in &*entry.files {
                        check_optional_cancelled(cancelled)?;
                        if file.key.parent() != Some(directory.as_path()) {
                            indexes.observe_completion_path(&file.key);
                        }
                    }
                }
                let queue = if matches!(&self.kind, SearchKind::Symbols(query) if
                    query.imports.iter().any(|import| import.path == entry.path.as_ref() && import.qualifier != "_"))
                {
                    &mut self.protected_queue
                } else {
                    &mut self.queue
                };
                queue.push_back(entry.clone());
            }
        }
        Ok(())
    }
}

enum Delivery {
    Skip,
    Omitted,
    Item(Candidate),
}

enum CandidateFile {
    Sliced(
        ExportFile,
        HashMap<String, CompletionExport>,
        Option<Box<SliceTypes>>,
    ),
    Full(Option<SourceRev>, Arc<FileIndex>),
}

impl CandidateFile {
    fn names(&self, cancelled: Option<&AtomicBool>) -> Result<Option<Arc<ExportNames>>> {
        let names = match self {
            Self::Sliced(file, ..) => file.locator.names().map(Arc::new),
            Self::Full(_, index) => match &index.export_names {
                Some(names) => Some(names.clone()),
                // Recovered names can be delivered, never published as complete.
                None => ExportNames::from_symbols(&index.symbols, cancelled)?.map(Arc::new),
            },
        };
        check_optional_cancelled(cancelled)?;
        Ok(names)
    }

    fn prepare_groups<'a>(
        &mut self,
        indexes: &mut IndexReader<'_>,
        file: &ImportFile,
        keep_docs: bool,
        names: impl Iterator<Item = &'a str>,
    ) -> Result<()> {
        if let Self::Sliced(slice, batch, _) = self {
            slice.keep_docs = keep_docs;
            *batch = slice.grouped(indexes.parser, &file.path, names, indexes.cancelled)?;
        }
        Ok(())
    }

    fn expand<'w>(
        &mut self,
        cache: &mut ImportCache,
        resolver: &mut Resolver<'w, '_>,
        job: &Job,
        file: &ImportFile,
        generation: Option<u64>,
        name: &str,
        package: Option<(&'w Package, &'w Package)>,
        query: &SymbolSearch,
        document: &DocumentSnapshot<'_>,
        grade: Match,
        caps: &CompletionClientCapabilities,
        probe: bool,
    ) -> Result<Delivery> {
        let accepts = |symbol: &Symbol| {
            !(query.types_only || query.address_of) || matches!(symbol.kind, SymbolKind::Type)
        };
        let build = |resolver: &mut Resolver<'w, '_>, data: CandidateData<'_>| {
            #[cfg(test)]
            if matches!(job.binding, Binding::New { .. })
                && let Some(trace) = resolver.indexes.trace()
            {
                trace.checkpoint("materialize_auto_import", resolver.indexes.cancelled);
            }
            resolver.check_cancelled()?;
            data.candidate(
                resolver, document, package, job, file, query, name, grade, caps,
            )
        };
        if let Self::Sliced(slice, batch, types) = self {
            let indexes = &mut resolver.indexes;
            let export = match batch.remove(name) {
                Some(export) => Ok(export),
                None => slice.get(indexes.parser, &file.path, name, indexes.cancelled)?,
            };
            let (reason, detail) = match export {
                Ok(export) => {
                    if !accepts(&export.symbol) {
                        return Ok(Delivery::Skip);
                    }
                    // After the limit only existence and deliverability matter.
                    // Scoring the first omitted item cannot change the response.
                    if probe {
                        return Ok(Delivery::Omitted);
                    }
                    let Some((_, target)) = package else {
                        telemetry::export_route(Route::SdkSlice);
                        return build(resolver, CandidateData::Sliced(export)).map(Delivery::Item);
                    };
                    let kind = export_kind(&export);
                    let (route, why) = if let Some(reason) =
                        export_fallback(&export, query.expected.as_ref(), target)
                    {
                        reason
                    } else {
                        let facts = types.get_or_insert_with(|| {
                            Box::new(SliceTypes::new(slice, &file.path, target))
                        });
                        let checked = facts.begin(&mut resolver.indexes, target, name, &export);
                        match checked.and_then(|_| {
                            resolver.with_slice_types(types, |resolver| {
                                build(resolver, CandidateData::Sliced(export))
                            })
                        }) {
                            Ok(candidate) => {
                                telemetry::export_route(Route::GraphSlice);
                                return Ok(Delivery::Item(candidate));
                            }
                            Err(error) => match error.downcast_ref::<Unproven>() {
                                Some(reason) => (reason.route(), reason.0),
                                None => return Err(error),
                            },
                        }
                    };
                    (route, Some((kind, why)))
                }
                Err(reason) => (reason, None),
            };
            resolver.check_cancelled()?;
            telemetry::export_route(reason);
            let indexes = &mut resolver.indexes;
            let full = if let SourceRev::Disk(rev) = &slice.revision {
                if let Some(request) = indexes.completion.as_mut() {
                    request.export_locators.fallback(rev, reason);
                }
                telemetry::trace_export_fallback(&file.key, rev, reason, detail, || {
                    full_candidate_index(cache, indexes, job, file, generation)
                })?
            } else {
                full_candidate_index(cache, indexes, job, file, generation)?
            };
            let Some((rev, index)) = full else {
                return Ok(Delivery::Skip);
            };
            *self = Self::Full(rev, index);
        }
        let Self::Full(rev, index) = self else {
            unreachable!()
        };
        let Some(symbol) = index.symbols.declaration(name).filter(|s| accepts(s)) else {
            return Ok(Delivery::Skip);
        };
        if probe {
            return Ok(Delivery::Omitted);
        }
        build(resolver, CandidateData::Full(rev, index, symbol)).map(Delivery::Item)
    }
}

pub(super) enum CandidateData<'a> {
    Sliced(CompletionExport),
    Full(&'a Option<SourceRev>, &'a FileIndex, &'a Symbol),
}

impl CandidateData<'_> {
    fn symbol(&self) -> &Symbol {
        match self {
            Self::Sliced(export) => &export.symbol,
            Self::Full(_, _, symbol) => symbol,
        }
    }

    fn candidate<'w>(
        &self,
        resolver: &mut Resolver<'w, '_>,
        document: &DocumentSnapshot<'_>,
        package: Option<(&'w Package, &'w Package)>,
        job: &Job,
        file: &ImportFile,
        query: &SymbolSearch,
        name: &str,
        grade: Match,
        caps: &CompletionClientCapabilities,
    ) -> Result<Candidate> {
        let symbol = self.symbol();
        let (revision, export) = match self {
            Self::Sliced(export) => (Some(export.revision.clone()), Some(export)),
            Self::Full(revision, _, _) => ((*revision).clone(), None),
        };
        let candidate = if let Some((caller, target)) = package {
            let resolved = ResolvedSymbol {
                package: target,
                file: file.path.to_path_buf(),
                symbol: symbol.clone(),
                receiver: None,
                method_receiver: None,
                completion_revision: revision,
            };
            resolved_export_candidate(
                resolver,
                caller,
                document,
                name,
                &resolved,
                grade,
                query.expected.as_ref(),
                query.literal,
                caps,
                Some((&file.key, self)),
            )
        } else {
            sdk_export_candidate(
                &mut resolver.indexes,
                self,
                &job.entry.path,
                name,
                symbol,
                Target {
                    file: file.path.to_path_buf(),
                    range: symbol.range,
                    revision,
                },
                query,
                grade,
            )
        }?;
        // A failed type proof must not publish a document on the retry path.
        if (!caps.resolve_documentation || document.version().is_none())
            && let Some(export) = export
            && let SourceRev::Disk(rev) = &export.revision
            && let Some(request) = resolver.indexes.completion.as_mut()
        {
            request
                .export_locators
                .remember_doc(rev, symbol.range, export.doc.clone());
        }
        Ok(candidate)
    }
}

fn candidate_index(
    cache: &mut ImportCache,
    indexes: &mut IndexReader<'_>,
    job: &Job,
    file: &ImportFile,
    sdk_generation: Option<u64>,
) -> Result<Option<CandidateFile>> {
    let graph = job.entry.package_id.is_some();
    check_optional_cancelled(indexes.cancelled)?;
    if !graph
        && let Some((rev, index)) =
            cache.cached_sdk_export(indexes, &file.path, &file.key, sdk_generation)
    {
        telemetry::export_route(Route::CachedIndex);
        return Ok(
            (index.package_name.as_deref() == Some(job.entry.name.as_ref()))
                .then_some(CandidateFile::Full(rev, index)),
        );
    }
    let reason = match indexes.completion_slice_text(&file.path, &file.key, graph) {
        Ok(Ok(text)) => {
            let ticket = text.read_ticket.as_ref().unwrap();
            let request = indexes.completion.as_mut().unwrap();
            let loaded = request.export_locators.lookup(ticket, || {
                indexes
                    .shared_disk
                    .completion_locator(&text, indexes.cancelled)
            })?;
            match loaded {
                (_, Some(_)) => Route::PriorFallback,
                (Some(locator), None) if locator.package.as_ref() == job.entry.name.as_ref() => {
                    return Ok(Some(CandidateFile::Sliced(
                        ExportFile {
                            locator,
                            revision: SourceRev::Disk(ticket.source_revision()),
                            text: text.text,
                            keep_docs: false,
                        },
                        HashMap::new(),
                        None,
                    )));
                }
                (Some(_), None) => Route::PackageMismatch,
                (None, None) => Route::UnreliableSyntax,
            }
        }
        Ok(Err(reason)) => reason,
        Err(error) if error.is::<SharedLoadPending>() || stale_presentation(&error) => {
            return Err(error);
        }
        Err(_) => {
            check_optional_cancelled(indexes.cancelled)?;
            Route::UnverifiedText
        }
    };
    telemetry::export_route(reason);
    Ok(
        full_candidate_index(cache, indexes, job, file, sdk_generation)?
            .map(|(rev, index)| CandidateFile::Full(rev, index)),
    )
}

fn full_candidate_index(
    cache: &mut ImportCache,
    indexes: &mut IndexReader<'_>,
    job: &Job,
    file: &ImportFile,
    sdk_generation: Option<u64>,
) -> Result<Option<(Option<SourceRev>, Arc<FileIndex>)>> {
    if job.entry.package_id.is_none() {
        return Ok(cache
            .export_index(indexes, &file.path, &file.key, sdk_generation)?
            .filter(|(_, index)| index.package_name.as_deref() == Some(job.entry.name.as_ref())));
    }
    match indexes.completion_file_index(&file.path, &file.key) {
        Ok(index) if index.package_name.as_deref() == Some(job.entry.name.as_ref()) => {
            Ok(Some((indexes.completion_revision(&file.path), index)))
        }
        Ok(_) => Ok(None),
        Err(error) if error.is::<SharedLoadPending>() || stale_presentation(&error) => Err(error),
        Err(_) => {
            check_optional_cancelled(indexes.cancelled)?;
            Ok(None)
        }
    }
}

impl SymbolSearch {
    fn matcher<'a>(&self, binding: &'a Binding, prefix: &'a str) -> SymbolMatcher<'a> {
        let qualified_prefix = binding.qualifier().filter(|qualifier| {
            matches!(self.selection, Selection::Name { .. })
                && prefix
                    .chars()
                    .next()
                    .zip(qualifier.chars().next())
                    .is_some_and(|(left, right)| left.to_lowercase().eq(right.to_lowercase()))
        });
        SymbolMatcher {
            prefix: Cow::Borrowed(prefix),
            qualified_prefix: qualified_prefix.map(Cow::Borrowed),
            allow_substring: matches!(binding, Binding::Dot)
                || matches!(
                    (&self.selection, binding),
                    (Selection::Qualifier { .. }, Binding::Existing(_))
                ),
            qualified_member: matches!(self.selection, Selection::Qualifier { .. }),
            types_only: self.types_only || self.address_of,
        }
    }

    fn shadows_dot_name(&self, name: &str) -> bool {
        self.declared.contains(name) || self.imports.iter().any(|import| import.qualifier == name)
    }

    fn matches_package(&self, entry: &Importable) -> bool {
        match &self.selection {
            Selection::Name { auto_import } => {
                *auto_import
                    || self.imports.iter().any(|import| {
                        import.path == entry.path.as_ref()
                            && import.qualifier == "."
                            && !import.in_graph
                    })
            }
            Selection::Qualifier { name, .. } => {
                let existing = self
                    .imports
                    .iter()
                    .find(|import| &import.qualifier == name && !self.declared.contains(name));
                existing.map_or_else(
                    || {
                        entry.name.starts_with(name)
                            || assumed_package_name(&entry.path).starts_with(name)
                    },
                    |import| entry.path.as_ref() == import.path,
                )
            }
        }
    }

    fn binding(
        &self,
        entry: &Importable,
        mut is_declared: impl FnMut(&str) -> Result<bool>,
    ) -> Result<Option<Binding>> {
        let imports = || {
            self.imports
                .iter()
                .filter(|import| import.path == entry.path.as_ref())
        };
        if let Some(dot) = imports().find(|import| import.qualifier == ".") {
            return Ok(
                (matches!(self.selection, Selection::Name { .. }) && !dot.in_graph)
                    .then_some(Binding::Dot),
            );
        }
        if let Some(import) = imports().find(|import| import.qualifier != "_") {
            if is_declared(&import.qualifier)? {
                return Ok(None);
            }
            return Ok(Some(Binding::Existing(import.qualifier.clone())));
        }
        let mut clean = |qualifier: &str| -> Result<bool> {
            Ok(qualifier != "init"
                && self
                    .imports
                    .iter()
                    .all(|import| import.qualifier != qualifier)
                && !is_declared(qualifier)?)
        };
        let mut qualifier = entry.name.to_string();
        let mut suffix = 2;
        while !clean(&qualifier)? {
            qualifier = format!("{}{suffix}", entry.name);
            suffix += 1;
        }
        let alias = (qualifier != entry.name.as_ref()
            || qualifier != assumed_package_name(&entry.path))
        .then(|| qualifier.clone());
        Ok(Some(Binding::New {
            qualifier,
            import: PendingImport {
                path: entry.path.to_string(),
                alias,
            },
        }))
    }
}

impl Binding {
    fn decorate(
        &self,
        entry: &Importable,
        weight: &Weight,
        query: &SymbolSearch,
        prefix: &str,
        mut candidate: Candidate,
    ) -> Candidate {
        candidate.import_path = Some(entry.path.to_string());
        candidate.weight.usage = weight.usage;
        candidate.weight.vgo = weight.vgo;
        let qualifier = match self {
            Self::Dot => return candidate,
            Self::Existing(qualifier) => qualifier,
            Self::New { qualifier, import } => {
                candidate.weight.priority += AUTO_IMPORT - SYMBOL;
                candidate.pending_import = Some(import.clone());
                qualifier
            }
        };
        candidate.qualified = true;
        match &query.selection {
            Selection::Name { .. } => {
                candidate.qualifier = Some(qualifier.clone());
                if match_start(prefix, &candidate.label).is_none() {
                    candidate.filter = Some(format!("{qualifier}.{}", candidate.label));
                }
            }
            Selection::Qualifier { name, start }
                if matches!(self, Self::New { .. }) || name != qualifier =>
            {
                // The typed qualifier is part of the edit and therefore
                // also part of the prefix the LSP client filters on.
                candidate.qualifier = Some(qualifier.clone());
                candidate.replace_start = Some(*start);
                candidate.filter = Some(format!("{name}.{}", candidate.label));
            }
            Selection::Qualifier { .. } => {}
        }
        candidate
    }
}

fn path_candidate(
    entry: &Importable,
    caller: Option<&Package>,
    prefix: &str,
    close: Option<char>,
    mut weight: Weight,
) -> Option<Candidate> {
    if prefix.starts_with("./") || prefix.starts_with("../") {
        return None;
    }
    let (head, tail) = entry.path.rsplit_once('/').unwrap_or(("", &entry.path));
    let full = match_start(prefix, &entry.path);
    let last = match prefix.rsplit_once('/') {
        Some((directory, segment)) if directory == head => {
            match_start(segment, tail).map(|matched| (matched, entry.path.to_string()))
        }
        Some((directory, segment)) if !segment.is_empty() && !directory.contains('/') => head
            .split('/')
            .any(|part| part.ends_with(directory))
            .then(|| match_start(segment, tail))
            .flatten()
            .map(|_| (Match::CamelHump, entry.path.to_string())),
        Some(_) => None,
        None => match_start(prefix, tail).map(|matched| (matched, tail.to_owned())),
    };
    let (matched, filter) = match (full, last) {
        (Some(full), Some((segment, filter))) if segment < full => (segment, filter),
        (Some(full), _) => (full, entry.path.to_string()),
        (None, Some(segment)) => segment,
        (None, None) => return None,
    };
    weight.priority = package_priority(caller.map_or("", Package::import_path), &entry.path);
    let mut candidate = Candidate::new(entry.path.as_ref(), Kind::MODULE, matched, weight.priority);
    candidate.weight = weight;
    candidate.filter = Some(filter);
    candidate.import_path = Some(entry.path.to_string());
    candidate.insert = Insert::ImportPath { close };
    Some(candidate)
}

fn sdk_export_candidate(
    indexes: &mut IndexReader<'_>,
    data: &CandidateData<'_>,
    package: &str,
    name: &str,
    symbol: &Symbol,
    target: Target,
    query: &SymbolSearch,
    matched: Match,
) -> Result<Candidate> {
    let (details, imports) = match data {
        CandidateData::Full(_, index, _) => {
            (index.symbols.type_details(name), index.imports.as_ref())
        }
        CandidateData::Sliced(export) => (export.details.as_ref(), export.imports.as_ref()),
    };
    let mut braces = false;
    let kind = match &symbol.kind {
        SymbolKind::Type => {
            if let Some(details) = details {
                let base = details.alias.as_ref().or(details.underlying.as_ref());
                braces = !details.interface && details.parameters.is_empty()
                    && base.is_none_or(|ty| ty.pointers == 0 && matches!(&ty.kind,
                        TypeRefKind::Container(container, _) if !matches!(container.as_ref(), Container::Channel { .. })
                    ));
                if details.interface {
                    Kind::INTERFACE
                } else if base.is_none() {
                    Kind::STRUCT
                } else {
                    Kind::CLASS
                }
            } else {
                Kind::CLASS
            }
        }
        SymbolKind::Function(_) => Kind::FUNCTION,
        _ => Kind::VARIABLE,
    };
    let description = match match data {
        CandidateData::Full(_, index, _) => {
            index.completion_description(symbol.range, name, kind, true)
        }
        CandidateData::Sliced(export) => Some(export.describe(kind, true)),
    } {
        Some(description) => description,
        None => {
            let syntax = indexes.declaration_syntax(&target.file)?;
            if indexes.completion_revision(&target.file) != target.revision {
                return Err(StaleCompletion.into());
            }
            match syntax {
                Some(syntax) => describe(syntax.as_ref(), symbol.range, name, kind, true),
                None => {
                    let mut description = Description::without_detail(kind);
                    if let SymbolKind::Function(signature) = &symbol.kind {
                        description.has_parameters = !signature.parameters.is_empty();
                    }
                    description
                }
            }
        }
    };
    let mut candidate = Candidate::new(name, description.kind, matched, SYMBOL);
    candidate.detail = description.detail;
    candidate.label_suffix = description.label_suffix;
    candidate.deprecated = description.deprecated;
    candidate.target = Some(target);
    if matches!(symbol.kind, SymbolKind::Function(_)) {
        candidate.insert = Insert::Call {
            has_parameters: description.has_parameters,
        };
    } else if braces && query.literal {
        candidate.insert = Insert::Braces;
    }
    let cancelled = indexes.cancelled;
    if let Some(expected) = &query.expected {
        let value = match &symbol.kind {
            SymbolKind::Type => Some(named_key(package, name)),
            SymbolKind::Function(signature) => {
                if let [Some(ty)] = signature.results.as_ref() {
                    sdk_type_key(imports, package, ty, cancelled)
                } else {
                    None
                }
            }
            SymbolKind::Value(Some(ty)) => sdk_type_key(imports, package, ty, cancelled),
            _ => None,
        };
        if let Some(value) = value.as_deref() {
            candidate.weight.priority += expected.keys_weight(value, Some(value));
        }
    }
    check_optional_cancelled(cancelled)?;
    Ok(candidate)
}

fn sdk_type_key(
    imports: &[crate::semantic::source::Import],
    package: &str,
    ty: &TypeRef,
    cancelled: Option<&AtomicBool>,
) -> Option<String> {
    if cancelled.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        return None;
    }
    let child = |ty| sdk_type_key(imports, package, ty, cancelled);
    let key = match &ty.kind {
        TypeRefKind::Named(named) => {
            let owner = if let Some(qualifier) = &named.qualifier {
                &imports
                    .iter()
                    .find(|import| {
                        import.alias.as_ref().map_or_else(
                            || assumed_package_name(&import.path) == *qualifier,
                            |alias| alias == qualifier,
                        )
                    })?
                    .path
            } else {
                package
            };
            let name = named_key(owner, &named.name);
            if named.arguments.is_empty() {
                name
            } else {
                let arguments = named
                    .arguments
                    .iter()
                    .map(|ty| ty.as_ref().and_then(child))
                    .collect::<Option<Vec<_>>>()?;
                format!("{name}[{}]", arguments.join(","))
            }
        }
        TypeRefKind::Container(container, _) => match container.as_ref() {
            Container::Slice(element) => format!("[]{}", child(element)?),
            Container::Array { element, length } => {
                format!(
                    "[{}]{}",
                    length.as_deref().unwrap_or("..."),
                    child(element)?
                )
            }
            Container::Map { key, value } => format!("map[{}]{}", child(key)?, child(value)?),
            Container::Channel {
                element,
                receive,
                send,
            } => format!("chan{receive}{send}:{}", child(element)?),
        },
        _ => return None,
    };
    Some(format!("{}{key}", "*".repeat(ty.pointers.into())))
}

#[cfg(test)]
mod tests {
    use crate::semantic::Engine;
    use crate::semantic::shared_disk::FileObservation;
    use crate::test_support::TestProject;

    use super::super::prefilter::FileNames;
    use super::*;

    #[test]
    fn prefix_refinement_respects_substring_activation_and_matching_modes() {
        let make = |prefix: &'static str| SymbolMatcher {
            allow_substring: true,
            ..SymbolMatcher::for_test(prefix)
        };
        let single = make("e");
        let two = make("et");
        assert!(single.match_symbol("Beta").is_none());
        assert!(two.match_symbol("Beta").is_some());
        assert!(!two.can_refine(&single));
        assert!(make("eta").can_refine(&two));
        assert!(!two.can_refine(&make("eta")));
        assert!(two.can_refine(&make("")));
        assert!(!make("Σx").can_refine(&make("Σ")));
        assert!(make("Σ").can_refine(&make("Σ")));
        assert!(
            !SymbolMatcher {
                types_only: true,
                ..make("eta")
            }
            .can_refine(&two)
        );
        assert!(
            !SymbolMatcher {
                qualified_member: true,
                ..make("eta")
            }
            .can_refine(&two)
        );
        assert!(!SymbolMatcher::for_test("eta").can_refine(&two));

        for (old, new) in [("F", "Fo"), ("BR", "BRu"), ("Foo", "FooB"), ("foo", "fooB")] {
            let old = SymbolMatcher::for_test(old);
            let new = SymbolMatcher::for_test(new);
            assert!(new.can_refine(&old));
            for name in [
                "Foo",
                "FooBar",
                "FOOBAR",
                "FooBarBaz",
                "fooBarBaz",
                "BigRun",
                "Bigrun",
                "FooΒar",
            ] {
                assert!(new.match_symbol(name).is_none() || old.match_symbol(name).is_some());
            }
        }
    }

    #[test]
    fn package_refinement_reuses_complete_hits_for_the_same_summary() {
        let project = TestProject::new();
        let file = ImportFile::new(&project.root.join("file.go"));
        let entry = Arc::new(Importable::catalog(
            "p".into(),
            "p".into(),
            project.root.as_path().into(),
            vec![file.clone()],
        ));
        let mut cache = ImportCache::default();
        let original = Arc::new(
            ExportNames::from_sorted([("Fifty", false), ("First", false), ("Other", true)])
                .unwrap(),
        );
        let start = SymbolMatcher::for_test("Fi");
        let mut build = PackageMatchBuild::new(
            &mut cache,
            &entry,
            &SelectedFiles::All,
            &Binding::Dot,
            &start,
            None,
        );
        let (first, reused) = build.match_file(&file, original.clone(), None).unwrap();
        assert_eq!(first.hits.len(), 2);
        assert!(!reused);
        build.publish(&mut cache);

        let refine = SymbolMatcher::for_test("Fir");
        let mut build = PackageMatchBuild::new(
            &mut cache,
            &entry,
            &SelectedFiles::All,
            &Binding::Dot,
            &refine,
            None,
        );
        let (second, reused) = build.match_file(&file, original, None).unwrap();
        assert!(reused);
        assert_eq!(second.hits.len(), 1);
        assert_eq!(
            second.names.entry(second.hits[0].ordinal as usize).0,
            "First"
        );
        build.publish(&mut cache);

        let narrowed = SymbolMatcher::for_test("First");
        let mut build = PackageMatchBuild::new(
            &mut cache,
            &entry,
            &SelectedFiles::All,
            &Binding::Dot,
            &narrowed,
            None,
        );
        let changed =
            Arc::new(ExportNames::from_sorted([("First", false), ("FirstAdded", true)]).unwrap());
        let (third, reused) = build.match_file(&file, changed, None).unwrap();
        assert!(!reused);
        assert_eq!(third.hits.len(), 2);
    }

    #[test]
    fn sdk_subset_uses_ordered_parent_indices_and_requires_watched_names() {
        let project = TestProject::new();
        let mut engine = Engine::new(project.root.clone());
        let workspace = project.workspace(&[], false);
        let mut snapshot = engine.state.snapshot(false);
        let resolver = snapshot.resolver_with_completion(&workspace, None);
        let mut cache = ImportCache::default();
        let make_file = |name, export, watched| {
            let text = format!("package p\nvar {export} int\n");
            let path = project.write(name, &text);
            let file = ImportFile::new(&path);
            let names = FileNames::sdk(FileObservation::read(&path).unwrap(), &text, watched);
            (file, names)
        };
        let named_files = [
            make_file("first.go", "First", true),
            make_file("other.go", "Other", true),
            make_file("redirected.go", "Redirected", false),
            make_file("final.go", "FirstLast", true),
        ];
        for (file, names) in &named_files {
            resolver
                .indexes
                .disk_names
                .insert(Arc::clone(&file.key), names.clone());
        }
        let entry = Arc::new(Importable::catalog(
            "p".into(),
            "p".into(),
            project.root.as_path().into(),
            named_files.iter().map(|(file, _)| file.clone()).collect(),
        ));
        let prefix = SymbolMatcher::for_test("First");
        let binding = Binding::New {
            qualifier: "p".into(),
            import: PendingImport {
                path: "p".into(),
                alias: None,
            },
        };
        let (selected, trusted) = cache
            .matching_sdk_files(&entry, &resolver.indexes, &binding, &prefix, 0)
            .unwrap();
        assert!(!trusted);
        let SelectedFiles::Subset(indices) = &selected else {
            panic!("expected watched negative match to remove the second file");
        };
        assert_eq!(&**indices, &[0, 2, 3]);
        assert!(std::ptr::eq(selected.get(&entry, 1), &entry.files[2]));
        let (again, _) = cache
            .matching_sdk_files(&entry, &resolver.indexes, &binding, &prefix, 0)
            .unwrap();
        assert!(matches!(again, SelectedFiles::Subset(ref cached) if Arc::ptr_eq(indices, cached)));

        // An old negative remains valid for the same watch and a monotone
        // extension, even when its once-verified name entry was evicted.
        resolver.indexes.disk_names.remove(&named_files[1].0.key);
        let narrowed = SymbolMatcher::for_test("FirstL");
        let (selected, trusted) = cache
            .matching_sdk_files(&entry, &resolver.indexes, &binding, &narrowed, 0)
            .unwrap();
        assert!(!trusted);
        assert!(matches!(selected, SelectedFiles::Subset(ref members) if &**members == [2, 3]));
        resolver
            .indexes
            .disk_names
            .insert(named_files[1].0.key.clone(), named_files[1].1.clone());

        // A changed watch generation must consider all candidates until their
        // observations have been validated again.
        let (all, trusted) = cache
            .matching_sdk_files(&entry, &resolver.indexes, &binding, &prefix, 1)
            .unwrap();
        assert!(!trusted);
        assert!(matches!(all, SelectedFiles::All));
        assert!(std::ptr::eq(all.get(&entry, 1), &entry.files[1]));

        // A package with the same import string and generation can select a
        // different sequence of members after a graph replacement.
        let replacement = Arc::new(Importable::catalog(
            "p".into(),
            "p".into(),
            project.root.as_path().into(),
            vec![entry.files[1].clone(), entry.files[0].clone()],
        ));
        let (selected, trusted) = cache
            .matching_sdk_files(&replacement, &resolver.indexes, &binding, &prefix, 0)
            .unwrap();
        assert!(trusted);
        assert!(matches!(selected, SelectedFiles::Subset(ref members) if &**members == [1]));
        assert!(std::ptr::eq(
            selected.get(&replacement, 0),
            &replacement.files[1]
        ));
        let (all, trusted) = cache
            .matching_sdk_files(
                &replacement,
                &resolver.indexes,
                &binding,
                &SymbolMatcher::for_test(""),
                0,
            )
            .unwrap();
        assert!(trusted);
        assert!(matches!(all, SelectedFiles::All));
    }
}
