use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use anyhow::Result;
use lsp_types::Range;

use super::index::PackageSources;
use super::shared_disk::SharedDeclarations;
use super::source::check_cancelled;
use crate::symbols::{FileSymbols, SymbolKind};
use crate::workspace::{Package, Workspace};

pub(super) struct PackageDeclFile {
    pub(super) path: PathBuf,
    pub(super) key: PathBuf,
    pub(super) declarations: Arc<SharedDeclarations>,
}

#[derive(Eq, Hash, PartialEq)]
pub(super) struct PackageDeclKey {
    pub(super) id: String,
    pub(super) directory: PathBuf,
    pub(super) name: String,
    pub(super) origin: PackageDeclOrigin,
    pub(super) private_name_owner: String,
    for_test: Option<String>,
    load_error: bool,
    includes_tests: bool,
    groups: Vec<usize>,
    environment: Arc<BTreeMap<OsString, OsString>>,
    allows_module_auto: bool,
    imports: BTreeMap<String, Option<String>>,
    pub(super) files: Vec<(PathBuf, PackageFileRevision)>,
    file_spellings: Vec<(usize, PathBuf)>,
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
pub(super) enum PackageDeclOrigin {
    Disk,
    Overlay(Option<u64>),
}

#[derive(Eq, Hash, PartialEq)]
pub(super) struct PackageFileRevision {
    pub(super) overlay: Option<(u64, u64)>,
    pub(super) scalar_elided: bool,
    pub(super) reliable_declarations: bool,
    pub(super) reliable_package_scope: bool,
    pub(super) content: DeclarationIdentity,
}

#[derive(Eq, Hash, PartialEq)]
pub(super) enum DeclarationIdentity {
    Summary([u8; 32]),
    Source([u8; 32]),
}

impl PackageDeclKey {
    pub(super) fn new(
        workspace: &Workspace,
        package: &Package,
        files: &[PackageDeclFile],
        revisions: Vec<(PathBuf, PackageFileRevision)>,
        origin: PackageDeclOrigin,
    ) -> Self {
        let (directory, name) = package.directory_and_name();
        let imports = workspace.diagnostic_import_paths(package).chain(
            files
                .iter()
                .flat_map(|file| file.declarations.index.imports.iter())
                .map(|import| import.path.as_str()),
        );
        let imports = imports
            .map(|path| {
                let target = workspace.resolve_import(package, path);
                (path.to_owned(), target.map(|target| target.id().to_owned()))
            })
            .collect();
        let environment = workspace.build_environment();
        let file_spellings = files
            .iter()
            .enumerate()
            .filter(|(_, file)| file.path != file.key)
            .map(|(ordinal, file)| (ordinal, file.path.clone()))
            .collect();
        Self {
            id: package.id().to_owned(),
            directory: directory.to_owned(),
            name: name.to_owned(),
            origin,
            private_name_owner: package.private_name_owner().to_owned(),
            for_test: package.test_of().map(str::to_owned),
            load_error: package.load_error,
            includes_tests: workspace.includes_tests(),
            groups: package.groups().to_owned(),
            environment: Arc::clone(environment.variables()),
            allows_module_auto: environment.allows_module_auto(),
            imports,
            files: revisions,
            file_spellings,
        }
    }

    pub(super) fn cache_weight(&self) -> usize {
        size_of::<Self>()
            + self.id.capacity()
            + self.directory.capacity()
            + self.name.capacity()
            + self.private_name_owner.capacity()
            + self.for_test.as_ref().map_or(0, String::capacity)
            + self.groups.capacity() * size_of::<usize>()
            + self.environment.len() * (size_of::<(OsString, OsString)>() + 4 * size_of::<usize>())
            + self
                .environment
                .iter()
                .map(|(name, value)| name.capacity() + value.capacity())
                .sum::<usize>()
            + self.imports.len() * (size_of::<(String, Option<String>)>() + 4 * size_of::<usize>())
            + self
                .imports
                .iter()
                .map(|(path, id)| path.capacity() + id.as_ref().map_or(0, String::capacity))
                .sum::<usize>()
            + self.files.capacity() * size_of::<(PathBuf, PackageFileRevision)>()
            + self
                .files
                .iter()
                .map(|(path, _)| path.capacity())
                .sum::<usize>()
            + self.file_spellings.capacity() * size_of::<(usize, PathBuf)>()
            + self
                .file_spellings
                .iter()
                .map(|(_, path)| path.capacity())
                .sum::<usize>()
    }
}

/// Candidate ordinals preserve package file order, including draft files.
/// Locations and semantic payloads come from the chosen file's current revision.
pub(super) struct PackageDeclIndex {
    pub(super) files: Vec<PathBuf>,
    pub(super) persistent_eligible: bool,
    pub(super) declarations: FileCandidates,
    pub(super) types: FileCandidates,
    pub(super) type_sites: Option<HashMap<String, Range>>,
    pub(super) members: HashMap<String, ReceiverCandidates>,
}

pub(super) type FileCandidates = HashMap<Box<str>, FileOrdinals>;

#[cfg_attr(test, derive(Debug, PartialEq))]
pub(super) enum FileOrdinals {
    One(u32),
    Many(Vec<u32>),
}

impl FileOrdinals {
    pub(super) fn push(&mut self, ordinal: u32) {
        match self {
            Self::One(first) => *self = Self::Many(vec![*first, ordinal]),
            Self::Many(ordinals) => ordinals.push(ordinal),
        }
    }

    pub(super) fn as_slice(&self) -> &[u32] {
        match self {
            Self::One(ordinal) => std::slice::from_ref(ordinal),
            Self::Many(ordinals) => ordinals,
        }
    }

    fn heap_weight(&self) -> usize {
        match self {
            Self::One(_) => 0,
            Self::Many(ordinals) => ordinals.capacity() * size_of::<u32>(),
        }
    }
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
pub(super) enum PackageLookup<Name> {
    Symbol(Name, Option<Name>),
    Type(Name),
    TypeLocation(Name),
    Receiver(Name),
}

impl PackageLookup<&str> {
    pub(super) fn spelling(&self) -> &str {
        match self {
            Self::Symbol(name, _)
            | Self::Type(name)
            | Self::TypeLocation(name)
            | Self::Receiver(name) => name,
        }
    }

    pub(super) fn into_owned(self) -> PackageLookup<String> {
        match self {
            Self::Symbol(name, receiver) => {
                PackageLookup::Symbol(name.to_owned(), receiver.map(str::to_owned))
            }
            Self::Type(name) => PackageLookup::Type(name.to_owned()),
            Self::TypeLocation(name) => PackageLookup::TypeLocation(name.to_owned()),
            Self::Receiver(name) => PackageLookup::Receiver(name.to_owned()),
        }
    }
}

pub(super) enum PackageLookupFiles<'a> {
    Indexed(Arc<PackageDeclIndex>),
    All(PackageSources<'a>),
}

impl PackageLookupFiles<'_> {
    pub(super) fn iter(&self, lookup: PackageLookup<&str>) -> impl Iterator<Item = &Path> {
        let (candidates, paths, fallback) = match self {
            Self::Indexed(index) => (index.candidates(lookup), index.files.as_slice(), None),
            Self::All(files) => (&[][..], &[][..], Some(files.iter())),
        };
        candidates
            .iter()
            .map(move |&ordinal| paths[ordinal as usize].as_path())
            .chain(fallback.into_iter().flatten().inspect(|file| {
                crate::telemetry::fallback_file(file);
            }))
    }
}

#[derive(Default)]
pub(super) struct ReceiverCandidates {
    pub(super) files: Vec<u32>,
    pub(super) names: FileCandidates,
}

impl PackageDeclIndex {
    pub(super) fn captured(file_count: usize) -> Self {
        Self {
            files: Vec::with_capacity(file_count),
            persistent_eligible: false,
            declarations: FileCandidates::new(),
            types: FileCandidates::new(),
            type_sites: Some(HashMap::new()),
            members: HashMap::new(),
        }
    }

    pub(super) fn collect(files: &[PackageDeclFile], cancelled: &AtomicBool) -> Result<Self> {
        let mut index = Self::captured(files.len());
        index.persistent_eligible = true;
        for file in files {
            index.persistent_eligible &= !file.declarations.scalar_elided;
            index.push_file(
                file.path.clone(),
                &file.declarations.index.symbols,
                cancelled,
            )?;
        }
        Ok(index)
    }

    pub(super) fn push_file(
        &mut self,
        path: PathBuf,
        symbols: &FileSymbols,
        cancelled: &AtomicBool,
    ) -> Result<()> {
        check_cancelled(cancelled)?;
        let ordinal = u32::try_from(self.files.len())?;
        self.files.push(path);
        for (name, symbol) in symbols.declarations() {
            check_cancelled(cancelled)?;
            match self.declarations.entry(name.into()) {
                Entry::Occupied(mut entry) => {
                    entry.get_mut().push(ordinal);
                }
                Entry::Vacant(entry) => {
                    entry.insert(FileOrdinals::One(ordinal));
                    if matches!(symbol.kind, SymbolKind::Type)
                        && symbols.type_details(name).is_some()
                        && let Some(sites) = &mut self.type_sites
                    {
                        sites.insert(name.to_owned(), symbol.range);
                    }
                }
            }
        }
        for (name, _) in symbols.type_declarations() {
            check_cancelled(cancelled)?;
            add_candidate(&mut self.types, name, ordinal);
        }
        for (owner, group) in symbols.member_groups() {
            check_cancelled(cancelled)?;
            let receiver = self.members.entry(owner.to_owned()).or_default();
            receiver.files.push(ordinal);
            for name in group.keys() {
                check_cancelled(cancelled)?;
                add_candidate(&mut receiver.names, name, ordinal);
            }
        }
        Ok(())
    }

    pub(super) fn candidates(&self, lookup: PackageLookup<impl AsRef<str>>) -> &[u32] {
        match lookup {
            PackageLookup::Symbol(name, None) | PackageLookup::TypeLocation(name) => {
                self.declarations.get(name.as_ref())
            }
            PackageLookup::Symbol(name, Some(owner)) => self
                .members
                .get(owner.as_ref())
                .and_then(|group| group.names.get(name.as_ref())),
            PackageLookup::Type(name) => self.types.get(name.as_ref()),
            PackageLookup::Receiver(owner) => {
                return self
                    .members
                    .get(owner.as_ref())
                    .map_or(&[], |group| group.files.as_slice());
            }
        }
        .map_or(&[], FileOrdinals::as_slice)
    }

    pub(super) fn type_location(&self, name: &str) -> Option<(&Path, Range)> {
        let range = *self.type_sites.as_ref()?.get(name)?;
        let &ordinal = self.candidates(PackageLookup::TypeLocation(name)).first()?;
        Some((&self.files[ordinal as usize], range))
    }

    pub(super) fn current_type_sites(&self, files: &[PackageDeclFile]) -> bool {
        self.type_sites.as_ref().is_none_or(|sites| {
            sites.iter().all(|(name, range)| {
                self.candidates(PackageLookup::TypeLocation(name))
                    .first()
                    .and_then(|&ordinal| files.get(ordinal as usize))
                    .and_then(|file| file.declarations.index.symbols.declaration(name))
                    .is_some_and(|symbol| symbol.range == *range)
            })
        })
    }

    pub(super) fn cache_weight(&self) -> usize {
        fn candidates_weight(candidates: &FileCandidates) -> usize {
            map_weight(candidates)
                + candidates
                    .iter()
                    .map(|(name, files)| name.len() + files.heap_weight())
                    .sum::<usize>()
        }

        size_of::<Self>()
            + self.files.capacity() * size_of::<PathBuf>()
            + self.files.iter().map(PathBuf::capacity).sum::<usize>()
            + candidates_weight(&self.declarations)
            + candidates_weight(&self.types)
            + self.type_sites.as_ref().map_or(0, |sites| {
                map_weight(sites) + sites.keys().map(String::capacity).sum::<usize>()
            })
            + map_weight(&self.members)
            + self
                .members
                .iter()
                .map(|(name, receiver)| {
                    name.capacity()
                        + receiver.files.capacity() * size_of::<u32>()
                        + candidates_weight(&receiver.names)
                })
                .sum::<usize>()
    }
}

fn add_candidate(candidates: &mut FileCandidates, name: &str, ordinal: u32) {
    candidates
        .entry(name.into())
        .and_modify(|files| files.push(ordinal))
        .or_insert(FileOrdinals::One(ordinal));
}

fn map_weight<K, V>(map: &HashMap<K, V>) -> usize {
    (map.capacity() * (size_of::<(K, V)>() + 1) * 8).div_ceil(7)
}

#[cfg(test)]
thread_local! {
    static ENABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

pub(super) fn enabled() -> bool {
    #[cfg(test)]
    return ENABLED.get();
    #[cfg(not(test))]
    true
}

#[cfg(test)]
pub(super) fn without_index<T>(run: impl FnOnce() -> T) -> T {
    struct Restore(bool);

    impl Drop for Restore {
        fn drop(&mut self) {
            ENABLED.set(self.0);
        }
    }

    let _restore = Restore(ENABLED.replace(false));
    run()
}

#[cfg(test)]
thread_local! {
    static CAPTURED_INDEX: std::cell::RefCell<Option<CapturedIndexProbe>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
#[derive(Default)]
struct CapturedIndexProbe {
    index: Option<Arc<PackageDeclIndex>>,
    directories: usize,
}

#[cfg(test)]
pub(super) fn observe_snapshot_index(index: &Arc<PackageDeclIndex>, directories: usize) {
    CAPTURED_INDEX.with_borrow_mut(|probe| {
        if let Some(probe) = probe {
            probe.index = Some(index.clone());
            probe.directories = directories;
        }
    });
}

#[cfg(test)]
mod tests {
    use std::fmt::Write;

    use lsp_types::{Position, Range, TextDocumentContentChangeEvent};
    use serde_json::json;

    use super::*;
    use crate::semantic::index::CompletionRead;
    use crate::semantic::navigation_trace::NavigationProbe;
    use crate::semantic::shared_disk::{DiagnosticIo, LivePackageKey};
    use crate::semantic::{DefinitionKind, Engine, QueryProgress, QueryReadMemo};
    use crate::test_support::TestProject;

    fn index(engine: &mut Engine, path: &Path) -> Arc<PackageDeclIndex> {
        let mut snapshot = engine.snapshot();
        let workspace = snapshot.workspace().unwrap();
        let package = workspace.package_of_file(path).unwrap();
        snapshot
            .diagnostic_resolver(workspace, None)
            .indexes
            .prepare_package_index(package)
            .unwrap()
            .unwrap()
    }

    fn index_by_id(engine: &mut Engine, id: &str) -> Arc<PackageDeclIndex> {
        let mut snapshot = engine.snapshot();
        let workspace = snapshot.workspace().unwrap();
        snapshot
            .diagnostic_resolver(workspace, None)
            .indexes
            .prepare_package_index(workspace.package(id).unwrap())
            .unwrap()
            .unwrap()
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

    fn lookup(
        engine: &mut Engine,
        id: &str,
        memo: &QueryReadMemo,
    ) -> Option<Arc<PackageDeclIndex>> {
        let mut snapshot = engine.snapshot().with_foreground(memo);
        let workspace = snapshot.workspace().unwrap();
        let package = workspace.package(id).unwrap();
        match snapshot
            .resolver(workspace)
            .indexes
            .lookup_files(package, None)
            .unwrap()
        {
            PackageLookupFiles::Indexed(index) => Some(index),
            PackageLookupFiles::All(_) => None,
        }
    }

    #[test]
    fn complete_negative_lookup_and_builtin_shadowing_use_all_declaration_names() {
        let project = TestProject::new();
        let source = "package sample\nvar Value string\n";
        let origin = project.write("origin.go", source);
        let sibling = project.write("sibling.go", "package sample\nvar Other int\n");
        let builtin = project.write("sdk/builtin.go", "package builtin\ntype string string\n");
        let workspace = project.workspace(&["origin.go", "sibling.go"], false);
        workspace.remember_builtin_source(builtin.clone());
        let mut engine = Engine::new(project.root.clone());
        assert!(engine.install_workspace(engine.workspace_load(), workspace));
        engine.open(origin.clone(), source.into(), 1).unwrap();
        let state = &mut engine.state;
        state
            .shared_disk
            .load_declarations(&mut state.parser, &builtin, None, None, None)
            .unwrap();

        let id = "example.test/sample";
        let query_type = |engine: &mut Engine, memo: &QueryReadMemo| {
            let QueryProgress::Ready(found) = engine
                .definition_foreground(&origin, Position::new(1, 5), DefinitionKind::Type, memo)
                .unwrap()
            else {
                panic!("complete package and builtin declarations are ready");
            };
            found
        };
        let seed = index(&mut engine, &origin);
        let memo = QueryReadMemo::default();
        let live = lookup(&mut engine, id, &memo).expect("complete package");
        assert!(Arc::ptr_eq(&live, &seed));
        assert!(
            live.candidates(PackageLookup::Symbol("string", None))
                .is_empty()
        );
        assert_eq!(
            query_type(&mut engine, &memo),
            Some((
                builtin.clone(),
                Range::new(Position::new(1, 5), Position::new(1, 11))
            )),
        );

        for (declaration, kind) in [
            ("var string int", PackageLookup::Symbol("string", None)),
            ("func string() {}", PackageLookup::Symbol("string", None)),
            ("type string int", PackageLookup::Type("string")),
        ] {
            engine
                .open(
                    sibling.clone(),
                    format!("package sample\n{declaration}\n"),
                    1,
                )
                .unwrap();
            assert!(!engine.query_overlays_current(&memo));
            assert!(lookup(&mut engine, id, &QueryReadMemo::default()).is_none());
            let index = index(&mut engine, &origin);
            assert_eq!(index.candidates(kind), [1]);
            let target = query_type(&mut engine, &QueryReadMemo::default());
            if declaration.starts_with("type ") {
                assert_eq!(
                    target,
                    Some((
                        sibling.clone(),
                        Range::new(Position::new(1, 5), Position::new(1, 11))
                    ))
                );
            } else {
                assert!(target.is_none(), "{declaration}");
            }
        }
        engine.close(&sibling);
        index(&mut engine, &origin);
        assert_eq!(
            query_type(&mut engine, &QueryReadMemo::default())
                .unwrap()
                .0,
            builtin
        );
    }

    #[test]
    fn completion_indexes_a_full_fallback_without_preloading_after_an_early_match() {
        let project = TestProject::new();
        let first = project.write(
            "a.go",
            "package sample\ntype Shape struct{}\nfunc (Shape) First() {}\n",
        );
        let second = project.write("b.go", "package sample\nfunc (Shape) Second() {}\n");
        let mut engine = Engine::new(project.root.clone());
        let workspace = project.workspace(&["a.go", "b.go"], false);
        assert!(engine.install_workspace(engine.workspace_load(), workspace));
        let mut snapshot = engine.snapshot();
        let workspace = snapshot.workspace().unwrap();
        let package = workspace.package_of_file(&first).unwrap();
        let mut request = CompletionRead::new(None);
        let mut resolver = snapshot.resolver_with_completion(workspace, Some(&mut request));
        resolver.memoize_completion_lookups();

        assert!(
            resolver
                .find_symbol(package, "First", Some("Shape"))
                .unwrap()
                .is_some()
        );
        assert!(
            resolver
                .indexes
                .declaration_ticket(&crate::workspace::path_key(&second))
                .is_none()
        );
        assert!(matches!(
            resolver.indexes.lookup_files(package, None).unwrap(),
            PackageLookupFiles::All(_)
        ));
        assert!(
            resolver
                .find_symbol(package, "Missing", Some("Shape"))
                .unwrap()
                .is_none()
        );
        let lookup = PackageLookup::Symbol("Second", Some("Shape"));
        let files = resolver
            .indexes
            .lookup_files(package, Some(lookup))
            .unwrap();
        let PackageLookupFiles::Indexed(index) = &files else {
            panic!("the full fallback should supply a private package index");
        };
        assert_eq!(index.files, [first, second.clone()]);
        assert!(!index.persistent_eligible);
        assert_eq!(files.iter(lookup).collect::<Vec<_>>(), [second.as_path()]);
    }

    #[test]
    fn complete_views_require_selected_reliable_files_and_current_overlays() {
        let project = TestProject::new();
        let origin = project.write("origin.go", "package sample\nvar Value string\n");
        let sibling = project.write("sibling.go", "package sample\nvar Other int\n");
        let missing = project.root.join("missing.go");
        let mut engine = Engine::new(project.root.clone());
        assert!(engine.install_workspace(
            engine.workspace_load(),
            project.workspace(&["origin.go", "sibling.go", "missing.go"], false),
        ));
        let id = "example.test/sample";
        {
            let mut snapshot = engine.snapshot();
            let workspace = snapshot.workspace().unwrap();
            let package = workspace.package(id).unwrap();
            assert!(workspace.package_files(package).any(|file| file == missing));
            assert!(
                snapshot
                    .diagnostic_resolver(workspace, None)
                    .indexes
                    .prepare_package_index(package)
                    .unwrap()
                    .is_none()
            );
        }
        assert!(lookup(&mut engine, id, &QueryReadMemo::default()).is_none());

        assert!(engine.install_workspace(
            engine.workspace_load(),
            project.workspace(&["origin.go", "sibling.go"], false),
        ));
        index(&mut engine, &origin);
        let memo = QueryReadMemo::default();
        assert!(lookup(&mut engine, id, &memo).is_some());
        for overlay in [
            "package sample\nvar Broken = (\n",
            "package other\nvar Other int\n",
            "//go:build never\n\npackage sample\nvar Other int\n",
        ] {
            engine.open(sibling.clone(), overlay.to_owned(), 1).unwrap();
            index(&mut engine, &origin);
            assert!(
                lookup(&mut engine, id, &QueryReadMemo::default()).is_none(),
                "{overlay}"
            );
            assert!(!engine.query_overlays_current(&memo));
        }
        engine.close(&sibling);
        index(&mut engine, &origin);
        assert!(lookup(&mut engine, id, &QueryReadMemo::default()).is_some());
        engine
            .open(
                project.root.join("draft.go"),
                format!(
                    "package sample\n/*{}*/",
                    " ".repeat(super::super::source::LARGE_OPEN_BYTES)
                ),
                1,
            )
            .unwrap();
        index(&mut engine, &origin);
        assert!(lookup(&mut engine, id, &QueryReadMemo::default()).is_none());
    }

    #[test]
    fn test_variants_and_new_draft_paths_have_distinct_complete_candidates() {
        let project = TestProject::new();
        let source = project.write("a.go", "package sample\nvar A int\n");
        let internal = project.write("a_test.go", "package sample\ntype string int\n");
        let external = project.write("e_test.go", "package sample_test\nvar string int\n");
        let production = "example.test/sample";
        let tests = "example.test/sample [example.test/sample.test]";
        let external_tests = "example.test/sample_test [example.test/sample.test]";
        let listing = [
            json!({"Dir": project.root, "ImportPath": production, "Name": "sample", "GoFiles": ["a.go"]}),
            json!({"Dir": project.root, "ImportPath": tests, "Name": "sample", "ForTest": production, "GoFiles": ["a.go", "a_test.go"]}),
            json!({"Dir": project.root, "ImportPath": external_tests, "Name": "sample_test", "ForTest": production, "GoFiles": ["e_test.go"]}),
        ].map(|package| package.to_string()).join("\n");
        let mut engine = Engine::new(project.root.clone());
        assert!(engine.install_workspace(
            engine.workspace_load(),
            Workspace::from_test_listing(std::slice::from_ref(&project.root), &listing, true)
        ));
        let warm = |engine: &mut Engine| {
            let mut snapshot = engine.snapshot();
            let workspace = snapshot.workspace().unwrap();
            let mut resolver = snapshot.diagnostic_resolver(workspace, None);
            for id in [production, tests, external_tests] {
                let package = workspace.package(id).unwrap();
                resolver
                    .indexes
                    .prepare_package_index(package)
                    .unwrap()
                    .unwrap();
            }
        };
        warm(&mut engine);
        let memo = QueryReadMemo::default();
        let candidates = |engine: &mut Engine, id: &str, memo: &QueryReadMemo| {
            PackageLookupFiles::Indexed(lookup(engine, id, memo).unwrap())
                .iter(PackageLookup::Symbol("string", None))
                .map(Path::to_owned)
                .collect::<Vec<_>>()
        };
        assert!(candidates(&mut engine, production, &memo).is_empty());
        assert_eq!(candidates(&mut engine, tests, &memo), [internal]);
        assert_eq!(
            candidates(&mut engine, external_tests, &memo),
            [external.clone()]
        );
        let draft = source.with_file_name("new.go");
        engine
            .open(draft.clone(), "package sample\nvar string int\n".into(), 1)
            .unwrap();
        assert!(!engine.query_overlays_current(&memo));
        warm(&mut engine);
        assert_eq!(
            candidates(&mut engine, production, &QueryReadMemo::default()),
            [draft.clone()]
        );
        assert_eq!(
            candidates(&mut engine, external_tests, &QueryReadMemo::default()),
            [external]
        );
        engine.close(&draft);
        warm(&mut engine);
        assert!(candidates(&mut engine, production, &QueryReadMemo::default()).is_empty());
    }

    #[test]
    fn test_draft_selection_keeps_unrelated_live_and_exact_indexes() {
        let project = TestProject::new();
        project.write("a.go", "package sample\nvar Production int\n");
        let prod = "example.test/sample";
        let mut engine = Engine::new(project.root.clone());
        assert!(
            engine.install_workspace(engine.workspace_load(), project.workspace(&["a.go"], true))
        );
        let regular = project.root.join("regular.go");
        let internal = project.root.join("inside_test.go");
        let external = project.root.join("outside_test.go");
        let moving = project.root.join("moving_test.go");
        engine
            .open(
                regular.clone(),
                "package sample\nvar Ordinary int\n".into(),
                1,
            )
            .unwrap();
        let production = index_by_id(&mut engine, prod);
        let memo = QueryReadMemo::default();
        assert!(Arc::ptr_eq(
            &production,
            &lookup(&mut engine, prod, &memo).unwrap()
        ));
        engine
            .open(
                internal.clone(),
                "package sample\nvar Internal int\n".into(),
                1,
            )
            .unwrap();
        engine
            .open(
                external.clone(),
                "package sample_test\nvar External int\n".into(),
                1,
            )
            .unwrap();
        let [inside, outside] = [&internal, &external].map(|path| {
            let mut snap = engine.snapshot();
            let doc = snap.document(path).unwrap().unwrap();
            snap.active_package(snap.workspace().unwrap(), doc.indexed())
                .unwrap()
                .id()
                .to_owned()
        });
        let inner = index_by_id(&mut engine, &inside);
        let outer = index_by_id(&mut engine, &outside);
        assert_eq!(inner.files.len(), 3);
        assert_eq!(outer.files, [external.clone()]);
        engine
            .open(moving.clone(), "package sample\nvar Moved int\n".into(), 1)
            .unwrap();
        assert!(lookup(&mut engine, &inside, &QueryReadMemo::default()).is_none());
        assert!(Arc::ptr_eq(&outer, &index_by_id(&mut engine, &outside)));
        let has_moved = |engine: &mut Engine, id| {
            !index_by_id(engine, id)
                .candidates(PackageLookup::Symbol("Moved", None))
                .is_empty()
        };
        assert!(has_moved(&mut engine, &inside));
        assert!(!has_moved(&mut engine, prod));
        replace(
            &mut engine,
            &moving,
            "package sample_test\nvar Moved int\n",
            2,
        );
        assert!(!has_moved(&mut engine, &inside));
        assert!(has_moved(&mut engine, &outside));
        engine.close(&moving);
        assert!(!has_moved(&mut engine, &outside));
        assert!(engine.query_overlays_current(&memo));
        assert!(Arc::ptr_eq(&production, &index_by_id(&mut engine, prod)));
        engine.close(&regular);
        assert!(!engine.query_overlays_current(&memo));
        assert!(lookup(&mut engine, &inside, &QueryReadMemo::default()).is_none());
    }

    #[test]
    fn exact_overlay_indexes_follow_selected_files_and_preserve_disk_variants() {
        let project = TestProject::new();
        let source_text = "package sample\nvar Production int\n";
        let internal_text = "package sample\nvar Internal int\n";
        let external_text = "package sample_test\nvar External int\n";
        let source = project.write("a.go", source_text);
        let internal = project.write("a_test.go", internal_text);
        let external = project.write("e_test.go", external_text);
        let production = "example.test/sample";
        let tests = "example.test/sample [example.test/sample.test]";
        let external_tests = "example.test/sample_test [example.test/sample.test]";
        let listing = [
            json!({"Dir": project.root, "ImportPath": production, "Name": "sample", "GoFiles": ["a.go"]}),
            json!({"Dir": project.root, "ImportPath": tests, "Name": "sample", "ForTest": production, "GoFiles": ["a.go", "a_test.go"]}),
            json!({"Dir": project.root, "ImportPath": external_tests, "Name": "sample_test", "ForTest": production, "GoFiles": ["e_test.go"]}),
        ].map(|package| package.to_string()).join("\n");
        let mut engine = Engine::new(project.root.clone());
        assert!(engine.install_workspace(
            engine.workspace_load(),
            Workspace::from_test_listing(std::slice::from_ref(&project.root), &listing, true),
        ));
        let ids = [production, tests, external_tests];
        let disk = ids.map(|id| index_by_id(&mut engine, id));
        let cache = engine.state.shared_disk.clone();
        assert_eq!(cache.overlay_package_index_count(), 0);

        for (path, text) in [
            (&source, source_text),
            (&internal, internal_text),
            (&external, external_text),
        ] {
            engine
                .open(path.clone(), text.replace("int", "string"), 1)
                .unwrap();
        }
        let [prod_overlay, test_overlay, external_overlay] =
            ids.map(|id| index_by_id(&mut engine, id));
        assert_eq!(cache.overlay_package_index_count(), 3);
        let retired_test = Arc::downgrade(&test_overlay);
        drop(test_overlay);

        replace(
            &mut engine,
            &internal,
            "package sample\nvar Updated int\n",
            2,
        );
        assert_eq!(cache.overlay_package_index_count(), 2);
        cache.wait_for_overlay_retirement();
        assert!(retired_test.upgrade().is_none());
        assert!(Arc::ptr_eq(
            &prod_overlay,
            &index_by_id(&mut engine, production)
        ));
        assert!(Arc::ptr_eq(
            &external_overlay,
            &index_by_id(&mut engine, external_tests)
        ));
        index_by_id(&mut engine, tests);

        let draft = project.root.join("draft.go");
        engine
            .open(draft.clone(), "package sample\nvar Draft int\n".into(), 1)
            .unwrap();
        assert_eq!(cache.overlay_package_index_count(), 1);
        assert!(Arc::ptr_eq(
            &external_overlay,
            &index_by_id(&mut engine, external_tests)
        ));
        for id in [production, tests] {
            assert_eq!(
                index_by_id(&mut engine, id)
                    .candidates(PackageLookup::Symbol("Draft", None))
                    .len(),
                1
            );
        }
        engine.close(&draft);
        assert_eq!(cache.overlay_package_index_count(), 1);
        replace(&mut engine, &internal, internal_text, 3);
        replace(&mut engine, &source, source_text, 2);
        assert!(Arc::ptr_eq(&disk[0], &index_by_id(&mut engine, production)));
        assert!(Arc::ptr_eq(&disk[1], &index_by_id(&mut engine, tests)));
        assert_eq!(cache.overlay_package_index_count(), 1);

        for path in [&source, &internal, &external] {
            engine.close(path);
        }
        assert_eq!(cache.overlay_package_index_count(), 0);
        for (id, disk) in ids.into_iter().zip(disk) {
            assert!(Arc::ptr_eq(&disk, &index_by_id(&mut engine, id)));
        }
    }

    #[test]
    fn exact_overlay_reclamation_preserves_another_build_group() {
        let project = TestProject::new();
        let module = "module example.test/sample\n\ngo 1.22\n";
        project.write("one/go.mod", module);
        project.write("two/go.mod", module);
        let text = "package sample\nvar Value int\n";
        let first = project.write("one/api.go", text);
        let second = project.write("two/api.go", text);
        let roots = ["one", "two"].map(|dir| project.root.join(dir));
        let workspace = Workspace::load_roots(&roots, false).unwrap();
        assert_ne!(
            workspace.package_of_file(&first).unwrap().group_id(),
            workspace.package_of_file(&second).unwrap().group_id(),
        );
        let mut engine = Engine::with_roots(roots.into());
        assert!(engine.install_workspace(engine.workspace_load(), workspace));
        let first_disk = index(&mut engine, &first);
        let second_disk = index(&mut engine, &second);
        for path in [&first, &second] {
            engine
                .open(path.clone(), text.replace("int", "string"), 1)
                .unwrap();
        }
        let first_overlay = Arc::downgrade(&index(&mut engine, &first));
        let second_overlay = index(&mut engine, &second);
        let cache = engine.state.shared_disk.clone();
        assert_eq!(cache.overlay_package_index_count(), 2);

        engine.close(&first);
        assert_eq!(cache.overlay_package_index_count(), 1);
        cache.wait_for_overlay_retirement();
        assert!(first_overlay.upgrade().is_none());
        assert!(Arc::ptr_eq(&first_disk, &index(&mut engine, &first)));
        assert!(Arc::ptr_eq(&second_overlay, &index(&mut engine, &second)));

        replace(&mut engine, &second, text, 2);
        assert_eq!(cache.overlay_package_index_count(), 0);
        assert!(Arc::ptr_eq(&second_disk, &index(&mut engine, &second)));
    }

    #[test]
    fn diagnostic_snapshot_reuses_exact_indexes_without_a_live_view() {
        let project = TestProject::new();
        let origin = project.write("a.go", "package sample\ntype Shape struct {}\n");
        let sibling = project.write("b.go", "package sample\nvar Value Shape\n");
        let mut engine = Engine::new(project.root.clone());
        // A diagnostic worker installs the captured graph directly.
        engine.state.workspace = Some(Arc::new(project.workspace(&["a.go", "b.go"], false)));

        let mut snapshot = engine.snapshot();
        let workspace = snapshot.workspace().unwrap();
        let package = workspace.package_of_file(&origin).unwrap();
        let prepared = {
            let mut resolver = snapshot.diagnostic_resolver(workspace, None);
            assert!(resolver.indexes.package_view.is_none());
            let prepared = resolver
                .indexes
                .prepare_package_index(package)
                .unwrap()
                .unwrap();
            let PackageLookupFiles::Indexed(index) =
                resolver.indexes.lookup_files(package, None).unwrap()
            else {
                panic!("diagnostics should reuse the index prepared from this snapshot");
            };
            assert!(Arc::ptr_eq(&prepared, &index));
            prepared
        };

        let mut resolver = snapshot.diagnostic_resolver(workspace, None);
        let lookups = resolver.indexes.lookup_files(package, None).unwrap();
        let PackageLookupFiles::Indexed(index) = &lookups else {
            panic!("a later snapshot should verify and reuse the cached exact index");
        };
        assert!(Arc::ptr_eq(&prepared, index));
        assert_eq!(
            lookups
                .iter(PackageLookup::Symbol("Value", None))
                .collect::<Vec<_>>(),
            [sibling.as_path()],
        );
        assert_eq!(lookups.iter(PackageLookup::Type("Missing")).count(), 0);
    }

    #[test]
    fn declaration_candidates_reuse_indexes_while_current_ranges_follow_edits() {
        let project = TestProject::new();
        let declaration = "package sample\ntype Shape struct { Field int }\n\
                           func (Shape) Method() {}\n";
        let path = project.write("api.go", declaration);
        let sibling = project.write("other.go", "package sample\nvar Other bool\n");
        let mut engine = Engine::new(project.root.clone());
        assert!(engine.install_workspace(
            engine.workspace_load(),
            project.workspace(&["api.go", "other.go"], false),
        ));

        let disk = index(&mut engine, &path);
        assert!(Arc::ptr_eq(&disk, &index(&mut engine, &path)));
        let candidates = PackageLookupFiles::Indexed(disk.clone());
        for lookup in [
            PackageLookup::Type("Shape"),
            PackageLookup::Symbol("Field", Some("Shape")),
            PackageLookup::Symbol("Method", Some("Shape")),
            PackageLookup::Receiver("Shape"),
        ] {
            assert_eq!(
                candidates.iter(lookup).collect::<Vec<_>>(),
                [path.as_path()]
            );
        }
        assert_eq!(
            candidates
                .iter(PackageLookup::Symbol("Other", None))
                .collect::<Vec<_>>(),
            [sibling.as_path()]
        );
        assert_eq!(candidates.iter(PackageLookup::Type("Other")).count(), 0);

        engine.open(path.clone(), declaration.into(), 1).unwrap();
        let overlay = index(&mut engine, &path);
        assert!(Arc::ptr_eq(&disk, &overlay));
        let moved = "package sample\n\n/*😀*/ type Shape struct { Field int }\n\
                     func (Shape) Method() { _ = 1 }\n";
        engine
            .edit(
                &path,
                &[TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: moved.into(),
                }],
                2,
            )
            .unwrap();
        assert!(Arc::ptr_eq(&overlay, &index(&mut engine, &path)));
        {
            let mut snapshot = engine.snapshot();
            let workspace = snapshot.workspace().unwrap();
            let package = workspace.package_of_file(&path).unwrap();
            let mut resolver = snapshot.resolver(workspace);
            let PackageLookupFiles::Indexed(warm) =
                resolver.indexes.lookup_files(package, None).unwrap()
            else {
                panic!("warm navigation should reuse the verified package index");
            };
            assert!(Arc::ptr_eq(&overlay, &warm));
            let found = resolver
                .find_symbol(package, "Shape", None)
                .unwrap()
                .unwrap();
            assert_eq!(found.symbol.range.start, Position::new(2, 12));
            assert_eq!(found.symbol.range.end, Position::new(2, 17));
        }

        engine
            .edit(
                &path,
                &[TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: moved.replace("Field int", "Renamed int"),
                }],
                3,
            )
            .unwrap();
        let signature = index(&mut engine, &path);
        assert!(!Arc::ptr_eq(&signature, &overlay));
        let candidates = PackageLookupFiles::Indexed(signature);
        assert_eq!(
            candidates
                .iter(PackageLookup::Symbol("Field", Some("Shape")))
                .count(),
            0
        );
        assert_eq!(
            candidates
                .iter(PackageLookup::Symbol("Renamed", Some("Shape")))
                .count(),
            1
        );

        engine.close(&path);
        assert!(Arc::ptr_eq(&disk, &index(&mut engine, &path)));
        let moved_disk = moved.replace("_ = 1", "_ = 2");
        project.write("api.go", &moved_disk);
        assert!(Arc::ptr_eq(&disk, &index(&mut engine, &path)));
        project.write("api.go", &moved_disk.replace("Shape", "Circle"));
        {
            let mut snapshot = engine.snapshot();
            let workspace = snapshot.workspace().unwrap();
            let package = workspace.package_of_file(&path).unwrap();
            let mut resolver = snapshot.resolver(workspace);
            assert!(matches!(
                resolver.indexes.lookup_files(package, None).unwrap(),
                PackageLookupFiles::All(_),
            ));
            assert!(
                resolver
                    .find_symbol(package, "Circle", None)
                    .unwrap()
                    .is_some()
            );
        }
        assert!(!Arc::ptr_eq(&disk, &index(&mut engine, &path)));
    }

    #[test]
    fn large_package_replays_reuse_proven_candidates_in_navigation_and_captured_diagnostics() {
        let project = TestProject::new();
        let source = "package sample\nfunc use(){ F0671_00(); MissingName() }\n";
        let origin = project.write("origin.go", source);
        let mut names = vec!["origin.go".to_owned()];
        for ordinal in 1..672 {
            let mut source = format!("package sample\nfunc F{ordinal:04}_00() {{}}\n");
            for name in 1..20 {
                writeln!(source, "func GeneratedFixtureLongPackageDeclarationDistinctAcrossFiles_{ordinal:04}_{name:02}() {{}}")
                    .unwrap();
            }
            let file = format!("file_{ordinal:04}.go");
            project.write(&file, &source);
            names.push(file);
        }
        let mut engine = Engine::new(project.root.clone());
        let id = "example.test/sample";
        let install = |engine: &mut Engine, names: &[String]| {
            let names = names.iter().map(String::as_str).collect::<Vec<_>>();
            let workspace = project.workspace(&names, false);
            assert!(engine.install_workspace(engine.workspace_load(), workspace));
        };
        install(&mut engine, &names);
        engine.open(origin.clone(), source.into(), 1).unwrap();

        let diagnose = |engine: &mut Engine, document: &Path| {
            let run = |engine: &mut Engine| {
                let key = engine.diagnostic_key(document).unwrap();
                engine
                    .capture_diagnostics(document, key)
                    .analyze(&AtomicBool::new(false))
                    .unwrap()
                    .unwrap()
            };
            CAPTURED_INDEX.set(Some(CapturedIndexProbe::default()));
            let io = DiagnosticIo::start(&crate::workspace::path_key(document));
            let quick = run(engine);
            let probe = CAPTURED_INDEX.take().unwrap();
            let cold = io.counts();
            drop(io);
            let linear = without_index(|| run(engine));
            assert_eq!(quick.items, linear.items);
            assert_eq!(quick.context_completeness, linear.context_completeness);
            (quick, probe, cold)
        };

        let navigate = |engine: &mut Engine, name: &str, indexed: bool| {
            let run = |engine: &mut Engine| {
                let memo = QueryReadMemo::default();
                let mut snapshot = engine.snapshot();
                if indexed {
                    snapshot = snapshot.with_foreground(&memo);
                }
                let workspace = snapshot.workspace().unwrap();
                let package = workspace.package(id).unwrap();
                let mut resolver = snapshot.resolver(workspace);
                let probe = NavigationProbe::default();
                resolver.indexes.navigation = Some(&probe);
                let result = resolver
                    .find_symbol(package, name, None)
                    .unwrap()
                    .map(|found| found.location());
                (result, probe.into_counts())
            };
            if indexed {
                run(engine)
            } else {
                without_index(|| run(engine))
            }
        };

        let mut current = None;
        for size in [672, 594, 238, 672] {
            install(&mut engine, &names[..size]);
            let name = format!("F{:04}_00", size - 1);
            let live = index(&mut engine, &origin);
            assert_eq!(live.files.len(), size);
            assert!(Arc::ptr_eq(
                &live,
                &lookup(&mut engine, id, &QueryReadMemo::default()).unwrap()
            ));
            if current.is_none() {
                assert!(
                    engine
                        .state
                        .shared_disk
                        .cached_package_diagnostics(&live)
                        .is_none()
                );
            }
            for replay in 0..2 {
                let (absent, misses) = navigate(&mut engine, "MissingName", true);
                assert_eq!(absent, navigate(&mut engine, "MissingName", false).0);
                assert!(absent.is_none());
                assert_eq!(misses.package_index_hits, 1);
                assert_eq!(misses.package_index_negative_names, 1);
                assert_eq!(misses.declaration_hits + misses.declaration_misses, 0);
                let (found, hits) = navigate(&mut engine, &name, true);
                assert_eq!(found, navigate(&mut engine, &name, false).0);
                assert_eq!(
                    found,
                    Some((
                        project.root.join(&names[size - 1]),
                        Range::new(Position::new(1, 5), Position::new(1, 13))
                    ))
                );
                assert_eq!(hits.package_index_hits, 1);
                assert_eq!(hits.declaration_hits + hits.declaration_misses, 1);
                assert_eq!(misses.disk_reads + hits.disk_reads, 0);
                assert_eq!(misses.ast_parses + hits.ast_parses, 0);
                let (_, diagnostic, cold) = diagnose(&mut engine, &origin);
                assert!(Arc::ptr_eq(&live, diagnostic.index.as_ref().unwrap()));
                assert_eq!(diagnostic.directories, usize::from(cfg!(windows)));
                if replay != 0 {
                    assert_eq!((cold.reads, cold.parses), (0, 0));
                }
                assert!(
                    engine
                        .state
                        .shared_disk
                        .cached_package_diagnostics(&live)
                        .is_some()
                );
            }
            let (exact, proof) = engine.state.shared_disk.package_index_weights(
                &LivePackageKey {
                    graph: engine.state.completion_graph_generation,
                    id: id.to_owned(),
                    production: None,
                },
                &live,
            );
            let (exact, proof) = (exact.unwrap(), proof.unwrap());
            eprintln!(
                "selected_files={size} index_bytes={} exact_admitted_bytes={exact} live_admitted_bytes={proof} navigation_candidates=0/1 diagnostics_directory_enumerations={} hot_source_reads=0 hot_parses=0 hot_fallbacks=0",
                live.cache_weight(),
                usize::from(cfg!(windows))
            );
            current = Some(live);
        }

        let candidate = project.root.join(names.last().unwrap());
        engine
            .open(
                candidate.clone(),
                "package sample\n\n/*😀*/ func F0671_00() {}\n".into(),
                1,
            )
            .unwrap();
        let overlay = index(&mut engine, &origin);
        assert!(!Arc::ptr_eq(current.as_ref().unwrap(), &overlay));
        assert_eq!(
            navigate(&mut engine, "F0671_00", true).0,
            navigate(&mut engine, "F0671_00", false).0
        );
        assert_eq!(
            navigate(&mut engine, "F0671_00", true).0.unwrap().1.start,
            Position::new(2, 12)
        );
        assert!(Arc::ptr_eq(
            &overlay,
            diagnose(&mut engine, &origin).1.index.as_ref().unwrap()
        ));
        engine.close(&candidate);
        index(&mut engine, &origin);
        project.write(names.last().unwrap(), "package sample\nfunc Changed() {}\n");
        let (report, stale, _) = diagnose(&mut engine, &origin);
        assert!(stale.index.is_none());
        assert!(
            report
                .items
                .iter()
                .any(|item| item.message.contains("F0671_00"))
        );

        let tagged = "tagged.go".to_owned();
        let tagged_path = project.write(
            &tagged,
            "//go:build wave2\n\npackage sample\nfunc F0671_00() {}\n",
        );
        names.pop();
        names.push(tagged);
        install(&mut engine, &names);
        let tagged = index(&mut engine, &origin);
        let target = navigate(&mut engine, "F0671_00", true).0;
        assert_eq!(target, navigate(&mut engine, "F0671_00", false).0);
        assert_eq!(target.unwrap().0, tagged_path);
        assert!(Arc::ptr_eq(
            &tagged,
            diagnose(&mut engine, &origin).1.index.as_ref().unwrap()
        ));

        let test_name = "selected_test.go";
        let test_source = "package sample\nfunc TestOnly() { F0671_00(); VariantMissing() }\n";
        let test_path = project.write(test_name, test_source);
        let test_id = "example.test/sample [example.test/sample.test]";
        let test_names = names
            .iter()
            .map(String::as_str)
            .chain([test_name])
            .collect::<Vec<_>>();
        let listing = [
            json!({"Dir": project.root, "ImportPath": id, "Name": "sample", "GoFiles": names}),
            json!({"Dir": project.root, "ImportPath": test_id, "Name": "sample", "ForTest": id, "GoFiles": test_names}),
        ].map(|package| package.to_string()).join("\n");
        assert!(engine.install_workspace(
            engine.workspace_load(),
            Workspace::from_test_listing(std::slice::from_ref(&project.root), &listing, true)
        ));
        engine
            .open(test_path.clone(), test_source.into(), 1)
            .unwrap();
        index(&mut engine, &origin);
        let tests = index(&mut engine, &test_path);
        let symbol = PackageLookup::Symbol("TestOnly", None);
        assert!(
            lookup(&mut engine, id, &QueryReadMemo::default())
                .unwrap()
                .candidates(symbol)
                .is_empty()
        );
        assert_eq!(tests.files.len(), 673);
        assert_eq!(
            PackageLookupFiles::Indexed(tests.clone())
                .iter(symbol)
                .collect::<Vec<_>>(),
            [test_path.as_path()]
        );
        assert!(Arc::ptr_eq(
            &tests,
            &lookup(&mut engine, test_id, &QueryReadMemo::default()).unwrap()
        ));
        let (report, diagnostic, cold) = diagnose(&mut engine, &test_path);
        assert!(Arc::ptr_eq(&tests, diagnostic.index.as_ref().unwrap()));
        assert_eq!(report.items.len(), 1);
        assert!(report.items[0].message.contains("VariantMissing"));
        assert_eq!((cold.reads, cold.parses), (0, 0));
    }
}
