use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use anyhow::Result;
use lsp_types::{Position, Range, SemanticTokens};
use tree_sitter::{Node, Parser};

use super::completion::{InferredMemo, prefilter::FileNames};
use super::diagnostics::DiagnosticKeys;
use super::index::{
    CachedNavigationText, CompletionRead, DiskIndex, FileIndex, IndexReader, IndexedSource,
    IndexedSourceRevision, PackageViewInputs, active_package, draft_files,
};
use super::navigation_trace::{NavigationProbe, record};
use super::open_overlay::PendingOpen;
use super::query::QueryProgress;
use super::resolver::{Resolver, TypeIdentity};
use super::shared_disk::{FileReadTicket, QueryReadMemo, SharedDiskCache, SharedLoadPending};
use super::source::{
    EditorNames, Import, Source, check_optional_cancelled, is_test_source, node_text,
};
use super::{Engine, EngineState, GraphChanges};
use crate::go_environment::GoEnvironment;
use crate::scope::{Binding, lexical_binding};
use crate::symbols::{FileOutline, FileSymbols};
use crate::workspace::{
    CancelToken, DiagnosticFileObservation, Package, Workspace, WorkspaceLoad, path_key,
};

static UNCANCELLED: AtomicBool = AtomicBool::new(false);

pub(super) fn pending_open_dependency(
    path: &Path,
    workspace: Option<&Workspace>,
    documents: &HashMap<PathBuf, IndexedSource>,
    pending_documents: &HashMap<PathBuf, PendingOpen>,
    new_documents: &HashSet<PathBuf>,
    cancel: Option<&CancelToken>,
) -> Result<Option<SharedLoadPending>> {
    if pending_documents.is_empty() {
        return Ok(None);
    }
    let key = path_key(path);
    let source = documents.get(&key);
    let package = workspace.and_then(|graph| {
        source.map_or_else(
            || graph.package_of_file(path),
            |source| active_package(graph, source, new_documents),
        )
    });
    for (pending, open) in pending_documents {
        if let Some(cancel) = cancel {
            cancel.check()?;
        }
        if pending == &key || pending.parent() == key.parent() {
            return Ok(Some(open.ready.pending()));
        }
        let Some((graph, package)) = workspace.zip(package) else {
            continue;
        };
        let Some(affected) = graph.affected_packages_cancellable(pending, cancel)? else {
            continue;
        };
        if affected.contains(package.id()) {
            return Ok(Some(open.ready.pending()));
        }
        for import in source
            .into_iter()
            .flat_map(|source| source.diagnostic_imports.iter())
        {
            if let Some(cancel) = cancel {
                cancel.check()?;
            }
            if import
                .path
                .as_deref()
                .or(import.decoded_path.as_deref())
                .and_then(|path| graph.resolve_import(package, path))
                .is_some_and(|dependency| affected.contains(dependency.id()))
            {
                return Ok(Some(open.ready.pending()));
            }
        }
    }
    Ok(None)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct SemanticTokensStamp {
    workspace: u64,
    graph: u64,
    origin: Option<(u64, u64)>,
}

pub(crate) struct SemanticTokensInput {
    path: PathBuf,
    load: WorkspaceLoad,
    roots: Vec<PathBuf>,
    environment: GoEnvironment,
    workspace: Option<Arc<Workspace>>,
    graph_generation: u64,
    graph_changes: GraphChanges,
    source_changes: u64,
    documents: HashMap<PathBuf, IndexedSourceRevision>,
    pending_documents: HashMap<PathBuf, PendingOpen>,
    disk_package_selections: HashMap<PathBuf, super::disk_selection::DiskPackageSelection>,
    new_documents: HashSet<PathBuf>,
    diagnostic_file_changes: Arc<HashMap<PathBuf, DiagnosticFileObservation>>,
    pending_package_watches: HashSet<PathBuf>,
    package_view_epoch: Option<u64>,
    shared_disk: Arc<SharedDiskCache>,
}

/// Query-local indexes and parser are private to a semantic token worker slot.
#[derive(Default)]
pub(crate) struct SemanticTokensWorker {
    scratch: Option<EngineState>,
}

impl Engine {
    pub(crate) fn semantic_tokens_stamp(&self, path: &Path) -> SemanticTokensStamp {
        let state = &self.state;
        SemanticTokensStamp {
            workspace: state.generation,
            graph: state.completion_graph_generation,
            origin: super::index::overlay_revision(
                &path_key(path),
                &state.documents,
                Some(&state.pending_documents),
            ),
        }
    }

    pub(crate) fn capture_semantic_tokens(&self, path: &Path) -> SemanticTokensInput {
        let state = &self.state;
        SemanticTokensInput {
            path: path.to_owned(),
            load: self.workspace_load(),
            roots: state.roots.clone(),
            environment: state.environment.clone(),
            workspace: state.workspace.clone(),
            graph_generation: state.completion_graph_generation,
            graph_changes: state.graph_changes.clone(),
            source_changes: state.completion_change_generation,
            documents: state
                .documents
                .iter()
                .map(|(key, source)| (key.clone(), source.revision()))
                .collect(),
            pending_documents: state
                .pending_documents
                .iter()
                .map(|(key, open)| (key.clone(), open.read_snapshot()))
                .collect(),
            disk_package_selections: state
                .documents
                .keys()
                .filter_map(|key| {
                    state
                        .disk_package_selections
                        .get(key)
                        .map(|selection| (key.clone(), selection.clone()))
                })
                .collect(),
            new_documents: state.new_documents.clone(),
            diagnostic_file_changes: state.diagnostic_file_changes.clone(),
            pending_package_watches: state.pending_package_watches.clone(),
            package_view_epoch: state.shared_disk.package_view_epoch(),
            shared_disk: state.shared_disk.clone(),
        }
    }

    pub(crate) fn semantic_tokens_current(
        &self,
        path: &Path,
        stamp: SemanticTokensStamp,
        memo: &QueryReadMemo,
    ) -> bool {
        let state = &self.state;
        self.semantic_tokens_stamp(path) == stamp
            && self.query_overlays_current(memo)
            && memo.semantic_token_packages_current(
                state.completion_change_generation,
                &state.completion_source_changes,
            )
    }
}

impl SemanticTokensInput {
    pub(crate) fn validate_disk(&self, memo: &QueryReadMemo, cancel: &CancelToken) -> Result<bool> {
        memo.validate_semantic_token_disk(&self.shared_disk, cancel)
    }
}

impl SemanticTokensWorker {
    pub(crate) fn run(
        &mut self,
        input: &SemanticTokensInput,
        memo: &QueryReadMemo,
        cancel: &CancelToken,
    ) -> Result<(SemanticTokens, Option<WorkspaceLoad>, bool)> {
        cancel.check()?;
        memo.begin_semantic_token_read(input.source_changes);
        let scratch = self.scratch.get_or_insert_with(|| {
            EngineState::new(
                Vec::new(),
                input.environment.clone(),
                input.shared_disk.clone(),
            )
        });
        let mut documents = HashMap::with_capacity(input.documents.len());
        for (key, revision) in &input.documents {
            cancel.check()?;
            documents.insert(key.clone(), revision.clone().into_indexed());
        }
        let mut snapshot = EngineSnapshot {
            roots: &input.roots,
            environment: &input.environment,
            workspace: input.workspace.as_deref(),
            graph_changes: &input.graph_changes,
            documents: &documents,
            pending_documents: &input.pending_documents,
            disk_package_selections: &input.disk_package_selections,
            new_documents: &input.new_documents,
            shared_disk: &input.shared_disk,
            load: input.load,
            installed_graph_generation: input.graph_generation,
            diagnostic_file_changes: &input.diagnostic_file_changes,
            pending_package_watches: &input.pending_package_watches,
            ..scratch.snapshot(input.load.include_tests)
        }
        .with_package_view_epoch(input.package_view_epoch)
        .with_foreground(memo)
        .with_completion_cancel_token(cancel);
        snapshot.semantic_tokens(&input.path)
    }
}

/// A query's view of the open documents and the installed package graph.
/// The parser and disk indexes are borrowed for lazy reads.
pub(crate) struct EngineSnapshot<'a> {
    roots: &'a [PathBuf],
    environment: &'a GoEnvironment,
    workspace: Option<&'a Workspace>,
    graph_changes: &'a GraphChanges,
    documents: &'a HashMap<PathBuf, IndexedSource>,
    pending_documents: &'a HashMap<PathBuf, PendingOpen>,
    disk_package_selections: &'a HashMap<PathBuf, super::disk_selection::DiskPackageSelection>,
    new_documents: &'a HashSet<PathBuf>,
    disk_index: &'a mut HashMap<PathBuf, DiskIndex>,
    shared_disk: &'a Arc<SharedDiskCache>,
    foreground: Option<&'a QueryReadMemo>,
    completion_cancelled: Option<&'a AtomicBool>,
    completion_cancel: Option<&'a CancelToken>,
    hover_docs: &'a RefCell<super::hover::HoverDocCache>,
    navigation_texts: &'a mut HashMap<PathBuf, CachedNavigationText>,
    disk_names: &'a mut HashMap<Arc<Path>, FileNames>,
    inferred_weights: &'a mut HashMap<InferredMemo, i32>,
    parser: &'a mut Parser,
    load: WorkspaceLoad,
    #[cfg(test)]
    completion_source_generation: u64,
    installed_graph_generation: u64,
    captured_package_view_epoch: Option<Option<u64>>,
    diagnostic_file_changes: &'a HashMap<PathBuf, DiagnosticFileObservation>,
    pending_package_watches: &'a HashSet<PathBuf>,
    diagnostic_keys: &'a RefCell<DiagnosticKeys>,
}

pub(crate) struct DocumentSnapshot<'a> {
    path: &'a Path,
    source: DocumentSource<'a>,
    disk_ticket: Option<FileReadTicket>,
}

enum DocumentSource<'a> {
    Borrowed(&'a IndexedSource),
    Disk(IndexedSource),
    ReparsedOverlay(IndexedSource),
}

impl Engine {
    pub(crate) fn snapshot(&mut self) -> EngineSnapshot<'_> {
        self.state.snapshot(self.include_tests)
    }
}

impl EngineState {
    // Query wrappers can borrow the source state while updating request
    // preferences or a feature cache on the engine.
    pub(super) fn snapshot(&mut self, include_tests: bool) -> EngineSnapshot<'_> {
        EngineSnapshot {
            roots: &self.roots,
            environment: &self.environment,
            workspace: self.workspace.as_deref(),
            graph_changes: &self.graph_changes,
            documents: &self.documents,
            pending_documents: &self.pending_documents,
            disk_package_selections: &self.disk_package_selections,
            new_documents: &self.new_documents,
            disk_index: &mut self.disk_index,
            shared_disk: &self.shared_disk,
            foreground: None,
            completion_cancelled: None,
            completion_cancel: None,
            hover_docs: &self.hover_docs,
            navigation_texts: &mut self.navigation_texts,
            disk_names: &mut self.completion_names,
            inferred_weights: &mut self.completion_weights,
            parser: &mut self.parser,
            load: WorkspaceLoad {
                generation: self.generation,
                include_tests,
            },
            #[cfg(test)]
            completion_source_generation: self.completion_source_generation,
            installed_graph_generation: self.completion_graph_generation,
            captured_package_view_epoch: None,
            diagnostic_file_changes: &self.diagnostic_file_changes,
            pending_package_watches: &self.pending_package_watches,
            diagnostic_keys: &self.diagnostic_keys,
        }
    }
}

impl<'a> EngineSnapshot<'a> {
    pub(super) fn with_package_view_epoch(mut self, epoch: Option<u64>) -> Self {
        self.captured_package_view_epoch = Some(epoch);
        self
    }

    pub(super) fn with_completion_cancelled(mut self, cancelled: &'a AtomicBool) -> Self {
        self.completion_cancelled = Some(cancelled);
        self
    }

    pub(super) fn with_completion_cancel_token(mut self, cancel: &'a CancelToken) -> Self {
        self.completion_cancel = Some(cancel);
        self.with_completion_cancelled(cancel.flag())
    }

    pub(super) fn completion_cancel_token(&self) -> Option<&'a CancelToken> {
        self.completion_cancel
    }

    pub(super) fn completion_cancelled(&self) -> Option<&'a AtomicBool> {
        self.completion_cancelled
    }

    pub(super) fn with_foreground(mut self, memo: &'a QueryReadMemo) -> Self {
        self.foreground = Some(memo);
        self
    }

    pub(super) fn hover_doc_cache(&self) -> &'a RefCell<super::hover::HoverDocCache> {
        self.hover_docs
    }

    pub(super) fn installed_graph_generation(&self) -> u64 {
        self.installed_graph_generation
    }

    pub(super) fn shared_disk(&self) -> &'a Arc<SharedDiskCache> {
        self.shared_disk
    }

    pub(super) fn navigation_symbols(&mut self, source: &IndexedSource) -> Result<Arc<FileIndex>> {
        if let Some(index) = source.cached_file_index() {
            return Ok(index.clone());
        }
        if let Some(memo) = self.foreground {
            self.shared_disk
                .source_declarations_foreground(source, memo)?;
        }
        source.declaration_index(&UNCANCELLED)
    }

    pub(crate) fn environment(&self) -> &'a GoEnvironment {
        self.environment
    }

    pub(crate) fn document<'d>(&mut self, path: &'d Path) -> Result<Option<DocumentSnapshot<'d>>>
    where
        'a: 'd,
    {
        self.navigation_document(path, None)
    }

    pub(super) fn semantic_tokens(
        &mut self,
        path: &Path,
    ) -> Result<(SemanticTokens, Option<WorkspaceLoad>, bool)> {
        let cancelled = self.completion_cancelled();
        check_optional_cancelled(cancelled)?;
        if self.foreground.is_some()
            && let Some(pending) = pending_open_dependency(
                path,
                self.workspace,
                self.documents,
                self.pending_documents,
                self.new_documents,
                self.completion_cancel_token(),
            )?
        {
            return Err(pending.into());
        }
        let Some(document) = self.document(path)? else {
            return Ok((SemanticTokens::default(), None, false));
        };
        let typed = self.uses_large_file_memory(&document);
        let (context, load) = match self.package_for(&document, is_test_source(path)) {
            QueryProgress::Ready(Some(package)) => {
                let workspace = self.workspace.expect("a package belongs to a workspace");
                (Some((package, self.resolver(workspace))), None)
            }
            QueryProgress::Ready(None) => (None, None),
            QueryProgress::Pending(load) => (None, Some(load)),
            QueryProgress::Searching(task) => match task {},
        };
        Ok((
            super::editor::semantic_tokens_full(&document, context, cancelled)?,
            load,
            typed,
        ))
    }

    pub(super) fn uses_large_file_memory(&self, document: &DocumentSnapshot<'_>) -> bool {
        self.shared_disk
            .large_file_memory()
            .applies_to(document.text().len())
    }

    pub(super) fn document_at<'d>(
        &mut self,
        path: &'d Path,
        position: Position,
    ) -> Result<Option<DocumentSnapshot<'d>>>
    where
        'a: 'd,
    {
        let cancelled = self.completion_cancelled();
        self.document(path)?
            .map(|document| {
                if document.indexed().scalar_hole_at(position) {
                    document.with_full_tree(self.parser, cancelled)
                } else {
                    Ok(document)
                }
            })
            .transpose()
    }

    pub(super) fn navigation_document<'d>(
        &mut self,
        path: &'d Path,
        probe: Option<&NavigationProbe>,
    ) -> Result<Option<DocumentSnapshot<'d>>>
    where
        'a: 'd,
    {
        let key = path_key(path);
        if let Some(memo) = self.foreground {
            super::index::track_overlay(memo, &key, self.documents, Some(self.pending_documents));
        }
        if let Some(pending) = self.pending_documents.get(&key) {
            return Err(pending.ready.pending().into());
        }
        if let Some(source) = self.docs().get(&key) {
            record(probe, |counts| {
                counts.scanned_files += 1;
                counts.ast_access(true);
            });
            return Ok(Some(DocumentSnapshot::borrowed(path, source)));
        }
        if path.extension().is_none_or(|extension| extension != "go") {
            return Ok(None);
        }
        record(probe, |counts| {
            counts.scanned_files += 1;
            counts.ast_access(false);
        });
        let cancelled = self.completion_cancelled();
        let source = match self.foreground {
            Some(memo) => self.shared_disk.load_foreground(path, memo, probe)?,
            None => self.shared_disk.load(self.parser, path, cancelled, probe)?,
        };
        Ok(Some(DocumentSnapshot {
            path,
            disk_ticket: source.text.read_ticket.clone(),
            source: DocumentSource::Disk(source.into_indexed()),
        }))
    }

    pub(crate) fn active_graph(&self, require_tests: bool) -> QueryProgress<&'a Workspace> {
        match self.diagnostics_graph(require_tests) {
            QueryProgress::Ready(graph) if graph.total_load_failure().is_some() => {
                QueryProgress::Pending(self.load_for(require_tests))
            }
            graph => graph,
        }
    }

    pub(super) fn diagnostics_graph(&self, require_tests: bool) -> QueryProgress<&'a Workspace> {
        match self.workspace {
            Some(workspace)
                if matches!(self.graph_changes, GraphChanges::Clean)
                    && (!require_tests || workspace.includes_tests()) =>
            {
                QueryProgress::Ready(workspace)
            }
            _ => QueryProgress::Pending(self.load_for(require_tests)),
        }
    }

    pub(super) fn diagnostic_workspace(
        &self,
        path: &Path,
        source: Option<&Source>,
    ) -> Option<&'a Workspace> {
        let workspace = self.workspace?;
        if is_test_source(path) && !workspace.includes_tests() {
            return None;
        }
        let package = self.diagnostic_package(workspace, path, source);
        let stale = match self.graph_changes {
            GraphChanges::Clean => false,
            GraphChanges::Global => true,
            GraphChanges::Packages(_) => source.map_or_else(
                || package.is_none_or(|package| self.graph_changes.affects(package)),
                |source| {
                    self.graph_changes
                        .affects_source(workspace, package, source)
                },
            ),
        };
        (!stale).then_some(workspace)
    }

    pub(super) fn diagnostic_package(
        &self,
        workspace: &'a Workspace,
        path: &Path,
        source: Option<&Source>,
    ) -> Option<&'a Package> {
        if workspace.total_load_failure().is_some() {
            return None;
        }
        match source {
            Some(source) => active_package(workspace, source, self.new_documents),
            None => workspace.package_of_file(path),
        }
    }

    pub(crate) fn package_for(
        &self,
        document: &DocumentSnapshot<'_>,
        require_tests: bool,
    ) -> QueryProgress<Option<&'a Package>> {
        let Some(workspace) = self.workspace else {
            return QueryProgress::Pending(self.load_for(require_tests));
        };
        if workspace.total_load_failure().is_some() || require_tests && !workspace.includes_tests()
        {
            return QueryProgress::Pending(self.load_for(require_tests));
        }
        let source = document.indexed();
        let package = active_package(workspace, source, self.new_documents);
        if self
            .graph_changes
            .affects_source(workspace, package, source)
        {
            return QueryProgress::Pending(self.load_for(require_tests));
        }
        QueryProgress::Ready(package)
    }

    // Feature modules with an existing resolver reuse it for several related
    // inferences. This entry point serves callers that start from a document.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn infer_type(
        &mut self,
        document: &DocumentSnapshot<'_>,
        expression: Node<'_>,
    ) -> Result<QueryProgress<Option<TypeIdentity<'a>>>> {
        match self.package_for(document, is_test_source(document.path())) {
            QueryProgress::Ready(Some(package)) => {
                let workspace = self.workspace.expect("a package belongs to a workspace");
                self.resolver(workspace)
                    .infer_type(package, document.indexed(), expression, 0, 0)
                    .map(QueryProgress::Ready)
            }
            QueryProgress::Ready(None) => Ok(QueryProgress::Ready(None)),
            QueryProgress::Pending(load) => Ok(QueryProgress::Pending(load)),
            QueryProgress::Searching(task) => match task {},
        }
    }

    pub(super) fn load_for(&self, require_tests: bool) -> WorkspaceLoad {
        WorkspaceLoad {
            include_tests: self.load.include_tests || require_tests,
            ..self.load
        }
    }

    pub(super) fn note_test_requirement(&mut self, require_tests: bool) {
        self.load.include_tests |= require_tests;
    }

    pub(super) fn root(&self) -> &'a Path {
        self.roots.first().map_or(Path::new("."), PathBuf::as_path)
    }

    pub(super) fn roots(&self) -> &'a [PathBuf] {
        self.roots
    }

    #[cfg(test)]
    pub(super) fn completion_source_generation(&self) -> u64 {
        self.completion_source_generation
    }

    pub(super) fn diagnostic_file_change(&self, path: &Path) -> Option<&DiagnosticFileObservation> {
        self.diagnostic_file_changes.get(path)
    }

    pub(super) fn diagnostic_cached_package_names(
        &self,
        graph: &Workspace,
        key: &Path,
        package: &str,
    ) -> Option<Arc<EditorNames>> {
        let stamp = graph.diagnostic_disk_stamp(key, self.diagnostic_file_change(key));
        self.shared_disk.cached_package_names(key, stamp?, package)
    }

    pub(super) fn diagnostic_keys(&self) -> &RefCell<DiagnosticKeys> {
        self.diagnostic_keys
    }

    pub(super) fn workspace(&self) -> Option<&'a Workspace> {
        self.workspace
    }

    pub(super) fn docs(&self) -> &'a HashMap<PathBuf, IndexedSource> {
        self.documents
    }

    pub(super) fn pending_documents(&self) -> &'a HashMap<PathBuf, PendingOpen> {
        self.pending_documents
    }

    pub(super) fn new_documents(&self) -> &'a HashSet<PathBuf> {
        self.new_documents
    }

    pub(super) fn parser(&mut self) -> &mut Parser {
        self.parser
    }

    pub(super) fn resolver(&mut self, workspace: &'a Workspace) -> Resolver<'a, '_> {
        self.resolver_with_completion(workspace, None)
    }

    pub(super) fn resolver_with_completion<'s>(
        &'s mut self,
        workspace: &'a Workspace,
        completion: Option<&'s mut CompletionRead>,
    ) -> Resolver<'a, 's> {
        let cancelled = self.completion_cancelled();
        self.resolver_for(workspace, completion, cancelled, false)
    }

    pub(super) fn completion_resolver<'s>(
        &'s mut self,
        workspace: &'a Workspace,
        completion: &'s mut CompletionRead,
    ) -> Resolver<'a, 's> {
        let mut resolver = self.resolver_with_completion(workspace, Some(completion));
        resolver.memoize_completion_lookups();
        resolver
    }

    pub(super) fn diagnostic_resolver<'s>(
        &'s mut self,
        workspace: &'a Workspace,
        cancelled: Option<&'s AtomicBool>,
    ) -> Resolver<'a, 's> {
        self.resolver_for(workspace, None, cancelled, true)
    }

    fn resolver_for<'s>(
        &'s mut self,
        workspace: &'a Workspace,
        completion: Option<&'s mut CompletionRead>,
        cancelled: Option<&'s AtomicBool>,
        diagnostics: bool,
    ) -> Resolver<'a, 's> {
        let indexes = IndexReader {
            workspace,
            package_view: self
                .workspace
                .filter(|installed| {
                    self.installed_graph_generation > 0 && std::ptr::eq(*installed, workspace)
                })
                .map(|_| PackageViewInputs {
                    graph: self.installed_graph_generation,
                    changes: self.graph_changes,
                    selections: self.disk_package_selections,
                    disk_changes: self.diagnostic_file_changes,
                    pending_watches: self.pending_package_watches,
                }),
            captured_package_epoch: self.captured_package_view_epoch,
            parser: self.parser,
            shared_disk: self.shared_disk,
            foreground: self.foreground,
            prefetch_builtin_type: false,
            documents: self.documents,
            pending_documents: Some(self.pending_documents),
            disk_index: self.disk_index,
            navigation_texts: self.navigation_texts,
            owned_reference: None,
            navigation: None,
            reference_dependencies: None,
            implementation_parse_time: None,
            drafts: draft_files(workspace, self.documents, self.new_documents),
            disk_names: self.disk_names,
            completion,
            inferred_weights: self.inferred_weights,
            cancelled,
            diagnostic_types: (diagnostics || self.foreground.is_some()).then(HashMap::new),
            diagnostic_observations: (diagnostics && self.foreground.is_none())
                .then(Default::default),
            package_indexes: Default::default(),
            request_declarations: Default::default(),
            use_captured_disk: false,
        };
        Resolver::new(workspace, indexes, diagnostics)
    }

    pub(super) fn active_package(
        &self,
        workspace: &'a Workspace,
        source: &Source,
    ) -> Option<&'a Package> {
        active_package(workspace, source, self.new_documents)
    }
}

impl<'a> DocumentSnapshot<'a> {
    pub(super) fn read_ticket(&self) -> Option<&FileReadTicket> {
        self.disk_ticket.as_ref()
    }

    pub(crate) fn path(&self) -> &Path {
        self.path
    }

    pub(crate) fn version(&self) -> Option<i32> {
        self.indexed().document_version
    }

    pub(crate) fn text(&self) -> &str {
        &self.indexed().text
    }

    pub(crate) fn root_node(&self) -> Node<'_> {
        self.indexed().tree.root_node()
    }

    pub(crate) fn offset(&self, position: Position) -> Option<usize> {
        self.indexed().lines.offset(self.text(), position)
    }

    pub(crate) fn byte_range(&self, bytes: std::ops::Range<usize>) -> Range {
        self.indexed().byte_range(bytes)
    }

    pub(crate) fn lexical_binding<'tree>(&self, name: Node<'tree>) -> Option<Binding<'tree>> {
        lexical_binding(name, node_text(name, self.text()), self.text())
    }

    pub(crate) fn declarations(&self) -> &FileSymbols {
        &self.indexed().declarations().symbols
    }

    /// The syntactic import list in source order, including dot and blank imports.
    #[allow(dead_code, reason = "consumed by completion in Wave 2")]
    pub(super) fn raw_imports(&self) -> impl Iterator<Item = Import> + '_ {
        self.indexed().editor_names.raw_imports.iter().cloned()
    }

    pub(crate) fn outline(&self) -> &FileOutline {
        self.indexed().outline()
    }

    pub(super) fn borrowed(path: &'a Path, source: &'a IndexedSource) -> Self {
        Self {
            path,
            source: DocumentSource::Borrowed(source),
            disk_ticket: None,
        }
    }

    pub(super) fn pinned_disk(
        path: &'a Path,
        source: &'a IndexedSource,
        ticket: FileReadTicket,
    ) -> Self {
        Self {
            path,
            source: DocumentSource::Borrowed(source),
            disk_ticket: Some(ticket),
        }
    }

    pub(super) fn indexed(&self) -> &IndexedSource {
        match &self.source {
            DocumentSource::Borrowed(source) => source,
            DocumentSource::Disk(source) | DocumentSource::ReparsedOverlay(source) => source,
        }
    }

    pub(super) fn with_full_tree(
        self,
        parser: &mut Parser,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Self> {
        let Some(source) = self.reparse_if_cropped(parser, cancelled)? else {
            return Ok(self);
        };
        Ok(self.with_reparsed_overlay(source))
    }

    pub(super) fn reparse_if_cropped(
        &self,
        parser: &mut Parser,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Option<IndexedSource>> {
        let source = self.indexed();
        if source.scalar_holes().is_empty() {
            return Ok(None);
        }
        // Keep the full overlay local to the request. It shares text and line
        // offsets with the captured revision and never enters the disk cache.
        source.reparse_full(parser, cancelled).map(Some)
    }

    pub(super) fn with_reparsed_overlay(&self, source: IndexedSource) -> Self {
        Self {
            path: self.path,
            source: DocumentSource::ReparsedOverlay(source),
            disk_ticket: self.disk_ticket.clone(),
        }
    }

    pub(super) fn into_disk(self) -> Option<(IndexedSource, FileReadTicket)> {
        match self.source {
            DocumentSource::Disk(source) => Some((source, self.disk_ticket?)),
            DocumentSource::Borrowed(_) | DocumentSource::ReparsedOverlay(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::semantic::resolver::TypeKind;
    use crate::test_support::TestProject;

    #[test]
    fn reads_raw_imports_without_adding_blank_bindings_to_the_index() {
        let project = TestProject::new();
        let path = project.root.join("sample.go");
        let text = concat!(
            "package sample\n",
            "import /* 😀 */ _ \"\\x66mt\"\n",
            "import . \"example.test/dot\"\n",
            "import \"io\"\n",
        );
        let mut engine = Engine::new(project.root.clone());
        engine.open(path.clone(), text.into(), 1).unwrap();
        let mut snapshot = engine.snapshot();
        let document = snapshot.document(&path).unwrap().unwrap();
        let imports: Vec<_> = document.raw_imports().collect();
        assert_eq!(
            imports
                .iter()
                .map(|import| (import.path.as_str(), import.alias.as_deref()))
                .collect::<Vec<_>>(),
            [
                ("fmt", Some("_")),
                ("example.test/dot", Some(".")),
                ("io", None)
            ]
        );
        let blank = imports[0].binding;
        assert_eq!(
            blank,
            Range::new(Position::new(1, 16), Position::new(1, 17))
        );
        assert_eq!(document.indexed().imports.len(), 2);
    }

    #[test]
    fn resolves_open_document_names_and_types_against_the_same_graph() {
        let project = TestProject::new();
        let path = project.write("sample.go", "package sample\nvar Disk int\n");
        let text = "package sample\ntype Box struct{}\nvar Needle Box\nvar _ = Needle\n";
        let mut engine = Engine::new(project.root.clone());
        engine.open(path.clone(), text.into(), 7).unwrap();
        assert!(engine.install_workspace(
            engine.workspace_load(),
            project.workspace(&["sample.go"], false)
        ));
        let mut snapshot = engine.snapshot();
        let document = snapshot.document(&path).unwrap().unwrap();
        let position = Position::new(3, 8);
        let offset = document.offset(position).unwrap();
        let name = document
            .root_node()
            .named_descendant_for_byte_range(offset, offset)
            .unwrap();
        assert_eq!(document.path(), path);
        assert_eq!(document.version(), Some(7));
        assert_eq!(node_text(name, document.text()), "Needle");
        assert!(document.declarations().declaration("Disk").is_none());
        let QueryProgress::Ready(graph) = snapshot.active_graph(false) else {
            panic!("expected a regular graph");
        };
        assert!(
            matches!(snapshot.active_graph(true), QueryProgress::Pending(load) if load.include_tests)
        );
        let QueryProgress::Ready(Some(package)) = snapshot.package_for(&document, false) else {
            panic!("expected an active package");
        };
        assert!(std::ptr::eq(package, graph.package_of_file(&path).unwrap()));
        let QueryProgress::Ready(Some((file, declaration))) =
            snapshot.resolve_name(&document, position).unwrap()
        else {
            panic!("expected a declaration from the overlay");
        };
        assert_eq!(file, path);
        assert_eq!(declaration.start, Position::new(2, 4));
        let QueryProgress::Ready(Some((file, definition))) = snapshot
            .resolve_type_definition(&document, position)
            .unwrap()
        else {
            panic!("expected the type definition from the overlay");
        };
        assert_eq!(file, path);
        assert_eq!(definition.start, Position::new(1, 5));
        let QueryProgress::Ready(Some(ty)) = snapshot.infer_type(&document, name).unwrap() else {
            panic!("expected the inferred type from the overlay");
        };
        assert!(matches!(ty.kind, TypeKind::Named { name, .. } if name == "Box"));
        assert!(std::ptr::eq(ty.package, package));
    }
}
