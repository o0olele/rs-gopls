use std::collections::{BTreeSet, HashMap, VecDeque, hash_map::Entry};
use std::io;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
use lsp_types::{SymbolInformation, Uri};

use super::document_symbols::symbol_information;
use super::index::{IndexedSource, NavigationText};
use super::open_overlay::PendingOpen;
use super::query::{QueryProgress, SemanticTask};
use super::shared_disk::{PreparedDeclarations, QueryReadMemo, SharedLoadPending};
use super::snapshot::EngineSnapshot;
use super::{Engine, EngineState};
use crate::protocol::path_uri;
use crate::symbols::{WorkspaceSymbolDeclaration, WorkspaceSymbolName, WorkspaceSymbolProjection};
use crate::workspace::{Workspace, is_symbol_source, path_key};

const INDEX_FILE_BATCH: usize = 16;
const PACKAGE_BUILD_BATCH: usize = 8;
const SEARCH_FILE_BATCH: usize = 128;
const SEARCH_BUDGET: Duration = Duration::from_millis(2);

#[derive(Default)]
pub(super) struct WorkspaceSymbolIndex {
    files: HashMap<PathBuf, CachedFile>,
    paths: Option<Vec<PathBuf>>,
    pending: BTreeSet<PathBuf>,
    project_current: bool,
    revision: u64,
    refresh: Option<SymbolRefresh>,
    package_builds: Option<PackageBuilds>,
}

struct CachedFile {
    path: PathBuf,
    project_file: bool,
    disk: Option<Rc<WorkspaceFileSymbols>>,
    overlay: Option<(i32, Rc<WorkspaceFileSymbols>)>,
    verify_disk: bool,
}

struct SymbolRefresh {
    memo: QueryReadMemo,
    generation: u64,
    files: Vec<SymbolFileLoad>,
}

struct SymbolFileLoad {
    key: PathBuf,
    pending: Option<SharedLoadPending>,
    result: Option<Result<LoadedProjection>>,
}

enum LoadedProjection {
    Disk(Option<Arc<WorkspaceSymbolProjection>>),
    Overlay(i32, Arc<WorkspaceSymbolProjection>),
}

struct PackageBuild {
    id: String,
    pending: Option<SharedLoadPending>,
}

#[derive(Default)]
struct PackageBuilds {
    by_file: HashMap<PathBuf, Vec<String>>,
    waiting: HashMap<String, usize>,
    ready: VecDeque<PackageBuild>,
}

struct WorkspaceFileSymbols {
    key: PathBuf,
    uri: Uri,
    projection: Arc<WorkspaceSymbolProjection>,
    search_names: Box<[SearchName]>,
    package_folded: Option<String>,
    containers: HashMap<WorkspaceSymbolName, String>,
}

pub(crate) struct WorkspaceSymbolSearch {
    query: String,
    revision: u64,
    next_file: usize,
    matches: Vec<RankedMatch>,
}

struct RankedMatch {
    rank: MatchRank,
    qualifier_rank: Option<MatchRank>,
    file: Rc<WorkspaceFileSymbols>,
    entry: usize,
}

impl Engine {
    pub(crate) fn workspace_symbols(
        &mut self,
        query: &str,
    ) -> QueryProgress<Vec<SymbolInformation>, WorkspaceSymbolSearch> {
        let query = query.trim();
        if query.is_empty() {
            return QueryProgress::Ready(Vec::new());
        }

        self.include_tests = true;
        let snapshot = self.state.snapshot(self.include_tests);
        let workspace = match snapshot.active_graph(true) {
            QueryProgress::Ready(workspace) => workspace,
            QueryProgress::Pending(load) => return QueryProgress::Pending(load),
            QueryProgress::Searching(task) => match task {},
        };
        let index = &mut self.workspace_symbol_index;
        if !index.project_current {
            index.synchronize(
                workspace,
                snapshot.roots(),
                snapshot.docs(),
                snapshot.pending_documents(),
            );
        }
        index
            .paths
            .get_or_insert_with(|| index.files.keys().cloned().collect());
        QueryProgress::Searching(WorkspaceSymbolSearch {
            query: fold(query),
            revision: index.revision,
            next_file: 0,
            matches: Vec::new(),
        })
    }
}

impl SemanticTask<Vec<SymbolInformation>> for WorkspaceSymbolSearch {
    fn ready(&self, engine: &Engine) -> bool {
        let index = &engine.workspace_symbol_index;
        if self.revision != index.revision {
            return true;
        }
        if !index.pending.is_empty() {
            return index.refresh.as_ref().is_none_or(|refresh| {
                refresh.generation != engine.state.shared_disk.generation()
                    || refresh.files.iter().any(SymbolFileLoad::ready)
            }) || index
                .package_builds
                .as_ref()
                .is_some_and(|builds| builds.ready.iter().any(PackageBuild::ready));
        }
        index
            .paths
            .as_ref()
            .is_some_and(|paths| self.next_file < paths.len())
            || index.package_builds.as_ref().is_none_or(|builds| {
                builds.ready.is_empty() || builds.ready.iter().any(PackageBuild::ready)
            })
    }

    fn advance(&mut self, engine: &mut Engine) -> Result<bool> {
        let index = &mut engine.workspace_symbol_index;
        let mut snapshot = engine.state.snapshot(engine.include_tests);
        let QueryProgress::Ready(workspace) = snapshot.active_graph(true) else {
            anyhow::bail!("workspace changed during symbol search");
        };
        ensure!(
            index.project_current && index.revision == self.revision,
            "workspace changed during symbol search"
        );
        let started = Instant::now();
        if index.package_builds.is_none() {
            index.package_builds =
                Some(PackageBuilds::new(workspace, &mut snapshot, &index.pending));
        }
        let files_ready = index.advance_refresh(&engine.state)?;
        let mut snapshot = engine.state.snapshot(engine.include_tests);
        let workspace = snapshot.workspace().expect("current symbol package graph");
        let packages_ready = index.advance_package_builds(workspace, &mut snapshot, started)?;
        if !files_ready {
            return Ok(false);
        }

        let paths = index
            .paths
            .as_deref()
            .expect("workspace symbol search paths prepared");
        let (qualifier, name) = match self.query.rsplit_once('.') {
            Some((qualifier, name)) => (Some(qualifier), name),
            None => (None, self.query.as_str()),
        };
        for _ in 0..SEARCH_FILE_BATCH {
            let Some(key) = paths.get(self.next_file) else {
                break;
            };
            self.next_file += 1;
            if let Some(file) = index.files[key].symbols() {
                for (entry, symbol) in file.projection.entries.iter().enumerate() {
                    if let Some(rank) = file.rank_name(symbol.name, name) {
                        let qualifier_rank = if let Some(qualifier) = qualifier {
                            let Some(qualifier_rank) = file.rank_qualifier(symbol, qualifier)
                            else {
                                continue;
                            };
                            Some(qualifier_rank)
                        } else {
                            None
                        };
                        self.matches.push(RankedMatch {
                            rank: rank.max(qualifier_rank.unwrap_or(MatchRank::Exact)),
                            qualifier_rank,
                            file: Rc::clone(file),
                            entry,
                        });
                    }
                }
            }
            if started.elapsed() >= SEARCH_BUDGET {
                break;
            }
        }
        Ok(packages_ready && self.next_file == paths.len())
    }

    fn finish(mut self) -> Vec<SymbolInformation> {
        self.matches
            .sort_unstable_by(|left, right| left.sort_key().cmp(&right.sort_key()));
        self.matches
            .into_iter()
            .map(|matched| {
                let file = matched.file;
                let entry = &file.projection.entries[matched.entry];
                symbol_information(
                    file.projection.name(entry.name).to_owned(),
                    entry.kind,
                    file.container(entry).map(str::to_owned),
                    file.uri.clone(),
                    entry.range,
                )
            })
            .collect()
    }
}

impl WorkspaceSymbolIndex {
    pub(super) fn graph_changed(&mut self) {
        self.project_current = false;
        self.revise();
    }

    fn revise(&mut self) {
        self.revision += 1;
        self.refresh = None;
        self.package_builds = None;
    }

    fn synchronize(
        &mut self,
        workspace: &Workspace,
        roots: &[PathBuf],
        documents: &HashMap<PathBuf, IndexedSource>,
        pending_documents: &HashMap<PathBuf, PendingOpen>,
    ) {
        let mut previous = std::mem::take(&mut self.files);
        for (key, path) in workspace.project_symbol_files() {
            let mut file = previous
                .remove(&key)
                .filter(|file| file.project_file && file.path == path)
                .unwrap_or_else(|| CachedFile::new(path, true));
            file.verify_disk = file.disk.is_some();
            self.files.insert(key, file);
        }
        let documents = documents
            .iter()
            .map(|(key, source)| (key, &source.path))
            .chain(
                pending_documents
                    .iter()
                    .map(|(key, open)| (key, &open.path)),
            );
        for (key, path) in documents {
            if !self.files.contains_key(key)
                && in_draft_scope(workspace, roots, key)
                && !path.is_file()
            {
                let file = previous
                    .remove(key)
                    .filter(|file| !file.project_file)
                    .unwrap_or_else(|| CachedFile::new(path.clone(), false));
                self.files.insert(key.clone(), file);
            }
        }
        self.pending = self.files.keys().cloned().collect();
        self.paths = None;
        self.project_current = true;
    }

    fn advance_refresh(&mut self, state: &EngineState) -> Result<bool> {
        if self.pending.is_empty() {
            return Ok(true);
        }
        let generation = state.shared_disk.generation();
        if self
            .refresh
            .as_ref()
            .is_none_or(|refresh| refresh.generation != generation)
        {
            self.refresh = Some(SymbolRefresh {
                memo: QueryReadMemo::default(),
                generation,
                files: self
                    .pending
                    .iter()
                    .take(INDEX_FILE_BATCH)
                    .cloned()
                    .map(SymbolFileLoad::new)
                    .collect(),
            });
        }
        let refresh = self.refresh.as_mut().unwrap();
        for file in &mut refresh.files {
            if file.ready() {
                let result = self.files[&file.key].load(&file.key, state, &refresh.memo);
                match result {
                    Ok(projection) => file.result = Some(Ok(projection)),
                    Err(error) => match error.downcast::<SharedLoadPending>() {
                        Ok(pending) => file.pending = Some(pending),
                        Err(error) => file.result = Some(Err(error)),
                    },
                }
            }
        }
        if refresh.files.iter().any(|file| file.result.is_none()) {
            return Ok(false);
        }
        let refresh = self.refresh.take().unwrap();
        for file in refresh.files {
            let projection = file.result.expect("symbol projection completed")?;
            self.files
                .get_mut(&file.key)
                .expect("pending symbol index file exists")
                .install(&file.key, projection)?;
            self.pending.remove(&file.key);
            self.package_builds.as_mut().unwrap().file_ready(&file.key);
        }
        Ok(self.pending.is_empty())
    }

    fn advance_package_builds<'a>(
        &mut self,
        workspace: &'a Workspace,
        snapshot: &mut EngineSnapshot<'a>,
        started: Instant,
    ) -> Result<bool> {
        let builds = &mut self.package_builds.as_mut().unwrap().ready;
        if builds.is_empty() {
            return Ok(true);
        }
        let mut resolver = snapshot.resolver(workspace);
        let mut attempted = 0;
        for _ in 0..builds.len() {
            let mut build = builds.pop_front().unwrap();
            if build.ready() {
                let package = workspace
                    .package(&build.id)
                    .expect("current project package");
                match resolver.indexes.publish_ready_package_index(package) {
                    Ok(_) => {}
                    Err(error) => match error.downcast::<SharedLoadPending>() {
                        Ok(pending) => {
                            build.pending = Some(pending);
                            builds.push_back(build);
                        }
                        Err(error) => return Err(error),
                    },
                }
                attempted += 1;
                if attempted == PACKAGE_BUILD_BATCH || started.elapsed() >= SEARCH_BUDGET {
                    break;
                }
            } else {
                builds.push_back(build);
            }
        }
        Ok(builds.is_empty())
    }

    pub(super) fn document_opened(
        &mut self,
        workspace: Option<&Workspace>,
        roots: &[PathBuf],
        key: &Path,
        path: &Path,
        draft: bool,
    ) {
        if self.project_current
            && draft
            && let Some(workspace) = workspace
            && in_draft_scope(workspace, roots, key)
            && let Entry::Vacant(slot) = self.files.entry(key.to_owned())
        {
            slot.insert(CachedFile::new(path.to_owned(), false));
            self.paths = None;
        }
        self.document_edited(key);
    }

    pub(super) fn document_edited(&mut self, key: &Path) {
        if let Some(file) = self.files.get_mut(key) {
            file.overlay = None;
            self.pending.insert(key.to_owned());
            self.revise();
        }
    }

    pub(super) fn document_closed(&mut self, key: &Path) {
        let Some(file) = self.files.get_mut(key) else {
            return;
        };
        file.overlay = None;
        if file.project_file {
            self.disk_changed(key, false);
        } else {
            self.files.remove(key);
            self.pending.remove(key);
            self.paths = None;
            self.revise();
        }
    }

    pub(super) fn disk_changed(&mut self, key: &Path, open: bool) {
        if !open && self.files.contains_key(key) {
            self.pending.insert(key.to_owned());
            self.revise();
        }
    }
}

impl PackageBuilds {
    fn new<'a>(
        workspace: &'a Workspace,
        snapshot: &mut EngineSnapshot<'a>,
        pending: &BTreeSet<PathBuf>,
    ) -> Self {
        let unresolved_drafts = snapshot
            .pending_documents()
            .keys()
            .filter(|path| pending.contains(*path) && workspace.package_of_file(path).is_none())
            .fold(HashMap::<_, Vec<_>>::new(), |mut by_dir, path| {
                if let Some(dir) = path.parent() {
                    by_dir.entry(dir).or_default().push(path);
                }
                by_dir
            });
        let resolver = snapshot.resolver(workspace);
        let mut packages = workspace.project_symbol_packages().collect::<Vec<_>>();
        packages.sort_unstable_by(|left, right| left.id().cmp(right.id()));
        let mut builds = Self::default();
        for package in packages {
            let paths = resolver.indexes.files(package);
            let keys = paths
                .iter()
                .map(|path| path_key(path))
                .filter(|key| pending.contains(key));
            let drafts = unresolved_drafts
                .get(package.directory_and_name().0)
                .into_iter()
                .flatten()
                .map(|path| (*path).clone());
            let mut count = 0;
            for key in keys.chain(drafts) {
                builds
                    .by_file
                    .entry(key)
                    .or_default()
                    .push(package.id().to_owned());
                count += 1;
            }
            if count == 0 {
                builds.enqueue(package.id().to_owned());
            } else {
                builds.waiting.insert(package.id().to_owned(), count);
            }
        }
        builds
    }

    fn file_ready(&mut self, key: &Path) {
        for id in self.by_file.remove(key).into_iter().flatten() {
            let count = self.waiting.get_mut(&id).expect("waiting project package");
            *count -= 1;
            if *count == 0 {
                self.waiting.remove(&id);
                self.enqueue(id);
            }
        }
    }

    fn enqueue(&mut self, id: String) {
        self.ready.push_back(PackageBuild { id, pending: None });
    }
}

impl SymbolFileLoad {
    fn new(key: PathBuf) -> Self {
        Self {
            key,
            pending: None,
            result: None,
        }
    }

    fn ready(&self) -> bool {
        self.result.is_none() && self.pending.as_ref().is_none_or(SharedLoadPending::ready)
    }
}

impl PackageBuild {
    fn ready(&self) -> bool {
        self.pending.as_ref().is_none_or(SharedLoadPending::ready)
    }
}

fn in_draft_scope(workspace: &Workspace, roots: &[PathBuf], key: &Path) -> bool {
    is_symbol_source(key)
        && (workspace.contains_project_path(key)
            || roots.iter().any(|root| key.starts_with(path_key(root))))
        && !workspace.contains_external_symbol_path(key)
}

impl CachedFile {
    fn new(path: PathBuf, project_file: bool) -> Self {
        Self {
            path,
            project_file,
            disk: None,
            overlay: None,
            verify_disk: false,
        }
    }

    fn symbols(&self) -> Option<&Rc<WorkspaceFileSymbols>> {
        self.overlay
            .as_ref()
            .map(|(_, symbols)| symbols)
            .or(self.disk.as_ref())
    }

    fn load(
        &self,
        key: &Path,
        state: &EngineState,
        memo: &QueryReadMemo,
    ) -> Result<LoadedProjection> {
        if let Some(pending) = state.pending_documents.get(key) {
            return Err(pending.ready.pending().into());
        }
        let cache = &state.shared_disk;
        if let Some(source) = state.documents.get(key) {
            let version = source
                .document_version
                .expect("open document has a client version");
            if let Some((previous, symbols)) = &self.overlay
                && *previous == version
            {
                return Ok(LoadedProjection::Overlay(
                    version,
                    symbols.projection.clone(),
                ));
            }
            cache.source_declarations_foreground(source, memo)?;
            let display = cache.source_presentation_foreground(source, memo)?;
            return Ok(LoadedProjection::Overlay(
                version,
                display.workspace_symbols.clone(),
            ));
        }

        let project = |prepared: &PreparedDeclarations,
                       text: &NavigationText|
         -> Result<Arc<WorkspaceSymbolProjection>> {
            if let Some(symbols) = &prepared.declarations.workspace_symbols
                && prepared
                    .text
                    .as_ref()
                    .is_some_and(|source| Arc::ptr_eq(&source.text, &text.text))
            {
                return Ok(symbols.clone());
            }
            Ok(cache
                .presentation_foreground(&self.path, text, memo)?
                .workspace_symbols
                .clone())
        };
        let load = || {
            if !self.verify_disk {
                let prepared = cache.load_declarations_batch_item(&self.path, memo, None)?;
                let expected = state.workspace.as_ref().and_then(|workspace| {
                    workspace.diagnostic_disk_stamp(key, state.diagnostic_file_changes.get(key))
                });
                // A graph rebuild may see a new disk revision before the
                // watcher has invalidated an existing shared-cache entry.
                if let Some(ticket) = prepared.ticket.as_ref()
                    && Some(ticket.observation().stamp) == expected
                {
                    let text = prepared
                        .text
                        .clone()
                        .map_or_else(|| cache.read_foreground(&self.path, memo, None), Ok)?;
                    if text
                        .read_ticket
                        .as_ref()
                        .is_some_and(|read| read.source_revision() == ticket.source_revision())
                    {
                        return project(&prepared, &text);
                    }
                }
            }
            let text = cache.read_foreground_verified(&self.path, memo, None)?;
            let prepared = cache.load_declarations_batch_item(&self.path, memo, None)?;
            project(&prepared, &text)
        };
        match load() {
            Ok(projection) => Ok(LoadedProjection::Disk(Some(projection))),
            Err(error)
                if error.downcast_ref::<io::Error>().is_some_and(|error| {
                    matches!(error.kind(), ErrorKind::NotFound | ErrorKind::InvalidData)
                }) =>
            {
                Ok(LoadedProjection::Disk(None))
            }
            Err(error) => Err(error),
        }
    }

    fn install(&mut self, key: &Path, projection: LoadedProjection) -> Result<()> {
        match projection {
            LoadedProjection::Overlay(version, projection) => {
                if let Some((previous, _)) = &self.overlay
                    && *previous == version
                {
                    return Ok(());
                }
                self.overlay = if !self.project_file && projection.package.is_none() {
                    None
                } else {
                    Some((
                        version,
                        Rc::new(WorkspaceFileSymbols::new(key, &self.path, projection)?),
                    ))
                };
            }
            LoadedProjection::Disk(projection) => {
                self.overlay = None;
                self.verify_disk = false;
                if let Some(projection) = projection {
                    if self.disk.as_ref().is_none_or(|disk| {
                        !Arc::ptr_eq(&disk.projection, &projection) && disk.projection != projection
                    }) {
                        self.disk = Some(Rc::new(WorkspaceFileSymbols::new(
                            key, &self.path, projection,
                        )?));
                    }
                } else {
                    self.disk = None;
                }
            }
        }
        Ok(())
    }
}

impl WorkspaceFileSymbols {
    fn new(key: &Path, path: &Path, projection: Arc<WorkspaceSymbolProjection>) -> Result<Self> {
        let search_names = projection.names().map(SearchName::new).collect();
        let package = projection.package.map(|id| projection.name(id));
        let mut containers = HashMap::new();
        for owner in projection.entries.iter().filter_map(|entry| entry.owner) {
            if let Some(package) = package {
                containers
                    .entry(owner)
                    .or_insert_with(|| format!("{package}.{}", projection.name(owner)));
            }
        }
        Ok(Self {
            key: key.to_owned(),
            uri: path_uri(path)?,
            package_folded: package.map(fold),
            projection,
            search_names,
            containers,
        })
    }

    fn rank_name(&self, id: WorkspaceSymbolName, query: &str) -> Option<MatchRank> {
        self.search_names[id.index()].rank(self.projection.name(id), query)
    }

    fn rank_qualifier(
        &self,
        entry: &WorkspaceSymbolDeclaration,
        qualifier: &str,
    ) -> Option<MatchRank> {
        match (entry.owner, qualifier.rsplit_once('.')) {
            (Some(owner), None) if !qualifier.is_empty() => self.rank_name(owner, qualifier),
            (Some(owner), Some((package, name)))
                if !name.is_empty() && self.package_folded.as_deref() == Some(package) =>
            {
                self.rank_name(owner, name)
            }
            (None, None) if self.package_folded.as_deref() == Some(qualifier) => {
                Some(MatchRank::Exact)
            }
            _ => None,
        }
    }

    fn container(&self, entry: &WorkspaceSymbolDeclaration) -> Option<&str> {
        if let Some(owner) = entry.owner {
            return Some(
                self.containers
                    .get(&owner)
                    .map_or_else(|| self.projection.name(owner), String::as_str),
            );
        }
        self.projection.package.map(|id| self.projection.name(id))
    }
}

impl RankedMatch {
    fn sort_key(&self) -> impl Ord + '_ {
        let entry = &self.file.projection.entries[self.entry];
        (
            self.rank,
            self.qualifier_rank,
            self.file.projection.name(entry.name),
            self.file.container(entry),
            &self.file.key,
            entry.range.start,
            entry.range.end,
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum MatchRank {
    Exact,
    Prefix,
    Substring,
    Camel,
    Subsequence,
}

struct SearchName {
    folded: Option<Box<str>>,
    initials: Box<str>,
}

impl SearchName {
    fn new(name: &str) -> Self {
        let mut folded = String::with_capacity(name.len());
        let mut chars = name.chars().peekable();
        let mut previous: Option<char> = None;
        let mut initials = String::new();
        while let Some(ch) = chars.next() {
            let byte = folded.len();
            folded.extend(ch.to_lowercase());
            if ch.is_alphanumeric()
                && previous.is_none_or(|prev| {
                    !prev.is_alphanumeric()
                        || (ch.is_uppercase()
                            && (prev.is_lowercase()
                                || chars.peek().is_some_and(|next| next.is_lowercase())))
                        || ch.is_numeric() != prev.is_numeric()
                })
            {
                initials.push_str(&folded[byte..]);
            }
            previous = Some(ch);
        }
        Self {
            folded: (folded != name).then(|| folded.into_boxed_str()),
            initials: initials.into_boxed_str(),
        }
    }

    fn rank(&self, name: &str, query: &str) -> Option<MatchRank> {
        let name = self.folded.as_deref().unwrap_or(name);
        if name == query {
            Some(MatchRank::Exact)
        } else if name.starts_with(query) {
            Some(MatchRank::Prefix)
        } else if name.contains(query) {
            Some(MatchRank::Substring)
        } else if is_subsequence(query, &self.initials) {
            Some(MatchRank::Camel)
        } else if is_subsequence(query, name) {
            Some(MatchRank::Subsequence)
        } else {
            None
        }
    }
}

fn fold(name: &str) -> String {
    name.chars().flat_map(char::to_lowercase).collect()
}

fn is_subsequence(query: &str, name: &str) -> bool {
    if query.len() > name.len() {
        return false;
    }
    let mut available = name.chars();
    query.chars().all(|wanted| available.any(|ch| ch == wanted))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use lsp_types::{FileChangeType, Position, Range, SymbolKind, TextDocumentContentChangeEvent};
    use serde_json::json;

    use super::*;
    use crate::semantic::definition::DefinitionKind;
    use crate::semantic::package_index::{PackageLookup, PackageLookupFiles};
    use crate::test_support::TestProject;

    fn query(engine: &mut Engine, name: &str) -> Vec<SymbolInformation> {
        let mut search = match engine.workspace_symbols(name) {
            QueryProgress::Ready(symbols) => return symbols,
            QueryProgress::Searching(search) => search,
            QueryProgress::Pending(load) => panic!("missing workspace for query {name}: {load:?}"),
        };
        while !search.advance(engine).unwrap() {
            while !search.ready(engine) {
                crossbeam_channel::select! {
                    recv(engine.shared_disk_wake()) -> wake => wake.unwrap(),
                    recv(engine.open_parse_wake()) -> parsed => {
                        engine.complete_open_parse(parsed.unwrap()).unwrap();
                    }
                    default(Duration::from_secs(10)) => panic!("workspace symbol search did not wake"),
                }
            }
        }
        search.finish()
    }

    fn install(engine: &mut Engine, workspace: Workspace) {
        assert!(engine.install_workspace(engine.workspace_load(), workspace));
    }

    fn replace(engine: &mut Engine, path: &Path, text: &str, version: i32) {
        engine
            .edit(
                path,
                &[TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: text.into(),
                }],
                version,
            )
            .unwrap();
    }

    #[test]
    fn ranks_case_insensitive_word_matches() {
        use MatchRank::*;
        for (name, query, expected) in [
            ("HS", "hs", Some(Exact)),
            ("HSWide", "hs", Some(Prefix)),
            ("HandleStart", "hs", Some(Camel)),
            ("MakeHTTPServer", "hs", Some(Camel)),
            ("When_Sorted", "sort", Some(Substring)),
            ("densehsvalue", "hs", Some(Substring)),
            ("hexes", "hs", Some(Subsequence)),
            ("İtemCat", "cat", Some(Substring)),
            ("Öpen", "ÖPEN", Some(Exact)),
            ("Else", "hs", None),
        ] {
            assert_eq!(
                SearchName::new(name).rank(name, &fold(query)),
                expected,
                "{name} {query}"
            );
        }
    }

    #[test]
    fn filters_project_files_and_deduplicates_test_compilations() {
        let project = TestProject::new();
        let first = project.root.join("first");
        let second = project.root.join("second");
        let original = project.write(
            "first/ordinary.go",
            "package sample\r\nvar Emoji = \"😀\"; var Same int\r\n",
        );
        let other = project.write(
            "second/ordinary.go",
            "package sample\nvar Same int\nvar Same int\n",
        );
        project.write(
            "first/inner_test.go",
            "package sample\nfunc TestNeedle() {}\n",
        );
        project.write(
            "first/outer_test.go",
            "package sample_test\nfunc TestNeedle() {}\n",
        );
        let synthetic_outside = project.write(
            "build/testmain.go",
            "package main\nvar Same int\nfunc TestNeedle() {}\n",
        );
        let vendor = project.write(
            "first/vendor/dep/a.go",
            "package sample\nvar Same int\nfunc TestNeedle() {}\n",
        );
        let outside = project.write(
            "other/a.go",
            "package sample\nvar Same int\nfunc TestNeedle() {}\n",
        );
        let goroot = project.write(
            "first/sdk/a.go",
            "package sample\nvar Same int\nfunc TestNeedle() {}\n",
        );
        let modcache = project.write(
            "first/deps/dep@v1/a.go",
            "package sample\nvar Same int\nfunc TestNeedle() {}\n",
        );
        project.write(
            "first/_testmain.go",
            "package main\nvar Same int\nfunc TestNeedle() {}\n",
        );
        let listing = [
            json!({"Dir": first, "Name": "sample", "ImportPath": "example.test/first", "GoFiles": ["ordinary.go"]}),
            json!({"Dir": first, "Name": "sample", "ImportPath": "example.test/first [example.test/first.test]", "ForTest": "example.test/first", "GoFiles": ["ordinary.go", "inner_test.go"]}),
            json!({"Dir": first, "Name": "sample_test", "ImportPath": "example.test/first_test [example.test/first.test]", "ForTest": "example.test/first", "GoFiles": ["outer_test.go"]}),
            json!({"Dir": first, "Name": "main", "ImportPath": "example.test/first.test", "GoFiles": [json!("_testmain.go"), json!(synthetic_outside)]}),
            json!({"Dir": second, "Name": "sample", "ImportPath": "example.test/second", "GoFiles": ["ordinary.go"]}),
            json!({"Dir": vendor.parent(), "Name": "sample", "ImportPath": "example.test/vendor", "GoFiles": ["a.go"]}),
            json!({"Dir": outside.parent(), "Name": "sample", "ImportPath": "example.test/outside", "GoFiles": ["a.go"]}),
            json!({"Dir": goroot.parent(), "Name": "sample", "ImportPath": "sdk", "GoFiles": ["a.go"], "Goroot": true}),
            json!({"Dir": modcache.parent(), "Name": "sample", "ImportPath": "example.test/deps", "GoFiles": ["a.go"], "Module": {"Version": "v1.0.0"}}),
        ].into_iter().map(|value| value.to_string()).collect::<Vec<_>>().join("\n");
        let mut engine = Engine::new(project.root.clone());
        install(
            &mut engine,
            Workspace::from_test_listing(&[first, second], &listing, true),
        );
        for external in [&vendor, &goroot, &modcache] {
            engine
                .open(
                    external.with_file_name("draft.go"),
                    "package sample\nvar Same int\n".into(),
                    1,
                )
                .unwrap();
        }

        let same = query(&mut engine, "sAmPlE.SaMe");
        assert_eq!(same.len(), 3);
        assert_eq!(same[0].location.uri, path_uri(&original).unwrap());
        assert_eq!(
            same[0].location.range,
            Range::new(Position::new(1, 22), Position::new(1, 26))
        );
        assert_eq!(same[1].location.uri, path_uri(&other).unwrap());
        assert_eq!(same[1].location.range.start, Position::new(1, 4));
        assert_eq!(same[2].location.uri, same[1].location.uri);
        assert_eq!(same[2].location.range.start, Position::new(2, 4));
        assert_eq!(query(&mut engine, "same"), same);
        let tests = query(&mut engine, "TestNeedle");
        assert_eq!(
            tests
                .iter()
                .map(|symbol| symbol.container_name.as_deref())
                .collect::<Vec<_>>(),
            [Some("sample"), Some("sample_test")]
        );
    }

    #[test]
    fn searches_declarations_and_type_members_with_stable_ranking() {
        let project = TestProject::new();
        project.write("outline.go", concat!(
            "package sample\nimport ExcludedAlias \"io\"\n",
            "const Limit = 1\nvar Visible int\nvar _ int\n",
            "type Count int\ntype Rename = Count\n",
            "type Widget[ExcludedType any] struct { *pkg.Embedded; Caption, Title string; Left, Right struct{ Nested int } }\n",
            "type Interface interface { io.EmbeddedFace; ReadFile(ExcludedParam int) bool }\n",
            "func HS() { var ExcludedLocal int }\nfunc HSWide() {}\nfunc densehsvalue() {}\nfunc hexes() {}\n",
            "func init() {}\nfunc init() {}\n",
        ));
        project.write(
            "method.go",
            concat!(
                "package sample\nfunc (*Widget[T]) HandleStart() {}\n",
                "type WidgetCore[T any] struct{}\n",
                "func (*WidgetCore[T]) HandleStart() {}\n",
                "type MemoryWidget[T any] struct{}\n",
                "func (*MemoryWidget[T]) HandleStart() {}\n",
            ),
        );
        let mut engine = Engine::new(project.root.clone());
        install(
            &mut engine,
            project.workspace(&["outline.go", "method.go"], true),
        );
        let names = |results: Vec<SymbolInformation>| {
            results
                .into_iter()
                .map(|symbol| symbol.name)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names(query(&mut engine, "HS")),
            [
                "HS",
                "HSWide",
                "densehsvalue",
                "HandleStart",
                "HandleStart",
                "HandleStart",
                "hexes"
            ]
        );
        for (text, name, kind, owner) in [
            ("sAmPlE.LiMiT", "Limit", SymbolKind::CONSTANT, "sample"),
            ("sample.Visible", "Visible", SymbolKind::VARIABLE, "sample"),
            ("sample.Count", "Count", SymbolKind::CLASS, "sample"),
            ("sample.Rename", "Rename", SymbolKind::CLASS, "sample"),
            ("sample.Widget", "Widget", SymbolKind::STRUCT, "sample"),
            (
                "sample.Interface",
                "Interface",
                SymbolKind::INTERFACE,
                "sample",
            ),
            (
                "widget.handlestart",
                "HandleStart",
                SymbolKind::METHOD,
                "sample.Widget",
            ),
            (
                "sample.Widget.HS",
                "HandleStart",
                SymbolKind::METHOD,
                "sample.Widget",
            ),
            (
                "sample.Widget.Embedded",
                "Embedded",
                SymbolKind::FIELD,
                "sample.Widget",
            ),
            (
                "widget.Caption",
                "Caption",
                SymbolKind::FIELD,
                "sample.Widget",
            ),
            ("widget.Title", "Title", SymbolKind::FIELD, "sample.Widget"),
            (
                "widget.Nested",
                "Nested",
                SymbolKind::FIELD,
                "sample.Widget",
            ),
            (
                "interface.ReadFile",
                "ReadFile",
                SymbolKind::METHOD,
                "sample.Interface",
            ),
            (
                "interface.EmbeddedFace",
                "EmbeddedFace",
                SymbolKind::INTERFACE,
                "sample.Interface",
            ),
            ("sample.HS", "HS", SymbolKind::FUNCTION, "sample"),
        ] {
            let results = query(&mut engine, text);
            let first = results
                .first()
                .unwrap_or_else(|| panic!("missing match for {text}"));
            assert_eq!(
                (
                    first.name.as_str(),
                    first.kind,
                    first.container_name.as_deref()
                ),
                (name, kind, Some(owner))
            );
            if name == "Nested" {
                assert_eq!(
                    results.len(),
                    1,
                    "the AST of a shared inline type is indexed once"
                );
            }
        }
        let embedded = query(&mut engine, "EmbeddedFace");
        assert_eq!(embedded.len(), 1);
        assert_eq!(
            embedded[0].location.range,
            Range::new(Position::new(8, 30), Position::new(8, 42))
        );
        for (text, owners) in [
            (
                "widget.Handlestart",
                &["sample.Widget", "sample.WidgetCore", "sample.MemoryWidget"][..],
            ),
            ("sample.WgCo.HandleStart", &["sample.WidgetCore"][..]),
        ] {
            assert_eq!(
                query(&mut engine, text)
                    .iter()
                    .map(|symbol| symbol.container_name.as_deref().unwrap())
                    .collect::<Vec<_>>(),
                owners
            );
        }
        assert!(query(&mut engine, "other.Widget.HandleStart").is_empty());
        assert_eq!(names(query(&mut engine, "sample.init")), ["init", "init"]);
        assert!(query(&mut engine, "Excluded").is_empty());
        assert!(query(&mut engine, "_").is_empty());
    }

    #[test]
    fn cold_search_warms_shared_declarations_and_package_candidates() {
        let project = TestProject::new();
        let use_text = "package sample\nvar Result = Sanitize(\"x\")\n";
        let reference = project.write("reference.go", use_text);
        let target = project.write(
            "target.go",
            "package sample\nconst Emoji = \"😀\"\nfunc Sanitize(s string) string { return s }\n",
        );
        let mut names = vec!["reference.go".to_owned(), "target.go".to_owned()];
        let mut cold = vec![target.clone()];
        for ordinal in 0..INDEX_FILE_BATCH {
            let name = format!("sibling{ordinal:02}.go");
            cold.push(project.write(&name, &format!("package sample\nvar Name{ordinal} int\n")));
            names.push(name);
        }
        let files: Vec<_> = names.iter().map(String::as_str).collect();
        let mut engine = Engine::new(project.root.clone());
        install(&mut engine, project.workspace(&files, true));
        engine.open(reference.clone(), use_text.into(), 1).unwrap();
        let cache = engine.state.shared_disk.clone();
        assert!(cold.iter().all(|path| cache.counts(path) == (0, 0)));

        let results = query(&mut engine, "Sanitize");
        let expected_range = Range::new(Position::new(2, 5), Position::new(2, 13));
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].kind, SymbolKind::FUNCTION);
        assert_eq!(results[0].location.uri, path_uri(&target).unwrap());
        assert_eq!(results[0].location.range, expected_range);
        for path in &cold {
            assert_eq!(cache.counts(path), (1, 1), "{}", path.display());
            assert_eq!(cache.projection_counts(path), (0, 1), "{}", path.display());
        }

        let memo = QueryReadMemo::default();
        {
            let mut snapshot = engine.snapshot().with_foreground(&memo);
            let workspace = snapshot.workspace().unwrap();
            let package = workspace.package_of_file(&reference).unwrap();
            let files = snapshot
                .resolver(workspace)
                .indexes
                .lookup_files(package, None)
                .unwrap();
            assert!(matches!(files, PackageLookupFiles::Indexed(_)));
            assert_eq!(
                files
                    .iter(PackageLookup::Symbol("Sanitize", None))
                    .collect::<Vec<_>>(),
                [target.as_path()],
            );
        }
        assert!(matches!(
            engine.definition_foreground(&reference, Position::new(1, 15), DefinitionKind::Declaration, &memo).unwrap(),
            QueryProgress::Ready(Some((path, range))) if path == target && range == expected_range
        ));
        for path in &cold {
            assert_eq!(cache.counts(path), (1, 1), "{}", path.display());
            assert_eq!(cache.projection_counts(path), (0, 1), "{}", path.display());
        }
    }

    #[test]
    fn shared_projection_preserves_multiline_and_astral_member_positions() {
        let project = TestProject::new();
        project.write(
            "positions.go",
            concat!(
                "package sample\n",
                "var Prefix = `😀\n",
                "tail`; var Multiline int\n",
                "type Envelope struct {\n",
                "    Left, Right struct {\n",
                "        Normalize, 𐐀rea string\n",
                "    }\n",
                "}\n",
            ),
        );
        let mut engine = Engine::new(project.root.clone());
        install(&mut engine, project.workspace(&["positions.go"], true));
        let multiline = query(&mut engine, "Multiline");
        assert_eq!(
            multiline[0].location.range,
            Range::new(Position::new(2, 11), Position::new(2, 20))
        );
        let astral = query(&mut engine, "sample.Envelope.𐐀rea");
        assert_eq!(astral.len(), 1);
        assert_eq!(astral[0].kind, SymbolKind::FIELD);
        assert_eq!(astral[0].container_name.as_deref(), Some("sample.Envelope"));
        assert_eq!(
            astral[0].location.range,
            Range::new(Position::new(5, 19), Position::new(5, 24))
        );
    }

    #[test]
    fn pending_overlay_takes_priority_over_disk_symbols() {
        let project = TestProject::new();
        let path = project.write("overlay.go", "package sample\nvar NeedleDisk int\n");
        let mut engine = Engine::new(project.root.clone());
        install(&mut engine, project.workspace(&["overlay.go"], true));
        let mut overlay = "package sample\nvar NeedleOverlay int\n".to_owned();
        overlay.push_str(&format!(
            "/* {} */",
            " ".repeat(super::super::source::LARGE_OPEN_BYTES)
        ));
        engine.open(path.clone(), overlay, 1).unwrap();
        assert!(engine.document_parse_pending(&path));
        let symbols = query(&mut engine, "Needle");
        assert_eq!(symbols.len(), 1);
        assert_eq!(symbols[0].name, "NeedleOverlay");
        assert_eq!(engine.state.shared_disk.counts(&path), (0, 0));
    }

    #[test]
    fn graph_rebuild_revalidates_shared_disk_symbols_before_the_first_search() {
        let project = TestProject::new();
        let path = project.write("disk.go", "package sample\nvar NeedleOld int\n");
        let mut engine = Engine::new(project.root.clone());
        install(&mut engine, project.workspace(&["disk.go"], true));
        engine
            .state
            .shared_disk
            .load_declarations(&mut engine.state.parser, &path, None, None, None)
            .unwrap();

        project.write("disk.go", "package sample\nvar NeedleReplacement int\n");
        install(&mut engine, project.workspace(&["disk.go"], true));
        let symbols = query(&mut engine, "Needle");
        assert_eq!(symbols.len(), 1);
        assert_eq!(symbols[0].name, "NeedleReplacement");
    }

    #[test]
    fn refreshes_only_changed_views_and_reuses_current_disk_entries() {
        let project = TestProject::new();
        let a = project.write("a.go", "package sample\nvar DiskOriginal int\n");
        let b = project.write("b.go", "package sample\nvar Stable int\n");
        let a_key = path_key(&a);
        let b_key = path_key(&b);
        let mut engine = Engine::new(project.root.clone());
        install(&mut engine, project.workspace(&["a.go", "b.go"], true));
        assert_eq!(query(&mut engine, "DiskOriginal").len(), 1);
        let stable = Rc::clone(
            engine.workspace_symbol_index.files[&b_key]
                .symbols()
                .unwrap(),
        );
        let original = Rc::clone(
            engine.workspace_symbol_index.files[&a_key]
                .symbols()
                .unwrap(),
        );

        engine
            .open(a.clone(), "package buffer\nfunc Overlay() {}\n".into(), 1)
            .unwrap();
        assert_eq!(
            engine.workspace_symbol_index.pending,
            BTreeSet::from([a_key.clone()])
        );
        assert!(query(&mut engine, "DiskOriginal").is_empty());
        assert_eq!(query(&mut engine, "buffer.Overlay").len(), 1);
        replace(
            &mut engine,
            &a,
            "package buffer\n\nfunc ChangedOverlay() {}\nvar NewEntry int\n",
            2,
        );
        assert_eq!(
            engine.workspace_symbol_index.pending,
            BTreeSet::from([a_key.clone()])
        );
        let current = query(&mut engine, "buffer.ChangedOverlay");
        assert_eq!(current.len(), 1);
        assert_eq!(current[0].location.range.start, Position::new(2, 5));
        assert_eq!(query(&mut engine, "buffer.NewEntry").len(), 1);
        assert_eq!(
            engine.workspace_symbol_index.files[&a_key]
                .overlay
                .as_ref()
                .unwrap()
                .0,
            2
        );
        engine.close(&a);
        assert_eq!(query(&mut engine, "DiskOriginal").len(), 1);
        assert!(Rc::ptr_eq(
            &original,
            engine.workspace_symbol_index.files[&a_key]
                .symbols()
                .unwrap()
        ));

        engine
            .open(a.clone(), "package buffer\nvar OpenOnly int\n".into(), 3)
            .unwrap();
        assert_eq!(query(&mut engine, "OpenOnly").len(), 1);
        let open = Rc::clone(
            engine.workspace_symbol_index.files[&a_key]
                .symbols()
                .unwrap(),
        );
        project.write("a.go", "package disk\nvar ChangedOnDisk int\n");
        engine.file_changed(&a, FileChangeType::CHANGED);
        assert!(matches!(
            engine.workspace_symbols("OpenOnly"),
            QueryProgress::Pending(_)
        ));
        install(&mut engine, project.workspace(&["a.go", "b.go"], true));
        assert_eq!(query(&mut engine, "OpenOnly").len(), 1);
        assert!(query(&mut engine, "ChangedOnDisk").is_empty());
        assert!(Rc::ptr_eq(
            &open,
            engine.workspace_symbol_index.files[&a_key]
                .symbols()
                .unwrap()
        ));
        engine.close(&a);
        assert!(query(&mut engine, "OpenOnly").is_empty());
        assert_eq!(query(&mut engine, "disk.ChangedOnDisk").len(), 1);
        assert!(Rc::ptr_eq(
            &stable,
            engine.workspace_symbol_index.files[&b_key]
                .symbols()
                .unwrap()
        ));

        let c = project.write("c.go", "package sample\nvar Created int\n");
        fs::remove_file(&a).unwrap();
        engine.file_changed(&a, FileChangeType::DELETED);
        engine.file_changed(&c, FileChangeType::CREATED);
        install(&mut engine, project.workspace(&["b.go", "c.go"], true));
        assert_eq!(query(&mut engine, "Created").len(), 1);
        assert!(query(&mut engine, "ChangedOnDisk").is_empty());
        assert!(!engine.workspace_symbol_index.files.contains_key(&a_key));
        assert!(Rc::ptr_eq(
            &stable,
            engine.workspace_symbol_index.files[&b_key]
                .symbols()
                .unwrap()
        ));
    }

    #[test]
    fn uses_valid_open_drafts_with_an_empty_project_and_removes_them_on_close() {
        let project = TestProject::new();
        project.write("go.mod", "module example.test/empty\n\ngo 1.22\n");
        let draft = project.root.join("draft.go");
        let mut engine = Engine::new(project.root.clone());
        assert!(query(&mut engine, "　\n  ").is_empty());
        assert!(!engine.workspace_load().include_tests);
        let QueryProgress::Pending(load) = engine.workspace_symbols("Draft") else {
            panic!("workspace symbols require a test-inclusive package graph");
        };
        assert!(load.include_tests);
        let workspace = Workspace::load(engine.root(), load.include_tests).unwrap();
        assert!(workspace.project_symbol_files().is_empty());
        install(&mut engine, workspace);
        assert!(query(&mut engine, "Draft").is_empty());

        engine
            .open(
                draft.clone(),
                "package draft\nvar DraftName int\n".into(),
                1,
            )
            .unwrap();
        engine
            .open(
                project.root.join("sub/vendor/dep.go"),
                "package draft\nvar DraftVendor int\n".into(),
                1,
            )
            .unwrap();
        let named = query(&mut engine, "Draft");
        assert_eq!(named.len(), 1);
        assert_eq!(named[0].container_name.as_deref(), Some("draft"));
        replace(&mut engine, &draft, "var DraftWithoutPackage int\n", 2);
        assert!(query(&mut engine, "Draft").is_empty());
        replace(
            &mut engine,
            &draft,
            "package renamed\nvar DraftRenamed int\n",
            3,
        );
        assert_eq!(query(&mut engine, "renamed.DraftRenamed").len(), 1);
        assert!(query(&mut engine, "draft.DraftRenamed").is_empty());
        engine.close(&draft);
        assert!(query(&mut engine, "Draft").is_empty());

        engine
            .open(
                draft.clone(),
                "package renamed\nvar UnsavedDraft int\n".into(),
                4,
            )
            .unwrap();
        assert_eq!(query(&mut engine, "UnsavedDraft").len(), 1);
        project.write("draft.go", "package renamed\nvar SavedToDisk int\n");
        engine.close(&draft);
        let QueryProgress::Pending(load) = engine.workspace_symbols("SavedToDisk") else {
            panic!("a saved draft must refresh the package graph");
        };
        let workspace = Workspace::load(engine.root(), load.include_tests).unwrap();
        install(&mut engine, workspace);
        assert_eq!(query(&mut engine, "renamed.SavedToDisk").len(), 1);
        assert!(query(&mut engine, "UnsavedDraft").is_empty());
    }
}
