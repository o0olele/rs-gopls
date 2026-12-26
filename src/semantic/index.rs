use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, Read};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use lsp_types::{CompletionItemKind, Range, TextDocumentContentChangeEvent};
use tree_sitter::Parser;

use super::completion::{
    CompletionDependencies, CompletionDependencyProof, InferredMemo, StaleCompletion, Trace,
    disk_observation::{DirectoryObservations, DirectoryWatch},
    prefilter::{BYTE_LIMIT, FileNames, SOURCE_LIMIT, Stamp},
    render::{Description, package_name},
    sdk_names::scan_function_bodies_cancellable,
};
use super::disk_selection::{DiskPackageSelection, PackageSelection};
use super::navigation_trace::{NavigationProbe, record};
use super::open_overlay::PendingOpen;
use super::package_index::{
    self, DeclarationIdentity, PackageDeclFile, PackageDeclIndex, PackageDeclKey,
    PackageDeclOrigin, PackageFileRevision, PackageLookup, PackageLookupFiles,
};
use super::references::{DependencySource, ReferenceDependencies};
use super::shared_disk::{
    BatchReader, DiskSourceRev, FileObservation, FileReadTicket, LivePackageKey, Lru,
    PackageIndexProof, PackageInputObservation, PackageViewFile, PackageViewStart,
    PreparedDeclarations, QueryReadMemo, ScanValidation, SharedDeclarations, SharedDiskCache,
    SharedPresentation, TextAdmission,
};
use super::source::{
    Import, Source, SourceRevision, TextEditDelta, check_cancelled, check_optional_cancelled,
    node_text,
};
use crate::symbols::{self, FileSymbols, TypeDetails};
use crate::telemetry::{self, PackageIndexFallback, PresentationMemo, presentation_memo};
use crate::workspace::{DiagnosticFileObservation, Package, PackageFiles, Workspace, path_key};

mod completion_metadata;
mod declaration_summary;
mod export_names;
mod reference_identifiers;

pub(super) use completion_metadata::{CompletionMetadata, CompletionRow};
pub(super) use declaration_summary::DeclarationSummary;
pub(super) use export_names::{ExportName, ExportNames, ExportNamesRead};
pub(super) use reference_identifiers::ReferenceIdentifiers;

static UNCANCELLED: AtomicBool = AtomicBool::new(false);

pub(super) struct FileIndex {
    pub(super) symbols: FileSymbols,
    pub(super) imports: Arc<[Import]>,
    pub(super) package_selection: Option<PackageSelection>,
    pub(super) package_name: Option<String>,
    pub(super) completion: CompletionMetadata,
    pub(super) export_names: Option<Arc<ExportNames>>,
}

impl FileIndex {
    fn new(source: &Source) -> Self {
        let symbols = symbols::collect(
            &source.tree,
            &source.text,
            |name| source.range(name),
            |_, _, _| {},
        );
        Self::from_symbols(source, symbols, &UNCANCELLED)
            .expect("uncancellable declaration collection")
    }

    fn cancellable(source: &Source, cancelled: &AtomicBool) -> Result<Self> {
        let symbols = symbols::collect_cancellable(
            &source.tree,
            &source.text,
            |name| source.range(name),
            cancelled,
        )?;
        Self::from_symbols(source, symbols, cancelled)
    }

    fn from_symbols(source: &Source, symbols: FileSymbols, cancelled: &AtomicBool) -> Result<Self> {
        let completion = CompletionMetadata::collect(source, &symbols, cancelled)?;
        let export_names = if source.tree.root_node().has_error() {
            None
        } else {
            ExportNames::from_symbols(&symbols, Some(cancelled))?.map(Arc::new)
        };
        Ok(Self {
            symbols,
            imports: source.imports.clone(),
            package_selection: PackageSelection::from_source(source),
            package_name: package_name(source).map(str::to_owned),
            completion,
            export_names,
        })
    }

    pub(super) fn completion_description(
        &self,
        range: Range,
        name: &str,
        default_kind: CompletionItemKind,
        detect_deprecation: bool,
    ) -> Option<Description> {
        self.completion
            .description(range, name, default_kind, detect_deprecation)
    }
}

pub(super) struct IndexedSource {
    source: Source,
    declarations: Arc<OnceLock<Arc<FileIndex>>>,
    shared_declarations: Arc<OnceLock<Arc<SharedDeclarations>>>,
    declaration_summary: Arc<OnceLock<Option<Arc<DeclarationSummary>>>>,
    reference_identifiers: Arc<OnceLock<Arc<ReferenceIdentifiers>>>,
    pub(super) overlay_path: Option<Arc<Path>>,
    pub(super) document_version: Option<i32>,
    pub(super) open_generation: u64,
    pub(super) content_revision: u64,
    pub(super) declaration_revision: u64,
}

#[derive(Clone)]
pub(super) struct IndexedSourceRevision {
    source: SourceRevision,
    declarations: Arc<OnceLock<Arc<FileIndex>>>,
    shared_declarations: Arc<OnceLock<Arc<SharedDeclarations>>>,
    declaration_summary: Arc<OnceLock<Option<Arc<DeclarationSummary>>>>,
    reference_identifiers: Arc<OnceLock<Arc<ReferenceIdentifiers>>>,
    overlay_path: Option<Arc<Path>>,
    document_version: Option<i32>,
    open_generation: u64,
    content_revision: u64,
    declaration_revision: u64,
}

impl IndexedSourceRevision {
    pub(super) fn into_indexed(self) -> IndexedSource {
        IndexedSource {
            source: self.source.into_source(),
            declarations: self.declarations,
            shared_declarations: self.shared_declarations,
            declaration_summary: self.declaration_summary,
            reference_identifiers: self.reference_identifiers,
            overlay_path: self.overlay_path,
            document_version: self.document_version,
            open_generation: self.open_generation,
            content_revision: self.content_revision,
            declaration_revision: self.declaration_revision,
        }
    }
}

impl IndexedSource {
    pub(super) fn new(source: Source, document_version: Option<i32>) -> Self {
        let overlay_path = document_version.map(|_| Arc::from(path_key(&source.path)));
        Self {
            source,
            declarations: Arc::default(),
            shared_declarations: Arc::default(),
            declaration_summary: Arc::default(),
            reference_identifiers: Arc::default(),
            overlay_path,
            document_version,
            open_generation: 0,
            content_revision: 0,
            declaration_revision: 0,
        }
    }

    pub(super) fn declaration_summary(&self) -> Option<&Arc<DeclarationSummary>> {
        self.declaration_summary
            .get_or_init(|| DeclarationSummary::collect(&self.source).map(Arc::new))
            .as_ref()
    }

    pub(super) fn reference_identifiers(
        &self,
        cancelled: &AtomicBool,
    ) -> Result<Arc<ReferenceIdentifiers>> {
        check_cancelled(cancelled)?;
        if let Some(identifiers) = self.reference_identifiers.get() {
            return Ok(Arc::clone(identifiers));
        }
        let identifiers = if self.tree.root_node().has_error() {
            ReferenceIdentifiers::default()
        } else {
            ReferenceIdentifiers::scan(&self.text, cancelled)?
        };
        let identifiers = self
            .reference_identifiers
            .get_or_init(|| Arc::new(identifiers));
        Ok(Arc::clone(identifiers))
    }

    pub(super) fn declarations(&self) -> &FileIndex {
        if let Some(declarations) = self.declarations.get() {
            return declarations;
        }
        // Build outside the lock so a foreground query can race a worker
        // without waiting for its parse or declaration collection.
        let declarations = Arc::new(FileIndex::new(&self.source));
        self.declarations.get_or_init(|| declarations)
    }

    fn cancellable_declarations(&self, cancelled: &AtomicBool) -> Result<&FileIndex> {
        self.declaration_index(cancelled)?;
        Ok(self.declarations.get().expect("declarations collected"))
    }

    pub(super) fn declaration_index(&self, cancelled: &AtomicBool) -> Result<Arc<FileIndex>> {
        check_cancelled(cancelled)?;
        if let Some(declarations) = self.declarations.get() {
            return Ok(Arc::clone(declarations));
        }
        let declarations = Arc::new(FileIndex::cancellable(&self.source, cancelled)?);
        check_cancelled(cancelled)?;
        Ok(Arc::clone(self.declarations.get_or_init(|| declarations)))
    }

    pub(super) fn cached_file_index(&self) -> Option<&Arc<FileIndex>> {
        self.declarations.get()
    }

    pub(super) fn remember_file_index(&self, index: Arc<FileIndex>) {
        let _ = self.declarations.set(index);
    }

    pub(super) fn shared_declarations(
        &self,
        cancelled: &AtomicBool,
    ) -> Result<Arc<SharedDeclarations>> {
        check_cancelled(cancelled)?;
        if let Some(declarations) = self.shared_declarations.get() {
            return Ok(Arc::clone(declarations));
        }
        let declarations = Arc::new(SharedDeclarations::collect(self, cancelled)?);
        check_cancelled(cancelled)?;
        Ok(Arc::clone(
            self.shared_declarations.get_or_init(|| declarations),
        ))
    }

    pub(super) fn cached_overlay_declarations(&self) -> Option<&Arc<SharedDeclarations>> {
        self.shared_declarations.get()
    }

    pub(super) fn revision(&self) -> IndexedSourceRevision {
        IndexedSourceRevision {
            source: self.source.revision(),
            declarations: self.declarations.clone(),
            shared_declarations: Arc::clone(&self.shared_declarations),
            declaration_summary: Arc::clone(&self.declaration_summary),
            reference_identifiers: Arc::clone(&self.reference_identifiers),
            overlay_path: self.overlay_path.clone(),
            document_version: self.document_version,
            open_generation: self.open_generation,
            content_revision: self.content_revision,
            declaration_revision: self.declaration_revision,
        }
    }

    pub(super) fn reparse_full(
        &self,
        parser: &mut Parser,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Self> {
        let mut full = Self::new(
            self.source.reparse_full(parser, cancelled)?,
            self.document_version,
        );
        full.open_generation = self.open_generation;
        full.content_revision = self.content_revision;
        full.declaration_revision = self.declaration_revision;
        Ok(full)
    }

    pub(super) fn edit(
        &mut self,
        parser: &mut Parser,
        changes: &[TextDocumentContentChangeEvent],
        version: i32,
        observe: Option<&mut dyn FnMut(TextEditDelta<'_>) -> bool>,
    ) -> Result<()> {
        self.source.edit(parser, changes, observe)?;
        self.document_version = Some(version);
        self.declarations = Arc::default();
        self.shared_declarations = Arc::default();
        self.declaration_summary = Arc::default();
        self.reference_identifiers = Arc::default();
        Ok(())
    }
}

impl IndexedSourceRevision {
    pub(super) fn build_declarations(self, cancelled: &AtomicBool) -> Result<()> {
        self.into_indexed().cancellable_declarations(cancelled)?;
        Ok(())
    }
}

impl Deref for IndexedSource {
    type Target = Source;

    fn deref(&self) -> &Source {
        &self.source
    }
}

pub(super) struct DiskIndex {
    pub(super) declarations: Weak<FileIndex>,
    text: Option<CachedNavigationText>,
    pub(super) fingerprint: u64,
    pub(super) stamp: Option<Stamp>,
    reference_source: Option<CachedReferenceSource>,
}

struct CachedReferenceSource {
    revision: Weak<IndexedSourceRevision>,
    text: CachedNavigationText,
    path: PathBuf,
}

impl DiskIndex {
    pub(super) fn from_prepared(prepared: &PreparedReferenceSource) -> Self {
        Self {
            declarations: Arc::downgrade(
                prepared
                    .revision
                    .declarations
                    .get()
                    .expect("prepared source must have declarations"),
            ),
            text: Some(prepared.text.downgrade()),
            fingerprint: prepared.fingerprint,
            stamp: prepared.text.stamp,
            reference_source: None,
        }
    }

    pub(super) fn references_text(&self, text: *const String) -> bool {
        self.text
            .as_ref()
            .is_some_and(|cached| cached.text.as_ptr() == text)
    }

    #[cfg(test)]
    pub(super) fn test_observation(source: &Source) -> (Self, Arc<FileIndex>) {
        let declarations = Arc::new(FileIndex::new(source));
        (
            Self {
                declarations: Arc::downgrade(&declarations),
                text: None,
                fingerprint: source.fingerprint(),
                stamp: None,
                reference_source: None,
            },
            declarations,
        )
    }

    pub(super) fn from_declarations(prepared: &PreparedDeclarations) -> Self {
        Self {
            declarations: Arc::downgrade(&prepared.declarations.index),
            text: prepared
                .text
                .as_ref()
                .map(NavigationText::downgrade)
                .or_else(|| {
                    let ticket = prepared.ticket.as_ref()?;
                    (!ticket.is_captured() && ticket.source_sha256().is_some())
                        .then(|| CachedNavigationText::from_ticket(ticket.clone()))
                }),
            fingerprint: prepared.fingerprint,
            stamp: prepared
                .ticket
                .as_ref()
                .map(|ticket| ticket.observation().stamp),
            reference_source: None,
        }
    }

    fn matches_revision(&self, text: &NavigationText) -> bool {
        self.text
            .as_ref()
            .is_some_and(|cached| cached.same_revision(text) && cached.matches(Some(&text.text)))
    }
}

pub(super) fn text_fingerprint(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

#[derive(Clone)]
pub(super) struct NavigationText {
    pub(super) text: Arc<String>,
    pub(super) stamp: Option<Stamp>,
    pub(super) read_ticket: Option<FileReadTicket>,
}

#[derive(Clone)]
pub(super) struct CachedNavigationText {
    pub(super) text: Weak<String>,
    pub(super) stamp: Option<Stamp>,
    ticket: Option<FileReadTicket>,
}

impl CachedNavigationText {
    pub(super) fn from_ticket(ticket: FileReadTicket) -> Self {
        Self {
            text: Weak::new(),
            stamp: Some(ticket.observation().stamp),
            ticket: Some(ticket),
        }
    }

    pub(super) fn read_ticket(&self) -> Option<&FileReadTicket> {
        self.ticket.as_ref()
    }

    pub(super) fn same_revision(&self, text: &NavigationText) -> bool {
        self.ticket
            .as_ref()
            .zip(text.read_ticket.as_ref())
            .is_some_and(|(previous, next)| previous.same_revision(next))
    }

    pub(super) fn matches_disk(&self, path: &Path, observed: Option<FileObservation>) -> bool {
        self.ticket.as_ref().is_some_and(|ticket| {
            observed.map_or_else(
                || ticket.matches_disk(path),
                |disk| disk == ticket.observation(),
            )
        })
    }

    pub(super) fn is_current(&self, path: &Path, cache: &SharedDiskCache) -> bool {
        self.ticket.as_ref().is_some_and(|ticket| {
            let text = self.text.upgrade();
            if text.is_none() && ticket.source_sha256().is_some() {
                cache.validates_scan_ticket(path, ticket)
            } else {
                cache.validates_ticket(path, ticket, text.as_ref())
            }
        })
    }

    pub(super) fn upgrade(&self) -> Option<NavigationText> {
        Some(NavigationText {
            text: self.text.upgrade()?,
            stamp: self.stamp,
            read_ticket: self.ticket.clone(),
        })
    }

    pub(super) fn matches(&self, disk_text: Option<&str>) -> bool {
        self.text
            .upgrade()
            .is_some_and(|text| Some(text.as_str()) == disk_text)
    }
}

impl NavigationText {
    fn is_captured(&self) -> bool {
        self.read_ticket
            .as_ref()
            .is_none_or(FileReadTicket::is_captured)
    }

    #[cfg(test)]
    pub(super) fn read_cancellable(path: &Path, cancelled: &AtomicBool) -> Result<Self> {
        Self::read_chunks(path, None, cancelled)?
            .with_context(|| format!("reading {}", path.display()))
    }

    pub(super) fn read_observation(
        path: &Path,
        observation: FileObservation,
        cancelled: &AtomicBool,
    ) -> Result<Option<Self>> {
        Self::read_chunks(path, Some(observation), cancelled)
            .with_context(|| format!("reading {}", path.display()))
    }

    fn read_chunks(
        path: &Path,
        expected: Option<FileObservation>,
        cancelled: &AtomicBool,
    ) -> Result<Option<Self>> {
        check_cancelled(cancelled)?;
        Self::read_file(&fs::File::open(path)?, expected, cancelled)
    }

    pub(super) fn read_open_file(
        file: &fs::File,
        expected: FileObservation,
        cancelled: &AtomicBool,
    ) -> Result<Option<Self>> {
        Self::read_file(file, Some(expected), cancelled)
    }

    fn read_file(
        mut file: &fs::File,
        expected: Option<FileObservation>,
        cancelled: &AtomicBool,
    ) -> Result<Option<Self>> {
        check_cancelled(cancelled)?;
        let observation = telemetry::metadata_handle_probe(|| file.metadata())
            .ok()
            .map(FileObservation::from_metadata);
        if expected.is_some() && expected != observation {
            return Ok(None);
        }
        let stamp = observation.map(|file| file.stamp);
        let length = stamp.map_or(0, |stamp| stamp.revision_parts().1);
        let mut text = Vec::with_capacity(usize::try_from(length).unwrap_or_default());
        let mut buffer = [0; 64 * 1024];
        let mut body = file.by_ref().take(expected.map_or(u64::MAX, |_| length));
        loop {
            check_cancelled(cancelled)?;
            match body.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => text.extend_from_slice(&buffer[..read]),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            }
        }
        // When serving an observed revision, do not read a growing file past
        // the reservation made by a prefilter subscriber.
        if expected.is_some() && (text.len() as u64 != length || file.read(&mut buffer[..1])? != 0)
        {
            return Ok(None);
        }
        let text = String::from_utf8(text)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.utf8_error()))?;
        check_cancelled(cancelled)?;
        Ok(Some(Self {
            text: Arc::new(text),
            stamp,
            read_ticket: None,
        }))
    }

    pub(super) fn downgrade(&self) -> CachedNavigationText {
        CachedNavigationText {
            text: Arc::downgrade(&self.text),
            stamp: self.stamp,
            ticket: self.read_ticket.clone(),
        }
    }
}

#[derive(Default)]
pub(super) struct DraftFiles<'a>(HashMap<&'a str, Vec<&'a PathBuf>>);

impl<'a> DraftFiles<'a> {
    pub(super) fn owned_by(&self, id: &str) -> Option<&[&'a PathBuf]> {
        self.0.get(id).map(Vec::as_slice)
    }

    pub(super) fn paths(&self) -> impl Iterator<Item = &'a PathBuf> + '_ {
        self.0.values().flatten().copied()
    }

    pub(super) fn for_package<'p>(
        &'p self,
        package: &'p Package,
    ) -> impl Iterator<Item = &'a PathBuf> + 'p {
        package
            .draft_owners()
            .filter_map(|id| self.owned_by(id))
            .flatten()
            .copied()
    }

    pub(super) fn sources<'p>(
        &self,
        graph: &'p Workspace,
        package: &'p Package,
    ) -> PackageSources<'p>
    where
        'a: 'p,
    {
        PackageSources {
            disk: graph.package_files(package),
            drafts: self.for_package(package).collect(),
        }
    }
}

pub(super) struct PackageSources<'a> {
    disk: PackageFiles<'a>,
    drafts: Vec<&'a PathBuf>,
}

impl PackageSources<'_> {
    pub(super) fn iter(&self) -> impl DoubleEndedIterator<Item = &Path> + Clone {
        self.disk
            .clone()
            .chain(self.drafts.iter().map(|path| path.as_path()))
    }

    pub(super) fn len(&self) -> usize {
        self.disk.len() + self.drafts.len()
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(super) fn contains(&self, path: &Path) -> bool {
        self.iter().any(|candidate| candidate == path)
    }

    pub(super) fn into_owned(self) -> Vec<PathBuf> {
        self.iter().map(Path::to_owned).collect()
    }
}

pub(super) fn active_package<'w>(
    workspace: &'w Workspace,
    source: &Source,
    new_documents: &HashSet<PathBuf>,
) -> Option<&'w Package> {
    workspace.package_of_file(&source.path).or_else(|| {
        new_documents
            .contains(&path_key(&source.path))
            .then(|| draft_package(workspace, source))
            .flatten()
    })
}

pub(super) fn draft_files<'a>(
    workspace: &'a Workspace,
    documents: &'a HashMap<PathBuf, IndexedSource>,
    new_documents: &HashSet<PathBuf>,
) -> DraftFiles<'a> {
    let mut drafts = DraftFiles::default();
    for path in new_documents {
        if let Some(document) = documents.get(path)
            && workspace.package_of_file(&document.path).is_none()
            && let Some(package) = draft_package(workspace, document)
        {
            drafts
                .0
                .entry(package.id())
                .or_default()
                .push(&document.path);
        }
    }
    for files in drafts.0.values_mut() {
        files.sort_unstable();
    }
    drafts
}

pub(super) fn draft_package<'w>(workspace: &'w Workspace, source: &Source) -> Option<&'w Package> {
    let name = source.path.file_stem()?.to_str()?;
    // go/build strips the final test segment before matching platform
    // suffixes. The last segment covers both GOARCH and GOOS_GOARCH.
    let test_stem = name.strip_suffix("_test");
    let suffix = test_stem.unwrap_or(name).rsplit_once('_');
    if name.starts_with(['_', '.'])
        || suffix.is_some_and(|(_, part)| {
            matches!(
                part,
                "aix"
                    | "android"
                    | "darwin"
                    | "dragonfly"
                    | "freebsd"
                    | "hurd"
                    | "illumos"
                    | "ios"
                    | "js"
                    | "linux"
                    | "nacl"
                    | "netbsd"
                    | "openbsd"
                    | "plan9"
                    | "solaris"
                    | "wasip1"
                    | "windows"
                    | "zos"
                    | "386"
                    | "amd64"
                    | "amd64p32"
                    | "arm"
                    | "armbe"
                    | "arm64"
                    | "arm64be"
                    | "loong64"
                    | "mips"
                    | "mipsle"
                    | "mips64"
                    | "mips64le"
                    | "mips64p32"
                    | "mips64p32le"
                    | "ppc"
                    | "ppc64"
                    | "ppc64le"
                    | "riscv"
                    | "riscv64"
                    | "s390"
                    | "s390x"
                    | "sparc"
                    | "sparc64"
                    | "wasm"
            )
        })
        || source
            .diagnostic_imports
            .iter()
            .any(|import| import.path.as_deref().or(import.decoded_path.as_deref()) == Some("C"))
    {
        return None;
    }
    let mut cursor = source.tree.root_node().walk();
    for node in source.tree.root_node().named_children(&mut cursor) {
        if let Some(name) = symbols::package_clause_name(node, &source.text) {
            return workspace.package_of_draft(&source.path, name, test_stem.is_some());
        }
        if node.kind() == "comment"
            && node_text(node, &source.text)
                .strip_prefix("//")
                .is_some_and(|text| {
                    matches!(text.split_whitespace().next(), Some("go:build" | "+build"))
                })
        {
            return None;
        }
    }
    None
}

pub(super) struct IndexReader<'a> {
    pub(super) workspace: &'a Workspace,
    pub(super) package_view: Option<PackageViewInputs<'a>>,
    pub(super) captured_package_epoch: Option<Option<u64>>,
    pub(super) parser: &'a mut Parser,
    pub(super) shared_disk: &'a Arc<SharedDiskCache>,
    pub(super) foreground: Option<&'a QueryReadMemo>,
    pub(super) prefetch_builtin_type: bool,
    pub(super) documents: &'a HashMap<PathBuf, IndexedSource>,
    pub(super) pending_documents: Option<&'a HashMap<PathBuf, PendingOpen>>,
    pub(super) disk_index: &'a mut HashMap<PathBuf, DiskIndex>,
    pub(super) navigation_texts: &'a mut HashMap<PathBuf, CachedNavigationText>,
    pub(super) owned_reference: Option<(&'a Path, Rc<IndexedSource>)>,
    pub(super) navigation: Option<&'a NavigationProbe>,
    pub(super) reference_dependencies: Option<&'a ReferenceDependencies<'a>>,
    pub(super) implementation_parse_time: Option<Duration>,
    pub(super) drafts: DraftFiles<'a>,
    pub(super) disk_names: &'a mut HashMap<Arc<Path>, FileNames>,
    pub(super) completion: Option<&'a mut CompletionRead>,
    pub(super) inferred_weights: &'a mut HashMap<InferredMemo, i32>,
    pub(super) cancelled: Option<&'a AtomicBool>,
    pub(super) diagnostic_types: Option<HashMap<String, TypeDetailsMemo>>,
    pub(super) diagnostic_observations: Option<DiagnosticObservations>,
    pub(super) package_indexes: HashMap<String, Option<Arc<PackageDeclIndex>>>,
    pub(super) request_declarations: RequestDeclarations,
    pub(super) use_captured_disk: bool,
}

pub(super) struct PackageViewInputs<'a> {
    pub(super) graph: u64,
    pub(super) changes: &'a super::GraphChanges,
    pub(super) selections: &'a HashMap<PathBuf, DiskPackageSelection>,
    pub(super) disk_changes: &'a HashMap<PathBuf, DiagnosticFileObservation>,
    pub(super) pending_watches: &'a HashSet<PathBuf>,
}

#[derive(Clone, Copy)]
enum PackageIndexRead {
    Prepare,
    ValidateCached,
    Ready,
}

struct PackageIndexFiles {
    files: Vec<PackageDeclFile>,
    revisions: Vec<(PathBuf, PackageFileRevision)>,
    view_files: Option<Vec<PackageViewFile>>,
    disk_baseline: bool,
    observations: Vec<PackageInputObservation>,
    pending_selection: bool,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum SourceRev {
    Overlay {
        open_generation: u64,
        content_revision: u64,
    },
    Disk(DiskSourceRev),
    Missing,
}

impl SourceRev {
    pub(super) fn overlay(source: &IndexedSource) -> Option<Self> {
        source.document_version.map(|_| Self::Overlay {
            open_generation: source.open_generation,
            content_revision: source.content_revision,
        })
    }
}

pub(super) fn overlay_revision(
    key: &Path,
    documents: &HashMap<PathBuf, IndexedSource>,
    pending_documents: Option<&HashMap<PathBuf, PendingOpen>>,
) -> Option<(u64, u64)> {
    if let Some(pending) = pending_documents.and_then(|pending| pending.get(key)) {
        return Some((pending.open_generation, pending.content_revision));
    }
    let source = documents.get(key)?;
    Some((source.open_generation, source.content_revision))
}

pub(super) fn track_overlay(
    memo: &QueryReadMemo,
    key: &Path,
    documents: &HashMap<PathBuf, IndexedSource>,
    pending_documents: Option<&HashMap<PathBuf, PendingOpen>>,
) {
    let mut overlays = memo.overlays.borrow_mut();
    if !overlays.contains_key(key) {
        overlays.insert(
            key.to_owned(),
            overlay_revision(key, documents, pending_documents),
        );
    }
}

pub(super) struct CompletionPackageScan {
    id: String,
    name: String,
    expected_files: usize,
    index: PackageDeclIndex,
}

pub(super) struct RequestDeclarations {
    entries: Lru<PathBuf, Rc<PreparedDeclarations>>,
    // The immediate caller may need to borrow from a result above the byte
    // limit. Keep it through that lookup without evicting the warm entries.
    oversized: Option<(PathBuf, Rc<PreparedDeclarations>)>,
    captured: Option<CapturedDeclarations>,
}

const REQUEST_DECLARATION_ENTRIES: usize = 256;
const REQUEST_DECLARATION_BYTES: usize = 16 * 1024 * 1024;
const CAPTURED_LARGE_DECLARATIONS: usize = 64;
const CAPTURED_LARGE_DECLARATION_BYTES: usize = 32 * 1024 * 1024;
pub(super) const IMPLEMENTATION_PREFETCH_FILES: usize = 8;
const IMPLEMENTATION_PREFETCH_BYTES: u64 = 512 * 1024;

impl Default for RequestDeclarations {
    fn default() -> Self {
        Self {
            entries: Lru::new(REQUEST_DECLARATION_ENTRIES, REQUEST_DECLARATION_BYTES),
            oversized: None,
            captured: None,
        }
    }
}

pub(super) struct ImplementationRead {
    declarations: RequestDeclarations,
    packages: HashMap<String, Option<Arc<PackageDeclIndex>>>,
    types: HashMap<String, TypeDetailsMemo>,
}

impl Default for ImplementationRead {
    fn default() -> Self {
        Self {
            declarations: RequestDeclarations {
                captured: Some(CapturedDeclarations::default()),
                ..RequestDeclarations::default()
            },
            packages: HashMap::new(),
            types: HashMap::new(),
        }
    }
}

impl ImplementationRead {
    pub(super) fn track_disk_observations(&mut self) {
        self.declarations
            .captured
            .as_mut()
            .expect("implementation read detached")
            .track_reused_indexes = true;
    }

    pub(super) fn disk_observations(&self) -> HashMap<PathBuf, CachedNavigationText> {
        self.declarations
            .captured
            .as_ref()
            .expect("implementation read detached")
            .files
            .iter()
            .filter_map(|(key, source)| {
                let ticket = source.ticket.as_ref()?;
                Some((
                    key.clone(),
                    source
                        .text
                        .clone()
                        .unwrap_or_else(|| CachedNavigationText::from_ticket(ticket.clone())),
                ))
            })
            .collect()
    }

    pub(super) fn is_complete(&self) -> bool {
        !self
            .declarations
            .captured
            .as_ref()
            .expect("implementation read detached")
            .skipped_source
    }

    pub(super) fn stats(&self) -> ImplementationReadStats {
        self.declarations
            .captured
            .as_ref()
            .expect("implementation read detached")
            .stats
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct ImplementationReadStats {
    pub(super) indexed_package_lookups: usize,
    pub(super) package_index_builds: usize,
    pub(super) package_index_reuses: usize,
    pub(super) package_index_files: usize,
    pub(super) package_linear_fallbacks: usize,
    pub(super) declaration_workset_hits: usize,
    pub(super) captured_declaration_hits: usize,
    pub(super) large_declaration_productions: usize,
    pub(super) shared_large_declaration_reuses: usize,
    pub(super) declaration_metadata_validations: usize,
}

struct CapturedDeclarations {
    files: HashMap<PathBuf, CapturedDeclaration>,
    probe_sources: Arc<HashMap<PathBuf, CachedNavigationText>>,
    track_reused_indexes: bool,
    skipped_source: bool,
    large: Lru<PathBuf, Rc<PreparedDeclarations>>,
    stats: ImplementationReadStats,
}

impl Default for CapturedDeclarations {
    fn default() -> Self {
        Self {
            files: HashMap::new(),
            probe_sources: Arc::default(),
            track_reused_indexes: false,
            skipped_source: false,
            large: Lru::new(
                CAPTURED_LARGE_DECLARATIONS,
                CAPTURED_LARGE_DECLARATION_BYTES,
            ),
            stats: ImplementationReadStats::default(),
        }
    }
}

struct CapturedDeclaration {
    declarations: Weak<SharedDeclarations>,
    text: Option<CachedNavigationText>,
    ticket: Option<FileReadTicket>,
    fingerprint: u64,
}

impl CapturedDeclaration {
    fn source_only(text: &NavigationText) -> Option<Self> {
        let ticket = text.read_ticket.as_ref()?;
        Some(Self {
            declarations: Weak::new(),
            text: Some(text.downgrade()),
            ticket: Some(ticket.clone()),
            fingerprint: ticket.fingerprint(),
        })
    }

    fn prepared(&self, path: &Path) -> Option<PreparedDeclarations> {
        Some(PreparedDeclarations {
            declarations: self.declarations.upgrade()?,
            text: self.text.as_ref().and_then(CachedNavigationText::upgrade),
            ticket: self.ticket.clone(),
            persistent_spellings: None,
            fingerprint: self.fingerprint,
            path: path.to_owned(),
            produced: false,
        })
    }

    fn same_revision(&self, fingerprint: u64, ticket: Option<&FileReadTicket>) -> bool {
        self.fingerprint == fingerprint
            && self
                .ticket
                .as_ref()
                .zip(ticket)
                .is_none_or(|(old, new)| old.same_revision(new))
    }
}

/// Cache the directory listing once a request actually scans siblings.
#[derive(Default)]
pub(super) struct DiagnosticObservations {
    generation: u64,
    visits: HashMap<PathBuf, usize>,
    directories: DirectoryObservations,
}

impl DiagnosticObservations {
    pub(super) fn observe(
        &mut self,
        file: &Path,
        generation: u64,
        batch: bool,
    ) -> Option<(FileObservation, u64)> {
        if !cfg!(windows) {
            return None;
        }
        if self.generation != generation {
            *self = Self {
                generation,
                ..Self::default()
            };
        }
        const BATCH_MIN: usize = 4;
        let parent = file.parent()?;
        let visits = if let Some(visits) = self.visits.get_mut(parent) {
            visits
        } else {
            if self.visits.len() >= 32 {
                self.visits.clear();
            }
            self.visits.entry(parent.to_owned()).or_default()
        };
        if batch {
            *visits = BATCH_MIN;
        } else {
            *visits = (*visits + 1).min(BATCH_MIN);
        }
        if *visits < BATCH_MIN {
            return None;
        }
        self.directories
            .observe(file)
            .map(|observation| (observation, generation))
    }
}

impl RequestDeclarations {
    fn peek(&self, key: &Path) -> Option<&Rc<PreparedDeclarations>> {
        self.oversized
            .as_ref()
            .filter(|(path, _)| path == key)
            .map(|(_, source)| source)
            .or_else(|| self.captured.as_ref()?.large.peek(key))
            .or_else(|| self.entries.peek(key))
    }

    fn get(&mut self, key: &Path) -> Option<&Rc<PreparedDeclarations>> {
        let source = self
            .oversized
            .as_ref()
            .filter(|(path, _)| path == key)
            .map(|(_, source)| source)
            .or_else(|| self.captured.as_mut()?.large.get(key))
            .or_else(|| self.entries.get(key))?;
        telemetry::completion_stats(|stats| stats.request_declarations.hits += 1);
        Some(source)
    }

    fn loaded(&self, key: &Path) -> &PreparedDeclarations {
        self.peek(key).expect("request declaration was loaded")
    }

    fn insert(&mut self, key: PathBuf, source: Rc<PreparedDeclarations>) {
        let weight = declaration_weight(&source);
        if let Some(captured) = &mut self.captured {
            let text = source
                .text
                .as_ref()
                .map(NavigationText::downgrade)
                .or_else(|| captured.files.get(&key)?.text.clone());
            captured.files.insert(
                key.clone(),
                CapturedDeclaration {
                    declarations: Arc::downgrade(&source.declarations),
                    text,
                    ticket: source.ticket.clone(),
                    fingerprint: source.fingerprint,
                },
            );
            if weight > super::shared_disk::LARGE_DECLARATION_ITEM_BYTES {
                captured.stats.large_declaration_productions += usize::from(source.produced);
                let projection_weight = source
                    .declarations
                    .cache_weight()
                    .saturating_add(size_of::<PreparedDeclarations>())
                    .saturating_add(key.capacity());
                if projection_weight <= CAPTURED_LARGE_DECLARATION_BYTES {
                    // A large body or comment can account for nearly all of
                    // the rejected weight. Retain the exact declarations and
                    // read ticket, with only a weak reference to source bytes.
                    let projection = PreparedDeclarations {
                        text: None,
                        persistent_spellings: None,
                        produced: false,
                        ..source.as_ref().clone()
                    };
                    captured
                        .large
                        .insert_untracked(key, Rc::new(projection), projection_weight);
                    return;
                }
            }
        }
        self.oversized = None;
        if weight > REQUEST_DECLARATION_BYTES {
            self.entries.remove(&key);
            self.oversized = Some((key, source));
            telemetry::completion_stats(|stats| stats.request_declarations.oversized += 1);
        } else {
            let retired = self.entries.insert_with_counts(
                key,
                source,
                weight,
                telemetry::completion_stats_active(),
            );
            telemetry::completion_stats(|stats| {
                let stats = &mut stats.request_declarations;
                retired.record_completion_cache_removals(stats);
                stats.record_peak(self.entries.len(), self.entries.bytes());
            });
        }
    }
}

fn declaration_weight(source: &PreparedDeclarations) -> usize {
    source
        .declarations
        .cache_weight()
        .saturating_add(source.text.as_ref().map_or(0, |text| text.text.capacity()))
}

enum ReferenceInput {
    Indexed,
    Declarations(Arc<SharedDeclarations>),
    Absent,
    Cold(Option<NavigationText>),
}

type TypeDetailsMemo = HashMap<String, Option<(PathBuf, TypeDetails)>>;

struct CompletionTypeDetails {
    value: Option<(PathBuf, TypeDetails)>,
    // Retain the lookup's proof so scoring can detect recovered declarations on reuse.
    complete: bool,
}

// Keep the delivery proof independently of the declaration worksets. The
// reuse budget limits weak projections; unusually large packages still keep
// their version observations so they can publish a validated response.
const COMPLETION_REUSE_PATHS: usize = 4_096;
const COMPLETION_REUSE_BYTES: usize = 2 * 1024 * 1024;

#[derive(Default)]
pub(super) struct CompletionDiskReads {
    files: HashMap<PathBuf, CompletionDiskFile>,
    reuse_paths: usize,
    reuse_bytes: usize,
    sdk_watch: Option<SdkRead>,
}

struct CompletionDiskFile {
    observation: FileObservation,
    fingerprint: Option<u64>,
    ticket: Option<FileReadTicket>,
    projection: CompletionProjection,
    scan_verified: bool,
    verified_name_absence: bool,
}

impl CompletionDiskReads {
    fn accepts_live_text(&self, key: &Path, text: &NavigationText) -> bool {
        text.read_ticket.as_ref().is_some_and(|ticket| {
            !ticket.is_captured()
                && !ticket.is_scanned()
                && self.files.get(key).is_some_and(|saved| {
                    saved.observation == ticket.observation()
                        && saved.fingerprint == Some(ticket.fingerprint())
                        && saved
                            .ticket
                            .as_ref()
                            .is_none_or(|previous| previous.same_revision(ticket))
                })
        })
    }

    fn observe(
        &mut self,
        key: &Path,
        observation: FileObservation,
        fingerprint: Option<u64>,
        ticket: Option<&FileReadTicket>,
    ) -> Result<()> {
        if let Some(saved) = self.files.get_mut(key) {
            if saved.observation != observation
                || saved
                    .fingerprint
                    .zip(fingerprint)
                    .is_some_and(|(old, new)| old != new)
                || saved
                    .ticket
                    .as_ref()
                    .zip(ticket)
                    .is_some_and(|(old, new)| !old.same_revision(new))
            {
                return Err(StaleCompletion.into());
            }
            saved.fingerprint = saved.fingerprint.or(fingerprint);
            if saved.ticket.is_none() {
                saved.ticket = ticket.cloned();
            }
        } else {
            let cost = size_of::<(PathBuf, CompletionDiskFile)>()
                .saturating_add(key.as_os_str().len().saturating_mul(2));
            let reusable = self.reuse_paths < COMPLETION_REUSE_PATHS
                && self.reuse_bytes.saturating_add(cost) <= COMPLETION_REUSE_BYTES;
            if reusable {
                self.reuse_paths += 1;
                self.reuse_bytes += cost;
            }
            self.files.insert(
                key.to_owned(),
                CompletionDiskFile {
                    observation,
                    fingerprint,
                    ticket: ticket.cloned(),
                    projection: CompletionProjection {
                        reusable,
                        ..Default::default()
                    },
                    scan_verified: false,
                    verified_name_absence: false,
                },
            );
        }
        Ok(())
    }

    fn observe_ticket(&mut self, key: &Path, ticket: &FileReadTicket) -> Result<()> {
        self.observe(
            key,
            ticket.observation(),
            Some(ticket.fingerprint()),
            Some(ticket),
        )
    }

    pub(super) fn validate(&self, disk: &SharedDiskCache, cancelled: &AtomicBool) -> Result<()> {
        check_cancelled(cancelled)?;
        if self.sdk_watch.as_ref().is_some_and(SdkRead::changed) {
            return Err(StaleCompletion.into());
        }
        for (path, saved) in &self.files {
            check_cancelled(cancelled)?;
            crate::telemetry::completion_stats(|stats| stats.delivery_disk_reads += 1);
            if !disk.completion_read_is_current(path, saved.observation, saved.ticket.as_ref()) {
                return Err(StaleCompletion.into());
            }
        }
        check_cancelled(cancelled)
    }
}

#[derive(Default)]
struct CompletionProjection {
    declarations: Weak<SharedDeclarations>,
    text: Weak<String>,
    reusable: bool,
    text_captured: bool,
    declarations_captured: bool,
}

pub(super) struct CompletionRead {
    pub(super) trace: Option<Trace>,
    // Scoped to this graph and overlay snapshot. Keep only source-free
    // products, including those rejected by the shared LRU.
    pub(super) export_locators: super::completion::exports::RequestLocators,
    dependencies: RefCell<CompletionDependencies>,
    disk_reads: CompletionDiskReads,
    pub(super) prefetched: HashMap<PathBuf, NavigationText>,
    sources: VecDeque<(PathBuf, CompletionSource)>,
    has_scanned_handoff: bool,
    presentations: Lru<PathBuf, (PresentationRevision, Arc<SharedPresentation>)>,
    pub(super) document: Option<(Rc<IndexedSource>, FileReadTicket)>,
    bytes: usize,
    disk_observations: DirectoryObservations,
    sdk_name_observations: BTreeMap<PathBuf, FileObservation>,
    scan_validation: ScanValidation,
    sdk_watch: Option<SdkRead>,
    // The completion task owns this value for a single graph and set of
    // overlays. Edits and graph replacements discard the task and its keys.
    types: HashMap<String, HashMap<String, CompletionTypeDetails>>,
    incomplete_type_lookups: u64,
    pub(super) type_kinds: HashMap<(String, String), (Option<CompletionItemKind>, bool)>,
}

struct SdkRead {
    watch: Arc<DirectoryWatch>,
    generation: u64,
    trusted_names: bool,
}

impl SdkRead {
    fn changed(&self) -> bool {
        self.trusted_names && self.watch.generation() != Some(self.generation)
    }
}

const REQUEST_PRESENTATION_ENTRIES: usize = 16;
const REQUEST_PRESENTATION_BYTES: usize = 64 * 1024 * 1024;

enum PresentationRevision {
    Overlay(u64, u64, u64),
    Disk(NavigationText),
}

impl PresentationRevision {
    fn matches(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Overlay(open, content, syntax),
                Self::Overlay(next_open, next_content, next_syntax),
            ) => (open, content, syntax) == (next_open, next_content, next_syntax),
            (Self::Disk(left), Self::Disk(right)) => {
                let same_ticket = match (&left.read_ticket, &right.read_ticket) {
                    (Some(left), Some(right)) => {
                        left.is_captured() == right.is_captured() && left.same_revision(right)
                    }
                    (None, None) => true,
                    _ => false,
                };
                same_ticket && (Arc::ptr_eq(&left.text, &right.text) || left.text == right.text)
            }
            _ => false,
        }
    }

    fn weight(&self) -> usize {
        match self {
            Self::Overlay(..) => 0,
            Self::Disk(text) => {
                text.text.capacity()
                    + text
                        .read_ticket
                        .as_ref()
                        .map_or(0, FileReadTicket::path_capacity)
            }
        }
    }
}

#[derive(Clone)]
enum CompletionSource {
    Declarations(Rc<PreparedDeclarations>),
    Syntax(Rc<IndexedSource>),
    Scanned(NavigationText),
}

// A deferred auto-import can cross many scanner batches. Reserve additional
// entries for raw text within the same byte budget as parsed sources.
const SCANNED_HANDOFF_ENTRIES: usize = 128;

impl CompletionSource {
    fn weight(&self) -> usize {
        match self {
            Self::Declarations(source) => declaration_weight(source),
            Self::Syntax(source) => source.text.len(),
            Self::Scanned(text) => text.text.capacity(),
        }
    }

    fn is_scanned(&self) -> bool {
        matches!(self, Self::Scanned(_))
    }
}

impl CompletionRead {
    pub(super) fn new(trace: Option<Trace>) -> Self {
        Self {
            trace,
            dependencies: RefCell::default(),
            export_locators: Default::default(),
            disk_reads: CompletionDiskReads::default(),
            prefetched: HashMap::new(),
            sources: VecDeque::new(),
            has_scanned_handoff: false,
            presentations: Lru::new(REQUEST_PRESENTATION_ENTRIES, REQUEST_PRESENTATION_BYTES),
            document: None,
            bytes: 0,
            disk_observations: DirectoryObservations::default(),
            sdk_name_observations: Default::default(),
            scan_validation: ScanValidation::default(),
            sdk_watch: None,
            types: HashMap::new(),
            incomplete_type_lookups: 0,
            type_kinds: HashMap::new(),
        }
    }

    fn remember_presentation(
        &mut self,
        key: &Path,
        revision: PresentationRevision,
        display: Arc<SharedPresentation>,
    ) {
        let weight = display
            .cache_weight()
            .saturating_add(revision.weight())
            .saturating_add(key.as_os_str().len())
            .saturating_add(size_of::<(
                PathBuf,
                PresentationRevision,
                Arc<SharedPresentation>,
            )>());
        if weight > REQUEST_PRESENTATION_BYTES {
            presentation_memo(PresentationMemo::Bypass);
            return;
        }
        self.presentations.remove(key);
        let before = self.presentations.len();
        self.presentations
            .insert_untracked(key.to_owned(), (revision, display), weight);
        for _ in self.presentations.len()..before + 1 {
            presentation_memo(PresentationMemo::Eviction);
        }
    }

    pub(super) fn disk_presentation(
        &mut self,
        disk: &SharedDiskCache,
        path: &Path,
        key: &Path,
        text: NavigationText,
        load: impl FnOnce(&mut NavigationText) -> Result<Arc<SharedPresentation>>,
    ) -> Result<Arc<SharedPresentation>> {
        let accepted = self.disk_reads.accepts_live_text(key, &text);
        let mut revision = PresentationRevision::Disk(text);
        if let Some((saved, display)) = self.presentations.get(key)
            && saved.matches(&revision)
            && let PresentationRevision::Disk(saved) = saved
        {
            if accepted
                || presentation_revision_current(disk, path, key, saved, &mut self.scan_validation)
            {
                presentation_memo(PresentationMemo::Hit);
                return Ok(display.clone());
            }
            self.presentations.remove(key);
            return Err(io::Error::new(io::ErrorKind::Interrupted, "Go source changed").into());
        }
        presentation_memo(PresentationMemo::Miss);
        let PresentationRevision::Disk(text) = &mut revision else {
            unreachable!("disk presentation revision");
        };
        let display = load(text)?;
        if !self.validates_completion_text(disk, path, key, text) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "Go source changed").into());
        }
        self.remember_presentation(key, revision, display.clone());
        Ok(display)
    }

    pub(super) fn validates_completion_text(
        &mut self,
        disk: &SharedDiskCache,
        path: &Path,
        key: &Path,
        text: &NavigationText,
    ) -> bool {
        if self.disk_reads.accepts_live_text(key, text) {
            return true;
        }
        presentation_revision_current(disk, path, key, text, &mut self.scan_validation)
            && text.read_ticket.as_ref().is_none_or(|ticket| {
                !ticket.is_scanned()
                    || ticket.source_sha256().is_none()
                    || (ticket.is_captured() && !ticket.matches_disk(path))
                    || disk.validates_completion_scan(path, key, ticket, &mut self.scan_validation)
            })
    }

    pub(super) fn observe_completion_sdk(
        &mut self,
        watch: Option<&Arc<DirectoryWatch>>,
    ) -> Option<u64> {
        self.sdk_watch = watch.and_then(|watch| {
            Some(SdkRead {
                watch: Arc::clone(watch),
                generation: watch.generation()?,
                trusted_names: false,
            })
        });
        if self.sdk_watch.is_some() {
            // Earlier lookups may have listed the directory before this SDK
            // generation was observed. Only fresh metadata can validate it.
            self.disk_observations = DirectoryObservations::default();
        }
        self.sdk_watch.as_ref().map(|sdk| sdk.generation)
    }

    pub(super) fn observe_completion_directory(&self, directory: &Path) {
        self.dependencies.borrow_mut().directory(directory);
    }

    pub(super) fn into_dependencies(mut self) -> (CompletionDependencyProof, CompletionDiskReads) {
        self.disk_reads.sdk_watch = self.sdk_watch.take();
        (
            self.dependencies.take().finish(),
            std::mem::take(&mut self.disk_reads),
        )
    }

    pub(super) fn observe_document(&mut self, path: &Path, ticket: &FileReadTicket) -> Result<()> {
        self.disk_reads.observe_ticket(&path_key(path), ticket)
    }

    pub(super) fn remember_text(&mut self, key: &Path, text: &NavigationText) -> Result<()> {
        if let Some(ticket) = &text.read_ticket {
            self.disk_reads.observe_ticket(key, ticket)?;
            if let Some(projection) = self.projection(key) {
                projection.text = Arc::downgrade(&text.text);
                projection.text_captured = ticket.is_captured();
            }
        }
        Ok(())
    }

    fn remember_projection(&mut self, key: &Path, source: &PreparedDeclarations) -> Result<()> {
        if let Some(ticket) = &source.ticket {
            self.disk_reads.observe_ticket(key, ticket)?;
            if let Some(projection) = self.projection(key) {
                projection.declarations = Arc::downgrade(&source.declarations);
                if let Some(text) = &source.text {
                    projection.text = Arc::downgrade(&text.text);
                    projection.text_captured = ticket.is_captured();
                }
                projection.declarations_captured = ticket.is_captured();
            }
        }
        Ok(())
    }

    fn projection(&mut self, key: &Path) -> Option<&mut CompletionProjection> {
        let projection = &mut self.disk_reads.files.get_mut(key)?.projection;
        projection.reusable.then_some(projection)
    }

    pub(super) fn projected_text(&self, key: &Path) -> Option<NavigationText> {
        let saved = self.disk_reads.files.get(key)?;
        let projection = &saved.projection;
        let ticket = saved.ticket.as_ref()?;
        Some(NavigationText {
            text: projection.text.upgrade()?,
            stamp: Some(ticket.observation().stamp),
            read_ticket: Some(ticket.with_capture(projection.text_captured)),
        })
    }

    fn projected_declarations(
        &mut self,
        path: &Path,
        key: &Path,
    ) -> Result<Option<Rc<PreparedDeclarations>>> {
        // A scanner may have provided a fresh captured version between
        // resolver passes. Compare it before reusing an older projection.
        if let Some(text) = self.scanned_source(key) {
            let ticket = text.read_ticket.clone();
            if let Some(ticket) = ticket.as_ref()
                && self.disk_reads.files.contains_key(key)
            {
                self.disk_reads.observe_ticket(key, ticket)?;
            }
            return Ok(None);
        }
        let Some((declarations, ticket, captured)) =
            self.disk_reads.files.get(key).and_then(|saved| {
                Some((
                    saved.projection.declarations.upgrade()?,
                    saved.ticket.as_ref()?,
                    saved.projection.declarations_captured,
                ))
            })
        else {
            return Ok(self.declarations(key));
        };
        crate::telemetry::completion_stats(|stats| stats.declaration_read_reuses += 1);
        Ok(Some(Rc::new(PreparedDeclarations {
            declarations,
            text: self
                .projected_text(key)
                .filter(|text| text.is_captured() == captured),
            ticket: Some(ticket.with_capture(captured)),
            persistent_spellings: None,
            fingerprint: ticket.fingerprint(),
            path: path.to_owned(),
            produced: false,
        })))
    }

    fn scanned_source(&self, key: &Path) -> Option<&NavigationText> {
        self.prefetched.get(key).or_else(|| {
            if !self.has_scanned_handoff {
                return None;
            }
            self.sources.iter().find_map(|(path, source)| match source {
                CompletionSource::Scanned(text) if path == key => Some(text),
                _ => None,
            })
        })
    }

    fn has_scanned_source(&self, key: &Path) -> bool {
        self.scanned_source(key).is_some()
    }

    pub(super) fn completion_disk_is_current(
        &mut self,
        disk: &SharedDiskCache,
        cancel: Option<&crate::workspace::CancelToken>,
    ) -> Result<bool> {
        check_optional_cancelled(cancel.map(crate::workspace::CancelToken::flag))?;
        if self.sdk_watch.as_ref().is_some_and(SdkRead::changed) {
            return Ok(false);
        }
        if !self.sdk_name_observations.is_empty() {
            let _phase = self
                .trace
                .as_ref()
                .map(|trace| trace.phase("validate_sdk_names"));
            let mut current = DirectoryObservations::default();
            for (path, expected) in std::mem::take(&mut self.sdk_name_observations) {
                check_optional_cancelled(cancel.map(crate::workspace::CancelToken::flag))?;
                if current.observe(&path) != Some(expected) {
                    return Ok(false);
                }
            }
        }
        disk.finish_completion_scan(&mut self.scan_validation, cancel)
    }

    pub(super) fn trust_completion_sdk_names(&mut self) -> Option<u64> {
        let sdk = self.sdk_watch.as_mut()?;
        if sdk.generation != 0 {
            return None;
        }
        sdk.trusted_names = true;
        Some(sdk.generation)
    }

    pub(super) fn get_syntax(&mut self, key: &Path, text: &str) -> Option<Rc<IndexedSource>> {
        let CompletionSource::Syntax(source) = self.take_recent(key, |source| {
            matches!(source, CompletionSource::Syntax(source) if source.text.as_str() == text)
        })? else {
            unreachable!("completion syntax entry")
        };
        Some(source)
    }

    pub(super) fn declarations(&mut self, key: &Path) -> Option<Rc<PreparedDeclarations>> {
        let CompletionSource::Declarations(source) = self.take_recent(key, |entry| {
            matches!(entry, CompletionSource::Declarations(_))
        })?
        else {
            unreachable!("completion declaration entry")
        };
        Some(source)
    }

    pub(super) fn retain_scanned_text(&mut self, key: &Path) {
        if let Some(text) = self.prefetched.remove(key) {
            self.has_scanned_handoff = true;
            self.store(key.to_owned(), CompletionSource::Scanned(text));
        }
    }

    fn take_scanned_text(&mut self, key: &Path) -> Option<NavigationText> {
        let position = self.sources.iter().position(|(path, entry)| {
            path == key && matches!(entry, CompletionSource::Scanned(_))
        })?;
        let (_, entry) = self.sources.remove(position)?;
        self.bytes -= entry.weight();
        telemetry::completion_stats(|stats| stats.request_sources.hits += 1);
        let CompletionSource::Scanned(text) = entry else {
            unreachable!();
        };
        Some(text)
    }

    fn take_recent(
        &mut self,
        key: &Path,
        accepts: impl Fn(&CompletionSource) -> bool,
    ) -> Option<CompletionSource> {
        let position = self
            .sources
            .iter()
            .position(|(path, entry)| path == key && accepts(entry))?;
        let entry = self.sources.remove(position).unwrap();
        let source = entry.1.clone();
        self.sources.push_back(entry);
        telemetry::completion_stats(|stats| stats.request_sources.hits += 1);
        Some(source)
    }

    fn store(&mut self, key: PathBuf, source: CompletionSource) {
        let len = source.weight();
        let doc_size = self.document.as_ref().map_or(0, |(doc, _)| doc.text.len());
        if len > BYTE_LIMIT - doc_size {
            telemetry::completion_stats(|stats| stats.request_sources.oversized += 1);
            return;
        }
        if let Some(position) = self.sources.iter().position(|(path, entry)| {
            path == &key && std::mem::discriminant(entry) == std::mem::discriminant(&source)
        }) {
            self.bytes -= self.sources.remove(position).unwrap().1.weight();
        }
        self.make_room(len, source.is_scanned());
        self.bytes += len;
        self.sources.push_back((key, source));
        self.report_size();
    }

    pub(super) fn pin_document(&mut self, source: IndexedSource, ticket: FileReadTicket) {
        let len = source.text.len();
        if len <= BYTE_LIMIT {
            self.make_room(len, false);
            self.bytes += len;
            self.document = Some((Rc::new(source), ticket));
            self.report_size();
        }
    }

    fn make_room(&mut self, len: usize, scanned: bool) {
        let limit = if scanned {
            SCANNED_HANDOFF_ENTRIES
        } else {
            SOURCE_LIMIT - usize::from(self.document.is_some())
        };
        if self
            .sources
            .iter()
            .filter(|(_, source)| source.is_scanned() == scanned)
            .count()
            >= limit
        {
            let oldest = self
                .sources
                .iter()
                .position(|(_, source)| source.is_scanned() == scanned)
                .expect("completion source entry limit");
            self.bytes -= self.sources.remove(oldest).unwrap().1.weight();
            telemetry::completion_stats(|stats| stats.request_sources.entry_evictions += 1);
        }
        while self.bytes + len > BYTE_LIMIT {
            let oldest = self
                .sources
                .iter()
                .position(|(_, source)| source.is_scanned())
                .unwrap_or(0);
            self.bytes -= self.sources.remove(oldest).unwrap().1.weight();
            telemetry::completion_stats(|stats| stats.request_sources.byte_evictions += 1);
        }
    }

    fn report_size(&self) {
        let count = self.sources.len() + usize::from(self.document.is_some());
        telemetry::completion_stats(|stats| stats.request_sources.record_peak(count, self.bytes));
        if let Some(trace) = &self.trace {
            trace.cache_size(count, self.bytes);
        }
    }

    #[cfg(test)]
    pub(super) fn retained_declarations(&self) -> Vec<std::rc::Weak<PreparedDeclarations>> {
        self.sources
            .iter()
            .filter_map(|(_, entry)| match entry {
                CompletionSource::Declarations(source) => Some(Rc::downgrade(source)),
                CompletionSource::Syntax(_) | CompletionSource::Scanned(_) => None,
            })
            .collect()
    }
}

fn presentation_revision_current(
    disk: &SharedDiskCache,
    path: &Path,
    key: &Path,
    text: &NavigationText,
    validation: &mut ScanValidation,
) -> bool {
    text.read_ticket.as_ref().is_none_or(|ticket| {
        if ticket.is_captured() {
            // The batch owns these exact bytes. A path change observed by the
            // cache still supersedes the request.
            return disk.ticket_path_is_current(ticket);
        }
        disk.validates_read(path, text)
            || (ticket.is_scanned()
                && ticket.source_sha256().is_some()
                && disk.validates_completion_scan(path, key, ticket, validation))
    })
}

impl Drop for CompletionRead {
    fn drop(&mut self) {
        self.sources.clear();
        self.document.take();
        self.prefetched.clear();
        self.presentations = Lru::new(0, 0);
        if let Some(trace) = &self.trace {
            trace.cache_released();
        }
    }
}

pub(super) enum ReferenceSource<'a> {
    Open(&'a IndexedSource),
    Disk(Rc<IndexedSource>),
}

#[derive(Clone)]
pub(super) struct PreparedReferenceSource {
    pub(super) revision: Arc<IndexedSourceRevision>,
    pub(super) text: NavigationText,
    fingerprint: u64,
    path: PathBuf,
}

impl PreparedReferenceSource {
    pub(super) fn new(
        revision: Arc<IndexedSourceRevision>,
        path: &Path,
        text: NavigationText,
        fingerprint: u64,
    ) -> Self {
        Self {
            revision,
            text,
            fingerprint,
            path: path.to_owned(),
        }
    }

    pub(super) fn into_indexed(self) -> IndexedSource {
        Self::indexed_at(self.revision, self.path)
    }

    fn indexed_at(revision: Arc<IndexedSourceRevision>, path: PathBuf) -> IndexedSource {
        let mut indexed = revision.as_ref().clone().into_indexed();
        indexed.source.rebind_path(path);
        indexed
    }
}

impl IndexedSourceRevision {
    pub(super) fn from_disk_source(
        source: Source,
        cancelled: &AtomicBool,
    ) -> Result<(Self, usize)> {
        let source = IndexedSource::new(source, None);
        source.cancellable_declarations(cancelled)?;
        let nodes = source.tree.root_node().descendant_count();
        Ok((source.revision(), nodes))
    }
}

impl AsRef<IndexedSource> for ReferenceSource<'_> {
    fn as_ref(&self) -> &IndexedSource {
        match self {
            Self::Open(source) => source,
            Self::Disk(source) => source,
        }
    }
}

impl<'a> IndexReader<'a> {
    pub(super) fn attach_implementation_read(&mut self, read: &mut ImplementationRead) {
        self.use_captured_disk = true;
        std::mem::swap(&mut self.package_indexes, &mut read.packages);
        std::mem::swap(&mut self.request_declarations, &mut read.declarations);
        self.diagnostic_types = Some(std::mem::take(&mut read.types));
    }

    pub(super) fn detach_implementation_read(&mut self, read: &mut ImplementationRead) {
        self.use_captured_disk = false;
        std::mem::swap(&mut self.package_indexes, &mut read.packages);
        std::mem::swap(&mut self.request_declarations, &mut read.declarations);
        read.types = self
            .diagnostic_types
            .take()
            .expect("implementation read attached");
    }

    pub(super) fn skip_implementation_source(&mut self) {
        if let Some(captured) = &mut self.request_declarations.captured {
            captured.skipped_source = true;
        }
    }

    pub(super) fn implementation_read_is_complete(&self) -> bool {
        self.request_declarations
            .captured
            .as_ref()
            .is_none_or(|captured| !captured.skipped_source)
    }

    pub(super) fn set_implementation_probe_sources(
        &mut self,
        sources: Arc<HashMap<PathBuf, CachedNavigationText>>,
    ) -> Result<()> {
        let captured = self
            .request_declarations
            .captured
            .as_mut()
            .expect("implementation read attached");
        for (key, observed) in &captured.files {
            if let Some(ticket) = sources.get(key).and_then(CachedNavigationText::read_ticket)
                && !observed.same_revision(ticket.fingerprint(), Some(ticket))
            {
                return Err(super::StaleImplementation::at_file(key));
            }
        }
        captured.probe_sources = sources;
        Ok(())
    }

    fn record_implementation(&mut self, counter: impl FnOnce(&mut ImplementationReadStats)) {
        if let Some(captured) = &mut self.request_declarations.captured {
            counter(&mut captured.stats);
        }
    }

    fn check_captured_revision(
        &self,
        key: &Path,
        fingerprint: u64,
        ticket: Option<&FileReadTicket>,
    ) -> Result<()> {
        if let Some(captured) = &self.request_declarations.captured {
            let captured_mismatch = captured
                .files
                .get(key)
                .is_some_and(|observed| !observed.same_revision(fingerprint, ticket));
            let probe_mismatch = captured
                .probe_sources
                .get(key)
                .and_then(CachedNavigationText::read_ticket)
                .is_some_and(|observed| {
                    observed.fingerprint() != fingerprint
                        || ticket.is_some_and(|ticket| !observed.same_revision(ticket))
                });
            if captured_mismatch || probe_mismatch {
                return Err(super::StaleImplementation::at_file(key));
            }
        }
        Ok(())
    }

    fn observed_implementation_ticket(&self, key: &Path) -> Option<&FileReadTicket> {
        let captured = self.request_declarations.captured.as_ref()?;
        captured
            .files
            .get(key)
            .and_then(|source| source.ticket.as_ref())
            .or_else(|| captured.probe_sources.get(key)?.read_ticket())
    }

    fn require_captured_source<T>(&self, key: &Path, result: Result<T>) -> Result<T> {
        if result.as_ref().is_err_and(missing_source)
            && self.observed_implementation_ticket(key).is_some()
        {
            return Err(super::StaleImplementation::at_file(key));
        }
        result
    }

    pub(super) fn has_overlay(&self, key: &Path) -> bool {
        self.observe_completion_path(key);
        self.documents.contains_key(key) || self.pending_overlay(key).is_some()
    }

    pub(super) fn observe_completion_path(&self, key: &Path) {
        if let Some(request) = self.completion.as_deref() {
            request.dependencies.borrow_mut().path(key);
        }
    }

    pub(super) fn observe_completion_directory(&self, directory: &Path) {
        if let Some(request) = self.completion.as_deref() {
            request.observe_completion_directory(directory);
        }
    }

    pub(super) fn observe_completion_tree(&self, root: &Path) {
        if let Some(request) = self.completion.as_deref() {
            request.dependencies.borrow_mut().tree(root);
        }
    }

    pub(super) fn mark_completion_dependencies_incomplete(&self) {
        if let Some(request) = self.completion.as_deref() {
            request.dependencies.borrow_mut().mark_incomplete();
        }
    }

    fn observe_completion_package(&self, package: &Package) {
        if let Some(memo) = self.foreground {
            memo.track_semantic_token_package(package.directory_and_name().0);
        }
        if let Some(request) = self.completion.as_deref() {
            request
                .dependencies
                .borrow_mut()
                .package(self.workspace, package);
        }
    }

    fn pending_overlay(&self, key: &Path) -> Option<&PendingOpen> {
        self.pending_documents?.get(key)
    }

    fn check_pending_overlay(&self, key: &Path) -> Result<()> {
        check_optional_cancelled(self.cancelled)?;
        self.observe_completion_path(key);
        if let Some(memo) = self.foreground {
            track_overlay(memo, key, self.documents, self.pending_documents);
        }
        if let Some(pending) = self.pending_overlay(key) {
            return Err(pending.ready.pending().into());
        }
        Ok(())
    }

    pub(super) fn navigation_text(
        &mut self,
        path: &Path,
        key: &Path,
    ) -> Result<(Arc<String>, bool)> {
        self.check_pending_overlay(key)?;
        if let Some(text) = self.captured_implementation_text(key) {
            return Ok((text.text, false));
        }
        if let Some(memo) = self.foreground {
            if let Some(prepared) = self.request_declarations.peek(key) {
                let materialize = prepared.text.is_none();
                let text = self.text_for_declarations(path, key)?;
                return Ok((text.text, materialize));
            }
            let text = self
                .shared_disk
                .read_foreground(path, memo, self.navigation)?;
            return Ok((text.text, true));
        }
        let (text, loaded) = if let Some(text) = self.cached_navigation_text(key) {
            (text, false)
        } else {
            let read = self.shared_disk.read(path, self.cancelled, self.navigation);
            (self.require_captured_source(key, read)?, true)
        };
        if let Some(ticket) = self.declaration_ticket(key) {
            self.shared_disk
                .validate_stub_ticket_text(path, ticket, &text.text)?;
        }
        if let Some(ticket) = &text.read_ticket {
            self.check_captured_revision(key, ticket.fingerprint(), Some(ticket))?;
        }
        if let Some(captured) = &mut self.request_declarations.captured
            && let Some(source) = CapturedDeclaration::source_only(&text)
        {
            captured.files.entry(key.to_owned()).or_insert(source);
        }
        if loaded {
            self.navigation_texts
                .insert(key.to_owned(), text.downgrade());
        }
        Ok((text.text, loaded))
    }

    pub(super) fn reference_source(&mut self, path: &Path) -> Result<Option<ReferenceSource<'a>>> {
        let key = path_key(path);
        self.check_pending_overlay(&key)?;
        let probe = self.navigation;
        record(probe, |counts| counts.scanned_files += 1);
        if let Some(source) = self.cached_reference_source(&key) {
            record(probe, |counts| counts.ast_access(true));
            return Ok(Some(source));
        }
        record(probe, |counts| counts.ast_access(false));
        let started = self.implementation_parse_time.map(|_| Instant::now());
        let loaded = self.load_navigation_source(path, &key);
        let prepared = match self.require_captured_source(&key, loaded) {
            Ok(prepared) => prepared,
            Err(error) if missing_source(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        self.check_captured_revision(
            &key,
            prepared.fingerprint,
            prepared.text.read_ticket.as_ref(),
        )?;
        if let Some(captured) = &mut self.request_declarations.captured
            && let Some(source) = CapturedDeclaration::source_only(&prepared.text)
        {
            captured.files.entry(key.clone()).or_insert(source);
        }
        let source = self.store_disk_source(key, prepared);
        if let Some(started) = started {
            *self.implementation_parse_time.as_mut().unwrap() += started.elapsed();
        }
        Ok(Some(ReferenceSource::Disk(source)))
    }

    pub(super) fn cached_reference_source(&self, key: &Path) -> Option<ReferenceSource<'a>> {
        if let Some(memo) = self.foreground {
            track_overlay(memo, key, self.documents, self.pending_documents);
        }
        if let Some(source) = self.documents.get(key) {
            return Some(ReferenceSource::Open(source));
        }
        if let Some((origin, source)) = &self.owned_reference
            && *origin == key
        {
            return Some(ReferenceSource::Disk(Rc::clone(source)));
        }
        if self.foreground.is_some() {
            // The foreground shared loader handles verified disk cache hits.
            return None;
        }
        let cached = self.disk_index.get(key)?.reference_source.as_ref()?;
        let source = cached.revision.upgrade()?;
        let usable = if let Some(observed) = self.observed_implementation_ticket(key) {
            cached
                .text
                .read_ticket()
                .is_some_and(|ticket| observed.same_revision(ticket))
        } else {
            match self.captured_implementation_text(key) {
                Some(text) => cached.text.matches(Some(&text.text)),
                None => cached.text.is_current(key, self.shared_disk),
            }
        };
        if !usable {
            return None;
        }
        Some(ReferenceSource::Disk(Rc::new(
            PreparedReferenceSource::indexed_at(source, cached.path.clone()),
        )))
    }

    pub(super) fn cached_navigation_text(&self, key: &Path) -> Option<NavigationText> {
        let text = self.navigation_texts.get(key)?.upgrade()?;
        self.shared_disk.validates_read(key, &text).then_some(text)
    }

    pub(super) fn install_reference_source(
        &mut self,
        key: PathBuf,
        prepared: PreparedReferenceSource,
    ) -> bool {
        if self.has_overlay(&key) || !self.shared_disk.validates_read(&key, &prepared.text) {
            return false;
        }
        self.navigation_texts
            .insert(key.clone(), prepared.text.downgrade());
        self.store_reference_index(key, &prepared);
        true
    }

    pub(super) fn declaration_source(
        &mut self,
        path: &Path,
    ) -> Result<Option<Arc<SharedDeclarations>>> {
        let key = path_key(path);
        self.check_pending_overlay(&key)?;
        if let Some(source) = self.overlay_or_owned(&key) {
            return self.indexed_declarations(source).map(Some);
        }
        match self.ensure_declarations(path, &key) {
            Ok(()) => Ok(Some(Arc::clone(
                &self.request_declarations.loaded(&key).declarations,
            ))),
            Err(error) if missing_source(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(super) fn indexed_declarations(
        &self,
        source: &IndexedSource,
    ) -> Result<Arc<SharedDeclarations>> {
        if let Some(memo) = self.foreground {
            return self
                .shared_disk
                .source_declarations_foreground(source, memo);
        }
        if source.document_version.is_some() {
            return source.shared_declarations(self.cancelled.unwrap_or(&UNCANCELLED));
        }
        // The Stage 2 worker holds a full disk snapshot even when the
        // shared declaration projection was built from elided syntax.
        self.shared_disk.source_declarations(source, self.cancelled)
    }

    pub(super) fn source_revision(&self, path: &Path) -> Result<SourceRev> {
        let key = path_key(path);
        self.check_pending_overlay(&key)?;
        if let Some(source) = self.documents.get(&key) {
            return Ok(SourceRev::overlay(source).expect("open document revision"));
        }
        let text = match self.foreground {
            Some(memo) => self
                .shared_disk
                .read_foreground(path, memo, self.navigation),
            None => self.shared_disk.read(path, self.cancelled, self.navigation),
        };
        match text {
            Ok(text) => Ok(SourceRev::Disk(
                text.read_ticket
                    .expect("disk read ticket")
                    .source_revision(),
            )),
            Err(error) if missing_source(&error) => Ok(SourceRev::Missing),
            Err(error) => Err(error),
        }
    }

    pub(super) fn builtin_path(&self, root: &Path) -> Result<PathBuf> {
        if self.foreground.is_none() && (self.completion.is_none() || self.cancelled.is_none()) {
            return self.workspace.builtin_source(root).map(Path::to_owned);
        }
        if let Some(path) = self.workspace.known_builtin_source() {
            return path;
        }
        let environment = self.workspace.environment();
        let path = if let Some(memo) = self.foreground {
            self.shared_disk
                .builtin_path_foreground(root, environment, memo)?
        } else {
            self.shared_disk.builtin_path_cancellable(
                root,
                environment,
                self.cancelled.expect("completion cancellation"),
            )?
        };
        self.workspace.remember_builtin_source(path.clone());
        Ok(path)
    }

    pub(super) fn verified_declaration_text(&self, key: &Path) -> Option<CachedNavigationText> {
        let prepared = self.request_declarations.peek(key)?;
        if let Some(text) = prepared
            .text
            .clone()
            .or_else(|| self.captured_implementation_text(key))
        {
            return self
                .shared_disk
                .validates_read(key, &text)
                .then(|| text.downgrade());
        }
        let ticket = prepared.ticket.as_ref()?;
        (!ticket.is_captured() && ticket.source_sha256().is_some())
            .then(|| CachedNavigationText::from_ticket(ticket.clone()))
    }

    pub(super) fn declaration_ticket(&self, key: &Path) -> Option<&FileReadTicket> {
        self.request_declarations.peek(key)?.ticket.as_ref()
    }

    pub(super) fn completion_revision(&self, path: &Path) -> Option<SourceRev> {
        self.completion.as_ref()?;
        let key = path_key(path);
        if let Some(source) = self.documents.get(&key) {
            return SourceRev::overlay(source);
        }
        self.declaration_ticket(&key)
            .map(|ticket| SourceRev::Disk(ticket.source_revision()))
    }

    // A file can be evicted while scoring a previous candidate. In that
    // case (or on a scanned handoff), repeat the normal acquisition checks.
    pub(super) fn has_completion_index(&mut self, key: &Path, index: &FileIndex) -> bool {
        self.completion
            .as_ref()
            .is_some_and(|r| !r.has_scanned_source(key))
            && self
                .request_declarations
                .get(key)
                .is_some_and(|p| std::ptr::eq(p.declarations.index.as_ref(), index))
    }

    pub(super) fn validate_completion_declaration(
        &mut self,
        path: &Path,
        key: &Path,
    ) -> Result<()> {
        let Some(request) = &mut self.completion else {
            return Ok(());
        };
        let Some(prepared) = self.request_declarations.peek(key) else {
            return Ok(());
        };
        let Some(ticket) = prepared.ticket.as_ref() else {
            return Ok(());
        };
        request.disk_reads.observe_ticket(key, ticket)?;
        let changed = || io::Error::new(io::ErrorKind::Interrupted, "Go source changed");
        let disk = self.shared_disk;
        if !disk.ticket_path_is_current(ticket) {
            return Err(changed().into());
        }
        if !ticket.is_scanned() {
            // The live projection was validated when it entered the read set.
            // Recheck it after encoding together with the negative inputs.
            return Ok(());
        }
        if request.disk_reads.files[key].scan_verified {
            return Ok(());
        }
        let valid = if let Some(mut text) = prepared.text.clone() {
            disk.recover_presentation_proof(path, &mut text, self.cancelled)?;
            request.validates_completion_text(disk, path, key, &text)
        } else if ticket.source_sha256().is_some() {
            disk.validates_completion_scan(path, key, ticket, &mut request.scan_validation)
        } else {
            disk.validates_ticket(path, ticket, None)
        };
        if !valid {
            return Err(changed().into());
        }
        request.disk_reads.files.get_mut(key).unwrap().scan_verified = true;
        Ok(())
    }

    pub(super) fn declaration_syntax(
        &mut self,
        path: &Path,
    ) -> Result<Option<ReferenceSource<'a>>> {
        if self.completion.is_none() {
            return self.reference_source(path);
        }
        let key = path_key(path);
        self.check_pending_overlay(&key)?;
        if let Some(source) = self.documents.get(&key) {
            return Ok(Some(ReferenceSource::Open(source)));
        }
        match self.ensure_declarations(path, &key) {
            Ok(()) => {}
            Err(error) if missing_source(&error) => return Ok(None),
            Err(error) => return Err(error),
        }
        let text = self.text_for_declarations(path, &key)?;
        if let Some(source) = self
            .completion
            .as_mut()
            .and_then(|request| request.get_syntax(&key, &text.text))
        {
            return Ok(Some(ReferenceSource::Disk(source)));
        }
        if let Some(source) = self.shared_disk.cached_parse(path, &text) {
            return Ok(Some(ReferenceSource::Disk(Rc::new(source.into_indexed()))));
        }
        let started = self.trace().map(|trace| (trace.clone(), Instant::now()));
        let large_file_memory = self.shared_disk.large_file_memory();
        let elided = {
            let _parse = self.trace().map(|trace| trace.phase("tree_sitter"));
            match scan_function_bodies_cancellable(&text.text, self.cancelled)? {
                Some(bodies)
                    if !bodies.is_empty() || large_file_memory.applies_to(text.text.len()) =>
                {
                    Source::try_parse_dependency_declarations(
                        self.parser,
                        path,
                        text.text.clone(),
                        &bodies,
                        self.cancelled.unwrap_or(&UNCANCELLED),
                        large_file_memory,
                    )?
                }
                _ => None,
            }
        };
        let declarations_only = elided.is_some();
        let source = Rc::new(match elided {
            Some(source) => IndexedSource::new(source, None),
            None => self
                .shared_disk
                .parse_snapshot_with(self.parser, path, text, self.cancelled, self.navigation)?
                .into_indexed(),
        });
        if let Some((trace, started)) = started {
            if declarations_only {
                trace.declaration_parse();
            } else {
                trace.parse();
            }
            trace.index_time(path, source.text.len(), declarations_only, started);
        }
        self.completion
            .as_mut()
            .unwrap()
            .store(key, CompletionSource::Syntax(Rc::clone(&source)));
        Ok(Some(ReferenceSource::Disk(source)))
    }

    pub(super) fn text_for_declarations(
        &mut self,
        path: &Path,
        key: &Path,
    ) -> Result<NavigationText> {
        let prepared = self.request_declarations.loaded(key);
        if let Some(text) = prepared
            .text
            .clone()
            .or_else(|| self.captured_implementation_text(key))
        {
            return Ok(text);
        }
        let expected = prepared.ticket.clone();
        let mut text = if let Some(memo) = self.foreground {
            self.shared_disk
                .read_foreground(path, memo, self.navigation)?
        } else if self.completion.is_some() {
            self.completion_text(path, key, false, false)?
        } else {
            self.shared_disk
                .read(path, self.cancelled, self.navigation)?
        };
        if let Some(expected) = &expected {
            let Some(actual) = text
                .read_ticket
                .as_ref()
                .filter(|actual| actual.same_revision(expected))
            else {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "Go source changed").into());
            };
            if actual.source_sha256().is_none() {
                if actual.is_captured() {
                    self.shared_disk
                        .validate_stub_ticket_text(path, expected, &text.text)?;
                } else {
                    self.shared_disk
                        .attach_presentation_proof(path, &mut text, expected)?;
                }
            }
        }
        Ok(text)
    }

    fn load_navigation_source(
        &mut self,
        path: &Path,
        key: &Path,
    ) -> Result<PreparedReferenceSource> {
        if let Some(memo) = self.foreground {
            return self
                .shared_disk
                .load_foreground(path, memo, self.navigation);
        }
        if let Some(dependencies) = self.reference_dependencies {
            let prefetched = dependencies
                .observations
                .cached_text(self.shared_disk, path, key);
            if let Some(source) = prefetched
                .as_ref()
                .and_then(|text| self.shared_disk.cached_parse(path, text))
            {
                record(self.navigation, |counts| counts.text_hits += 1);
                return Ok(source);
            }
            let prepared = self.shared_disk.load_prefetched(
                self.parser,
                path,
                prefetched,
                self.cancelled,
                self.navigation,
            )?;
            dependencies
                .observations
                .remember(key, Some(&prepared.text));
            return Ok(prepared);
        }
        if let Some(text) = self.captured_implementation_text(key) {
            return self
                .shared_disk
                .parse_snapshot(self.parser, path, text, self.navigation);
        }
        let prefetched = self.cached_navigation_text(key);
        self.shared_disk.load_prefetched(
            self.parser,
            path,
            prefetched,
            self.cancelled,
            self.navigation,
        )
    }

    fn store_disk_source(
        &mut self,
        key: PathBuf,
        prepared: PreparedReferenceSource,
    ) -> Rc<IndexedSource> {
        if self.foreground.is_none()
            && (self.request_declarations.captured.is_none() || self.cancelled.is_none())
            && self.shared_disk.validates_read(&key, &prepared.text)
        {
            self.store_reference_index(key, &prepared);
        }
        Rc::new(prepared.into_indexed())
    }

    fn store_reference_index(&mut self, key: PathBuf, prepared: &PreparedReferenceSource) {
        let hit = self
            .disk_index
            .get(&key)
            .is_some_and(|disk| disk.matches_revision(&prepared.text));
        record(self.navigation, |counts| counts.declaration_access(hit));
        if !hit {
            self.disk_index
                .insert(key.clone(), DiskIndex::from_prepared(prepared));
        }
        let index = self.disk_index.get_mut(&key).unwrap();
        index.reference_source = Some(CachedReferenceSource {
            revision: Arc::downgrade(&prepared.revision),
            text: prepared.text.downgrade(),
            path: prepared.path.clone(),
        });
    }

    pub(super) fn files<'p>(&self, package: &'p Package) -> PackageSources<'p>
    where
        'a: 'p,
    {
        self.observe_completion_package(package);
        self.drafts.sources(self.workspace, package)
    }

    pub(super) fn prepare_package_index(
        &mut self,
        package: &Package,
    ) -> Result<Option<Arc<PackageDeclIndex>>> {
        if !self.package_index_allowed() {
            return Ok(None);
        }
        if let Some(Some(index)) = self.package_indexes.get(package.id()) {
            return Ok(Some(index.clone()));
        }
        if let Some(index) = self.validated_package_index(package)? {
            self.package_indexes
                .insert(package.id().to_owned(), Some(index.clone()));
            return Ok(Some(index));
        }
        let exact_epoch = self.package_index_epoch();
        let view = self.live_package_key(package).and_then(|key| {
            match self.shared_disk.package_view_start(&key) {
                PackageViewStart::Vacant(epoch)
                    if self
                        .captured_package_epoch
                        .is_none_or(|captured| captured == Some(epoch)) =>
                {
                    Some((key, epoch))
                }
                _ => None,
            }
        });
        let Some(mut files) =
            self.package_index_files(package, PackageIndexRead::Prepare, view.is_some())?
        else {
            return Ok(None);
        };
        let (exact, proof) = self.exact_package_key(package, &mut files, exact_epoch);
        let prepared = self.shared_disk.package_index(
            exact,
            &files.files,
            proof,
            true,
            self.cancelled.unwrap_or(&UNCANCELLED),
        )?;
        if let Some(((key, epoch), view_files)) = view.zip(files.view_files)
            && let Some(prepared) = &prepared
            && prepared.current
        {
            let index = &prepared.index;
            self.shared_disk.publish_package_view(
                epoch,
                key,
                package.directory_and_name().0.to_owned(),
                package.name().to_owned(),
                view_files.into(),
                index.clone(),
                self.persistent_package_key(package)
                    .filter(|_| index.current_type_sites(&files.files)),
            );
        }
        let index = prepared.map(|prepared| prepared.index);
        self.package_indexes
            .insert(package.id().to_owned(), index.clone());
        Ok(index)
    }

    pub(super) fn publish_ready_package_index(
        &mut self,
        package: &Package,
    ) -> Result<Option<Arc<PackageDeclIndex>>> {
        if !self.package_index_allowed() {
            return Ok(None);
        }
        let Some(key) = self.live_package_key(package) else {
            return Ok(None);
        };
        let epoch = match self.shared_disk.package_view_start(&key) {
            PackageViewStart::Ready(index) => return Ok(Some(index)),
            PackageViewStart::Vacant(epoch) => epoch,
            PackageViewStart::Deferred(pending) => return Err(pending.into()),
            PackageViewStart::Unavailable => return Ok(None),
        };
        if self
            .captured_package_epoch
            .is_some_and(|captured| captured != Some(epoch))
        {
            return Ok(None);
        }
        let Some(mut inputs) = self.package_index_files(package, PackageIndexRead::Ready, true)?
        else {
            return Ok(None);
        };
        let Some(view_files) = inputs.view_files.take() else {
            return Ok(None);
        };
        let (exact, proof) = self.exact_package_key(package, &mut inputs, Some(epoch));
        self.shared_disk.build_package_view(
            epoch,
            key,
            package.directory_and_name().0.to_owned(),
            inputs.files,
            view_files,
            exact,
            proof,
            self.persistent_package_key(package),
        )
    }

    fn persistent_package_key(&self, package: &Package) -> Option<[u8; 32]> {
        if !self.shared_disk.stub_active() {
            return None;
        }
        let (directory, _) = package.directory_and_name();
        if self.drafts.for_package(package).next().is_some()
            || self
                .pending_documents
                .is_some_and(|pending| pending.keys().any(|path| path.parent() == Some(directory)))
            || self.documents.iter().any(|(path, source)| {
                source.document_version.is_some() && path.parent() == Some(directory)
            })
        {
            return None;
        }
        self.workspace.stub_package_key(package)
    }

    pub(super) fn lookup_files<'p>(
        &mut self,
        package: &'p Package,
        lookup: Option<PackageLookup<&str>>,
    ) -> Result<PackageLookupFiles<'p>>
    where
        'a: 'p,
    {
        self.observe_completion_package(package);
        if self.use_captured_disk && package_index::enabled() {
            if let Some(index) = self.captured_package_index(package)? {
                self.record_implementation(|stats| stats.indexed_package_lookups += 1);
                return Ok(PackageLookupFiles::Indexed(index));
            }
            self.record_implementation(|stats| stats.package_linear_fallbacks += 1);
            return Ok(PackageLookupFiles::All(self.files(package)));
        }
        if self.package_index_allowed() {
            if let Some(memo) = self.foreground.filter(|_| self.completion.is_none()) {
                let Some(key) = self.live_package_key(package) else {
                    return Ok(PackageLookupFiles::All(self.files(package)));
                };
                let completed_batch = memo.has_completed_declaration_batch();
                if !memo.ordered_package_scans.borrow().contains(&key) {
                    if let Some(index) = self.shared_disk.live_package_index(&key, Some(memo)) {
                        record(self.navigation, |counts| counts.package_index_hits += 1);
                        return Ok(PackageLookupFiles::Indexed(index));
                    }
                    if !completed_batch
                        && let Some(locator) = self.persistent_package_key(package)
                        && let Some(index) = self.shared_disk.try_persistent_package_view(
                            &key,
                            locator,
                            package.directory_and_name().0,
                            package.name(),
                            self.workspace.package_files(package),
                            memo,
                            lookup,
                            self.prefetch_builtin_type
                                .then_some(self.workspace)
                                .and_then(Workspace::known_builtin_source)
                                .and_then(Result::ok),
                        )?
                    {
                        record(self.navigation, |counts| counts.package_index_hits += 1);
                        return Ok(PackageLookupFiles::Indexed(index));
                    }
                }
                if completed_batch && !self.package_indexes.contains_key(package.id()) {
                    // Keep the ordered scan's dependencies through replays.
                    // Publish the reusable index for following requests.
                    memo.ordered_package_scans.borrow_mut().insert(key);
                    let _ = self.publish_ready_package_index(package);
                    self.package_indexes.insert(package.id().to_owned(), None);
                }
            } else if let Some(index) = self.lookup_snapshot_package_index(package)? {
                return Ok(PackageLookupFiles::Indexed(index));
            }
            if self.completion.is_some() {
                telemetry::completion_package_index_fallback(
                    PackageIndexFallback::MissingOrUnverified,
                );
            }
        } else if self.completion.is_some() {
            telemetry::completion_package_index_fallback(if package_index::enabled() {
                PackageIndexFallback::IncompatibleSourceMode
            } else {
                PackageIndexFallback::Disabled
            });
        }
        Ok(PackageLookupFiles::All(self.files(package)))
    }

    pub(super) fn begin_completion_package_scan(
        &self,
        package: &Package,
        files: &PackageLookupFiles<'_>,
    ) -> Option<CompletionPackageScan> {
        let PackageLookupFiles::All(files) = files else {
            return None;
        };
        self.begin_completion_declaration_scan(package, files.len())
    }

    pub(super) fn begin_completion_declaration_scan(
        &self,
        package: &Package,
        expected_files: usize,
    ) -> Option<CompletionPackageScan> {
        if self.completion.is_none()
            || package.load_error
            || !self.package_index_allowed()
            || self
                .package_indexes
                .get(package.id())
                .is_some_and(Option::is_some)
        {
            return None;
        }
        Some(CompletionPackageScan {
            id: package.id().to_owned(),
            name: package.name().to_owned(),
            expected_files,
            index: PackageDeclIndex::captured(expected_files),
        })
    }

    pub(super) fn scan_completion_package_file(
        &self,
        scan: &mut Option<CompletionPackageScan>,
        file: &Path,
    ) -> Result<()> {
        let Some(builder) = scan else {
            return Ok(());
        };
        let key = path_key(file);
        let index = if let Some(source) = self.overlay_or_owned(&key) {
            source
                .cached_file_index()
                .filter(|index| index.export_names.is_some())
                .map(Arc::as_ref)
        } else {
            self.request_declarations.peek(&key).and_then(|prepared| {
                let declarations = &prepared.declarations;
                (prepared.ticket.is_some()
                    && declarations.reliable_declarations
                    && declarations.reliable_package_scope)
                    .then_some(declarations.index.as_ref())
            })
        };
        let Some(index) =
            index.filter(|index| index.package_name.as_deref() == Some(builder.name.as_str()))
        else {
            // Name-only filters and recovered files cannot provide complete
            // postings. Leave the fallback scan and its order intact.
            *scan = None;
            return Ok(());
        };
        builder.index.push_file(
            file.to_owned(),
            &index.symbols,
            self.cancelled.unwrap_or(&UNCANCELLED),
        )
    }

    pub(super) fn finish_completion_package_scan(&mut self, scan: Option<CompletionPackageScan>) {
        if let Some(scan) = scan
            && scan.index.files.len() == scan.expected_files
        {
            self.package_indexes
                .insert(scan.id, Some(Arc::new(scan.index)));
            telemetry::completion_stats(|stats| stats.private_package_index_builds += 1);
        }
    }

    pub(super) fn completion_symbol_file_is_proven(&self, path: &Path) -> bool {
        let key = path_key(path);
        if let Some(source) = self.overlay_or_owned(&key) {
            return source
                .cached_file_index()
                .is_some_and(|index| index.export_names.is_some());
        }
        if let Some(declarations) = self.request_declarations.peek(&key) {
            return declarations.ticket.is_some()
                && declarations.declarations.reliable_declarations
                && declarations.declarations.reliable_package_scope;
        }
        // A lexical prefilter can prove absence without creating a FileIndex.
        self.completion.as_ref().is_some_and(|request| {
            request
                .disk_reads
                .files
                .get(&key)
                .is_some_and(|file| file.verified_name_absence)
        })
    }

    fn captured_package_index(
        &mut self,
        package: &Package,
    ) -> Result<Option<Arc<PackageDeclIndex>>> {
        if let Some(index) = self.package_indexes.get(package.id()) {
            return Ok(index.clone());
        }
        let index = self.build_captured_package_index(package)?;
        self.package_indexes
            .insert(package.id().to_owned(), index.clone());
        Ok(index)
    }

    fn build_captured_package_index(
        &mut self,
        package: &Package,
    ) -> Result<Option<Arc<PackageDeclIndex>>> {
        if package.load_error {
            return Ok(None);
        }
        let paths = self.files(package);
        let key = self.live_package_key(package);
        if let Some(index) = key
            .as_ref()
            .and_then(|key| self.reuse_captured_package_index(key, &paths))
        {
            self.record_implementation(|stats| stats.package_index_reuses += 1);
            return Ok(Some(index));
        }

        let selection_overlay = paths.len() != package.file_count();
        let mut proof = key
            .as_ref()
            .and_then(|_| self.package_index_epoch())
            .map(|epoch| (epoch, Vec::with_capacity(paths.len())));
        let mut index = PackageDeclIndex::captured(paths.len());
        let cancelled = self.cancelled.unwrap_or(&UNCANCELLED);
        self.record_implementation(|stats| stats.package_index_builds += 1);
        let prefetch = self.prefetch_implementation_package(package);
        let mut paths = paths.iter();
        let mut ordinal = 0;
        while let Some(file) = paths.next() {
            if prefetch && ordinal % IMPLEMENTATION_PREFETCH_FILES == 0 {
                self.prefetch_implementation_files(std::iter::once(file).chain(paths.clone()))?;
            }
            ordinal += 1;
            let file_key = path_key(file);
            self.record_implementation(|stats| stats.package_index_files += 1);
            let declarations = match self.file_index_at(file, &file_key) {
                Ok(index) if index.package_name.as_deref() == Some(package.name()) => index,
                Ok(_) => return Ok(None),
                Err(error) if unreadable_candidate_source(&error) => {
                    // Keep readable declarations available in this query.
                    // An incomplete index cannot prove a shared negative lookup.
                    proof = None;
                    continue;
                }
                Err(error) => return Err(error),
            };
            index.push_file(file.to_owned(), &declarations.symbols, cancelled)?;
            if let Some((_, files)) = &mut proof {
                if let Some(file) = self.captured_package_file(file_key) {
                    files.push(file);
                } else {
                    proof = None;
                }
            }
        }
        let index = Arc::new(index);
        if let Some((key, (epoch, files))) = key.zip(proof) {
            let overlay = selection_overlay || files.iter().any(|file| file.overlay.is_some());
            self.shared_disk.remember_captured_package_index(
                epoch,
                key,
                package.directory_and_name().0.to_owned(),
                overlay,
                files,
                index.clone(),
            );
        }
        Ok(Some(index))
    }

    pub(super) fn prefetch_implementation_package(&self, package: &Package) -> bool {
        self.cancelled.is_some()
            && !self
                .workspace
                .is_project_source(package, package.directory_and_name().0)
    }

    pub(super) fn prefetch_implementation_files<'p>(
        &self,
        paths: impl Iterator<Item = &'p Path>,
    ) -> Result<()> {
        let Some(captured) = &self.request_declarations.captured else {
            return Ok(());
        };
        let mut bytes = IMPLEMENTATION_PREFETCH_BYTES;
        for path in paths.take(IMPLEMENTATION_PREFETCH_FILES) {
            check_optional_cancelled(self.cancelled)?;
            let key = path_key(path);
            let Some(probe) = captured.probe_sources.get(&key) else {
                continue;
            };
            let Some(ticket) = probe.read_ticket().filter(|ticket| ticket.is_scanned()) else {
                continue;
            };
            let len = ticket.observation().stamp.revision_parts().1;
            if len <= bytes
                && !self.has_overlay(&key)
                && !captured.files.contains_key(&key)
                && probe.text.strong_count() == 0
                && self.shared_disk.prefetch_implementation_text(path, ticket)
            {
                bytes -= len;
            }
        }
        Ok(())
    }

    fn captured_package_file(&self, key: PathBuf) -> Option<PackageViewFile> {
        if let Some(source) = self.documents.get(&key) {
            return Some(PackageViewFile {
                key,
                overlay: Some((source.open_generation, source.declaration_revision)),
                disk: None,
                fingerprint: source.fingerprint(),
            });
        }
        let ticket = self.observed_implementation_ticket(&key)?;
        Some(PackageViewFile {
            key,
            overlay: None,
            disk: Some((ticket.observation(), ticket.fingerprint())),
            fingerprint: ticket.fingerprint(),
        })
    }

    fn reuse_captured_package_index(
        &mut self,
        key: &LivePackageKey,
        paths: &PackageSources<'_>,
    ) -> Option<Arc<PackageDeclIndex>> {
        let mut captured_files = Vec::new();
        let mut validate =
            |previous: &[PathBuf], proof: &[PackageViewFile]| {
                captured_files.clear();
                previous.len() == paths.len()
                    && proof.len() == paths.len()
                    && previous.iter().zip(paths.iter()).zip(proof).all(
                        |((previous, path), file)| {
                            if previous.as_os_str() != path.as_os_str() && previous != path {
                                return false;
                            }
                            if check_optional_cancelled(self.cancelled).is_err()
                                || self.pending_overlay(&file.key).is_some()
                            {
                                return false;
                            }
                            if let Some(source) = self.documents.get(&file.key) {
                                return file.overlay
                                    == Some((source.open_generation, source.declaration_revision));
                            }
                            if let Some(ticket) = self.observed_implementation_ticket(&file.key) {
                                if file.disk != Some((ticket.observation(), ticket.fingerprint())) {
                                    return false;
                                }
                                if self.request_declarations.captured.as_ref().is_some_and(
                                    |captured| {
                                        captured.track_reused_indexes
                                            && !captured.files.contains_key(&file.key)
                                    },
                                ) {
                                    captured_files.push((
                                        file.key.clone(),
                                        CapturedDeclaration {
                                            declarations: Weak::new(),
                                            text: None,
                                            ticket: Some(ticket.clone()),
                                            fingerprint: ticket.fingerprint(),
                                        },
                                    ));
                                }
                                return true;
                            }
                            let Some(source) = self
                                .captured_implementation_text(&file.key)
                                .as_ref()
                                .and_then(CapturedDeclaration::source_only)
                            else {
                                return false;
                            };
                            let ticket = source.ticket.as_ref().expect("captured source ticket");
                            if file.disk == Some((ticket.observation(), ticket.fingerprint())) {
                                captured_files.push((file.key.clone(), source));
                                return true;
                            }
                            false
                        },
                    )
            };
        let index = self
            .shared_disk
            .validated_captured_package_index(key, &mut validate)
            .or_else(|| self.shared_disk.validated_package_index(key, validate))?;
        if let Some(captured) = &mut self.request_declarations.captured {
            for (key, source) in captured_files {
                captured.files.entry(key).or_insert(source);
            }
        }
        Some(index)
    }

    pub(super) fn indexed_type_location(
        &mut self,
        package: &Package,
        name: &str,
    ) -> Result<Option<(PathBuf, Range)>> {
        let Some(memo) = self.foreground.filter(|_| self.completion.is_none()) else {
            return Ok(None);
        };
        if let PackageLookupFiles::Indexed(index) =
            self.lookup_files(package, Some(PackageLookup::TypeLocation(name)))?
            && let Some((path, range)) = index.type_location(name)
            && let Some(key) = self.live_package_key(package)
            && self
                .shared_disk
                .has_fresh_package_type_locations(&key, memo)
        {
            let key = path_key(path);
            self.check_pending_overlay(&key)?;
            // An overlay can move a declaration without changing the names
            // or signatures which keep the package candidate index valid.
            if !self.documents.contains_key(&key) {
                return Ok(Some((path.to_owned(), range)));
            }
        }
        Ok(None)
    }

    fn package_index_allowed(&self) -> bool {
        package_index::enabled()
            && self.reference_dependencies.is_none()
            && self.owned_reference.is_none()
            && !self.use_captured_disk
            && !self.completion.as_ref().is_some_and(|request| {
                // Keep source selection on the same bytes as the prefilter
                // while this request owns a frozen batch revision.
                !request.prefetched.is_empty()
                    || request.sources.iter().any(|(_, source)| match source {
                        CompletionSource::Declarations(source) => source.is_captured(),
                        CompletionSource::Scanned(text) => text.is_captured(),
                        CompletionSource::Syntax(_) => false,
                    })
            })
    }

    fn live_package_key(&self, package: &Package) -> Option<LivePackageKey> {
        let view = self.package_view.as_ref()?;
        let (directory, _) = package.directory_and_name();
        (!package.load_error
            && !view.changes.affects(package)
            && !view.pending_watches.iter().any(|path| {
                path.parent() == Some(directory) || crate::workspace::is_go_manifest(path)
            })
            && self
                .workspace
                .package(package.id())
                .is_some_and(|installed| std::ptr::eq(installed, package)))
        .then(|| LivePackageKey {
            graph: view.graph,
            id: package.id().to_owned(),
            production: package.ordinary_draft_owner().cloned(),
        })
    }

    fn lookup_snapshot_package_index(
        &mut self,
        package: &Package,
    ) -> Result<Option<Arc<PackageDeclIndex>>> {
        if let Some(cached) = self.package_indexes.get(package.id()) {
            return Ok(cached.clone());
        }
        if let Some(index) = self.validated_package_index(package)? {
            self.package_indexes
                .insert(package.id().to_owned(), Some(index.clone()));
            return Ok(Some(index));
        }

        // Without a matching view, validate the exact cached declarations.
        let cached = self.diagnostic_observations.is_some()
            && self.shared_disk.has_package_index(package.id());
        let epoch = cached.then(|| self.package_index_epoch()).flatten();
        let index = if cached
            && let Some(mut files) =
                self.package_index_files(package, PackageIndexRead::ValidateCached, false)?
        {
            let (key, proof) = self.exact_package_key(package, &mut files, epoch);
            self.shared_disk
                .package_index(
                    key,
                    &files.files,
                    proof,
                    false,
                    self.cancelled.unwrap_or(&UNCANCELLED),
                )?
                .map(|prepared| prepared.index)
        } else {
            None
        };
        self.package_indexes
            .insert(package.id().to_owned(), index.clone());
        Ok(index)
    }

    fn validated_package_index(
        &mut self,
        package: &Package,
    ) -> Result<Option<Arc<PackageDeclIndex>>> {
        let Some(key) = self.live_package_key(package) else {
            return Ok(None);
        };
        let paths = self.files(package);
        let view = self.package_view.as_ref().expect("live view inputs");
        #[cfg(test)]
        let diagnostics = self.diagnostic_observations.is_some();
        let mut fallback_observations = DiagnosticObservations::default();
        let observations = self
            .diagnostic_observations
            .as_mut()
            .unwrap_or(&mut fallback_observations);
        let generation = self.shared_disk.generation();
        let batch = paths.len() >= 8;
        let mut completion_files = Vec::new();
        let mut invalidated_file = None;
        let previous_reads = self
            .completion
            .as_ref()
            .map(|request| &request.disk_reads.files);
        let index = self
            .shared_disk
            .validated_package_index(&key, |selected, proof| {
                selected.iter().map(PathBuf::as_path).eq(paths.iter())
                    && selected.len() == proof.len()
                    && selected.iter().zip(proof).all(|(path, file)| {
                        if check_optional_cancelled(self.cancelled).is_err() {
                            return false;
                        }
                        let overlay = self.documents.get(&file.key).and_then(|source| {
                            source
                                .document_version
                                .map(|_| (source.open_generation, source.declaration_revision))
                        });
                        if overlay != file.overlay
                            || self
                                .pending_documents
                                .is_some_and(|pending| pending.contains_key(&file.key))
                        {
                            return false;
                        }
                        let expected = self
                            .workspace
                            .verified_selection_stamp(&file.key, view.disk_changes.get(&file.key));
                        let previous = previous_reads.and_then(|reads| reads.get(&file.key));
                        let mut observe = || {
                            if let Some(previous) = previous {
                                return Some(previous.observation);
                            }
                            observations
                                .observe(path, generation, batch)
                                .map(|(observation, _)| observation)
                                .or_else(|| FileObservation::read(path).ok())
                        };
                        if let Some((disk, fingerprint)) = file.disk {
                            if expected != Some(disk.stamp) {
                                return false;
                            }
                            // A same-stamp rewrite can invalidate both the
                            // guarded core and the shared package postings.
                            let prepared = if cfg!(windows)
                                && previous_reads.is_some()
                                && previous.is_none()
                            {
                                let prepared = match self.shared_disk.load_cached_core(
                                    path,
                                    &file.key,
                                    Some((disk, generation)),
                                    self.cancelled,
                                ) {
                                    Ok(prepared) => prepared,
                                    Err(_) => return false,
                                };
                                if !self
                                    .shared_disk
                                    .path_is_current_since(&file.key, generation)
                                {
                                    invalidated_file = Some(file.key.clone());
                                    return false;
                                }
                                prepared
                            } else {
                                None
                            };
                            let current = prepared.as_ref().map_or_else(
                                || observe() == Some(disk),
                                |source| {
                                    source.fingerprint == fingerprint
                                        && source
                                            .ticket
                                            .as_ref()
                                            .is_some_and(|ticket| ticket.observation() == disk)
                                },
                            );
                            if current && previous_reads.is_some() {
                                completion_files.push((
                                    file.key.clone(),
                                    disk,
                                    Some(fingerprint),
                                    prepared,
                                ));
                            }
                            return current;
                        }
                        overlay.is_some()
                            && (self.workspace.package_of_file(&file.key).is_none()
                                || expected.is_some_and(|stamp| {
                                    view.selections
                                        .get(&file.key)
                                        .is_some_and(|disk| disk.stamp == stamp)
                                        && observe().is_some_and(|disk| {
                                            if disk.stamp != stamp {
                                                return false;
                                            }
                                            if previous_reads.is_some() {
                                                completion_files.push((
                                                    file.key.clone(),
                                                    disk,
                                                    None,
                                                    None,
                                                ));
                                            }
                                            true
                                        })
                                }))
                    })
            });
        if let Some(key) = invalidated_file {
            self.disk_names.remove(key.as_path());
            self.disk_index.remove(&key);
        }
        check_optional_cancelled(self.cancelled)?;
        let index = index.filter(|_| generation == self.shared_disk.generation());
        if index.is_some()
            && let Some(request) = &mut self.completion
        {
            for (key, observation, fingerprint, prepared) in completion_files {
                if let Some(prepared) = prepared {
                    request.remember_projection(&key, &prepared)?;
                } else {
                    request
                        .disk_reads
                        .observe(&key, observation, fingerprint, None)?;
                }
            }
        }
        #[cfg(test)]
        if diagnostics && let Some(index) = &index {
            package_index::observe_snapshot_index(
                index,
                observations.directories.enumerated_directories(),
            );
        }
        Ok(index)
    }

    fn package_index_files(
        &mut self,
        package: &Package,
        read: PackageIndexRead,
        verify_view: bool,
    ) -> Result<Option<PackageIndexFiles>> {
        let cancelled = self.cancelled.unwrap_or(&UNCANCELLED);
        let (directory, _) = package.directory_and_name();
        let paths = self.files(package);
        // `files` only appends drafts to the installed package selection.
        let mut disk_baseline = paths.len() == package.file_count();
        let observe =
            matches!(read, PackageIndexRead::Ready) || !self.documents.is_empty() || !disk_baseline;
        let mut observations = if observe {
            Vec::with_capacity(paths.len())
        } else {
            Vec::new()
        };
        let batch = paths.len() >= 8;
        let mut files = Vec::with_capacity(paths.len());
        let mut revisions = Vec::with_capacity(paths.len());
        let pending_selection = self.pending_documents.is_some_and(|pending| {
            pending.keys().any(|key| {
                key.parent() == Some(directory) && self.workspace.package_of_file(key).is_none()
            })
        });
        let mut view_files =
            (verify_view && !paths.is_empty() && !package.load_error && !pending_selection)
                .then(|| Vec::with_capacity(paths.len()));
        for path in paths.iter() {
            check_cancelled(cancelled)?;
            let key = path_key(path);
            let Some((declarations, revision, text, fingerprint)) =
                self.package_decl_file(path, &key, read, batch)?
            else {
                return Ok(None);
            };
            let reliable_package = declarations.reliable_package_scope
                && declarations.index.package_name.as_deref() == Some(package.name());
            let mut observed_disk = text
                .as_ref()
                .map(|ticket| (ticket.observation(), ticket.fingerprint()));
            if disk_baseline && revision.overlay.is_some() {
                observed_disk =
                    self.equivalent_disk_declarations(path, &key, &declarations, &revision, read);
                disk_baseline = observed_disk.is_some();
            }
            if observe {
                observations.push(PackageInputObservation {
                    disk: observed_disk,
                    fingerprint,
                });
            }
            if let Some(current) = view_files.as_mut() {
                if reliable_package
                    && let Some(disk) = self.package_file_selection(
                        &key,
                        &declarations,
                        revision.overlay,
                        text.as_ref(),
                    )
                {
                    current.push(PackageViewFile {
                        key: key.clone(),
                        overlay: revision.overlay,
                        disk,
                        fingerprint,
                    });
                } else {
                    view_files = None;
                }
            }
            if !matches!(read, PackageIndexRead::Prepare)
                && (!reliable_package || (verify_view && view_files.is_none()))
            {
                return Ok(None);
            }
            revisions.push((key.clone(), revision));
            files.push(PackageDeclFile {
                path: path.to_owned(),
                key,
                declarations,
            });
        }
        Ok(Some(PackageIndexFiles {
            files,
            revisions,
            view_files,
            disk_baseline,
            observations,
            pending_selection,
        }))
    }

    fn package_index_epoch(&self) -> Option<u64> {
        self.captured_package_epoch
            .unwrap_or_else(|| self.shared_disk.package_view_epoch())
    }

    fn exact_package_key(
        &self,
        package: &Package,
        files: &mut PackageIndexFiles,
        epoch: Option<u64>,
    ) -> (PackageDeclKey, PackageIndexProof) {
        let origin = if files.disk_baseline {
            for (_, revision) in &mut files.revisions {
                revision.overlay = None;
            }
            PackageDeclOrigin::Disk
        } else {
            PackageDeclOrigin::Overlay(self.package_view.as_ref().map(|view| view.graph))
        };
        (
            PackageDeclKey::new(
                self.workspace,
                package,
                &files.files,
                std::mem::take(&mut files.revisions),
                origin,
            ),
            PackageIndexProof {
                epoch: epoch.filter(|_| !files.pending_selection),
                observations: std::mem::take(&mut files.observations),
                verify_for_live_view: false,
            },
        )
    }

    fn equivalent_disk_declarations(
        &self,
        path: &Path,
        key: &Path,
        declarations: &SharedDeclarations,
        revision: &PackageFileRevision,
        read: PackageIndexRead,
    ) -> Option<(FileObservation, u64)> {
        let disk_changes = self
            .package_view
            .as_ref()
            .and_then(|view| view.disk_changes.get(key));
        let stamp = self.workspace.verified_selection_stamp(key, disk_changes)?;
        let view = self.package_view.as_ref()?;
        let selection = declarations.index.package_selection.as_ref()?;
        let baseline = view.selections.get(key)?;
        if baseline.stamp != stamp || !selection.same_file_selection(&baseline.selection) {
            return None;
        }
        let disk = self
            .shared_disk
            .ready_package_declarations(key)
            .ok()
            .flatten()?;
        let ticket = disk.ticket?;
        if ticket.is_captured()
            || ticket.observation().stamp != stamp
            || revision.scalar_elided != disk.declarations.scalar_elided
            || revision.reliable_declarations != disk.declarations.reliable_declarations
            || revision.reliable_package_scope != disk.declarations.reliable_package_scope
        {
            return None;
        }
        let equivalent = match (&declarations.summary, &disk.declarations.summary) {
            (Some(overlay), Some(disk)) => overlay == disk,
            (None, None) => {
                let digest = ticket
                    .source_sha256()
                    .or_else(|| Some(disk.declarations.source_digest(&disk.text.as_ref()?.text)))?;
                DeclarationIdentity::Source(digest) == revision.content
            }
            _ => false,
        };
        // The ready path checks these observations on the package worker
        // together with those of the other files before publishing either index.
        (equivalent
            && (matches!(read, PackageIndexRead::Ready)
                || FileObservation::read(path).ok() == Some(ticket.observation())))
        .then_some((ticket.observation(), ticket.fingerprint()))
    }

    fn package_file_selection(
        &self,
        key: &Path,
        declarations: &SharedDeclarations,
        overlay: Option<(u64, u64)>,
        ticket: Option<&FileReadTicket>,
    ) -> Option<Option<(FileObservation, u64)>> {
        let view = self.package_view.as_ref()?;
        let selection = declarations.index.package_selection.as_ref()?;
        if overlay.is_some() {
            let compatible = if self.workspace.package_of_file(key).is_some() {
                let expected = self
                    .workspace
                    .verified_selection_stamp(key, view.disk_changes.get(key))?;
                let disk = view.selections.get(key)?;
                disk.stamp == expected && selection.same_file_selection(&disk.selection)
            } else {
                !selection.has_build_constraints()
            };
            return compatible.then_some(None);
        }
        let ticket = ticket?;
        let observation = ticket.observation();
        let expected = self
            .workspace
            .verified_selection_stamp(key, view.disk_changes.get(key))?;
        (!ticket.is_captured() && observation.stamp == expected)
            .then_some(Some((observation, ticket.fingerprint())))
    }

    fn package_decl_file(
        &mut self,
        path: &Path,
        key: &Path,
        read: PackageIndexRead,
        batch: bool,
    ) -> Result<
        Option<(
            Arc<SharedDeclarations>,
            PackageFileRevision,
            Option<FileReadTicket>,
            u64,
        )>,
    > {
        let prepare = matches!(read, PackageIndexRead::Prepare);
        if !prepare && self.pending_overlay(key).is_some() {
            return Ok(None);
        }
        if prepare {
            self.check_pending_overlay(key)?;
        }
        let (declarations, overlay, text, ticket, fingerprint) =
            if let Some(source) = self.documents.get(key) {
                let declarations = if prepare {
                    self.indexed_declarations(source)?
                } else if let Some(projected) = source.shared_declarations.get() {
                    projected.clone()
                } else {
                    return Ok(None);
                };
                let overlay = source
                    .document_version
                    .map(|_| (source.open_generation, source.declaration_revision));
                (
                    declarations,
                    overlay,
                    Some(source.text.clone()),
                    None,
                    source.fingerprint(),
                )
            } else {
                let prepared = if prepare {
                    match self.ensure_declarations_in_batch(path, key, batch) {
                        Ok(()) => {}
                        Err(error) if missing_source(&error) => return Ok(None),
                        Err(error) => return Err(error),
                    }
                    self.request_declarations.loaded(key).clone()
                } else if let Some(prepared) = self.request_declarations.get(key) {
                    prepared.as_ref().clone()
                } else {
                    let cached = if matches!(read, PackageIndexRead::Ready) {
                        self.shared_disk.ready_package_declarations(key)?
                    } else {
                        self.shared_disk.cached_declaration_read(path, key, None)
                    };
                    let Some(prepared) = cached else {
                        return Ok(None);
                    };
                    prepared
                };
                (
                    prepared.declarations,
                    None,
                    prepared.text.map(|text| text.text),
                    prepared.ticket,
                    prepared.fingerprint,
                )
            };
        let content = if let Some(summary) = &declarations.summary {
            DeclarationIdentity::Summary(summary.digest())
        } else if let Some(digest) = ticket.as_ref().and_then(FileReadTicket::source_sha256) {
            DeclarationIdentity::Source(digest)
        } else if let Some(text) = text {
            DeclarationIdentity::Source(declarations.source_digest(&text))
        } else {
            return Ok(None);
        };
        let revision = PackageFileRevision {
            overlay,
            scalar_elided: declarations.scalar_elided,
            reliable_declarations: declarations.reliable_declarations,
            reliable_package_scope: declarations.reliable_package_scope,
            content,
        };
        Ok(Some((declarations, revision, ticket, fingerprint)))
    }

    pub(super) fn file_index(&mut self, file: &Path) -> Result<&FileIndex> {
        let key = path_key(file);
        self.file_index_at(file, &key)
    }

    pub(super) fn completion_file_index(
        &mut self,
        file: &Path,
        key: &Path,
    ) -> Result<Arc<FileIndex>> {
        self.check_pending_overlay(key)?;
        if let Some(source) = self.overlay_or_owned(key) {
            return source.declaration_index(self.cancelled.unwrap_or(&UNCANCELLED));
        }
        self.ensure_declarations(file, key)?;
        let prepared = self.request_declarations.loaded(key);
        Ok(Arc::clone(&prepared.declarations.index))
    }

    pub(super) fn lookup_file_index(
        &mut self,
        files: &PackageLookupFiles<'_>,
        ordinal: usize,
        file: &Path,
    ) -> Result<&FileIndex> {
        let _origin = telemetry::declaration_scope(
            telemetry::DeclarationOrigin::TypeOrSymbol,
            matches!(files, PackageLookupFiles::All(_)),
        );
        let key = path_key(file);
        if let (PackageLookupFiles::All(paths), Some(memo)) = (files, self.foreground)
            && self.completion.is_none()
            && self.reference_dependencies.is_none()
            && self.owned_reference.is_none()
            && !self.use_captured_disk
            && self.request_declarations.peek(&key).is_none()
        {
            check_optional_cancelled(self.cancelled)?;
            let reader = BatchReader {
                cache: self.shared_disk,
                documents: self.documents,
                pending_documents: self.pending_documents,
            };
            if let Some(prepared) =
                reader.lookup(paths.iter().skip(ordinal), &key, memo, self.navigation)?
            {
                record(self.navigation, |counts| {
                    counts.declaration_access(false);
                    counts.scanned_files += 1;
                });
                self.request_declarations
                    .insert(key.clone(), Rc::new(prepared));
                return Ok(&self.request_declarations.loaded(&key).declarations.index);
            }
        }
        self.file_index_at(file, &key)
    }

    pub(super) fn lookup_readable_file_index(
        &mut self,
        files: &PackageLookupFiles<'_>,
        ordinal: usize,
        file: &Path,
    ) -> Result<Option<&FileIndex>> {
        let captured = self.use_captured_disk;
        match self.lookup_file_index(files, ordinal, file) {
            Ok(index) => Ok(Some(index)),
            Err(error) if captured && unreadable_candidate_source(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn file_index_at(&mut self, file: &Path, key: &Path) -> Result<&FileIndex> {
        self.check_pending_overlay(key)?;
        if let Some(source) = self.documents.get(key) {
            record(self.navigation, |counts| {
                counts.declaration_access(source.declarations.get().is_some());
            });
            return if let Some(memo) = self.foreground {
                if source.cached_file_index().is_none() {
                    self.shared_disk
                        .source_declarations_foreground(source, memo)?;
                }
                Ok(source.declarations())
            } else if let Some(cancelled) = self.cancelled {
                source.cancellable_declarations(cancelled)
            } else {
                Ok(source.declarations())
            };
        }
        if self
            .owned_reference
            .as_ref()
            .is_some_and(|(origin, _)| *origin == key)
        {
            return Ok(self.owned_reference.as_ref().unwrap().1.declarations());
        }
        self.ensure_declarations(file, key)?;
        Ok(&self.request_declarations.loaded(key).declarations.index)
    }

    pub(super) fn trace(&self) -> Option<&Trace> {
        self.completion.as_ref()?.trace.as_ref()
    }

    fn overlay_or_owned(&self, key: &Path) -> Option<&IndexedSource> {
        self.documents.get(key).or_else(|| {
            let (origin, source) = self.owned_reference.as_ref()?;
            (*origin == key).then_some(source)
        })
    }

    pub(super) fn content_identity(&self, key: &Path) -> Option<ContentIdentity> {
        self.documents
            .get(key)
            .and_then(|source| source.document_version)
            .map(ContentIdentity::Buffer)
            .or_else(|| {
                self.request_declarations
                    .peek(key)
                    .map(|index| ContentIdentity::Disk(index.fingerprint))
            })
            .or_else(|| {
                self.disk_index
                    .get(key)
                    .map(|index| ContentIdentity::Disk(index.fingerprint))
            })
    }

    /// Read the same captured bytes and register the same delivery guards as
    /// a declaration load, without publishing a partial declaration product.
    pub(super) fn completion_slice_text(
        &mut self,
        path: &Path,
        key: &Path,
        project: bool,
    ) -> Result<Result<NavigationText, telemetry::ExportRoute>> {
        use telemetry::ExportRoute as Route;
        if self.has_overlay(key) || self.overlay_or_owned(key).is_some() {
            return Ok(Err(Route::Overlay));
        }
        let Some(request) = &self.completion else {
            return Ok(Err(Route::UnverifiedText));
        };
        let size = request
            .scanned_source(key)
            .map(|text| text.text.len() as u64)
            .or_else(|| {
                self.disk_names
                    .get(key)
                    .map(|file| file.stamp().revision_parts().1)
            });
        if size.is_some_and(|len| !self.shared_disk.use_export_slices(len)) {
            return Ok(Err(Route::SmallFile));
        }
        if self.request_declarations.peek(key).is_some()
            || self.restore_completion_declarations(path, key)?
        {
            return Ok(Err(Route::CachedIndex));
        }
        if let Some(prepared) = self.cached_declaration_source(path, key)? {
            self.remember_declarations(key.to_owned(), prepared)?;
            return Ok(Err(Route::CachedIndex));
        }
        let text = self.completion_text(path, key, false, project)?;
        if !self.shared_disk.use_export_slices(text.text.len() as u64) {
            return Ok(Err(Route::SmallFile));
        }
        let Some(ticket) = &text.read_ticket else {
            return Ok(Err(Route::UnverifiedText));
        };
        if !self.shared_disk.ticket_path_is_current(ticket)
            || !self.completion.as_mut().unwrap().validates_completion_text(
                self.shared_disk,
                path,
                key,
                &text,
            )
        {
            return Err(StaleCompletion.into());
        }
        if self.shared_disk.cached_declarations(&text).is_some() {
            return Ok(Err(Route::CachedIndex));
        }
        Ok(Ok(text))
    }

    fn completion_text(
        &mut self,
        path: &Path,
        key: &Path,
        prefilter: bool,
        project: bool,
    ) -> Result<NavigationText> {
        check_optional_cancelled(self.cancelled)?;
        if let Some(text) = self.completion.as_mut().and_then(|request| {
            request
                .prefetched
                .remove(key)
                .or_else(|| request.take_scanned_text(key))
        }) {
            if let Some(trace) = self.trace() {
                trace.text_handoff();
            }
            // This request still owns its captured bytes if the path turns over.
            if text
                .read_ticket
                .as_ref()
                .is_some_and(FileReadTicket::is_scanned)
            {
                let _ = self.shared_disk.promote_scan_read(path, &text);
            }
            if let Some(request) = &mut self.completion {
                request.remember_text(key, &text)?;
            }
            return Ok(text);
        }
        if let Some(text) = self
            .completion
            .as_ref()
            .and_then(|request| request.projected_text(key))
        {
            return Ok(text);
        }
        let (text, produced) =
            self.shared_disk
                .read_with_status(path, self.cancelled, self.navigation)?;
        if produced && let Some(trace) = self.trace() {
            trace.read(key, prefilter, project, self.disk_index.contains_key(key));
        }
        if let Some(request) = &mut self.completion {
            request.remember_text(key, &text)?;
        }
        Ok(text)
    }

    pub(super) fn listed_completion_observation(&mut self, path: &Path) -> Option<FileObservation> {
        self.completion.as_mut()?.disk_observations.listed(path)
    }

    pub(super) fn completion_export_names(
        &mut self,
        path: &Path,
        key: &Path,
    ) -> Result<ExportNamesRead> {
        check_optional_cancelled(self.cancelled)?;
        if self.pending_overlay(key).is_some() {
            return Ok(ExportNamesRead::Unknown);
        }
        if let Some(source) = self.overlay_or_owned(key) {
            let index = source.cancellable_declarations(self.cancelled.unwrap_or(&UNCANCELLED))?;
            return Ok(index
                .export_names
                .clone()
                .map_or(ExportNamesRead::Unknown, ExportNamesRead::Verified));
        }
        let Some(request) = &mut self.completion else {
            return Ok(ExportNamesRead::Unknown);
        };
        let file_names = self.disk_names.get(key);
        if let Some(file) = file_names {
            // The request already captured this watch generation; it must
            // still hold when the response (including negative hits) is sent.
            if let Some(sdk) = &mut request.sdk_watch
                && let Some(names) = file.watched_exports(sdk.generation)
            {
                sdk.trusted_names = true;
                return Ok(ExportNamesRead::Verified(names));
            }
            if let Some(ticket) = file.scan_ticket()
                && let Some(names) = file.complete_exports()
                && self.shared_disk.completion_exports_are_current(
                    path,
                    key,
                    ticket,
                    &mut request.scan_validation,
                )
            {
                request.disk_reads.observe_ticket(key, ticket)?;
                return Ok(ExportNamesRead::Verified(names));
            }
        }
        let indexed = self
            .request_declarations
            .peek(key)
            .and_then(|entry| {
                Some((
                    entry.declarations.index.export_names.clone()?,
                    entry.ticket.clone()?,
                ))
            })
            .or_else(|| self.shared_disk.retained_completion_exports(key))
            .or_else(|| {
                let disk = self.disk_index.get(key)?;
                let index = disk.declarations.upgrade()?;
                Some((
                    index.export_names.clone()?,
                    disk.text.as_ref()?.read_ticket()?.clone(),
                ))
            });
        if let Some((names, ticket)) = indexed
            && self.shared_disk.completion_exports_are_current(
                path,
                key,
                &ticket,
                &mut request.scan_validation,
            )
        {
            request.disk_reads.observe_ticket(key, &ticket)?;
            return Ok(ExportNamesRead::Verified(names));
        }
        if let Some(names) = self.shared_disk.load_completion_stub_exports(
            path,
            key,
            &mut request.scan_validation,
            self.cancelled,
        )? {
            return Ok(ExportNamesRead::Verified(names));
        }
        Ok(ExportNamesRead::Unknown)
    }

    pub(super) fn cached_completion_names(
        &mut self,
        path: &Path,
        key: &Path,
    ) -> Option<&FileNames> {
        let names = self.disk_names.get(key)?;
        let Some(request) = &mut self.completion else {
            return names
                .scan_ticket()
                .map_or_else(
                    || names.matches_disk(path),
                    |ticket| self.shared_disk.validates_scan_ticket(path, ticket),
                )
                .then_some(names);
        };
        if request.disk_reads.files.get(key).is_some_and(|saved| {
            names.matches_observation(Some(saved.observation))
                && saved
                    .fingerprint
                    .is_none_or(|fingerprint| fingerprint == names.fingerprint())
        }) {
            return Some(names);
        }
        if let Some(ticket) = names.scan_ticket() {
            return self
                .shared_disk
                .validates_completion_scan(path, key, ticket, &mut request.scan_validation)
                .then_some(names);
        }
        if let Some(sdk) = &mut request.sdk_watch
            && names.sdk_generation == Some(sdk.generation)
        {
            sdk.trusted_names = true;
            return Some(names);
        }
        names
            .matches_observation(request.disk_observations.observe(path))
            .then_some(names)
    }

    pub(super) fn track_sdk_name_prune(&mut self, path: &Path, key: &Path) {
        let (Some(request), Some(names)) = (&mut self.completion, self.disk_names.get(key)) else {
            return;
        };
        if request
            .sdk_watch
            .as_ref()
            .is_some_and(|sdk| names.sdk_generation == Some(sdk.generation))
        {
            return;
        }
        // The lexical fallback can use legacy directory observations, but
        // they do not promote a cached name to the current watch generation.
        if let Some(observed) = names.disk_observation() {
            request
                .sdk_name_observations
                .entry(path.to_owned())
                .or_insert(observed);
        }
    }

    pub(super) fn completion_cached_text_is_current(
        &mut self,
        path: &Path,
        key: &Path,
        text: &CachedNavigationText,
    ) -> bool {
        if let Some(request) = &mut self.completion
            && let Some(ticket) = text
                .read_ticket()
                .filter(|ticket| ticket.source_sha256().is_some())
        {
            return self.shared_disk.validates_completion_scan(
                path,
                key,
                ticket,
                &mut request.scan_validation,
            );
        }
        text.is_current(path, self.shared_disk)
    }

    pub(super) fn type_details(
        &mut self,
        package: &Package,
        name: &str,
        project: bool,
    ) -> Result<Option<(PathBuf, TypeDetails)>> {
        check_optional_cancelled(self.cancelled)?;
        if let Some(cached) = self
            .diagnostic_types
            .as_ref()
            .and_then(|types| types.get(package.id())?.get(name))
        {
            return Ok(cached.clone());
        }
        if let Some(request) = &mut self.completion
            && let Some(cached) = request
                .types
                .get(package.id())
                .and_then(|types| types.get(name))
        {
            if let Some(trace) = &request.trace {
                trace.type_location_hit();
            }
            request.incomplete_type_lookups += u64::from(!cached.complete);
            return Ok(cached.value.clone());
        }
        if self.reference_dependencies.is_some() {
            return self.find_reference_index(package, PackageLookup::Type(name), |index| {
                index.symbols.type_details(name).cloned()
            });
        }
        let mut result = None;
        let completion = self.completion.is_some();
        let mut complete = !package.load_error;
        let lookup = PackageLookup::Type(name);
        let files = self.lookup_files(package, Some(lookup))?;
        let mut scan = self.begin_completion_package_scan(package, &files);
        for (ordinal, file) in files.iter(lookup).enumerate() {
            let index = if self.completion.is_some() && !package.load_error {
                let _origin = telemetry::declaration_scope(
                    telemetry::DeclarationOrigin::TypeOrSymbol,
                    matches!(files, PackageLookupFiles::All(_)),
                );
                self.filtered_index(file, project, |names| names.may_declare_type(name))?
            } else {
                self.lookup_readable_file_index(&files, ordinal, file)?
            };
            let details = index
                .and_then(|index| index.symbols.type_details(name))
                .cloned();
            if completion {
                complete = complete && self.completion_symbol_file_is_proven(file);
            }
            self.scan_completion_package_file(&mut scan, file)?;
            if let Some(details) = details {
                result = Some((file.to_owned(), details));
                break;
            }
        }
        self.finish_completion_package_scan(scan);
        if let Some(request) = &mut self.completion {
            request.incomplete_type_lookups += u64::from(!complete);
            request
                .types
                .entry(package.id().to_owned())
                .or_default()
                .insert(
                    name.to_owned(),
                    CompletionTypeDetails {
                        value: result.clone(),
                        complete,
                    },
                );
        }
        if let Some(types) = &mut self.diagnostic_types {
            types
                .entry(package.id().to_owned())
                .or_default()
                .insert(name.to_owned(), result.clone());
        }
        Ok(result)
    }

    pub(super) fn incomplete_type_lookups(&self) -> u64 {
        self.completion
            .as_ref()
            .map_or(0, |request| request.incomplete_type_lookups)
    }

    pub(super) fn filtered_index(
        &mut self,
        file: &Path,
        project: bool,
        mut accepts: impl FnMut(&FileNames) -> bool,
    ) -> Result<Option<&FileIndex>> {
        let key = path_key(file);
        self.check_pending_overlay(&key)?;
        if self.overlay_or_owned(&key).is_some() || self.request_declarations.peek(&key).is_some() {
            return self.file_index_at(file, &key).map(Some);
        }
        if self.restore_completion_declarations(file, &key)? {
            return self.file_index_at(file, &key).map(Some);
        }
        if let Some(prepared) = self.cached_declaration_source(file, &key)? {
            self.remember_declarations(key.clone(), prepared)?;
            return self.file_index_at(file, &key).map(Some);
        }
        if let Some(names) = self.cached_completion_names(file, &key) {
            let matches = accepts(names);
            if matches {
                check_optional_cancelled(self.cancelled)?;
                return self.file_index_at(file, &key).map(Some);
            }
            // A positive lexical match only selects the actual declaration
            // read. The prefilter is itself evidence when it excludes a file.
            let ticket = names.scan_ticket().cloned();
            let observation = names.disk_observation();
            let fingerprint = names.fingerprint();
            check_optional_cancelled(self.cancelled)?;
            if let Some(request) = &mut self.completion {
                if let Some(ticket) = &ticket {
                    request.disk_reads.observe_ticket(&key, ticket)?;
                } else if let Some(observation) = observation {
                    request
                        .disk_reads
                        .observe(&key, observation, Some(fingerprint), None)?;
                }
                if let Some(file) = request.disk_reads.files.get_mut(&key) {
                    file.verified_name_absence = true;
                }
            }
            return Ok(None);
        }
        let text = self.completion_text(file, &key, true, project)?;
        if let Some(names) = FileNames::from_read(&text, self.cancelled)? {
            let matches = accepts(&names);
            check_optional_cancelled(self.cancelled)?;
            self.disk_names.insert(Arc::from(key.as_path()), names);
            if !matches {
                if let Some(file) = self
                    .completion
                    .as_mut()
                    .and_then(|request| request.disk_reads.files.get_mut(&key))
                {
                    file.verified_name_absence = true;
                }
                return Ok(None);
            }
        }
        let prepared = self.load_declarations_for(file, Some(text))?;
        self.remember_declarations(key.clone(), prepared)?;
        self.file_index_at(file, &key).map(Some)
    }

    pub(super) fn find_reference_index<T>(
        &mut self,
        package: &Package,
        kind: PackageLookup<&str>,
        lookup: impl Fn(&FileIndex) -> Option<T>,
    ) -> Result<Option<(PathBuf, T)>> {
        use super::references::ReferencePackageMatch;

        let observations = self
            .reference_dependencies
            .expect("reference resolver")
            .observations;
        // Recovery declarations in a worker's own malformed file may differ from
        // the disk declaration projection used by workers resolving other files.
        if package.load_error
            || self
                .owned_reference
                .as_ref()
                .is_some_and(|(_, source)| source.tree.root_node().has_error())
        {
            return self.scan_reference_index(package, kind.spelling(), lookup);
        }
        let entry = observations.package_lookup(package, kind);
        let mut cached = entry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        check_optional_cancelled(self.cancelled)?;
        match &*cached {
            ReferencePackageMatch::Pending => {
                let result = self.scan_reference_index(package, kind.spelling(), lookup)?;
                *cached = match &result {
                    Some((file, _)) => ReferencePackageMatch::Found(file.clone()),
                    None => ReferencePackageMatch::Missing,
                };
                Ok(result)
            }
            ReferencePackageMatch::Missing => {
                record(self.navigation, |counts| {
                    counts.reference_package_lookup_hits += 1
                });
                Ok(None)
            }
            ReferencePackageMatch::Found(file) => {
                record(self.navigation, |counts| {
                    counts.reference_package_lookup_hits += 1
                });
                let file = file.clone();
                drop(cached);
                let key = path_key(&file);
                let value = lookup(self.file_index_at(&file, &key)?);
                if value.is_none() {
                    observations.mark_changed(&key);
                }
                Ok(value.map(|value| (file, value)))
            }
        }
    }

    fn scan_reference_index<T>(
        &mut self,
        package: &Package,
        spelling: &str,
        lookup: impl Fn(&FileIndex) -> Option<T>,
    ) -> Result<Option<(PathBuf, T)>> {
        const DEPENDENCY_BATCH_SIZE: usize = 16;
        let dependencies = self.reference_dependencies.expect("reference resolver");
        let files = self.files(package);
        let mut files = files.iter();
        while let Some(file) = files.next() {
            let key = path_key(file);
            match self.reference_input(file, &key, spelling, dependencies)? {
                ReferenceInput::Indexed => {
                    if let Some(value) = lookup(self.file_index_at(file, &key)?) {
                        return Ok(Some((file.to_owned(), value)));
                    }
                }
                ReferenceInput::Declarations(declarations) => {
                    if let Some(value) = lookup(&declarations.index) {
                        return Ok(Some((file.to_owned(), value)));
                    }
                }
                ReferenceInput::Absent => {}
                ReferenceInput::Cold(text) => {
                    let mut batch = vec![(file, key, ReferenceInput::Cold(text))];
                    for file in files.by_ref().take(DEPENDENCY_BATCH_SIZE - 1) {
                        let key = path_key(file);
                        let input = self.reference_input(file, &key, spelling, dependencies);
                        batch.push((file, key, input?));
                    }
                    let cold: Vec<_> = batch
                        .iter()
                        .filter_map(|(file, _, input)| match input {
                            ReferenceInput::Cold(text) => Some(((*file).to_owned(), text.clone())),
                            _ => None,
                        })
                        .collect();
                    let mut loaded = dependencies
                        .load(cold, spelling, self.navigation)?
                        .into_iter();
                    // Resolve in package file order even when loads complete out of order.
                    for (file, key, input) in batch {
                        match input {
                            ReferenceInput::Absent => continue,
                            ReferenceInput::Declarations(declarations) => {
                                if let Some(value) = lookup(&declarations.index) {
                                    return Ok(Some((file.to_owned(), value)));
                                }
                                continue;
                            }
                            ReferenceInput::Indexed => {}
                            ReferenceInput::Cold(_) => {
                                let result = match loaded.next().expect("cold reference dependency")
                                {
                                    Ok(result) => result,
                                    Err(error) if unreadable_candidate_source(&error) => continue,
                                    Err(error) => return Err(error),
                                };
                                match result {
                                    DependencySource::Ready(source) => {
                                        dependencies
                                            .observations
                                            .remember_declarations(&key, &source);
                                        self.remember_declarations(key.clone(), source)?;
                                    }
                                    DependencySource::Absent(text) => {
                                        dependencies.observations.remember(&key, Some(&text));
                                        continue;
                                    }
                                }
                            }
                        }
                        if let Some(value) = lookup(self.file_index_at(file, &key)?) {
                            return Ok(Some((file.to_owned(), value)));
                        }
                    }
                }
            }
        }
        Ok(None)
    }

    fn reference_input(
        &mut self,
        file: &Path,
        key: &Path,
        spelling: &str,
        dependencies: &ReferenceDependencies<'_>,
    ) -> Result<ReferenceInput> {
        check_cancelled(dependencies.cancelled)?;
        record(self.navigation, |counts| {
            counts.reference_package_file_visits += 1
        });
        if self.overlay_or_owned(key).is_some() || self.request_declarations.peek(key).is_some() {
            return Ok(ReferenceInput::Indexed);
        }
        let Some(text) = dependencies
            .observations
            .cached_text(self.shared_disk, file, key)
        else {
            return Ok(ReferenceInput::Cold(None));
        };
        if text.read_ticket.is_none() {
            record(self.navigation, |counts| {
                counts.reference_fingerprint_recomputes += 1
            });
        }
        if let Some(declarations) = self.shared_disk.cached_declarations(&text) {
            record(self.navigation, |counts| counts.text_hits += 1);
            record(self.navigation, |counts| counts.declaration_access(true));
            return Ok(ReferenceInput::Declarations(declarations));
        }
        if self
            .shared_disk
            .cached_reference_identifiers(&text)
            .and_then(|names| names.offsets(spelling).map(<[_]>::is_empty))
            == Some(true)
            || !super::references::contains_spelling(&text.text, spelling, dependencies.cancelled)?
        {
            record(self.navigation, |counts| counts.text_hits += 1);
            return Ok(ReferenceInput::Absent);
        }
        Ok(ReferenceInput::Cold(Some(text)))
    }

    pub(super) fn find(
        &mut self,
        package: &Package,
        spelling: &str,
        lookup: impl Fn(&FileIndex) -> Option<Range>,
    ) -> Result<Option<(PathBuf, Range)>> {
        let candidates = PackageLookup::Symbol(spelling, None);
        if self.reference_dependencies.is_some() {
            return self.find_reference_index(package, candidates, lookup);
        }
        let files = self.lookup_files(package, Some(candidates))?;
        let mut scan = self.begin_completion_package_scan(package, &files);
        for (ordinal, file) in files.iter(candidates).enumerate() {
            let range = self
                .lookup_readable_file_index(&files, ordinal, file)?
                .and_then(&lookup);
            self.scan_completion_package_file(&mut scan, file)?;
            if let Some(range) = range {
                self.finish_completion_package_scan(scan);
                return Ok(Some((file.to_owned(), range)));
            }
        }
        self.finish_completion_package_scan(scan);
        Ok(None)
    }

    pub(super) fn find_dot_import(
        &mut self,
        workspace: &Workspace,
        from: &Package,
        imports: &[Import],
        name: &str,
    ) -> Result<Option<(PathBuf, Range)>> {
        let mut found = None;
        for import in imports
            .iter()
            .filter(|import| import.alias.as_deref() == Some("."))
        {
            check_optional_cancelled(self.cancelled)?;
            if let Some(package) = workspace.resolve_import(from, &import.path)
                && let Some(location) = self.find(package, name, |index| {
                    index.symbols.declaration(name).map(|symbol| symbol.range)
                })?
            {
                if found.is_some() {
                    return Ok(None);
                }
                found = Some(location);
            }
        }
        Ok(found)
    }
}

#[derive(Eq, Hash, PartialEq)]
pub(super) enum ContentIdentity {
    Buffer(i32),
    Disk(u64),
}

pub(super) fn missing_source(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
}

pub(super) fn unreadable_candidate_source(error: &anyhow::Error) -> bool {
    error.downcast_ref::<io::Error>().is_some_and(|error| {
        matches!(
            error.kind(),
            io::ErrorKind::NotFound
                | io::ErrorKind::PermissionDenied
                | io::ErrorKind::InvalidData
                | io::ErrorKind::IsADirectory
                | io::ErrorKind::NotADirectory
                | io::ErrorKind::WouldBlock
        ) || (cfg!(windows) && matches!(error.raw_os_error(), Some(32 | 33)))
    })
}

impl IndexReader<'_> {
    pub(super) fn presentation_source(
        &mut self,
        path: &Path,
    ) -> Result<Option<Arc<SharedPresentation>>> {
        let key = path_key(path);
        self.check_pending_overlay(&key)?;
        let syntax = self.documents.get(&key).or_else(|| {
            let (origin, source) = self.owned_reference.as_ref()?;
            (*origin == key).then_some(source.as_ref())
        });
        if let Some(source) = syntax {
            if let Some(request) = &mut self.completion {
                let revision = PresentationRevision::Overlay(
                    source.open_generation,
                    source.content_revision,
                    source.syntax_revision,
                );
                if let Some((saved, display)) = request.presentations.get(&key)
                    && saved.matches(&revision)
                {
                    presentation_memo(PresentationMemo::Hit);
                    return Ok(Some(display.clone()));
                }
                presentation_memo(PresentationMemo::Miss);
                let display =
                    self.shared_disk
                        .source_presentation(source, self.parser, self.cancelled)?;
                request.remember_presentation(&key, revision, display.clone());
                return Ok(Some(display));
            }
            return match self.foreground {
                Some(memo) => self
                    .shared_disk
                    .source_presentation_foreground(source, memo),
                None => self
                    .shared_disk
                    .source_presentation(source, self.parser, self.cancelled),
            }
            .map(Some);
        }

        match self.ensure_declarations(path, &key) {
            Ok(()) => {}
            Err(error) if missing_source(&error) => return Ok(None),
            Err(error) => return Err(error),
        }
        let prepared = self.request_declarations.loaded(&key).clone();
        if !self.use_captured_disk
            && prepared.text.is_none()
            && let Some(ticket) = prepared.ticket.as_ref()
            && let Some(display) =
                self.shared_disk
                    .stub_presentation(path, ticket, self.foreground, self.cancelled)?
        {
            return Ok(Some(display));
        }
        let mut text = self.text_for_declarations(path, &key)?;
        if let Some(memo) = self.foreground {
            return self
                .shared_disk
                .presentation_foreground(path, &text, memo)
                .map(Some);
        }
        if let Some(request) = &mut self.completion {
            return request
                .disk_presentation(self.shared_disk, path, &key, text, |text| {
                    if let Some(ticket) = &prepared.ticket {
                        self.shared_disk
                            .attach_presentation_proof(path, text, ticket)?;
                    }
                    self.shared_disk
                        .recover_presentation_proof(path, text, self.cancelled)?;
                    self.shared_disk
                        .presentation_snapshot(self.parser, path, text, self.cancelled)
                })
                .map(Some);
        }
        if let Some(ticket) = &prepared.ticket {
            self.shared_disk
                .attach_presentation_proof(path, &mut text, ticket)?;
        }
        let display =
            self.shared_disk
                .presentation_snapshot(self.parser, path, &text, self.cancelled)?;
        if !text.is_captured() && !self.shared_disk.validates_read(path, &text) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "Go source changed").into());
        }
        Ok(Some(display))
    }

    fn captured_implementation_text(&self, key: &Path) -> Option<NavigationText> {
        if !self.use_captured_disk {
            return None;
        }
        let captured = self.request_declarations.captured.as_ref();
        let exact = |text: NavigationText| {
            let ticket = text.read_ticket.as_ref()?;
            self.check_captured_revision(key, ticket.fingerprint(), Some(ticket))
                .ok()?;
            Some(text.capture())
        };
        self.request_declarations
            .peek(key)
            .and_then(|source| source.text.clone())
            .and_then(exact)
            .or_else(|| {
                [
                    captured.and_then(|read| read.files.get(key)?.text.as_ref()),
                    captured.and_then(|read| read.probe_sources.get(key)),
                    self.navigation_texts.get(key),
                ]
                .into_iter()
                .flatten()
                .filter_map(CachedNavigationText::upgrade)
                .find_map(exact)
            })
            .or_else(|| {
                // An earlier exact query can have admitted the same revision
                // after the probe's weak text reference expired.
                let ticket = self.observed_implementation_ticket(key)?;
                self.shared_disk
                    .cached_read_observed(key, ticket.observation(), None)
                    .and_then(exact)
            })
    }

    fn cached_declaration_source(
        &mut self,
        path: &Path,
        key: &Path,
    ) -> Result<Option<PreparedDeclarations>> {
        if self
            .completion
            .as_ref()
            .is_some_and(|request| request.has_scanned_source(key))
        {
            return Ok(None);
        }
        if !self.use_captured_disk && self.reference_dependencies.is_none() {
            let generation = self.shared_disk.generation();
            if let Some(prepared) =
                self.shared_disk
                    .load_cached_core(path, key, None, self.cancelled)?
            {
                return Ok(Some(prepared));
            }
            if self.completion.is_some() && !self.shared_disk.path_is_current_since(key, generation)
            {
                // A guarded core probe can disprove a metadata-only match,
                // for example after a rewrite that restored the timestamp.
                self.disk_names.remove(key);
                self.disk_index.remove(key);
            }
        }
        let Some(index) = self.disk_index.get(key) else {
            return Ok(None);
        };
        let Some(mut text) = index.text.as_ref().and_then(CachedNavigationText::upgrade) else {
            return Ok(None);
        };
        let fingerprint = index.fingerprint;
        self.record_implementation(|stats| stats.declaration_metadata_validations += 1);
        let accepted = self
            .completion
            .as_ref()
            .is_some_and(|request| request.disk_reads.accepts_live_text(key, &text));
        if !accepted && !self.shared_disk.validates_read(path, &text) {
            return Ok(None);
        }
        if self.completion.is_some()
            && !self
                .shared_disk
                .renew_completion_text_ticket(path, &mut text, self.cancelled)?
        {
            return Ok(None);
        }
        Ok(self
            .shared_disk
            .cached_declarations(&text)
            .map(|declarations| {
                PreparedDeclarations::from_text(path, declarations, text, fingerprint)
            }))
    }

    fn load_declarations_for(
        &mut self,
        file: &Path,
        text: Option<NavigationText>,
    ) -> Result<PreparedDeclarations> {
        let phase = self.trace().map(|trace| trace.phase("file_index"));
        let started = telemetry::completion_stats_active().then(Instant::now);
        let result = match text {
            Some(text) if text.is_captured() => self.shared_disk.declarations_snapshot(
                self.parser,
                file,
                text,
                self.cancelled,
                self.navigation,
            ),
            text => self.shared_disk.load_declarations(
                self.parser,
                file,
                text,
                self.cancelled,
                self.navigation,
            ),
        };
        drop(phase);
        if let Some(started) = started {
            telemetry::declaration_load(started);
        }
        result
    }

    fn load_implementation_declarations(
        &mut self,
        file: &Path,
        key: &Path,
        observed: &FileReadTicket,
    ) -> Result<PreparedDeclarations> {
        let probe = self.navigation;
        if (!observed.is_scanned() || self.shared_disk.has_pending_or_ready_file_stub(key))
            && let Some(stub) = self.shared_disk.load_file_stub(file, probe)?
        {
            return Ok(stub);
        }
        let (text, _) = self
            .shared_disk
            .read_for_prefilter(
                file,
                key,
                observed.observation(),
                self.cancelled,
                None,
                TextAdmission::Interactive,
            )?
            .ok_or_else(|| super::StaleImplementation::at_file(key))?;
        let ticket = text
            .read_ticket
            .as_ref()
            .expect("shared text has a read ticket");
        self.check_captured_revision(key, ticket.fingerprint(), Some(ticket))?;

        let prepared = self.shared_disk.implementation_declarations_snapshot(
            self.parser,
            file,
            text.clone().capture(),
            self.cancelled,
            probe,
            true,
        )?;
        if prepared.produced {
            // The captured projection can be used after a change. The Stub
            // writer separately checks the original live ticket and text.
            let source = PreparedDeclarations::from_text(
                file,
                prepared.declarations.clone(),
                text,
                prepared.fingerprint,
            );
            self.shared_disk.enqueue_file_stub(&source);
        }
        Ok(prepared)
    }

    fn ensure_declarations(&mut self, file: &Path, key: &Path) -> Result<()> {
        self.ensure_declarations_in_batch(file, key, false)
    }

    fn ensure_declarations_in_batch(&mut self, file: &Path, key: &Path, batch: bool) -> Result<()> {
        if let Some(cancelled) = self.cancelled {
            check_cancelled(cancelled)?;
        }
        let mut cached = self.request_declarations.get(key).is_some();
        if cached
            && let Some(request) = &mut self.completion
            && let Some(ticket) = request
                .scanned_source(key)
                .and_then(|text| text.read_ticket.clone())
        {
            request.disk_reads.observe_ticket(key, &ticket)?;
            cached = ticket.is_captured() == self.request_declarations.loaded(key).is_captured();
        }
        record(self.navigation, |counts| counts.declaration_access(cached));
        if cached {
            self.record_implementation(|stats| stats.declaration_workset_hits += 1);
            return Ok(());
        }
        if let Some(captured) = &mut self.request_declarations.captured
            && let Some(source) = captured.files.get(key).and_then(|read| read.prepared(file))
        {
            captured.stats.captured_declaration_hits += 1;
            self.request_declarations
                .insert(key.to_owned(), Rc::new(source));
            return Ok(());
        }
        if let Some(observations) = &mut self.diagnostic_observations {
            let observed = observations.observe(file, self.shared_disk.generation(), batch);
            if let Some(prepared) = self
                .shared_disk
                .cached_declaration_read(file, key, observed)
            {
                self.request_declarations
                    .insert(key.to_owned(), Rc::new(prepared));
                return Ok(());
            }
        }
        let loaded = self.index_navigation_file(file, key);
        if loaded.as_ref().is_err_and(unreadable_candidate_source) {
            self.skip_implementation_source();
        }
        loaded
    }

    fn index_navigation_file(&mut self, file: &Path, key: &Path) -> Result<()> {
        let started = self.implementation_parse_time.map(|_| Instant::now());
        let probe = self.navigation;
        record(probe, |counts| counts.scanned_files += 1);
        if let Some(memo) = self.foreground {
            let prepared = self
                .shared_disk
                .load_declarations_foreground(file, memo, probe)?;
            self.request_declarations
                .insert(key.to_owned(), Rc::new(prepared));
            return Ok(());
        }
        if self.restore_completion_declarations(file, key)? {
            return Ok(());
        }
        let captured = self.captured_implementation_text(key).or_else(|| {
            self.reference_dependencies?
                .observations
                .cached_text(self.shared_disk, file, key)
        });
        let prepared = if let Some(text) = captured {
            // Candidate discovery and exact matching use the same bytes.
            if let Some(ticket) = text
                .read_ticket
                .as_ref()
                .filter(|ticket| ticket.is_captured())
                && let Some(declarations) = self
                    .shared_disk
                    .captured_large_declarations(ticket, &text.text)
            {
                let fingerprint = ticket.fingerprint();
                self.record_implementation(|stats| stats.shared_large_declaration_reuses += 1);
                Ok(PreparedDeclarations::from_text(
                    file,
                    declarations,
                    text,
                    fingerprint,
                ))
            } else if self.use_captured_disk {
                let stub_checked = self
                    .request_declarations
                    .captured
                    .as_ref()
                    .and_then(|captured| captured.probe_sources.get(key))
                    .is_some_and(|proof| proof.text.strong_count() != 0);
                self.shared_disk.implementation_declarations_snapshot(
                    self.parser,
                    file,
                    text,
                    self.cancelled,
                    probe,
                    stub_checked,
                )
            } else {
                self.shared_disk.declarations_snapshot(
                    self.parser,
                    file,
                    text,
                    self.cancelled,
                    probe,
                )
            }
        } else if let Some(cached) = self.cached_declaration_source(file, key)? {
            Ok(cached)
        } else if let Some(observed) = self.observed_implementation_ticket(key).cloned() {
            self.load_implementation_declarations(file, key, &observed)
        } else {
            let text = if self.completion.is_some() {
                Some(self.completion_text(file, key, false, false)?)
            } else {
                self.cached_navigation_text(key)
            };
            self.load_declarations_for(file, text)
        };
        let prepared = self.require_captured_source(key, prepared)?;
        if let Some(dependencies) = self.reference_dependencies {
            dependencies
                .observations
                .remember_declarations(key, &prepared);
        }
        self.check_captured_revision(key, prepared.fingerprint, prepared.ticket.as_ref())?;
        self.remember_declarations(key.to_owned(), prepared)?;
        if let Some(started) = started {
            *self.implementation_parse_time.as_mut().unwrap() += started.elapsed();
        }
        Ok(())
    }

    fn restore_completion_declarations(&mut self, file: &Path, key: &Path) -> Result<bool> {
        let Some(request) = &mut self.completion else {
            return Ok(false);
        };
        check_optional_cancelled(self.cancelled)?;
        let Some(saved) = request.projected_declarations(file, key)? else {
            return Ok(false);
        };
        self.request_declarations.insert(key.to_owned(), saved);
        Ok(true)
    }

    fn remember_declarations(
        &mut self,
        key: PathBuf,
        prepared: PreparedDeclarations,
    ) -> Result<()> {
        if let Some(request) = &mut self.completion {
            request.remember_projection(&key, &prepared)?;
        }
        // The implementation worker has a private path index. The direct
        // engine path still publishes verified baselines for file watches.
        let publish = self.reference_dependencies.is_none()
            && self.request_declarations.captured.is_none()
            || (self.cancelled.is_none()
                && !self.disk_index.get(&key).is_some_and(|index| {
                    prepared
                        .text
                        .as_ref()
                        .is_some_and(|text| index.matches_revision(text))
                }));
        if publish
            && prepared.ticket.as_ref().is_some_and(|ticket| {
                if self.completion.is_some() {
                    // The projection was read in this snapshot and comes
                    // with a ticket for final delivery validation.
                    return !ticket.is_captured();
                }
                self.shared_disk.validates_ticket(
                    &prepared.path,
                    ticket,
                    prepared.text.as_ref().map(|text| &text.text),
                )
            })
        {
            let mut index = DiskIndex::from_declarations(&prepared);
            if let Some(previous) = self.disk_index.get_mut(&key)
                && prepared
                    .text
                    .as_ref()
                    .is_some_and(|text| previous.matches_revision(text))
            {
                index.reference_source = previous.reference_source.take();
            }
            self.disk_index.insert(key.clone(), index);
        }
        let prepared = Rc::new(prepared);
        if let Some(request) = &mut self.completion {
            request.store(
                key.clone(),
                CompletionSource::Declarations(Rc::clone(&prepared)),
            );
        }
        self.request_declarations.insert(key, prepared);
        Ok(())
    }

    pub(super) fn diagnostic_outline(
        &mut self,
        path: &Path,
    ) -> Result<Option<Arc<crate::symbols::DiagnosticOutline>>> {
        let Some(core) = self.declaration_source(path)? else {
            return Ok(None);
        };
        if !core.reliable_declarations {
            return Ok(None);
        }
        if let Some(outline) = self.shared_disk.cached_diagnostic_outline(&core) {
            return Ok(Some(outline));
        }
        let key = path_key(path);
        if let Some(source) = self.overlay_or_owned(&key) {
            return self
                .shared_disk
                .indexed_diagnostic_outline(&core, source, self.cancelled)
                .map(Some);
        }
        let text = self.text_for_declarations(path, &key)?;
        self.shared_disk
            .disk_diagnostic_outline(&core, self.parser, path, &text, self.cancelled)
            .map(Some)
    }

    pub(super) fn candidate_index(&mut self, file: &Path) -> Result<Option<&FileIndex>> {
        let key = path_key(file);
        self.check_pending_overlay(&key)?;
        if let Some(source) = self.documents.get(&key) {
            return Ok(Some(source.declarations()));
        }
        if self.request_declarations.get(&key).is_none() {
            let text = match self.captured_implementation_text(&key) {
                Some(text) => text.text,
                None => self.navigation_text(file, &key)?.0,
            };
            if !text.contains("type") {
                return Ok(None);
            }
            self.ensure_declarations(file, &key)?;
        }
        Ok(Some(
            &self.request_declarations.loaded(&key).declarations.index,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completion_disk_reads_outlive_entry_and_byte_evictions() {
        for (files, capacity) in [
            (REQUEST_DECLARATION_ENTRIES + 1, 0),
            (5, REQUEST_DECLARATION_BYTES / 4),
        ] {
            let project = crate::test_support::TestProject::new();
            let disk = SharedDiskCache::default();
            let mut parser = Parser::new();
            parser
                .set_language(&tree_sitter_go::LANGUAGE.into())
                .unwrap();
            let mut workset = RequestDeclarations::default();
            let mut request = CompletionRead::new(None);
            let mut first = None;
            for ordinal in 0..files {
                let path = project.write(
                    &format!("part{ordinal}.go"),
                    "package sample\nvar Exported int\n",
                );
                let key = path_key(&path);
                first.get_or_insert_with(|| key.clone());
                let mut source = disk
                    .load_declarations(&mut parser, &path, None, None, None)
                    .unwrap();
                if capacity != 0 {
                    let text = source.text.as_mut().unwrap();
                    let mut padded = String::with_capacity(capacity);
                    padded.push_str(&text.text);
                    text.text = Arc::new(padded);
                }
                request.remember_projection(&key, &source).unwrap();
                workset.insert(key, Rc::new(source));
            }
            let first = first.unwrap();
            assert!(workset.peek(&first).is_none());
            assert_eq!(request.disk_reads.files.len(), files);
            request.disk_reads.validate(&disk, &UNCANCELLED).unwrap();
            fs::write(&first, "package sample\nvar Rewritten string\n").unwrap();
            let error = request
                .disk_reads
                .validate(&disk, &UNCANCELLED)
                .unwrap_err();
            assert!(error.is::<StaleCompletion>());
        }
    }

    #[test]
    fn completion_disk_reads_reject_two_versions_of_one_path() {
        let project = crate::test_support::TestProject::new();
        let path = project.write("sample.go", "package sample\nvar Before int\n");
        let disk = SharedDiskCache::default();
        let mut request = CompletionRead::new(None);
        let initial = disk.read(&path, None, None).unwrap();
        request.remember_text(&path_key(&path), &initial).unwrap();
        fs::write(&path, "package sample\nvar Updated string\n").unwrap();
        let updated = disk.read(&path, None, None).unwrap();
        let error = request
            .remember_text(&path_key(&path), &updated)
            .unwrap_err();
        assert!(error.is::<StaleCompletion>());
    }

    #[test]
    fn captured_package_index_and_large_declarations_reuse_only_matching_file_proofs() {
        let project = crate::test_support::TestProject::new();
        let padding = " ".repeat(super::super::shared_disk::LARGE_DECLARATION_ITEM_BYTES);
        let first = project.write(
            "a.go",
            &format!("package sample\ntype Alpha struct{{}}\n//{padding}"),
        );
        let last = project.write("b.go", "package sample\nconst Other = 1\n");
        let mut engine = Engine::new(project.root.clone());
        assert!(engine.install_workspace(
            engine.workspace_load(),
            project.workspace(&["a.go", "b.go"], true),
        ));
        let capture = |engine: &Engine| {
            Arc::new(
                [&first, &last]
                    .into_iter()
                    .map(|file| {
                        let text = engine.state.shared_disk.read(file, None, None).unwrap();
                        (path_key(file), text.downgrade())
                    })
                    .collect::<HashMap<_, _>>(),
            )
        };
        let lookup = |engine: &mut Engine, sources, expected_name, absent_name| {
            let mut read = ImplementationRead::default();
            read.track_disk_observations();
            let mut snapshot = engine.state.snapshot(true);
            let workspace = snapshot.workspace().unwrap();
            let package = workspace.package_of_file(&first).unwrap();
            let mut resolver = snapshot.resolver(workspace);
            resolver.indexes.attach_implementation_read(&mut read);
            resolver
                .indexes
                .set_implementation_probe_sources(sources)
                .unwrap();
            let scope = resolver.indexes.lookup_files(package, None).unwrap();
            let PackageLookupFiles::Indexed(index) = scope else {
                panic!("captured lookup must use a declaration index");
            };
            assert_eq!(index.candidates(PackageLookup::Type(expected_name)), [0]);
            assert!(
                index
                    .candidates(PackageLookup::Type(absent_name))
                    .is_empty()
            );
            let declarations = resolver.indexes.file_index(&first).unwrap();
            assert!(declarations.symbols.types.contains_key(expected_name));
            assert!(!declarations.symbols.types.contains_key(absent_name));
            resolver.indexes.detach_implementation_read(&mut read);
            assert_eq!(read.disk_observations().len(), 2);
            (index, read.stats())
        };

        let initial = capture(&engine);
        let (old, cold) = lookup(&mut engine, initial.clone(), "Alpha", "Beta");
        assert_eq!(cold.package_index_builds, 1);
        assert_eq!(cold.large_declaration_productions, 1);
        let released_probes = Arc::new(
            initial
                .iter()
                .map(|(key, source)| {
                    let ticket = source.read_ticket().unwrap().clone();
                    (key.clone(), CachedNavigationText::from_ticket(ticket))
                })
                .collect(),
        );
        let (reused, warm) = lookup(&mut engine, released_probes, "Alpha", "Beta");
        assert!(Arc::ptr_eq(&old, &reused));
        assert_eq!(warm.package_index_builds, 0);
        assert_eq!(warm.package_index_reuses, 1);
        assert_eq!(warm.large_declaration_productions, 0);
        assert_eq!(warm.shared_large_declaration_reuses, 1);

        project.write(
            "a.go",
            &format!("package sample\ntype Beta struct{{ Field int }}\n//{padding}"),
        );
        let changed = capture(&engine);
        let (new, edited) = lookup(&mut engine, changed, "Beta", "Alpha");
        assert!(!Arc::ptr_eq(&old, &new));
        assert_eq!(edited.package_index_builds, 1);
        assert_eq!(edited.package_index_reuses, 0);
        assert_eq!(edited.large_declaration_productions, 1);
        assert_eq!(edited.shared_large_declaration_reuses, 0);
    }

    #[test]
    fn identifier_postings_follow_the_open_document_revision() {
        let cancelled = AtomicBool::new(false);
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_go::LANGUAGE.into())
            .unwrap();
        let source = Source::parse(
            &mut parser,
            "sample.go".into(),
            "package sample\nvar Before int\n".into(),
            None,
        )
        .unwrap();
        let mut document = IndexedSource::new(source, Some(1));
        let snapshot = document.revision().into_indexed();
        let before = document.reference_identifiers(&cancelled).unwrap();
        assert!(Arc::ptr_eq(
            &before,
            &snapshot.reference_identifiers(&cancelled).unwrap(),
        ));
        document
            .edit(
                &mut parser,
                &[TextDocumentContentChangeEvent {
                    text: "package sample\nvar After int\n".into(),
                    range: None,
                    range_length: None,
                }],
                2,
                None,
            )
            .unwrap();
        let after = document.reference_identifiers(&cancelled).unwrap();
        assert_eq!(before.offsets("Before").unwrap().len(), 1);
        assert!(after.offsets("Before").unwrap().is_empty());
        assert_eq!(after.offsets("After").unwrap().len(), 1);
    }

    #[test]
    fn an_index_built_after_snapshot_capture_is_shared_only_for_its_revision() {
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_go::LANGUAGE.into())
            .unwrap();
        let source = Source::parse(
            &mut parser,
            "sample.go".into(),
            "package sample\nvar Before int\n".into(),
            None,
        )
        .unwrap();
        let mut document = IndexedSource::new(source, Some(1));
        let snapshot = document.revision().into_indexed();
        assert!(Arc::ptr_eq(
            document.declaration_summary().unwrap(),
            snapshot.declaration_summary().unwrap()
        ));
        assert!(snapshot.declarations.get().is_none());
        assert!(std::ptr::eq(
            document.declarations(),
            snapshot
                .cancellable_declarations(&AtomicBool::new(false))
                .unwrap()
        ));

        document
            .edit(
                &mut parser,
                &[TextDocumentContentChangeEvent {
                    text: "package sample\nvar After int\n".into(),
                    range: None,
                    range_length: None,
                }],
                2,
                None,
            )
            .unwrap();
        assert_ne!(
            document.declaration_summary(),
            snapshot.declaration_summary()
        );
        assert!(
            document
                .declarations()
                .symbols
                .declaration("After")
                .is_some()
        );
        assert!(
            snapshot
                .declarations()
                .symbols
                .declaration("Before")
                .is_some()
        );
        assert!(!std::ptr::eq(
            document.declarations(),
            snapshot.declarations()
        ));
    }

    #[test]
    fn completion_metadata_follows_comment_only_edits() {
        let original = "package sample\n// Deprecated: use Newer.\nfunc Old() {}\n";
        let mut engine = Engine::new(PathBuf::new());
        let source = Source::parse(
            &mut engine.state.parser,
            "sample.go".into(),
            original.into(),
            None,
        )
        .unwrap();
        let mut document = IndexedSource::new(source, Some(1));
        let snapshot = document.revision().into_indexed();
        let description = |source: &IndexedSource, detect_deprecation| {
            let index = source.declarations();
            let range = index.symbols.declaration("Old").unwrap().range;
            index
                .completion_description(
                    range,
                    "Old",
                    CompletionItemKind::FUNCTION,
                    detect_deprecation,
                )
                .unwrap()
        };
        assert!(description(&document, true).deprecated);
        assert!(!description(&document, false).deprecated);
        document
            .edit(
                &mut engine.state.parser,
                &[TextDocumentContentChangeEvent {
                    text: original.replace("Deprecated:", "Recommended"),
                    range: None,
                    range_length: None,
                }],
                2,
                None,
            )
            .unwrap();
        assert!(!description(&document, true).deprecated);
        assert!(description(&snapshot, true).deprecated);
    }

    use crate::semantic::Engine;

    #[test]
    fn indexes_public_and_private_symbols_in_grouped_declarations() {
        let mut engine = Engine::new(PathBuf::new());
        let source = Source::parse(
            &mut engine.state.parser,
            PathBuf::new(),
            "package test\nvar (First, Second = 1, 2)\nconst (Third, fourth = 3, 4)\ntype (Fifth int)\nfunc Sixth() {}\n".into(),
            None,
        )
        .unwrap();
        let source = IndexedSource::new(source, None);
        let names = &source.declarations().symbols;
        for name in ["First", "Second", "Third", "Fifth", "Sixth"] {
            assert!(names.declaration(name).is_some(), "missing {name}");
        }
        assert!(names.declaration("fourth").is_some());
    }

    fn request_fixture() -> Arc<SharedDeclarations> {
        let mut engine = Engine::new(PathBuf::new());
        let source = Source::parse(
            &mut engine.state.parser,
            PathBuf::from("fixture.go"),
            "package sample\nvar Value int\n".into(),
            None,
        )
        .unwrap();
        IndexedSource::new(source, None)
            .shared_declarations(&UNCANCELLED)
            .unwrap()
    }

    fn request_entry(
        path: &Path,
        declarations: &Arc<SharedDeclarations>,
        text_capacity: usize,
    ) -> Rc<PreparedDeclarations> {
        Rc::new(PreparedDeclarations::from_text(
            path,
            Arc::clone(declarations),
            NavigationText {
                text: Arc::new(String::with_capacity(text_capacity)),
                stamp: None,
                read_ticket: None,
            },
            0,
        ))
    }

    #[test]
    fn request_declarations_evict_the_least_recent_entry_at_the_count_limit() {
        let declarations = request_fixture();
        let mut cache = RequestDeclarations::default();
        let keys: Vec<_> = (0..=REQUEST_DECLARATION_ENTRIES)
            .map(|index| PathBuf::from(format!("{index}.go")))
            .collect();
        for key in &keys[..REQUEST_DECLARATION_ENTRIES] {
            cache.insert(key.clone(), request_entry(key, &declarations, 0));
        }
        assert!(cache.get(&keys[0]).is_some());

        let key = &keys[REQUEST_DECLARATION_ENTRIES];
        cache.insert(key.clone(), request_entry(key, &declarations, 0));

        for (index, key) in keys.iter().enumerate() {
            assert_eq!(cache.peek(key).is_some(), index != 1, "{key:?}");
        }
    }

    #[test]
    fn request_declarations_keep_warm_entries_when_bytes_or_an_oversized_file_arrive() {
        let declarations = request_fixture();
        let mut cache = RequestDeclarations::default();
        let text_capacity = REQUEST_DECLARATION_BYTES / 4 - declarations.cache_weight();
        let keys = ["one.go", "two.go", "three.go", "four.go", "five.go"].map(PathBuf::from);
        for key in &keys[..4] {
            cache.insert(
                key.clone(),
                request_entry(key, &declarations, text_capacity),
            );
            assert!(cache.peek(key).is_some());
        }
        assert!(cache.get(&keys[0]).is_some());

        let key = PathBuf::from("oversized.go");
        let oversized = request_entry(&key, &declarations, REQUEST_DECLARATION_BYTES);
        cache.insert(key.clone(), Rc::clone(&oversized));
        assert!(Rc::ptr_eq(cache.peek(&key).unwrap(), &oversized));
        assert!(keys[..4].iter().all(|key| cache.peek(key).is_some()));

        let last = &keys[4];
        cache.insert(
            last.clone(),
            request_entry(last, &declarations, text_capacity),
        );
        assert!(cache.peek(&key).is_none());
        for (index, key) in keys.iter().enumerate() {
            assert_eq!(cache.peek(key).is_some(), index != 1, "{key:?}");
        }
    }

    #[test]
    fn captured_large_package_lookup_uses_one_index_and_one_large_projection() {
        let project = crate::test_support::TestProject::new();
        let hot = project.write(
            "000_hot.go",
            &format!(
                "package sample\ntype Selected struct{{}}\nfunc (Selected) Run() {{}}\n/*{}*/\n",
                "x".repeat(super::super::shared_disk::LARGE_DECLARATION_ITEM_BYTES),
            ),
        );
        let mut names = vec!["000_hot.go".to_owned()];
        for i in 1..672 {
            let name = format!("{i:03}_other.go");
            project.write(
                &name,
                &format!("package sample\nconst Unrelated{i} = {i}\n"),
            );
            names.push(name);
        }
        let files: Vec<_> = names.iter().map(String::as_str).collect();
        let mut engine = Engine::new(project.root.clone());
        assert!(engine.install_workspace(engine.workspace_load(), project.workspace(&files, true)));

        let mut read = ImplementationRead::default();
        for _ in 0..2 {
            // Exactly as implementation does between slices, create a fresh reader
            // and resume with the same bounded declaration and package worksets.
            let mut snapshot = engine.state.snapshot(true);
            let workspace = snapshot.workspace().unwrap();
            let package = workspace.package_of_file(&hot).unwrap();
            let mut resolver = snapshot.resolver(workspace);
            resolver.indexes.attach_implementation_read(&mut read);
            for lookup in [
                PackageLookup::Type("Selected"),
                PackageLookup::Symbol("Run", Some("Selected")),
            ] {
                let files = resolver
                    .indexes
                    .lookup_files(package, Some(lookup))
                    .unwrap();
                assert!(matches!(files, PackageLookupFiles::Indexed(_)));
                assert_eq!(files.iter(lookup).collect::<Vec<_>>(), [hot.as_path()]);
                resolver.indexes.lookup_file_index(&files, 0, &hot).unwrap();
            }
            for lookup in [
                PackageLookup::Type("Missing"),
                PackageLookup::Symbol("Missing", Some("Selected")),
            ] {
                let files = resolver
                    .indexes
                    .lookup_files(package, Some(lookup))
                    .unwrap();
                assert!(matches!(files, PackageLookupFiles::Indexed(_)));
                assert_eq!(files.iter(lookup).count(), 0);
            }
            resolver.indexes.detach_implementation_read(&mut read);
        }
        let stats = read.stats();
        assert_eq!(stats.indexed_package_lookups, 8);
        assert_eq!(stats.package_index_builds, 1);
        assert_eq!(stats.package_index_files, 672);
        assert_eq!(stats.package_linear_fallbacks, 0);
        assert_eq!(stats.large_declaration_productions, 1);
        assert_eq!(stats.declaration_metadata_validations, 0);
    }

    #[test]
    fn completion_keeps_scanned_bytes_for_deferred_candidate_expansion() {
        let project = crate::test_support::TestProject::new();
        let file = project.write("sample.go", "package sample\nvar Exported int\n");
        let key = path_key(&file);
        let disk = SharedDiskCache::default();
        let (text, _) = disk.read_scan(&file, None, None).unwrap();
        let expected = Arc::clone(&text.text);
        let mut request = CompletionRead::new(None);
        request.prefetched.insert(key.clone(), text.capture());
        request.retain_scanned_text(&key);
        assert!(request.prefetched.is_empty());
        assert!(request.bytes > 0);
        let retained = request.take_scanned_text(&key).unwrap();
        assert!(Arc::ptr_eq(&retained.text, &expected));
        assert!(retained.is_captured());
        assert_eq!(request.bytes, 0);
        assert!(request.take_scanned_text(&key).is_none());
    }

    #[test]
    fn completion_source_cache_bounds_count_and_bytes_and_drops_the_sources() {
        let mut engine = Engine::new(PathBuf::new());
        let mut file = |name: &str, len: usize| {
            let path = PathBuf::from(name);
            let mut source = Source::parse(
                &mut engine.state.parser,
                path.clone(),
                "package sample\n".into(),
                None,
            )
            .unwrap();
            source.text = " ".repeat(len).into();
            (path, Rc::new(IndexedSource::new(source, None)))
        };
        let mut cache = CompletionRead::new(None);
        let mut weak = Vec::new();
        for index in 0..=SOURCE_LIMIT {
            let (path, source) = file(&format!("{index}.go"), 64);
            weak.push(Rc::downgrade(&source));
            cache.store(path, CompletionSource::Syntax(source));
        }
        assert_eq!(cache.sources.len(), SOURCE_LIMIT);
        assert!(weak[0].upgrade().is_none());
        let (path, source) = file("large.go", BYTE_LIMIT);
        weak.push(Rc::downgrade(&source));
        cache.store(path, CompletionSource::Syntax(source));
        assert_eq!(cache.sources.len(), 1);
        assert_eq!(cache.bytes, BYTE_LIMIT);
        let (path, source) = file("oversize.go", BYTE_LIMIT + 1);
        weak.push(Rc::downgrade(&source));
        cache.store(path, CompletionSource::Syntax(source));
        assert_eq!(cache.sources.len(), 1);
        assert!(weak.last().unwrap().upgrade().is_none());
        drop(cache);
        assert!(weak.iter().all(|source| source.upgrade().is_none()));
    }
}
