use std::collections::hash_map::Entry;
use std::ffi::OsStr;
use std::hash::Hash;
use std::mem::size_of_val;

use super::*;
use crate::workspace::FileId as WorkspaceFileId;

#[derive(Debug)]
pub(super) enum BuildError {
    Cancelled,
    Width,
}

type BuildResult<T> = std::result::Result<T, BuildError>;

pub(super) trait IndexWidth: Copy + Default + Eq + Hash + Ord {
    fn checked(value: usize) -> BuildResult<Self>;
    fn offset(self) -> usize;
}

impl IndexWidth for u32 {
    fn checked(value: usize) -> BuildResult<Self> {
        Self::try_from(value).map_err(|_| BuildError::Width)
    }

    fn offset(self) -> usize {
        self as usize
    }
}

impl IndexWidth for usize {
    fn checked(value: usize) -> BuildResult<Self> {
        Ok(value)
    }

    fn offset(self) -> usize {
        self
    }
}

#[derive(Clone, Copy, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(super) struct TypeId<W = u32>(W);
#[derive(Clone, Copy, Eq, Hash, Ord, PartialEq, PartialOrd)]
struct MethodId<W = u32>(W);
#[derive(Clone, Copy, Eq, Hash, Ord, PartialEq, PartialOrd)]
struct FileId<W = u32>(W);
#[derive(Clone, Copy)]
struct NameId<W>(W);

#[derive(Clone, Copy)]
struct TypeIdentity<W> {
    package: W,
    name: NameId<W>,
}

struct Names<W> {
    bytes: Box<str>,
    offsets: Box<[W]>,
}

impl<W: IndexWidth> Names<W> {
    fn get(&self, id: NameId<W>) -> &str {
        let offset = id.0.offset();
        &self.bytes[self.offsets[offset].offset()..self.offsets[offset + 1].offset()]
    }

    fn owned_bytes(&self) -> usize {
        self.bytes.len() + size_of_val(self.offsets.as_ref())
    }
}

struct Slices<W, T> {
    offsets: Box<[W]>,
    values: Box<[T]>,
}

impl<W: IndexWidth, T> Slices<W, T> {
    fn range(&self, range: std::ops::Range<usize>) -> &[T] {
        &self.values[self.offsets[range.start].offset()..self.offsets[range.end].offset()]
    }

    fn get(&self, index: usize) -> &[T] {
        self.range(index..index + 1)
    }

    fn owned_bytes(&self) -> usize {
        size_of_val(self.offsets.as_ref()) + size_of_val(self.values.as_ref())
    }
}

struct SliceBuilder<W, T> {
    offsets: Vec<W>,
    values: Vec<T>,
}

impl<W: IndexWidth, T: Ord> SliceBuilder<W, T> {
    fn new(len: usize, values: usize) -> Self {
        let mut offsets = Vec::with_capacity(len + 1);
        offsets.push(W::default());
        Self {
            offsets,
            values: Vec::with_capacity(values),
        }
    }

    fn push(&mut self, mut values: Vec<T>) -> BuildResult<()> {
        values.sort_unstable();
        values.dedup();
        self.values.extend(values);
        self.end_slice()
    }

    fn end_slice(&mut self) -> BuildResult<()> {
        self.offsets.push(W::checked(self.values.len())?);
        Ok(())
    }

    fn finish(self) -> Slices<W, T> {
        Slices {
            offsets: self.offsets.into_boxed_slice(),
            values: self.values.into_boxed_slice(),
        }
    }
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
struct PackedArity<W> {
    // Sorting puts the unknown bucket first, independently of known arities.
    kind: u8,
    parameters: W,
    results: W,
}

impl<W: IndexWidth> PackedArity<W> {
    fn new(arity: Option<Arity>) -> BuildResult<Self> {
        let (parameters, results, variadic) = arity.unwrap_or_default();
        Ok(Self {
            kind: arity.map_or(0, |_| if variadic { 2 } else { 1 }),
            parameters: W::checked(parameters)?,
            results: W::checked(results)?,
        })
    }
}

pub(super) struct MethodTable<W> {
    methods: Slices<W, PackedArity<W>>,
    types: Slices<W, TypeId<W>>,
}

impl<W: IndexWidth> MethodTable<W> {
    fn matching(&self, id: MethodId<W>, arity: Option<Arity>) -> (&[TypeId<W>], &[TypeId<W>]) {
        let row = id.0.offset();
        let start = self.methods.offsets[row].offset();
        let end = self.methods.offsets[row + 1].offset();
        let Some(arity) = arity else {
            return (self.types.range(start..end), &[]);
        };
        let arities = self.methods.get(row);
        let unknown = if arities.first().is_some_and(|arity| arity.kind == 0) {
            self.types.get(start)
        } else {
            &[]
        };
        let exact = PackedArity::new(Some(arity))
            .ok()
            .and_then(|arity| arities.binary_search(&arity).ok())
            .map_or(&[][..], |position| self.types.get(start + position));
        (unknown, exact)
    }

    fn owned_bytes(&self) -> usize {
        self.methods.owned_bytes() + self.types.owned_bytes()
    }
}

pub(super) struct DensePostings<W> {
    names: Names<W>,
    packages: Box<[NameId<W>]>,
    types: Box<[TypeIdentity<W>]>,
    type_lookup: Box<[TypeId<W>]>,
    methods: Box<[NameId<W>]>,
    method_lookup: Box<[MethodId<W>]>,
    files: Box<[Arc<Path>]>,
    owned_path_bytes: usize,
    shared_path_bytes: usize,
    pub(super) receivers: MethodTable<W>,
    pub(super) interfaces: MethodTable<W>,
    declarations: Slices<W, FileId<W>>,
    derived: Slices<W, TypeId<W>>,
    pub(super) implicit_error: Box<[TypeId<W>]>,
    unknown: Box<[TypeId<W>]>,
    pub(super) uncertain: Box<[W]>,
    local_types: Box<[FileId<W>]>,
}

impl<W: IndexWidth> DensePostings<W> {
    pub(super) fn package_id(&self, number: W) -> &str {
        self.names.get(self.packages[number.offset()])
    }

    pub(super) fn type_package(&self, id: TypeId<W>) -> W {
        self.types[id.0.offset()].package
    }

    pub(super) fn type_name(&self, id: TypeId<W>) -> &str {
        self.names.get(self.types[id.0.offset()].name)
    }

    pub(super) fn type_id(&self, package_id: &str, name: &str) -> Option<TypeId<W>> {
        let package = self
            .packages
            .binary_search_by(|&id| self.names.get(id).cmp(package_id))
            .ok()?;
        let package = W::checked(package).expect("published package number fits");
        let index = self
            .type_lookup
            .binary_search_by(|&id| {
                (self.type_package(id), self.type_name(id)).cmp(&(package, name))
            })
            .ok()?;
        Some(self.type_lookup[index])
    }

    pub(super) fn files(&self, id: TypeId<W>) -> impl Iterator<Item = &Path> {
        self.declarations
            .get(id.0.offset())
            .iter()
            .map(|id| self.files[id.0.offset()].as_ref())
    }

    pub(super) fn local_types(&self) -> impl Iterator<Item = &Path> {
        self.local_types
            .iter()
            .map(|id| self.files[id.0.offset()].as_ref())
    }

    pub(super) fn inherited(
        &self,
        seeds: impl IntoIterator<Item = TypeId<W>>,
    ) -> HashSet<TypeId<W>> {
        let mut types = HashSet::new();
        let mut pending = Vec::new();
        for ty in seeds {
            if types.insert(ty) {
                pending.push(ty);
            }
        }
        while let Some(ty) = pending.pop() {
            for &derived in self.derived.get(ty.0.offset()) {
                if types.insert(derived) {
                    pending.push(derived);
                }
            }
        }
        types
    }

    pub(super) fn unknown_seeds(&self) -> impl Iterator<Item = TypeId<W>> + '_ {
        self.unknown.iter().copied()
    }

    pub(super) fn matching<'a>(
        &'a self,
        postings: &'a MethodTable<W>,
        name: &str,
        arity: Option<Arity>,
    ) -> impl Iterator<Item = TypeId<W>> + use<'a, W> {
        let matching = self
            .method_lookup
            .binary_search_by(|id| self.names.get(self.methods[id.0.offset()]).cmp(name))
            .ok()
            .map(|position| postings.matching(self.method_lookup[position], arity));
        matching
            .into_iter()
            .flat_map(|(unknown, exact)| unknown.iter().chain(exact).copied())
    }

    pub(super) fn shape_matches(
        &self,
        shape: &MethodShape,
    ) -> impl Iterator<Item = TypeId<W>> + '_ {
        let arity = Some((shape.parameters, shape.results, shape.variadic));
        self.matching(&self.receivers, &shape.name, arity)
            .chain(self.interface_shape_matches(shape))
    }

    pub(super) fn interface_shape_matches(
        &self,
        shape: &MethodShape,
    ) -> impl Iterator<Item = TypeId<W>> + '_ {
        let arity = Some((shape.parameters, shape.results, shape.variadic));
        self.matching(&self.interfaces, &shape.name, arity).chain(
            (shape.name == "Error" && arity == Some((0, 1, false)))
                .then_some(&self.implicit_error)
                .into_iter()
                .flatten()
                .copied(),
        )
    }

    pub(super) fn report_layout(&self, generation: u64, include_tests: bool, owner_bytes: usize) {
        let owned_bytes = owner_bytes
            + self.owned_path_bytes
            + self.names.owned_bytes()
            + size_of_val(self.packages.as_ref())
            + size_of_val(self.types.as_ref())
            + size_of_val(self.type_lookup.as_ref())
            + size_of_val(self.methods.as_ref())
            + size_of_val(self.method_lookup.as_ref())
            + size_of_val(self.files.as_ref())
            + self.receivers.owned_bytes()
            + self.interfaces.owned_bytes()
            + self.declarations.owned_bytes()
            + self.derived.owned_bytes()
            + size_of_val(self.implicit_error.as_ref())
            + size_of_val(self.unknown.as_ref())
            + size_of_val(self.uncertain.as_ref())
            + size_of_val(self.local_types.as_ref());
        telemetry::event!("postings_layout", {
            "generation": generation, "include_tests": include_tests, "owned_bytes": owned_bytes,
            "types": self.types.len(), "methods": self.methods.len(), "indexed_files": self.files.len(),
            "packages": self.packages.len(), "name_bytes": self.names.bytes.len(),
            "path_bytes": self.owned_path_bytes, "shared_path_bytes": self.shared_path_bytes,
            "receiver_buckets": self.receivers.methods.values.len(),
            "interface_buckets": self.interfaces.methods.values.len(),
            "receiver_entries": self.receivers.types.values.len(),
            "interface_entries": self.interfaces.types.values.len(),
            "declaration_edges": self.declarations.values.len(), "derived_edges": self.derived.values.len(),
            "index_width_bytes": std::mem::size_of::<W>(),
        });
    }
}

enum PendingRow<T> {
    Empty,
    One(T),
    Many(Vec<T>),
}

impl<T> Default for PendingRow<T> {
    fn default() -> Self {
        Self::Empty
    }
}

impl<T: Copy + Ord> PendingRow<T> {
    fn push(&mut self, value: T) {
        match self {
            Self::Empty => *self = Self::One(value),
            Self::One(first) => *self = Self::Many(vec![*first, value]),
            Self::Many(values) => values.push(value),
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::One(_) => 1,
            Self::Many(values) => values.len(),
        }
    }

    fn sorted_unique(&mut self) -> &[T] {
        match self {
            Self::Empty => &[],
            Self::One(value) => std::slice::from_ref(value),
            Self::Many(values) => {
                values.sort_unstable();
                values.dedup();
                values
            }
        }
    }
}

struct TypeBuilder<W> {
    identity: TypeIdentity<W>,
    files: PendingRow<FileId<W>>,
    derived: Vec<TypeId<W>>,
    implicit_error: bool,
    unknown: bool,
}

#[derive(Default)]
struct MethodBuilder<W> {
    receivers: PendingRow<(PackedArity<W>, TypeId<W>)>,
    interfaces: PendingRow<(PackedArity<W>, TypeId<W>)>,
}

#[derive(Default)]
struct NameBuilder<'a, W> {
    ids: HashMap<&'a str, NameId<W>>,
    values: Vec<&'a str>,
    byte_len: usize,
}

impl<'a, W: IndexWidth> NameBuilder<'a, W> {
    fn intern(&mut self, name: &'a str) -> BuildResult<NameId<W>> {
        let entry = match self.ids.entry(name) {
            Entry::Occupied(entry) => return Ok(*entry.get()),
            Entry::Vacant(entry) => entry,
        };
        let id = NameId(W::checked(self.values.len())?);
        self.byte_len = self
            .byte_len
            .checked_add(name.len())
            .ok_or(BuildError::Width)?;
        W::checked(self.byte_len)?;
        entry.insert(id);
        self.values.push(name);
        Ok(id)
    }

    fn finish(self, cancelled: &AtomicBool) -> BuildResult<Names<W>> {
        let Self {
            ids,
            values,
            byte_len,
        } = self;
        drop(ids);
        active(cancelled)?;
        let mut bytes = String::with_capacity(byte_len);
        let mut offsets = Vec::with_capacity(values.len() + 1);
        offsets.push(W::default());
        for (position, name) in values.into_iter().enumerate() {
            if position % 256 == 0 {
                active(cancelled)?;
            }
            bytes.push_str(name);
            offsets.push(W::checked(bytes.len())?);
        }
        Ok(Names {
            bytes: bytes.into_boxed_str(),
            offsets: offsets.into_boxed_slice(),
        })
    }
}

struct IndexBuilder<'a, W> {
    names: NameBuilder<'a, W>,
    package_numbers: HashMap<&'a str, W>,
    packages: Vec<NameId<W>>,
    type_ids: HashMap<(W, &'a str), TypeId<W>>,
    types: Vec<TypeBuilder<W>>,
    method_ids: HashMap<&'a str, MethodId<W>>,
    methods: Vec<MethodBuilder<W>>,
    method_names: Vec<NameId<W>>,
    file_ids: HashMap<&'a OsStr, FileId<W>>,
    files: Vec<(&'a Path, Option<WorkspaceFileId>)>,
    uncertain: Vec<bool>,
    local_types: Vec<FileId<W>>,
}

impl<W: IndexWidth> DensePostings<W> {
    pub(super) fn build(
        workspace: &Workspace,
        packages: &PackageSummaries,
        files: &FileSpellings,
        cancelled: &AtomicBool,
    ) -> BuildResult<Self> {
        let mut index = IndexBuilder {
            names: NameBuilder::default(),
            package_numbers: HashMap::with_capacity(packages.len()),
            packages: Vec::with_capacity(packages.len()),
            type_ids: HashMap::new(),
            types: Vec::new(),
            method_ids: HashMap::new(),
            methods: Vec::new(),
            method_names: Vec::new(),
            file_ids: HashMap::new(),
            files: Vec::new(),
            uncertain: Vec::with_capacity(packages.len()),
            local_types: Vec::new(),
        };
        // Navigation packages iterate in package ID order by spelling.
        for package in workspace.navigation_packages() {
            active(cancelled)?;
            let name = index.names.intern(package.id())?;
            let number = W::checked(index.packages.len())?;
            index.package_numbers.insert(package.id(), number);
            index.packages.push(name);
            index.uncertain.push(false);
        }
        for (id, summary) in packages {
            active(cancelled)?;
            let package = workspace.package(id).expect("active package");
            let number = index.package_numbers[id.as_str()];
            if summary.load_error {
                index.uncertain[number.offset()] = true;
            }
            for file in summary.files.iter() {
                active(cancelled)?;
                let key = path_key(file);
                let Some(source) = files.get(&key).and_then(Option::as_deref) else {
                    index.uncertain[number.offset()] = true;
                    continue;
                };
                index.add_file(workspace, package, number, (file, &key), source, cancelled)?;
            }
        }
        index.finish(workspace, cancelled)
    }
}

fn active(cancelled: &AtomicBool) -> BuildResult<()> {
    if cancelled.load(Relaxed) {
        return Err(BuildError::Cancelled);
    }
    Ok(())
}

impl<'a, W: IndexWidth> IndexBuilder<'a, W> {
    fn type_id(&mut self, package: W, name: &'a str) -> BuildResult<TypeId<W>> {
        let entry = match self.type_ids.entry((package, name)) {
            Entry::Occupied(entry) => return Ok(*entry.get()),
            Entry::Vacant(entry) => entry,
        };
        let id = TypeId(W::checked(self.types.len())?);
        let identity = TypeIdentity {
            package,
            name: self.names.intern(name)?,
        };
        entry.insert(id);
        self.types.push(TypeBuilder {
            identity,
            files: PendingRow::Empty,
            derived: Vec::new(),
            implicit_error: false,
            unknown: false,
        });
        Ok(id)
    }

    fn method_id(&mut self, name: &'a str) -> BuildResult<MethodId<W>> {
        let entry = match self.method_ids.entry(name) {
            Entry::Occupied(entry) => return Ok(*entry.get()),
            Entry::Vacant(entry) => entry,
        };
        let id = MethodId(W::checked(self.methods.len())?);
        let name_id = self.names.intern(name)?;
        entry.insert(id);
        self.method_names.push(name_id);
        self.methods.push(MethodBuilder::default());
        Ok(id)
    }

    fn file_id(
        &mut self,
        workspace: &Workspace,
        path: &'a Path,
        key: &Path,
    ) -> BuildResult<FileId<W>> {
        // Keep the exact path used by declarations, including path spelling.
        let entry = match self.file_ids.entry(path.as_os_str()) {
            Entry::Occupied(entry) => return Ok(*entry.get()),
            Entry::Vacant(entry) => entry,
        };
        let id = FileId(W::checked(self.files.len())?);
        entry.insert(id);
        self.files.push((path, workspace.file_id_at(key, path)));
        Ok(id)
    }

    fn add_file(
        &mut self,
        workspace: &Workspace,
        package: &Package,
        number: W,
        (file, key): (&'a Path, &Path),
        source: &'a InterfaceSpellings,
        cancelled: &AtomicBool,
    ) -> BuildResult<()> {
        if source.has_local_types || !source.type_names.is_empty() {
            let file = self.file_id(workspace, file, key)?;
            if source.has_local_types {
                self.local_types.push(file);
            }
            for name in &source.type_names {
                active(cancelled)?;
                let id = self.type_id(number, name)?;
                self.types[id.0.offset()].files.push(file);
            }
        }
        for (methods, interfaces) in [
            (&source.receiver_methods, false),
            (&source.interface_methods, true),
        ] {
            for method in methods {
                active(cancelled)?;
                let id = self.method_id(&method.name)?;
                let ty = self.type_id(number, &method.receiver)?;
                let entry = (PackedArity::new(method.arity)?, ty);
                let buckets = &mut self.methods[id.0.offset()];
                if interfaces {
                    buckets.interfaces.push(entry);
                } else {
                    buckets.receivers.push(entry);
                }
            }
        }
        for name in &source.uncertain_types {
            active(cancelled)?;
            let id = self.type_id(number, name)?;
            self.types[id.0.offset()].unknown = true;
        }
        if source.type_references.is_empty() {
            return Ok(());
        }

        // Resolve qualifiers in the declaring build group and test view.
        let mut qualified: HashMap<&str, Vec<W>> = HashMap::new();
        if source
            .type_references
            .iter()
            .any(|reference| reference.qualifier.is_some())
        {
            for path in &source.default_imports {
                active(cancelled)?;
                if let Some(target) = workspace.resolve_import(package, path) {
                    qualified
                        .entry(target.name())
                        .or_default()
                        .push(self.package_numbers[target.id()]);
                }
            }
            for (name, path) in &source.alias_imports {
                active(cancelled)?;
                if let Some(target) = workspace.resolve_import(package, path) {
                    qualified
                        .entry(name)
                        .or_default()
                        .push(self.package_numbers[target.id()]);
                }
            }
        }
        let dots: Vec<_> = source
            .dot_imports
            .iter()
            .filter_map(|path| workspace.resolve_import(package, path))
            .map(|target| self.package_numbers[target.id()])
            .collect();
        for reference in &source.type_references {
            active(cancelled)?;
            let owner = self.type_id(number, &reference.owner)?;
            if let Some(qualifier) = &reference.qualifier {
                if let Some(targets) = qualified.get(qualifier.as_str()) {
                    for &target in targets {
                        self.add_reference(target, &reference.target, owner, reference.alias)?;
                    }
                } else {
                    // Incomplete imports may resolve differently at exact matching.
                    self.types[owner.0.offset()].unknown = true;
                }
            } else {
                if reference.target == "error" {
                    self.types[owner.0.offset()].implicit_error = true;
                }
                for target in std::iter::once(number).chain(dots.iter().copied()) {
                    self.add_reference(target, &reference.target, owner, reference.alias)?;
                }
            }
        }
        Ok(())
    }

    fn add_reference(
        &mut self,
        package: W,
        name: &'a str,
        owner: TypeId<W>,
        alias: bool,
    ) -> BuildResult<()> {
        let target = self.type_id(package, name)?;
        if alias {
            self.types[owner.0.offset()].derived.push(target);
        }
        self.types[target.0.offset()].derived.push(owner);
        Ok(())
    }

    fn finish(
        self,
        workspace: &Workspace,
        cancelled: &AtomicBool,
    ) -> BuildResult<DensePostings<W>> {
        let Self {
            names,
            package_numbers,
            packages,
            type_ids,
            types,
            method_ids,
            methods,
            method_names,
            file_ids,
            files,
            uncertain,
            mut local_types,
        } = self;
        drop((package_numbers, type_ids, method_ids, file_ids));
        let names = names.finish(cancelled)?;

        let mut type_lookup = Vec::with_capacity(types.len());
        let mut identities = Vec::with_capacity(types.len());
        let mut declarations =
            SliceBuilder::new(types.len(), types.iter().map(|ty| ty.files.len()).sum());
        let mut derived =
            SliceBuilder::new(types.len(), types.iter().map(|ty| ty.derived.len()).sum());
        let mut implicit_error = Vec::new();
        let mut unknown = Vec::new();
        for (number, ty) in types.into_iter().enumerate() {
            if number % 64 == 0 {
                active(cancelled)?;
            }
            let id = TypeId(W::checked(number)?);
            if ty.implicit_error {
                implicit_error.push(id);
            }
            // Uncertain packages can supply names absent from the declaration
            // summary. Every outgoing reference from such a package is a seed.
            if ty.unknown || (!ty.derived.is_empty() && uncertain[ty.identity.package.offset()]) {
                unknown.push(id);
            }
            type_lookup.push(id);
            identities.push(ty.identity);
            let mut files = ty.files;
            declarations.values.extend_from_slice(files.sorted_unique());
            declarations.end_slice()?;
            derived.push(ty.derived)?;
        }
        type_lookup.sort_unstable_by_key(|id| {
            let ty = identities[id.0.offset()];
            (ty.package, names.get(ty.name))
        });
        active(cancelled)?;

        let mut method_lookup = (0..methods.len())
            .map(|position| W::checked(position).map(MethodId))
            .collect::<BuildResult<Vec<_>>>()?;
        method_lookup.sort_unstable_by_key(|id| names.get(method_names[id.0.offset()]));
        let (receivers, interfaces) = flatten_methods(methods, cancelled)?;
        let uncertain = uncertain
            .into_iter()
            .enumerate()
            .filter(|&(_, uncertain)| uncertain)
            .map(|(number, _)| W::checked(number))
            .collect::<BuildResult<Vec<_>>>()?;
        local_types.sort_unstable();
        local_types.dedup();
        active(cancelled)?;
        let mut paths = Vec::with_capacity(files.len());
        let mut owned_path_bytes = 0;
        let mut shared_path_bytes = 0;
        for (position, (file, selected)) in files.into_iter().enumerate() {
            if position % 256 == 0 {
                active(cancelled)?;
            }
            let bytes = (2 * size_of::<usize>() + file.as_os_str().len())
                .next_multiple_of(align_of::<usize>());
            if let Some(id) = selected {
                shared_path_bytes += bytes;
                paths.push(Arc::clone(workspace.file_path_arc(id)));
            } else {
                owned_path_bytes += bytes;
                paths.push(Arc::from(file));
            }
        }
        Ok(DensePostings {
            names,
            packages: packages.into_boxed_slice(),
            types: identities.into_boxed_slice(),
            type_lookup: type_lookup.into_boxed_slice(),
            methods: method_names.into_boxed_slice(),
            method_lookup: method_lookup.into_boxed_slice(),
            files: paths.into_boxed_slice(),
            owned_path_bytes,
            shared_path_bytes,
            receivers,
            interfaces,
            declarations: declarations.finish(),
            derived: derived.finish(),
            implicit_error: implicit_error.into_boxed_slice(),
            unknown: unknown.into_boxed_slice(),
            uncertain: uncertain.into_boxed_slice(),
            local_types: local_types.into_boxed_slice(),
        })
    }
}

struct MethodTableBuilder<W> {
    arities: SliceBuilder<W, PackedArity<W>>,
    types: SliceBuilder<W, TypeId<W>>,
}

impl<W: IndexWidth> MethodTableBuilder<W> {
    fn new(names: usize, entries: usize) -> Self {
        Self {
            arities: SliceBuilder::new(names, names),
            types: SliceBuilder::new(names, entries),
        }
    }

    fn push(&mut self, mut entries: PendingRow<(PackedArity<W>, TypeId<W>)>) -> BuildResult<()> {
        let entries = entries.sorted_unique();
        let mut at = 0;
        while at < entries.len() {
            let arity = entries[at].0;
            self.arities.values.push(arity);
            while at < entries.len() && entries[at].0 == arity {
                self.types.values.push(entries[at].1);
                at += 1;
            }
            self.types.end_slice()?;
        }
        self.arities.end_slice()
    }

    fn finish(self) -> MethodTable<W> {
        MethodTable {
            methods: self.arities.finish(),
            types: self.types.finish(),
        }
    }
}

fn flatten_methods<W: IndexWidth>(
    methods: Vec<MethodBuilder<W>>,
    cancelled: &AtomicBool,
) -> BuildResult<(MethodTable<W>, MethodTable<W>)> {
    let mut receivers = MethodTableBuilder::new(
        methods.len(),
        methods.iter().map(|m| m.receivers.len()).sum(),
    );
    let mut interfaces = MethodTableBuilder::new(
        methods.len(),
        methods.iter().map(|m| m.interfaces.len()).sum(),
    );
    for (position, method) in methods.into_iter().enumerate() {
        if position % 64 == 0 {
            active(cancelled)?;
        }
        receivers.push(method.receivers)?;
        interfaces.push(method.interfaces)?;
    }
    Ok((receivers.finish(), interfaces.finish()))
}

#[cfg(all(test, target_pointer_width = "64"))]
mod tests {
    use super::*;
    use crate::semantic::implementation::interface_probe::ReceiverMethod;
    use crate::test_support::TestProject;

    #[test]
    fn wide_postings_preserve_unrepresentable_arities_and_unknown_buckets() {
        let project = TestProject::new();
        let file = project.write("sample.go", "package sample\n");
        let workspace = project.workspace(&["sample.go"], true);
        let package = workspace.navigation_packages().next().unwrap();
        let narrowed = usize::try_from(u32::MAX).unwrap() + 1;
        let shape = (narrowed, 7, true);
        let spellings = Arc::new(InterfaceSpellings {
            receiver_methods: vec![
                ReceiverMethod {
                    receiver: "Wide".into(),
                    name: "Write".into(),
                    arity: Some(shape),
                },
                ReceiverMethod {
                    receiver: "Unknown".into(),
                    name: "Write".into(),
                    arity: None,
                },
            ],
            type_names: HashSet::from(["Wide".into(), "Unknown".into()]),
            ..InterfaceSpellings::default()
        });
        let packages = HashMap::from([(
            package.id().to_owned(),
            Arc::new(PackageSpellings {
                files: Arc::from([file.clone()]),
                next: 1,
                load_error: false,
            }),
        )]);
        let files = HashMap::from([(path_key(&file), Some(spellings))]);
        let cancelled = AtomicBool::new(false);
        assert!(matches!(
            DensePostings::<u32>::build(&workspace, &packages, &files, &cancelled),
            Err(BuildError::Width)
        ));
        let postings = TypePostings::build(&workspace, &packages, &files, &cancelled).unwrap();
        let PostingsIndex::Wide(index) = &postings.index else {
            panic!("large arities must retain their full width");
        };
        for (arity, expected) in [
            (Some(shape), HashSet::from(["Wide", "Unknown"])),
            (Some((0, 7, true)), HashSet::from(["Unknown"])),
            (None, HashSet::from(["Wide", "Unknown"])),
        ] {
            let actual = index
                .matching(&index.receivers, "Write", arity)
                .map(|ty| index.type_name(ty))
                .collect::<HashSet<_>>();
            assert_eq!(actual, expected);
        }
        cancelled.store(true, Relaxed);
        assert!(TypePostings::build(&workspace, &packages, &files, &cancelled).is_none());
    }
}
