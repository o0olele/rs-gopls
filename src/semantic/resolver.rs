use std::collections::{BTreeMap, HashMap, HashSet, btree_map::Entry};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use anyhow::Result;
use lsp_types::{Position, Range};
use tree_sitter::Node;

use super::completion::exports::{SliceTypes, Unproven};
use super::implementation::method_sets::MethodReceiver;
use super::index::{IndexReader, SourceRev};
use super::inference_memo::{InferenceKey, InferenceMemo, InferenceMode, Lookup};
use super::navigation_trace::record;
use super::package_index::{PackageLookup, PackageLookupFiles};
use super::source::{
    Import, ReferenceQuery, Source, check_optional_cancelled, is_declaration_name,
    is_type_declaration, node_text,
};
use crate::scope::{
    declaration_binding, is_interface_method_name, lexical_binding, lexical_binding_cancellable,
    receiver_type_parameters, reference_binding,
};
use crate::symbols::{
    self, Container, FunctionSignature, GenericParameter, InlineType, Symbol, SymbolKind,
    TypeDetails, TypeRef, TypeRefKind,
};
use crate::workspace::{Package, Workspace, path_key};

pub(super) const MAX_TYPE_DEPTH: usize = 32;

#[derive(Clone)]
pub(crate) struct TypeIdentity<'w> {
    pub(super) package: &'w Package,
    pub(super) kind: TypeKind<'w>,
    pub(super) pointers: u8,
    pub(super) addressable: bool,
    pub(super) type_expression: bool,
    // A type parameter is resolved through its constraint for member lookup.
    // Method expressions still present the explicitly named receiver type.
    pub(super) type_parameter_name: Option<Arc<str>>,
    pub(super) parameter_constraint: Option<Arc<TypeIdentity<'w>>>,
}

#[derive(Clone)]
pub(super) enum TypeKind<'w> {
    Named {
        name: String,
        arguments: Vec<Option<TypeIdentity<'w>>>,
    },
    Container(Box<Container<TypeIdentity<'w>>>, Option<(PathBuf, Range)>),
    Function {
        file: PathBuf,
        signature: Arc<FunctionSignature>,
        substitutions: Substitutions<'w>,
        method_receiver: Option<Box<TypeIdentity<'w>>>,
    },
    Parameter(usize),
    Inline {
        file: PathBuf,
        shape: Arc<InlineType>,
        substitutions: Substitutions<'w>,
    },
}

#[derive(Clone, Eq, PartialEq, Hash)]
pub(super) enum TypeKey {
    Named(*const Package, String),
    Inline(PathBuf, Position),
}

impl<'w> TypeIdentity<'w> {
    pub(super) fn new(package: &'w Package, kind: TypeKind<'w>, pointers: u8) -> Self {
        Self {
            package,
            kind,
            pointers,
            addressable: false,
            type_expression: false,
            type_parameter_name: None,
            parameter_constraint: None,
        }
    }

    pub(super) fn named(package: &'w Package, name: &str) -> Self {
        Self::new(
            package,
            TypeKind::Named {
                name: name.to_owned(),
                arguments: Vec::new(),
            },
            0,
        )
    }

    fn member_owner(&self) -> &Self {
        // *P 不继承 P 的约束方法。
        if self.pointers == 0 {
            self.parameter_constraint.as_deref().unwrap_or(self)
        } else {
            self
        }
    }

    pub(super) fn key(&self) -> Option<TypeKey> {
        match &self.kind {
            TypeKind::Named { name, .. } => Some(TypeKey::Named(
                std::ptr::from_ref(self.package),
                name.clone(),
            )),
            TypeKind::Inline { file, shape, .. } => {
                Some(TypeKey::Inline(file.clone(), shape.origin.start))
            }
            TypeKind::Container(..) | TypeKind::Function { .. } | TypeKind::Parameter(_) => None,
        }
    }

    fn project_properties(&mut self, from: &Self) {
        self.pointers = self.pointers.saturating_add(from.pointers);
        self.addressable = from.addressable;
        self.type_expression = from.type_expression;
    }
}

#[derive(Clone)]
pub(super) struct ResolvedSymbol<'w> {
    pub(super) package: &'w Package,
    pub(super) file: PathBuf,
    pub(super) symbol: Symbol,
    pub(super) receiver: Option<TypeIdentity<'w>>,
    pub(super) method_receiver: Option<Box<TypeIdentity<'w>>>,
    pub(super) completion_revision: Option<SourceRev>,
}

impl ResolvedSymbol<'_> {
    pub(super) fn location(self) -> (PathBuf, Range) {
        (self.file, self.symbol.range)
    }
}

#[allow(dead_code, reason = "consumed by completion in Wave 2")]
pub(super) struct VisibleMember<'w> {
    pub(super) name: String,
    pub(super) resolved: ResolvedSymbol<'w>,
    /// Embedded fields from the queried type to the owner. Empty for direct members.
    pub(super) embedded_path: Vec<String>,
}

#[allow(dead_code, reason = "consumed by completion in Wave 2")]
pub(super) struct StructField<'w> {
    pub(super) member: VisibleMember<'w>,
    /// Whether this entire path can be written as nested literal keys.
    pub(super) visible: bool,
    pub(super) ty: Option<TypeIdentity<'w>>,
}

struct MemberPath<'w> {
    owner: TypeIdentity<'w>,
    ancestors: Vec<TypeKey>,
    embedded_path: Vec<String>,
    indirect: bool,
    fields_only: bool,
}

enum InterfaceSelection<'w> {
    Missing,
    Found(ResolvedSymbol<'w>),
    Conflict,
}

// Unexported names of different packages are independent selector names.
type MemberKey<'w> = (String, Option<&'w str>);

impl<'w> VisibleMember<'w> {
    fn key(&self) -> MemberKey<'w> {
        (
            self.name.clone(),
            (!is_exported(&self.name)).then(|| package_identity(self.resolved.package)),
        )
    }

    fn visible_from(&self, from: &Package) -> bool {
        is_exported(&self.name) || package_identity(self.resolved.package) == package_identity(from)
    }
}

fn package_identity(package: &Package) -> &str {
    package
        .id()
        .split_once(" [")
        .map_or(package.id(), |(id, _)| id)
}

pub(super) fn receiver_parameter_origin(parameter: Node<'_>) -> Option<(Node<'_>, usize)> {
    let method = std::iter::successors(parameter.parent(), |node| node.parent())
        .find(|node| node.kind() == "method_declaration")?;
    let (base, arguments) = receiver_type_parameters(method)?;
    let index = arguments
        .named_children(&mut arguments.walk())
        .filter(|node| node.kind() == "type_elem")
        .position(|node| node.named_child(0) == Some(parameter))?;
    Some((base, index))
}

pub(super) type Substitutions<'w> = Vec<(String, Option<TypeIdentity<'w>>)>;

#[derive(PartialEq)]
enum TypeScope {
    Unscoped,
    Lexical,
    Constraint,
}

enum DeclarationSelection<'a> {
    All,
    Exports(&'a dyn Fn(&str) -> bool),
    Local {
        matches: &'a dyn Fn(&str) -> bool,
        skipped: &'a mut HashSet<String>,
    },
}

pub(super) struct Resolver<'w, 'idx> {
    pub(super) workspace: &'w Workspace,
    pub(super) indexes: IndexReader<'idx>,
    slice_types: Option<Box<SliceTypes>>,
    pub(super) inference_memo: InferenceMemo<'w>,
    symbols: Option<SymbolMemo<'w>>,
    completion_members: Option<CompletionMembers<'w>>,
    pub(super) implementation_methods: Option<super::implementation::method_sets::MethodMemo>,
    #[cfg(test)]
    symbol_memo_hits: usize,
    #[cfg(test)]
    embedded_interface_visits: usize,
}

type SymbolMemo<'w> = HashMap<&'w str, PackageSymbols<'w>>;
type SymbolNames<'w> = HashMap<String, Option<ResolvedSymbol<'w>>>;
type CompletionMembers<'w> = HashMap<&'w str, HashMap<String, Rc<[RawMemberFile]>>>;

struct RawMemberFile {
    file: PathBuf,
    members: Vec<(String, Symbol)>,
    revision: Option<SourceRev>,
}

#[derive(Default)]
struct PackageSymbols<'w> {
    declarations: SymbolNames<'w>,
    members: HashMap<String, SymbolNames<'w>>,
}

impl<'w, 'idx> Resolver<'w, 'idx> {
    pub(super) fn new(
        workspace: &'w Workspace,
        indexes: IndexReader<'idx>,
        diagnostics: bool,
    ) -> Self {
        let memoize_symbols = diagnostics || indexes.foreground.is_some();
        Self {
            workspace,
            indexes,
            slice_types: None,
            inference_memo: InferenceMemo::new(),
            symbols: memoize_symbols.then(HashMap::new),
            completion_members: None,
            implementation_methods: None,
            #[cfg(test)]
            symbol_memo_hits: 0,
            #[cfg(test)]
            embedded_interface_visits: 0,
        }
    }

    pub(super) fn memoize_symbols(&mut self) {
        self.symbols.get_or_insert_with(HashMap::new);
    }

    pub(super) fn memoize_completion_lookups(&mut self) {
        self.memoize_symbols();
        self.completion_members.get_or_insert_with(HashMap::new);
    }

    pub(super) fn memoize_implementation(&mut self) {
        self.memoize_symbols();
        self.implementation_methods
            .get_or_insert_with(Default::default);
    }
}

impl<'w> Resolver<'w, '_> {
    pub(super) fn check_cancelled(&self) -> Result<()> {
        check_optional_cancelled(self.indexes.cancelled)
    }

    pub(super) fn declaration_location(
        &mut self,
        from: &'w Package,
        source: &Source,
        reference: ReferenceQuery<'_>,
        root: &Path,
    ) -> Result<Option<(PathBuf, Range)>> {
        match reference {
            ReferenceQuery::Name(name) => self.name_location(from, source, name, root),
            ReferenceQuery::Member { receiver, name } => {
                let member =
                    self.selector(from, source, receiver, node_text(name, &source.text), 0)?;
                if let Some(member) = &member {
                    record(self.indexes.navigation, |counts| {
                        counts.definition_route = if member.receiver.is_some() {
                            "member"
                        } else {
                            "cross_package"
                        };
                    });
                }
                Ok(member.map(ResolvedSymbol::location))
            }
            ReferenceQuery::LiteralKey { value, name } => {
                let Some(ty) = self.literal_type(from, source, value, 0)? else {
                    return Ok(None);
                };
                if self.container(ty.clone())?.is_some() {
                    return self.name_location(from, source, name, root);
                }
                let member = self.member(from, &ty, node_text(name, &source.text), false)?;
                let member =
                    member.filter(|found| matches!(found.symbol.kind, SymbolKind::Value(_)));
                if member.is_some() {
                    record(self.indexes.navigation, |counts| {
                        counts.definition_route = "member"
                    });
                }
                Ok(member.map(ResolvedSymbol::location))
            }
        }
    }

    pub(super) fn reference_location(
        &mut self,
        from: &'w Package,
        source: &Source,
        reference: ReferenceQuery<'_>,
        root: &Path,
    ) -> Result<Option<(PathBuf, Range)>> {
        if let ReferenceQuery::Name(name) = reference {
            if let Some(binding) = reference_binding(name, &source.text) {
                return Ok(Some((source.path.clone(), source.range(binding))));
            }
            if is_declaration_name(name) {
                return Ok(Some((source.path.clone(), source.range(name))));
            }
        }
        self.declaration_location(from, source, reference, root)
    }
    pub(super) fn type_definition(
        &mut self,
        from: &'w Package,
        source: &Source,
        reference: ReferenceQuery<'_>,
        root: &Path,
    ) -> Result<Option<(PathBuf, Range)>> {
        self.indexes.prefetch_builtin_type = true;
        let ty = match reference {
            ReferenceQuery::Name(name) => return self.name_type_location(from, source, name, root),
            ReferenceQuery::Member { receiver, name } => {
                let spelling = node_text(name, &source.text);
                let Some(symbol) = self.selector(from, source, receiver, spelling, 0)? else {
                    return Ok(None);
                };
                if symbol.receiver.is_some() {
                    record(self.indexes.navigation, |counts| {
                        counts.definition_route = "member"
                    });
                }
                if let Some(location) = self.field_type_parameter(&symbol)? {
                    return Ok(Some(location));
                }
                self.symbol_type(source, &symbol, spelling, 0)?
            }
            ReferenceQuery::LiteralKey { value, name } => {
                let Some(owner) = self.literal_type(from, source, value, 0)? else {
                    return Ok(None);
                };
                if self.container(owner.clone())?.is_some() {
                    self.infer_type(from, source, name, 0, 0)?
                } else {
                    let spelling = node_text(name, &source.text);
                    let Some(symbol) = self.member(from, &owner, spelling, false)? else {
                        return Ok(None);
                    };
                    record(self.indexes.navigation, |counts| {
                        counts.definition_route = "member"
                    });
                    self.symbol_type(source, &symbol, spelling, 0)?
                }
            }
        };
        match ty {
            Some(ty) => self.type_location(ty, root),
            None => Ok(None),
        }
    }

    fn field_type_parameter(
        &mut self,
        field: &ResolvedSymbol<'w>,
    ) -> Result<Option<(PathBuf, Range)>> {
        let SymbolKind::Value(Some(TypeRef {
            kind: TypeRefKind::Named(named),
            ..
        })) = &field.symbol.kind
        else {
            return Ok(None);
        };
        let Some(receiver) = &field.receiver else {
            return Ok(None);
        };
        let TypeKind::Named { name, .. } = &receiver.kind else {
            return Ok(None);
        };
        if named.qualifier.is_some() || !named.arguments.is_empty() {
            return Ok(None);
        }
        let Some((file, details)) = self.type_info(receiver.package, name)? else {
            return Ok(None);
        };
        Ok(details
            .parameters
            .iter()
            .find(|parameter| parameter.name == named.name)
            .map(|parameter| (file, parameter.name_range)))
    }

    fn name_type_location(
        &mut self,
        from: &'w Package,
        source: &Source,
        name: Node<'_>,
        root: &Path,
    ) -> Result<Option<(PathBuf, Range)>> {
        let owner = name.parent();
        if name.kind() == "package_identifier"
            || owner.is_some_and(|node| node.kind() == "import_spec")
        {
            return Ok(None);
        }
        let spelling = node_text(name, &source.text);
        let location = |node| Some((source.path.clone(), source.range(node)));
        let binding = declaration_binding(name, &source.text)
            .or_else(|| lexical_binding(name, spelling, &source.text));
        let ty = if let Some(binding) = binding {
            if binding.name.parent().is_some_and(is_lexical_type_owner) {
                record(self.indexes.navigation, |counts| {
                    counts.definition_route = "local"
                });
                return Ok(location(binding.name));
            }
            if let Some(explicit) = binding.explicit_type {
                if let Some(local) = lexical_type_declaration(source, explicit) {
                    record(self.indexes.navigation, |counts| {
                        counts.definition_route = "local"
                    });
                    return Ok(location(local));
                }
                self.source_type_checked(from, source, explicit)?
            } else if let Some(initializer) = binding.initializer {
                if binding.result_index == 0
                    && let Some(local) = lexical_expression_type(source, initializer)
                {
                    record(self.indexes.navigation, |counts| {
                        counts.definition_route = "local"
                    });
                    return Ok(location(local));
                }
                let ty = self.infer_type(from, source, initializer, 0, binding.result_index)?;
                if ty.is_none()
                    && binding.result_index == 0
                    && let Some(builtin) = untyped_default(initializer)
                {
                    return self.builtin_type_location(builtin, root);
                }
                ty
            } else {
                None
            }
        } else if let Some(owner) = owner.filter(|node| {
            matches!(
                node.kind(),
                "function_declaration" | "method_declaration" | "method_elem"
            ) && node.child_by_field_name("name") == Some(name)
        }) {
            self.source_type_checked(from, source, owner)?
        } else if source
            .imported_package(self.workspace, from, spelling)
            .is_some()
        {
            None
        } else {
            let ty = self.infer_type(from, source, name, 0, 0)?;
            if ty.is_none() && name.kind() == "type_identifier" {
                self.source_type_checked(from, source, name)?
            } else {
                ty
            }
        };
        match ty {
            Some(ty) => self.type_location(ty, root),
            None => Ok(None),
        }
    }

    fn builtin_type_location(
        &mut self,
        name: &str,
        root: &Path,
    ) -> Result<Option<(PathBuf, Range)>> {
        let file = self.indexes.builtin_path(root)?;
        let probe = self.indexes.navigation;
        let found = self.indexes.file_index(&file)?.symbols.declaration(name);
        if found.is_some() {
            record(probe, |counts| counts.definition_route = "builtin");
        }
        Ok(found.map(|symbol| (file, symbol.range)))
    }

    fn type_location(
        &mut self,
        mut ty: TypeIdentity<'w>,
        root: &Path,
    ) -> Result<Option<(PathBuf, Range)>> {
        for _ in 0..MAX_TYPE_DEPTH {
            match ty.kind {
                TypeKind::Named { name, .. } => {
                    if let Some(location) = self.indexes.indexed_type_location(ty.package, &name)? {
                        return Ok(Some(location));
                    }
                    if let Some(symbol) = self.find_symbol(ty.package, &name, None)? {
                        return Ok(matches!(symbol.symbol.kind, SymbolKind::Type)
                            .then(|| symbol.location()));
                    }
                    if !is_predeclared_type(&name) {
                        return Ok(None);
                    }
                    return self.builtin_type_location(&name, root);
                }
                TypeKind::Container(container, location) => {
                    // Follow a direct named element in []T or [N]T. Keep the
                    // array or slice syntax as the target for nested types.
                    if let Container::Array { element, .. } | Container::Slice(element) = *container
                        && element.pointers == 0
                        && matches!(element.kind, TypeKind::Named { .. })
                        && let Some(target) = self.type_location(element, root)?
                    {
                        return Ok(Some(target));
                    }
                    return Ok(location);
                }
                TypeKind::Inline { file, shape, .. } => return Ok(Some((file, shape.origin))),
                TypeKind::Function {
                    file,
                    signature,
                    substitutions,
                    ..
                } => {
                    if let Some(range) = signature.origin.function_type().or_else(|| {
                        (signature.results.len() > 1)
                            .then_some(signature.result_tuple)
                            .flatten()
                    }) {
                        return Ok(Some((file, range)));
                    }
                    let [Some(result)] = signature.results.as_ref() else {
                        return Ok(None);
                    };
                    if let TypeRefKind::Named(named) = &result.kind
                        && named.qualifier.is_none()
                        && let Some(parameter) = signature
                            .type_parameters
                            .iter()
                            .find(|parameter| parameter.name == named.name)
                    {
                        return Ok(Some((file, parameter.name_range)));
                    }
                    let imports = &self.indexes.file_index(&file)?.imports;
                    let Some(result) = materialize_type(
                        self.workspace,
                        ty.package,
                        &file,
                        imports,
                        result.clone(),
                        &substitutions,
                    ) else {
                        return Ok(None);
                    };
                    ty = result;
                }
                TypeKind::Parameter(_) => return Ok(None),
            }
        }
        Ok(None)
    }

    fn name_location(
        &mut self,
        from: &'w Package,
        source: &Source,
        name: Node<'_>,
        root: &Path,
    ) -> Result<Option<(PathBuf, Range)>> {
        let location = self.source_name_location(from, source, name)?;
        let identifier = node_text(name, &source.text);
        if location.is_some() || !is_predeclared(identifier) {
            return Ok(location);
        }
        let file = self.indexes.builtin_path(root)?;
        let probe = self.indexes.navigation;
        let definition = self
            .indexes
            .file_index(&file)?
            .symbols
            .declaration(identifier);
        if definition.is_some() {
            record(probe, |counts| counts.definition_route = "builtin");
        }
        Ok(definition.map(|symbol| (file, symbol.range)))
    }

    pub(super) fn source_name_location(
        &mut self,
        from: &'w Package,
        source: &Source,
        name: Node<'_>,
    ) -> Result<Option<(PathBuf, Range)>> {
        if is_interface_method_name(name) {
            record(self.indexes.navigation, |counts| {
                counts.definition_route = "member"
            });
            return Ok(Some((source.path.clone(), source.range(name))));
        }
        let identifier = node_text(name, &source.text);
        if let Some(binding) = lexical_binding(name, identifier, &source.text) {
            record(self.indexes.navigation, |counts| {
                counts.definition_route = "local"
            });
            return Ok(Some((source.path.clone(), source.range(binding.name))));
        }
        if let Some((import, _)) = source.imported_package(self.workspace, from, identifier) {
            return Ok(Some((source.path.clone(), import.binding)));
        }
        Ok(self
            .unqualified_symbol(from, source, identifier)?
            .map(ResolvedSymbol::location))
    }

    pub(super) fn unqualified_symbol(
        &mut self,
        from: &'w Package,
        source: &Source,
        identifier: &str,
    ) -> Result<Option<ResolvedSymbol<'w>>> {
        if let Some(symbol) = self.find_symbol(from, identifier, None)? {
            return Ok(Some(symbol));
        }
        if is_exported(identifier) {
            let mut found = None;
            for import in source
                .imports
                .iter()
                .filter(|import| import.alias.as_deref() == Some("."))
            {
                if let Some(package) = self.workspace.resolve_import(from, &import.path)
                    && let Some(symbol) = self.find_symbol(package, identifier, None)?
                {
                    if found.is_some() {
                        return Ok(None);
                    }
                    found = Some(symbol);
                }
            }
            return Ok(found);
        }
        Ok(None)
    }

    pub(super) fn literal_type(
        &mut self,
        from: &'w Package,
        source: &Source,
        value: Node<'_>,
        depth: usize,
    ) -> Result<Option<TypeIdentity<'w>>> {
        if depth >= MAX_TYPE_DEPTH {
            return Ok(None);
        }
        let Some(parent) = value.parent() else {
            return Ok(None);
        };
        if parent.kind() == "composite_literal" {
            return match parent.child_by_field_name("type") {
                Some(ty) => self.source_type_checked(from, source, ty),
                None => Ok(None),
            };
        }
        let Some(container_element) = parent.parent() else {
            return Ok(None);
        };
        let (surrounding, map_key) = if container_element.kind() == "keyed_element" {
            (
                container_element.parent(),
                container_element.child_by_field_name("key") == Some(parent),
            )
        } else {
            (Some(container_element), false)
        };
        let Some(surrounding) = surrounding else {
            return Ok(None);
        };
        if surrounding.kind() != "literal_value" {
            return Ok(None);
        }
        let Some(ty) = self.literal_type(from, source, surrounding, depth + 1)? else {
            return Ok(None);
        };
        Ok(match self.container(ty)? {
            Some((Container::Slice(ty) | Container::Array { element: ty, .. }, 0)) => Some(ty),
            Some((Container::Map { key, value }, 0)) => Some(if map_key { key } else { value }),
            _ => None,
        })
    }

    pub(super) fn selector(
        &mut self,
        from: &'w Package,
        source: &Source,
        receiver: Node<'_>,
        name: &str,
        depth: usize,
    ) -> Result<Option<ResolvedSymbol<'w>>> {
        if matches!(receiver.kind(), "identifier" | "package_identifier") {
            let qualifier = node_text(receiver, &source.text);
            if lexical_binding(receiver, qualifier, &source.text).is_none()
                && let Some((_, package)) = source.imported_package(self.workspace, from, qualifier)
            {
                return if is_exported(name) {
                    self.find_symbol(package, name, None)
                } else {
                    Ok(None)
                };
            }
        }

        let Some(ty) = self.infer_type(from, source, receiver, depth + 1, 0)? else {
            return Ok(None);
        };
        self.member_selector(from, ty, name)
    }

    pub(super) fn member_selector(
        &mut self,
        from: &Package,
        ty: TypeIdentity<'w>,
        name: &str,
    ) -> Result<Option<ResolvedSymbol<'w>>> {
        let mut member = self.member(from, &ty, name, true)?;
        if ty.type_expression
            && let Some(member) = &mut member
        {
            member.method_receiver = Some(Box::new(ty));
        }
        Ok(member)
    }

    pub(super) fn member(
        &mut self,
        from: &Package,
        ty: &TypeIdentity<'w>,
        name: &str,
        promote: bool,
    ) -> Result<Option<ResolvedSymbol<'w>>> {
        if ty.pointers > 1 {
            return Ok(None);
        }
        let mut frontier: Vec<(TypeIdentity<'w>, Vec<TypeKey>)> =
            vec![(ty.member_owner().clone(), Vec::new())];

        // A unique match at the shallowest struct field depth wins. Each
        // embedded interface contributes its entire method set at that depth.
        for _ in 0..MAX_TYPE_DEPTH {
            let mut next = Vec::new();
            let mut found = None;
            let mut blocked = false;
            for (mut owner, mut visited) in frontier {
                let mut inherited = false;
                while let Some(key) = owner.key() {
                    if owner.pointers > 1 {
                        break;
                    }
                    if visited.contains(&key) {
                        self.inference_memo.transient();
                        break;
                    }
                    visited.push(key);

                    if (is_exported(name) || std::ptr::eq(from, owner.package))
                        && let Some(mut symbol) = self.direct_member(&owner, name, inherited)?
                    {
                        if found.is_some() || blocked {
                            return Ok(None);
                        }
                        let method = matches!(symbol.symbol.kind, SymbolKind::Function(_));
                        blocked = (owner.type_expression && !method)
                            || (symbol.symbol.pointer_receiver
                                && owner.pointers == 0
                                && !owner.addressable);
                        if !blocked {
                            symbol.receiver = Some(owner);
                            found = Some(symbol);
                        }
                        break;
                    }

                    let Some((file, details, substitutions)) = self.type_context(&owner)? else {
                        break;
                    };
                    if details.interface && promote {
                        if details.embedded.is_empty() {
                            break;
                        }
                        match self.embedded_interface_method(from, owner, name)? {
                            InterfaceSelection::Found(method) if found.is_none() && !blocked => {
                                found = Some(method);
                            }
                            InterfaceSelection::Found(_) | InterfaceSelection::Conflict => {
                                return Ok(None);
                            }
                            InterfaceSelection::Missing => {}
                        }
                        break;
                    }
                    let index = self.indexes.file_index(&file)?;
                    if let Some(base) = details.alias.or_else(|| {
                        inherited = true;
                        details.underlying
                    }) {
                        let Some(mut target) = materialize_type(
                            self.workspace,
                            owner.package,
                            &file,
                            &index.imports,
                            base,
                            &substitutions,
                        ) else {
                            break;
                        };
                        target.project_properties(&owner);
                        owner = target;
                        continue;
                    }
                    if promote && found.is_none() && !blocked {
                        for embedded in details.embedded {
                            let Some(mut target) = materialize_type(
                                self.workspace,
                                owner.package,
                                &file,
                                &index.imports,
                                embedded,
                                &substitutions,
                            ) else {
                                continue;
                            };
                            target.addressable = owner.addressable && !owner.type_expression;
                            target.pointers = target.pointers.max(owner.pointers);
                            target.type_expression = owner.type_expression;
                            next.push((target, visited.clone()));
                        }
                    }
                    break;
                }
            }
            if blocked || found.is_some() || next.is_empty() {
                return Ok(found);
            }
            frontier = next;
        }
        self.inference_memo.transient();
        Ok(None)
    }

    fn embedded_interface_method(
        &mut self,
        from: &Package,
        mut ty: TypeIdentity<'w>,
        name: &str,
    ) -> Result<InterfaceSelection<'w>> {
        // The outer walk has already accounted for an indirect struct receiver.
        ty.pointers = 0;
        let mut frontier = vec![(ty, Vec::new())];
        let mut seen = HashSet::new();
        while !frontier.is_empty() {
            let mut found = None;
            let mut descend = Vec::new();
            for (ty, mut ancestors) in frontier {
                self.check_cancelled()?;
                let original = ty.key();
                if !seen.insert(MethodReceiver::of(&ty)) {
                    continue;
                }
                let Some((owner, file, details, substitutions)) = self.constraint_interface(ty)?
                else {
                    continue;
                };
                let Some(key) = owner.key() else {
                    continue;
                };
                if ancestors.len() >= MAX_TYPE_DEPTH || ancestors.contains(&key) {
                    self.inference_memo.transient();
                    continue;
                }
                if original.as_ref() != Some(&key) && !seen.insert(MethodReceiver::of(&owner)) {
                    continue;
                }
                #[cfg(test)]
                {
                    self.embedded_interface_visits += 1;
                }
                if (is_exported(name) || std::ptr::eq(from, owner.package))
                    && let Some(mut method) = self.direct_member(&owner, name, false)?
                {
                    method.receiver = Some(owner);
                    if let Some(previous) = &found {
                        if !self.identical_interface_methods(previous, &method)? {
                            return Ok(InterfaceSelection::Conflict);
                        }
                    } else {
                        found = Some(method);
                    }
                } else if found.is_none() && !details.embedded.is_empty() {
                    ancestors.push(key);
                    descend.push((
                        owner.package,
                        file,
                        details.embedded,
                        substitutions,
                        ancestors,
                    ));
                }
            }
            if let Some(method) = found {
                // Compare all direct declarations at the winning depth, but
                // leave deeper embedding paths untouched.
                return Ok(InterfaceSelection::Found(method));
            }

            frontier = Vec::new();
            for (package, file, embedded, substitutions, ancestors) in descend {
                let imports = &self.indexes.file_index(&file)?.imports;
                for reference in embedded {
                    if let Some(embedded) = materialize_type(
                        self.workspace,
                        package,
                        &file,
                        imports,
                        reference,
                        &substitutions,
                    ) {
                        frontier.push((embedded, ancestors.clone()));
                    }
                }
            }
        }
        Ok(InterfaceSelection::Missing)
    }

    /// Enumerates declarations in the supplied package view. An imported
    /// package contributes exported names; a local package contributes its
    /// package scope. The result is ordered by name.
    #[allow(dead_code, reason = "consumed by completion in Wave 2")]
    pub(super) fn package_declarations(
        &mut self,
        from: &Package,
        target: &'w Package,
    ) -> Result<Vec<(String, ResolvedSymbol<'w>)>> {
        self.package_declarations_where(from, target, DeclarationSelection::All)
    }

    pub(super) fn matching_exports(
        &mut self,
        from: &Package,
        target: &'w Package,
        matches: impl Fn(&str) -> bool,
    ) -> Result<Vec<(String, ResolvedSymbol<'w>)>> {
        self.package_declarations_where(from, target, DeclarationSelection::Exports(&matches))
    }

    pub(super) fn local_declarations(
        &mut self,
        target: &'w Package,
        matches: impl Fn(&str) -> bool,
        skipped: &mut HashSet<String>,
    ) -> Result<Vec<(String, ResolvedSymbol<'w>)>> {
        self.package_declarations_where(
            target,
            target,
            DeclarationSelection::Local {
                matches: &matches,
                skipped,
            },
        )
    }

    fn package_declarations_where(
        &mut self,
        from: &Package,
        target: &'w Package,
        mut selection: DeclarationSelection<'_>,
    ) -> Result<Vec<(String, ResolvedSymbol<'w>)>> {
        let mut declarations = BTreeMap::new();
        let local = !matches!(selection, DeclarationSelection::Exports(_))
            && package_identity(from) == package_identity(target);
        let _import = (!local).then(|| {
            crate::telemetry::declaration_scope(
                crate::telemetry::DeclarationOrigin::ExistingImport,
                false,
            )
        });
        let project = self.workspace.is_project_package(target);
        let can_prefilter = self.indexes.completion.is_some() && !target.load_error;
        let files = self.indexes.files(target);
        let mut scan = self.completion_members.as_ref().and_then(|_| {
            self.indexes
                .begin_completion_declaration_scan(target, files.len())
        });
        for file in files.iter() {
            self.check_cancelled()?;
            let cancelled = self.indexes.cancelled;
            let index = match &mut selection {
                DeclarationSelection::Exports(matches) if can_prefilter => self
                    .indexes
                    .filtered_index(file, project, |names| names.may_export(*matches, cancelled))?,
                DeclarationSelection::Local { matches, skipped } if can_prefilter => {
                    self.indexes.filtered_index(file, project, |names| {
                        names.local_matches(*matches, skipped, cancelled)
                    })?
                }
                _ => Some(self.indexes.file_index(file)?),
            };
            let Some(index) = index else {
                self.indexes.scan_completion_package_file(&mut scan, file)?;
                continue;
            };
            let mut symbols = Vec::new();
            for (name, symbol) in index.symbols.declarations() {
                check_optional_cancelled(cancelled)?;
                if name != "init"
                    && (local || is_exported(name))
                    && !matches!(selection, DeclarationSelection::Exports(matches) if !matches(name))
                    && !declarations.contains_key(name)
                {
                    symbols.push((name.to_owned(), symbol.clone()));
                }
            }
            self.indexes.scan_completion_package_file(&mut scan, file)?;
            let completion_revision = self.indexes.completion_revision(file);
            for (name, symbol) in symbols {
                self.check_cancelled()?;
                declarations.insert(
                    name,
                    ResolvedSymbol {
                        package: target,
                        file: file.to_owned(),
                        symbol,
                        receiver: None,
                        method_receiver: None,
                        completion_revision: completion_revision.clone(),
                    },
                );
            }
        }
        self.indexes.finish_completion_package_scan(scan);
        Ok(declarations.into_iter().collect())
    }

    /// Enumerates selectors at the shallowest embedding depth for each name.
    /// A field or an unavailable pointer method can still shadow deeper names.
    #[allow(dead_code, reason = "consumed by completion in Wave 2")]
    pub(super) fn visible_members(
        &mut self,
        from: &Package,
        ty: &TypeIdentity<'w>,
    ) -> Result<Vec<VisibleMember<'w>>> {
        self.visible_members_matching(from, ty, |_| true)
    }

    /// Filters by spelling while preserving the complete embedding search.
    /// A matching name participates in shadowing even when its member is unusable.
    pub(super) fn visible_members_matching(
        &mut self,
        from: &Package,
        ty: &TypeIdentity<'w>,
        matches: impl Fn(&str) -> bool,
    ) -> Result<Vec<VisibleMember<'w>>> {
        let mut names = BTreeMap::new();
        self.walk_member_paths(ty, false, &matches, |depth, mut member, pointer_allowed| {
            if !member.visible_from(from) {
                return;
            }
            match names.entry(member.key()) {
                Entry::Vacant(entry) => {
                    let method = matches!(member.resolved.symbol.kind, SymbolKind::Function(_));
                    let eligible = (!ty.type_expression || method)
                        && (!member.resolved.symbol.pointer_receiver || pointer_allowed);
                    if ty.type_expression && eligible {
                        member.resolved.method_receiver = Some(Box::new(ty.clone()));
                    }
                    entry.insert((depth, eligible.then_some(member)));
                }
                Entry::Occupied(mut entry) if entry.get().0 == depth => {
                    entry.get_mut().1 = None;
                }
                Entry::Occupied(_) => {}
            }
        })?;
        Ok(names
            .into_values()
            .filter_map(|(_, member)| member)
            .collect())
    }

    /// Enumerates the individual paths to fields, starting with direct fields.
    /// A caller can use the path to construct nested keyed literals and skip
    /// descendants of an embedded field that is already assigned.
    #[allow(dead_code, reason = "consumed by completion in Wave 2")]
    pub(super) fn struct_fields(
        &mut self,
        from: &Package,
        ty: &TypeIdentity<'w>,
    ) -> Result<Vec<StructField<'w>>> {
        let mut members = Vec::new();
        self.walk_member_paths(ty, true, &|_| true, |_, member, _| members.push(member))?;
        let mut hidden_paths = HashSet::new();
        members
            .into_iter()
            .map(|member| {
                self.check_cancelled()?;
                let visible =
                    member.visible_from(from) && !hidden_paths.contains(&member.embedded_path);
                if !visible {
                    let mut path = member.embedded_path.clone();
                    path.push(member.name.clone());
                    hidden_paths.insert(path);
                }
                let ty = match &member.resolved.symbol.kind {
                    SymbolKind::Value(Some(reference)) => {
                        self.type_from_symbol(&member.resolved, reference.clone(), false)?
                    }
                    _ => None,
                };
                Ok(StructField {
                    member,
                    visible,
                    ty,
                })
            })
            .collect()
    }

    fn walk_member_paths(
        &mut self,
        ty: &TypeIdentity<'w>,
        fields_only: bool,
        matches: &impl Fn(&str) -> bool,
        mut visit: impl FnMut(usize, VisibleMember<'w>, bool),
    ) -> Result<()> {
        let mut frontier = vec![MemberPath {
            owner: ty.member_owner().clone(),
            ancestors: Vec::new(),
            embedded_path: Vec::new(),
            indirect: false,
            fields_only,
        }];
        for depth in 0..MAX_TYPE_DEPTH {
            self.check_cancelled()?;
            if frontier.is_empty() {
                break;
            }
            let mut next = Vec::new();
            for path in frontier {
                for (member, pointer_allowed) in self.members_at_path(path, &mut next, matches)? {
                    self.check_cancelled()?;
                    visit(depth, member, pointer_allowed);
                }
            }
            frontier = next;
        }
        if !frontier.is_empty() {
            self.inference_memo.transient();
        }
        Ok(())
    }

    fn members_at_path(
        &mut self,
        path: MemberPath<'w>,
        next: &mut Vec<MemberPath<'w>>,
        matches: &impl Fn(&str) -> bool,
    ) -> Result<Vec<(VisibleMember<'w>, bool)>> {
        let MemberPath {
            mut owner,
            mut ancestors,
            embedded_path,
            indirect,
            mut fields_only,
        } = path;
        let mut members = BTreeMap::new();
        let mut inherited = false;
        while let Some(key) = owner.key() {
            self.check_cancelled()?;
            if owner.pointers > 1 {
                break;
            }
            if ancestors.len() >= MAX_TYPE_DEPTH || ancestors.contains(&key) {
                self.inference_memo.transient();
                break;
            }
            let Some((file, details, substitutions)) = self.type_context(&owner)? else {
                break;
            };
            if details.interface {
                if !fields_only && owner.pointers == 0 {
                    self.interface_members(
                        owner,
                        &mut ancestors,
                        &embedded_path,
                        &mut members,
                        matches,
                    )?;
                }
                break;
            }
            ancestors.push(key);
            let pointer_allowed =
                indirect || owner.pointers == 1 || (!owner.type_expression && owner.addressable);
            self.add_direct_members(
                &owner,
                &embedded_path,
                inherited || fields_only,
                pointer_allowed,
                &mut members,
                matches,
            )?;

            let cancelled = self.indexes.cancelled;
            let completion = self.indexes.completion.is_some();
            let imports = &self.indexes.file_index(&file)?.imports;
            let resolve = |reference| {
                materialize_type(
                    self.workspace,
                    owner.package,
                    &file,
                    imports,
                    reference,
                    &substitutions,
                )
            };
            if let Some(base) = details.alias.or_else(|| {
                inherited = true;
                details.underlying
            }) {
                let Some(mut target) = resolve(base) else {
                    if completion {
                        self.inference_memo.transient();
                    }
                    break;
                };
                // A defined pointer permits field selectors through one
                // dereference. It does not inherit pointer methods.
                fields_only |= inherited && target.pointers != 0;
                target.project_properties(&owner);
                owner = target;
                continue;
            }

            for embedded in details.embedded {
                check_optional_cancelled(cancelled)?;
                let TypeRefKind::Named(named) = &embedded.kind else {
                    continue;
                };
                let mut member_path = embedded_path.clone();
                member_path.push(named.name.clone());
                let Some(mut target) = resolve(embedded) else {
                    if completion {
                        self.inference_memo.transient();
                    }
                    continue;
                };
                target.type_expression = owner.type_expression;
                target.addressable = !owner.type_expression && pointer_allowed;
                next.push(MemberPath {
                    owner: target,
                    ancestors: ancestors.clone(),
                    embedded_path: member_path,
                    indirect: indirect || owner.pointers == 1,
                    fields_only,
                });
            }
            break;
        }
        Ok(members.into_values().collect())
    }

    fn interface_members(
        &mut self,
        ty: TypeIdentity<'w>,
        ancestors: &mut Vec<TypeKey>,
        embedded_path: &[String],
        members: &mut BTreeMap<MemberKey<'w>, (VisibleMember<'w>, bool)>,
        matches: &impl Fn(&str) -> bool,
    ) -> Result<()> {
        self.check_cancelled()?;
        if ancestors.len() >= MAX_TYPE_DEPTH {
            self.inference_memo.transient();
            return Ok(());
        }
        let Some((owner, file, details, substitutions)) = self.constraint_interface(ty)? else {
            return Ok(());
        };
        let Some(key) = owner.key() else {
            return Ok(());
        };
        if ancestors.contains(&key) {
            self.inference_memo.transient();
            return Ok(());
        }
        ancestors.push(key);
        self.add_direct_members(&owner, embedded_path, false, false, members, matches)?;
        let imports = self.indexes.file_index(&file)?.imports.clone();
        // Interface embedding contributes to one method set. The embedding
        // depth for selectors counts struct fields, not interface elements.
        for embedded in details.embedded {
            self.check_cancelled()?;
            let Some(embedded) = materialize_type(
                self.workspace,
                owner.package,
                &file,
                &imports,
                embedded,
                &substitutions,
            ) else {
                self.mark_incomplete_completion_type();
                continue;
            };
            self.interface_members(embedded, ancestors, embedded_path, members, matches)?;
        }
        ancestors.pop();
        Ok(())
    }

    fn add_direct_members(
        &mut self,
        owner: &TypeIdentity<'w>,
        embedded_path: &[String],
        fields_only: bool,
        pointer_allowed: bool,
        members: &mut BTreeMap<MemberKey<'w>, (VisibleMember<'w>, bool)>,
        matches: &impl Fn(&str) -> bool,
    ) -> Result<()> {
        let keep = |name: &str, symbol: &Symbol| {
            !name.is_empty()
                && name != "_"
                && (!fields_only || !matches!(symbol.kind, SymbolKind::Function(_)))
                && matches(name)
        };
        let mut add = |file: &Path, name: String, symbol: Symbol, completion_revision| {
            let member = VisibleMember {
                name,
                resolved: ResolvedSymbol {
                    package: owner.package,
                    file: file.to_owned(),
                    symbol,
                    receiver: Some(owner.clone()),
                    method_receiver: None,
                    completion_revision,
                },
                embedded_path: embedded_path.to_vec(),
            };
            members
                .entry(member.key())
                .or_insert((member, pointer_allowed));
        };
        match &owner.kind {
            TypeKind::Named { name, .. } if self.completion_members.is_some() => {
                let files = self.raw_completion_members(owner.package, name)?;
                for file in files.iter() {
                    self.check_cancelled()?;
                    for (name, symbol) in &file.members {
                        self.check_cancelled()?;
                        if keep(name, symbol) {
                            add(
                                &file.file,
                                name.clone(),
                                symbol.clone(),
                                file.revision.clone(),
                            );
                        }
                    }
                }
            }
            TypeKind::Named { name, .. } => {
                let lookup = PackageLookup::Receiver(name.as_str());
                let files = self.indexes.lookup_files(owner.package, Some(lookup))?;
                for (ordinal, file) in files.iter(lookup).enumerate() {
                    self.check_cancelled()?;
                    let cancelled = self.indexes.cancelled;
                    let mut symbols = Vec::new();
                    for (name, symbol) in self
                        .indexes
                        .lookup_file_index(&files, ordinal, file)?
                        .symbols
                        .members_of(name)
                    {
                        check_optional_cancelled(cancelled)?;
                        if keep(name, symbol) {
                            symbols.push((name.to_owned(), symbol.clone()));
                        }
                    }
                    let revision = self.indexes.completion_revision(file);
                    for (name, symbol) in symbols {
                        self.check_cancelled()?;
                        add(file, name, symbol, revision.clone());
                    }
                }
            }
            TypeKind::Inline { file, shape, .. } => {
                let revision = self.indexes.completion_revision(file);
                for (name, symbol) in &shape.members {
                    self.check_cancelled()?;
                    if keep(name, symbol) {
                        add(file, name.clone(), symbol.clone(), revision.clone());
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn raw_completion_members(
        &mut self,
        package: &'w Package,
        receiver: &str,
    ) -> Result<Rc<[RawMemberFile]>> {
        self.check_cancelled()?;
        let id = package.id();
        let memo = self.completion_members.as_ref().unwrap();
        if let Some(files) = memo.get(id).and_then(|receivers| receivers.get(receiver)) {
            return Ok(files.clone());
        }

        let lookup = PackageLookup::Receiver(receiver);
        let files = self.indexes.lookup_files(package, Some(lookup))?;
        let mut scan = self.indexes.begin_completion_package_scan(package, &files);
        let mut complete = !package.load_error;
        let mut raw_files = Vec::new();
        for (ordinal, file) in files.iter(lookup).enumerate() {
            self.check_cancelled()?;
            let cancelled = self.indexes.cancelled;
            let index = self.indexes.lookup_file_index(&files, ordinal, file)?;
            let mut members = Vec::new();
            for (name, symbol) in index.symbols.members_of(receiver) {
                check_optional_cancelled(cancelled)?;
                members.push((name.to_owned(), symbol.clone()));
            }
            self.indexes.scan_completion_package_file(&mut scan, file)?;
            complete = complete && self.indexes.completion_symbol_file_is_proven(file);
            if !members.is_empty() {
                raw_files.push(RawMemberFile {
                    file: file.to_owned(),
                    members,
                    revision: self.indexes.completion_revision(file),
                });
            }
        }
        self.indexes.finish_completion_package_scan(scan);
        self.check_cancelled()?;
        let raw_files: Rc<[RawMemberFile]> = raw_files.into();
        if complete {
            self.completion_members
                .as_mut()
                .unwrap()
                .entry(id)
                .or_default()
                .insert(receiver.to_owned(), raw_files.clone());
        } else {
            self.mark_incomplete_completion_type();
        }
        Ok(raw_files)
    }

    pub(super) fn direct_member(
        &mut self,
        ty: &TypeIdentity<'w>,
        name: &str,
        inherited: bool,
    ) -> Result<Option<ResolvedSymbol<'w>>> {
        match &ty.kind {
            TypeKind::Named { name: owner, .. } => {
                let member = self.find_symbol(ty.package, name, Some(owner))?;
                if inherited
                    && member
                        .as_ref()
                        .is_some_and(|member| matches!(member.symbol.kind, SymbolKind::Function(_)))
                    && !self
                        .type_info(ty.package, owner)?
                        .is_some_and(|(_, details)| details.interface)
                {
                    return Ok(None);
                }
                Ok(member)
            }
            TypeKind::Inline { file, shape, .. } => {
                Ok(shape.members.get(name).map(|symbol| ResolvedSymbol {
                    package: ty.package,
                    file: file.clone(),
                    symbol: symbol.clone(),
                    receiver: None,
                    method_receiver: None,
                    completion_revision: self.indexes.completion_revision(file),
                }))
            }
            TypeKind::Container(..) | TypeKind::Function { .. } | TypeKind::Parameter(_) => {
                Ok(None)
            }
        }
    }

    pub(super) fn type_context(
        &mut self,
        ty: &TypeIdentity<'w>,
    ) -> Result<Option<(PathBuf, TypeDetails, Substitutions<'w>)>> {
        match &ty.kind {
            TypeKind::Named { name, .. } => {
                Ok(self.type_info(ty.package, name)?.map(|(file, details)| {
                    let substitutions = type_substitutions(ty, &details.parameters, &[]);
                    (file, details, substitutions)
                }))
            }
            TypeKind::Inline {
                file,
                shape,
                substitutions,
            } => Ok(Some((
                file.clone(),
                TypeDetails {
                    interface: shape.interface,
                    structure: !shape.interface,
                    method_names: if shape.interface {
                        shape.members.keys().cloned().collect()
                    } else {
                        Vec::new()
                    },
                    embedded: shape.embedded.clone(),
                    has_type_terms: shape.has_type_terms,
                    ..TypeDetails::default()
                },
                substitutions.clone(),
            ))),
            TypeKind::Container(..) | TypeKind::Function { .. } | TypeKind::Parameter(_) => {
                Ok(None)
            }
        }
    }

    pub(super) fn type_info(
        &mut self,
        package: &Package,
        name: &str,
    ) -> Result<Option<(PathBuf, TypeDetails)>> {
        if let Some(slice) = &mut self.slice_types {
            return slice.lookup(&mut self.indexes, package, name);
        }
        self.indexes
            .type_details(package, name, self.workspace.is_project_package(package))
    }

    // Scope both the declaration lookup and the import environment to the
    // candidate. Restore the normal resolver before any retry or error exit.
    pub(super) fn with_slice_types<T>(
        &mut self,
        types: &mut Option<Box<SliceTypes>>,
        build: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        debug_assert!(self.slice_types.is_none());
        self.slice_types = types.take();
        let result = build(self);
        *types = self.slice_types.take();
        result
    }

    pub(super) fn type_imports(&mut self, file: &Path) -> Result<&[Import]> {
        match &self.slice_types {
            Some(slice) => slice.imports(file),
            None => Ok(&self.indexes.file_index(file)?.imports),
        }
    }

    pub(super) fn type_resolution_epoch(&self) -> (u64, u64) {
        (
            self.inference_memo.transient_epoch(),
            self.indexes.incomplete_type_lookups(),
        )
    }

    pub(super) fn mark_incomplete_completion_type(&mut self) {
        if self.indexes.completion.is_some() {
            self.inference_memo.transient();
        }
    }

    pub(super) fn container(
        &mut self,
        ty: TypeIdentity<'w>,
    ) -> Result<Option<(Container<TypeIdentity<'w>>, u8)>> {
        if ty.type_expression {
            return Ok(None);
        }
        Ok(match self.underlying_type(ty)? {
            Some(TypeIdentity {
                kind: TypeKind::Container(container, _),
                pointers,
                ..
            }) => Some((*container, pointers)),
            _ => None,
        })
    }

    pub(super) fn underlying_type(
        &mut self,
        mut ty: TypeIdentity<'w>,
    ) -> Result<Option<TypeIdentity<'w>>> {
        let mut seen = TypeExpansion::default();
        for _ in 0..MAX_TYPE_DEPTH {
            self.check_cancelled()?;
            if !matches!(ty.kind, TypeKind::Named { .. }) {
                return Ok(Some(ty));
            }
            let Some((file, details, substitutions)) = self.type_context(&ty)? else {
                return Ok(Some(ty));
            };
            let Some(reference) = details.alias.or(details.underlying) else {
                return Ok(Some(ty));
            };
            let Some(mut underlying) =
                self.follow_type(&ty, &file, reference, &substitutions, &mut seen)?
            else {
                return Ok(None);
            };
            underlying.project_properties(&ty);
            ty = underlying;
        }
        if self.slice_types.is_some() {
            return Err(Unproven("type_depth_limit").into());
        }
        self.inference_memo.transient();
        Ok(None)
    }

    fn follow_type(
        &mut self,
        ty: &TypeIdentity<'w>,
        file: &Path,
        reference: TypeRef,
        substitutions: &Substitutions<'w>,
        expansion: &mut TypeExpansion,
    ) -> Result<Option<TypeIdentity<'w>>> {
        if self.slice_types.is_some()
            && let TypeKind::Named { name, arguments } = &ty.kind
            && arguments.is_empty()
        {
            if expansion.seen.contains(name) {
                return Err(Unproven("type_cycle").into());
            }
            expansion.seen.push(name.clone());
        }
        let workspace = self.workspace;
        let cancelled = self.indexes.cancelled;
        let underlying = materialize_bounded(
            workspace,
            ty.package,
            file,
            self.type_imports(file)?,
            reference,
            substitutions,
            cancelled,
            expansion,
            0,
        );
        if underlying.is_none() {
            self.check_cancelled()?;
            if expansion.exhausted() {
                self.inference_memo.transient();
                if self.slice_types.is_some() {
                    return Err(Unproven("type_expansion_limit").into());
                }
            } else if self.slice_types.is_some() {
                return Err(Unproven("unresolved_underlying").into());
            }
        }
        Ok(underlying)
    }

    pub(super) fn find_symbol(
        &mut self,
        package: &'w Package,
        name: &str,
        receiver: Option<&str>,
    ) -> Result<Option<ResolvedSymbol<'w>>> {
        if self.symbols.is_none() {
            return self
                .find_symbol_in_files(package, name, receiver)
                .map(|result| result.0);
        }
        self.project_symbol(package, name, receiver, |symbol| symbol.cloned())
    }

    pub(super) fn has_symbol(&mut self, package: &'w Package, name: &str) -> Result<bool> {
        self.project_symbol(package, name, None, |symbol| symbol.is_some())
    }

    // Predeclared names are represented in the caller's package. Never
    // synthesize a result using a package declaration with the same name.
    pub(super) fn builtin_type(
        &mut self,
        package: &'w Package,
        name: &str,
    ) -> Result<Option<TypeIdentity<'w>>> {
        Ok((!self.has_symbol(package, name)?).then(|| TypeIdentity::named(package, name)))
    }

    fn project_symbol<T>(
        &mut self,
        package: &'w Package,
        name: &str,
        receiver: Option<&str>,
        project: impl FnOnce(Option<&ResolvedSymbol<'w>>) -> T,
    ) -> Result<T> {
        let id = package.id();
        let cached = self.symbols.as_ref().and_then(|symbols| {
            let package = symbols.get(id)?;
            let names = match receiver {
                Some(owner) => package.members.get(owner)?,
                None => &package.declarations,
            };
            names.get(name)
        });
        if let Some(cached) = cached {
            self.check_cancelled()?;
            crate::telemetry::completion_symbol_memo_hit(cached.is_some());
            #[cfg(test)]
            {
                self.symbol_memo_hits += 1;
            }
            return Ok(project(cached.as_ref()));
        }
        let (result, complete) = self.find_symbol_in_files(package, name, receiver)?;
        let projected = project(result.as_ref());
        if (result.is_some() || self.completion_members.is_none() || complete)
            && let Some(symbols) = &mut self.symbols
        {
            check_optional_cancelled(self.indexes.cancelled)?;
            let package = symbols.entry(id).or_default();
            let names = match receiver {
                Some(owner) => package.members.entry(owner.to_owned()).or_default(),
                None => &mut package.declarations,
            };
            names.insert(name.to_owned(), result);
        }
        Ok(projected)
    }

    fn find_symbol_in_files(
        &mut self,
        package: &'w Package,
        name: &str,
        receiver: Option<&str>,
    ) -> Result<(Option<ResolvedSymbol<'w>>, bool)> {
        let lookup = PackageLookup::Symbol(name, receiver);
        if self.indexes.reference_dependencies.is_some() {
            let match_ = self
                .indexes
                .find_reference_index(package, lookup, |index| {
                    match receiver {
                        Some(ty) => index.symbols.member(ty, name),
                        None => index.symbols.declaration(name),
                    }
                    .cloned()
                })?;
            return Ok((
                match_.map(|(file, symbol)| ResolvedSymbol {
                    package,
                    file,
                    symbol,
                    receiver: None,
                    method_receiver: None,
                    completion_revision: None,
                }),
                false,
            ));
        }
        let files = self.indexes.lookup_files(package, Some(lookup))?;
        let mut scan = self.indexes.begin_completion_package_scan(package, &files);
        let mut complete = self.completion_members.is_some() && !package.load_error;
        let candidates = files.iter(lookup);
        if self.indexes.navigation.is_some()
            && receiver.is_none()
            && matches!(&files, PackageLookupFiles::Indexed(_))
            && candidates.size_hint().1 == Some(0)
        {
            record(self.indexes.navigation, |counts| {
                counts.package_index_negative_names += 1
            });
        }
        for (ordinal, file) in candidates.enumerate() {
            self.check_cancelled()?;
            let index =
                if receiver.is_none() && self.indexes.completion.is_some() && !package.load_error {
                    let _origin = crate::telemetry::declaration_scope(
                        crate::telemetry::DeclarationOrigin::TypeOrSymbol,
                        matches!(files, PackageLookupFiles::All(_)),
                    );
                    self.indexes.filtered_index(
                        file,
                        self.workspace.is_project_package(package),
                        |names| names.may_declare(name),
                    )?
                } else {
                    self.indexes
                        .lookup_readable_file_index(&files, ordinal, file)?
                };
            let symbol = index
                .and_then(|index| match receiver {
                    Some(ty) => index.symbols.member(ty, name),
                    None => index.symbols.declaration(name),
                })
                .cloned();
            self.indexes.scan_completion_package_file(&mut scan, file)?;
            if let Some(symbol) = symbol {
                self.indexes.finish_completion_package_scan(scan);
                return Ok((
                    Some(ResolvedSymbol {
                        package,
                        file: file.to_owned(),
                        symbol,
                        receiver: None,
                        method_receiver: None,
                        completion_revision: self.indexes.completion_revision(file),
                    }),
                    false,
                ));
            }
            complete = complete && self.indexes.completion_symbol_file_is_proven(file);
        }
        self.indexes.finish_completion_package_scan(scan);
        Ok((None, complete))
    }

    pub(super) fn infer_type(
        &mut self,
        from: &'w Package,
        source: &Source,
        expression: Node<'_>,
        depth: usize,
        result_index: usize,
    ) -> Result<Option<TypeIdentity<'w>>> {
        self.check_cancelled()?;
        #[cfg(test)]
        if !self.inference_memo.enabled() {
            return if depth >= MAX_TYPE_DEPTH {
                Ok(None)
            } else {
                self.infer_type_uncached(from, source, expression, depth, result_index)
            };
        }
        let key = InferenceKey::expr(
            source,
            from,
            InferenceMode::Resolver,
            expression,
            result_index,
        );
        let cancelled = self.indexes.cancelled;
        match self
            .inference_memo
            .start(key, depth, clean_inference_node(expression), cancelled)?
        {
            Lookup::Ready(value) => Ok(value),
            Lookup::Evaluate(evaluation) => {
                let result =
                    self.infer_type_uncached(from, source, expression, depth, result_index);
                self.inference_memo.finish(evaluation, result, cancelled)
            }
        }
    }

    fn infer_type_uncached(
        &mut self,
        from: &'w Package,
        source: &Source,
        expression: Node<'_>,
        depth: usize,
        result_index: usize,
    ) -> Result<Option<TypeIdentity<'w>>> {
        let mut result = self.infer_expression(from, source, expression, depth, result_index)?;
        // 约束里的参数仅记录声明位置。结果再次成为表达式时再取一层约束，
        // 让 P Cloner[P] 的连续调用可逐步解析，无需预先展开递归类型。
        if let Some(ty) = &mut result
            && let TypeKind::Parameter(offset) = ty.kind
            && ty.parameter_constraint.is_none()
            && let Some(name) = &ty.type_parameter_name
            && std::ptr::eq(ty.package, from)
            && let Some(binding) = source
                .tree
                .root_node()
                .named_descendant_for_byte_range(offset, offset + name.len())
            && binding.start_byte() == offset
            && node_text(binding, &source.text) == name.as_ref()
            && binding.parent().is_some_and(|owner| {
                matches!(owner.kind(), "type_parameter_declaration" | "type_elem")
            })
        {
            ty.parameter_constraint = self
                .source_type_with_scope(from, source, binding, TypeScope::Constraint)?
                .map(Arc::new);
        }
        Ok(result)
    }

    fn infer_expression(
        &mut self,
        from: &'w Package,
        source: &Source,
        expression: Node<'_>,
        depth: usize,
        result_index: usize,
    ) -> Result<Option<TypeIdentity<'w>>> {
        if expression.kind() == "parenthesized_expression" {
            return match symbols::only_named_child(expression) {
                Some(inner) => self.infer_type(from, source, inner, depth + 1, result_index),
                None => Ok(None),
            };
        }
        if expression.kind() == "call_expression" {
            return self.call_result(from, source, expression, depth + 1, result_index);
        }
        if expression.kind() == "type_conversion_expression" {
            return self.conversion_result(from, source, expression, depth + 1, result_index);
        }
        if expression.kind() == "range_clause" {
            let Some(operand) = expression.child_by_field_name("right") else {
                return Ok(None);
            };
            let Some(ty) = self.infer_type(from, source, operand, depth + 1, 0)? else {
                return Ok(None);
            };
            return Ok(match (self.container(ty)?, result_index) {
                (Some((Container::Array { element, .. }, 0 | 1)), 1)
                | (Some((Container::Slice(element), 0)), 1)
                | (Some((Container::Map { value: element, .. }, 0)), 1)
                | (
                    Some((
                        Container::Channel {
                            element,
                            receive: true,
                            ..
                        },
                        0,
                    )),
                    0,
                ) => Some(element),
                (Some((Container::Map { key, .. }, 0)), 0) => Some(key),
                _ => None,
            });
        }
        if result_index == 1 && is_second_ok_slot(expression) {
            let ok = match expression.kind() {
                "type_assertion_expression" => true,
                "unary_expression" => expression
                    .child_by_field_name("operator")
                    .is_some_and(|op| op.kind() == "<-"),
                "index_expression" => {
                    let Some(operand) = expression.child_by_field_name("operand") else {
                        return Ok(None);
                    };
                    let Some(ty) = self.infer_type(from, source, operand, depth + 1, 0)? else {
                        return Ok(None);
                    };
                    matches!(self.container(ty)?, Some((Container::Map { .. }, 0)))
                }
                _ => false,
            };
            return if ok {
                self.builtin_type(from, "bool")
            } else {
                Ok(None)
            };
        }
        if result_index != 0 {
            return Ok(None);
        }
        match expression.kind() {
            "identifier" | "type_identifier" | "package_identifier" | "true" | "false" => {
                let name = node_text(expression, &source.text);
                if let Some(binding) = lexical_binding_cancellable(
                    expression,
                    name,
                    &source.text,
                    self.indexes.cancelled,
                ) {
                    return self.infer_local(from, source, binding, depth);
                }
                if let Some(slice) = &self.slice_types {
                    let call = expression
                        .parent()
                        .is_some_and(|node| node.kind() == "call_expression");
                    let Some((symbol, operand)) =
                        slice.initializer_binding(&mut self.indexes, from, name, call)?
                    else {
                        return Ok(None);
                    };
                    if operand.is_some() && depth > 0 {
                        return Err(Unproven("untyped_value_init").into());
                    }
                    let source = operand.as_deref().unwrap_or(source);
                    let resolved = ResolvedSymbol {
                        package: from,
                        file: source.path.clone(),
                        symbol,
                        receiver: None,
                        method_receiver: None,
                        completion_revision: None,
                    };
                    return self.symbol_type_with_imports(
                        source,
                        &resolved,
                        name,
                        depth + 1,
                        Some(&source.imports),
                    );
                }
                let Some(symbol) = self.find_symbol(from, name, None)? else {
                    return Ok(None);
                };
                self.symbol_type(source, &symbol, name, depth + 1)
            }
            "func_literal" => self.source_type_checked(from, source, expression),
            "composite_literal" | "type_assertion_expression" => {
                match expression.child_by_field_name("type") {
                    Some(ty) => self.source_type_checked(from, source, ty),
                    None => Ok(None),
                }
            }
            "index_expression" | "slice_expression" => {
                let Some(operand) = expression.child_by_field_name("operand") else {
                    return Ok(None);
                };
                if expression.kind() == "index_expression"
                    && untyped_default(operand) == Some("string")
                {
                    return self.string_byte(from);
                }
                let Some(ty) = self.infer_type(from, source, operand, depth + 1, 0)? else {
                    return Ok(None);
                };
                if expression.kind() == "index_expression" {
                    if let Some(argument) = expression.child_by_field_name("index") {
                        if ty.type_expression {
                            return self.instantiate_type_expression(from, source, ty, [argument]);
                        }
                        if matches!(&ty.kind, TypeKind::Function { signature, .. } if !signature.type_parameters.is_empty())
                        {
                            return self.specialize_function(from, source, ty, [argument]);
                        }
                    }
                    return self.indexed_element(ty);
                }
                let Some((container, pointers)) = self.container(ty.clone())? else {
                    return Ok(None);
                };
                Ok(match (container, pointers) {
                    (Container::Slice(_), 0) => Some(TypeIdentity {
                        addressable: false,
                        ..ty
                    }),
                    (Container::Array { element, .. }, 0 | 1)
                        if ty.addressable || pointers == 1 =>
                    {
                        Some(TypeIdentity::new(
                            ty.package,
                            TypeKind::Container(Box::new(Container::Slice(element)), None),
                            0,
                        ))
                    }
                    _ => None,
                })
            }
            // 多实参的 (*Pair[P, Q]).Method 会将 *Pair 解析为 pointer_type，
            // 与单实参的 (*Box[P]).Method 中的 unary_expression 不同。
            "pointer_type" => {
                let Some(base) = symbols::only_named_child(expression) else {
                    return Ok(None);
                };
                let Some(mut ty) = self
                    .infer_type(from, source, base, depth + 1, 0)?
                    .filter(|ty| ty.type_expression)
                else {
                    return Ok(None);
                };
                ty.pointers = ty.pointers.saturating_add(1);
                Ok(Some(ty))
            }
            "type_instantiation_expression" => {
                let Some(function) = expression.child_by_field_name("type") else {
                    return Ok(None);
                };
                let Some(ty) = self.infer_type(from, source, function, depth + 1, 0)? else {
                    return Ok(None);
                };
                let mut cursor = expression.walk();
                let arguments = expression
                    .named_children(&mut cursor)
                    .filter(|node| !node.is_extra() && *node != function);
                if ty.type_expression {
                    self.instantiate_type_expression(from, source, ty, arguments)
                } else {
                    self.specialize_function(from, source, ty, arguments)
                }
            }
            "unary_expression" => {
                let (Some(operator), Some(operand)) = (
                    expression.child_by_field_name("operator"),
                    expression.child_by_field_name("operand"),
                ) else {
                    return Ok(None);
                };
                if !matches!(operator.kind(), "&" | "*" | "<-") {
                    return Ok(None);
                }
                let Some(mut ty) = self.infer_type(from, source, operand, depth + 1, 0)? else {
                    return Ok(None);
                };
                if operator.kind() == "<-" {
                    return Ok(match self.container(ty)? {
                        Some((
                            Container::Channel {
                                element,
                                receive: true,
                                ..
                            },
                            0,
                        )) => Some(element),
                        _ => None,
                    });
                }
                if operator.kind() == "&" || (operator.kind() == "*" && ty.type_expression) {
                    ty.pointers = ty.pointers.saturating_add(1);
                    ty.addressable = false;
                } else if operator.kind() == "*" && ty.pointers > 0 {
                    ty.pointers -= 1;
                    ty.addressable = !ty.type_expression;
                } else {
                    return Ok(None);
                }
                Ok(Some(ty))
            }
            "selector_expression" | "qualified_type" => {
                let fields = if expression.kind() == "qualified_type" {
                    ("package", "name")
                } else {
                    ("operand", "field")
                };
                let Some(receiver) = expression.child_by_field_name(fields.0) else {
                    return Ok(None);
                };
                let Some(name) = expression.child_by_field_name(fields.1) else {
                    return Ok(None);
                };
                let name = node_text(name, &source.text);
                let Some(symbol) = self.selector(from, source, receiver, name, depth + 1)? else {
                    return Ok(None);
                };
                self.symbol_type(source, &symbol, name, depth + 1)
            }
            _ => Ok(None),
        }
    }

    fn infer_local(
        &mut self,
        from: &'w Package,
        source: &Source,
        binding: crate::scope::Binding<'_>,
        depth: usize,
    ) -> Result<Option<TypeIdentity<'w>>> {
        #[cfg(test)]
        if !self.inference_memo.enabled() {
            return self.infer_local_uncached(from, source, binding, depth);
        }
        let scope = binding.scope.expect("lexical binding scope");
        let key = InferenceKey::local(
            source,
            from,
            InferenceMode::Resolver,
            scope.id(),
            binding.name,
            binding.result_index,
        );
        let stable_input = clean_inference_node(binding.name)
            && binding.name.parent().is_none_or(clean_inference_node)
            && clean_inference_node(scope);
        let cancelled = self.indexes.cancelled;
        match self
            .inference_memo
            .start(key, depth, stable_input, cancelled)?
        {
            Lookup::Ready(value) => Ok(value),
            Lookup::Evaluate(evaluation) => {
                let result = self.infer_local_uncached(from, source, binding, depth);
                self.inference_memo.finish(evaluation, result, cancelled)
            }
        }
    }

    fn infer_local_uncached(
        &mut self,
        from: &'w Package,
        source: &Source,
        binding: crate::scope::Binding<'_>,
        depth: usize,
    ) -> Result<Option<TypeIdentity<'w>>> {
        let owner = binding.name.parent();
        let result = if owner
            .is_some_and(|node| matches!(node.kind(), "type_parameter_declaration" | "type_elem"))
        {
            self.source_type_checked(from, source, binding.name)?
        } else if let Some(ty) = binding.explicit_type {
            self.source_type_checked(from, source, ty)?
        } else if let Some(initializer) = binding.initializer {
            if owner.is_some_and(|n| n.kind() == "const_spec") {
                self.infer_type(from, source, initializer, depth + 1, binding.result_index)?
            } else {
                self.variable_initializer(
                    from,
                    source,
                    initializer,
                    depth + 1,
                    binding.result_index,
                )?
            }
        } else {
            None
        };
        Ok(result.map(|mut ty| {
            ty.type_expression = owner.is_some_and(is_lexical_type_owner);
            ty.addressable = !ty.type_expression && owner.is_none_or(|n| n.kind() != "const_spec");
            ty
        }))
    }

    // Default a variable at its declaration. Literal arguments must stay
    // untyped until generic inference has unified the typed inputs.
    fn variable_initializer(
        &mut self,
        from: &'w Package,
        source: &Source,
        initializer: Node<'_>,
        depth: usize,
        result_index: usize,
    ) -> Result<Option<TypeIdentity<'w>>> {
        if result_index == 0 && untyped_default(initializer) == Some("string") {
            if let Some(slice) = &self.slice_types {
                return Ok(slice
                    .initializer_binding(&mut self.indexes, from, "string", false)?
                    .is_none()
                    .then(|| TypeIdentity::named(from, "string")));
            }
            self.builtin_type(from, "string")
        } else {
            self.infer_type(from, source, initializer, depth, result_index)
        }
    }

    fn call_result(
        &mut self,
        from: &'w Package,
        source: &Source,
        call: Node<'_>,
        depth: usize,
        result_index: usize,
    ) -> Result<Option<TypeIdentity<'w>>> {
        let Some(function) = call.child_by_field_name("function") else {
            return Ok(None);
        };
        let spelling = node_text(function, &source.text);
        if result_index == 0
            && function.kind() == "identifier"
            && matches!(spelling, "new" | "make")
            && lexical_binding_cancellable(function, spelling, &source.text, self.indexes.cancelled)
                .is_none()
            && self.find_symbol(from, spelling, None)?.is_none()
        {
            let Some(argument) = call
                .child_by_field_name("arguments")
                .and_then(|args| args.named_child(0))
            else {
                return Ok(None);
            };
            let Some(argument) = self.source_type_checked(from, source, argument)? else {
                return Ok(None);
            };
            if spelling == "new" {
                return Ok(argument
                    .pointers
                    .checked_add(1)
                    .map(|pointers| TypeIdentity {
                        pointers,
                        ..argument
                    }));
            }
            return Ok(matches!(
                self.container(argument.clone())?,
                Some((
                    Container::Slice(_) | Container::Map { .. } | Container::Channel { .. },
                    0
                ))
            )
            .then_some(argument));
        }
        let Some(ty) = self.infer_type(from, source, function, depth, 0)? else {
            return Ok(None);
        };
        self.call_result_from_callee(from, source, call, ty, depth, result_index)
    }

    pub(super) fn call_result_from_callee(
        &mut self,
        from: &'w Package,
        source: &Source,
        call: Node<'_>,
        mut ty: TypeIdentity<'w>,
        depth: usize,
        result_index: usize,
    ) -> Result<Option<TypeIdentity<'w>>> {
        if let Some(explicit) = call.child_by_field_name("type_arguments") {
            let Some(specialized) =
                self.specialize_function(from, source, ty, explicit_type_arguments(explicit))?
            else {
                return Ok(None);
            };
            ty = specialized;
        }
        let arguments = CallArguments::List(call.child_by_field_name("arguments"));
        self.result_of_call(from, source, ty, arguments, depth, result_index)
    }

    fn conversion_result(
        &mut self,
        from: &'w Package,
        source: &Source,
        expression: Node<'_>,
        depth: usize,
        result_index: usize,
    ) -> Result<Option<TypeIdentity<'w>>> {
        let Some(syntax) = expression.child_by_field_name("type") else {
            return Ok(None);
        };
        let mut ty = syntax;
        // *F[T](v) 的星号可能被解析进转换类型。仅在 F 为值时解引用调用结果。
        let mut dereferences = 0u8;
        while ty.kind() == "pointer_type" {
            let (Some(inner), Some(count)) =
                (symbols::only_named_child(ty), dereferences.checked_add(1))
            else {
                return Ok(None);
            };
            ty = inner;
            dereferences = count;
        }
        let Some(ty) = symbols::unparenthesized_type(ty) else {
            return Ok(None);
        };
        // The grammar can parse F[T](x), Box[T](x), and callbacks[i](x)
        // using the same node. The binding determines which operation it is.
        if ty.kind() == "generic_type"
            && let (Some(base), Some(explicit), Some(argument)) = (
                ty.child_by_field_name("type"),
                ty.child_by_field_name("type_arguments"),
                expression.child_by_field_name("operand"),
            )
        {
            let Some(callee) = self.infer_type(from, source, base, depth, 0)? else {
                return Ok(None);
            };
            if !callee.type_expression {
                let callee = if matches!(&callee.kind, TypeKind::Function { signature, .. } if !signature.type_parameters.is_empty())
                {
                    self.specialize_function(
                        from,
                        source,
                        callee,
                        explicit_type_arguments(explicit),
                    )?
                } else if explicit_type_arguments(explicit).len() == 1 {
                    self.indexed_element(callee)?
                } else {
                    None
                };
                let Some(callee) = callee else {
                    return Ok(None);
                };
                let result = self.result_of_call(
                    from,
                    source,
                    callee,
                    CallArguments::Single(argument),
                    depth,
                    result_index,
                )?;
                return Ok(result.and_then(|mut ty| {
                    ty.pointers = ty.pointers.checked_sub(dereferences)?;
                    ty.addressable |= dereferences > 0;
                    Some(ty)
                }));
            }
        }
        if result_index == 0 {
            self.source_type_checked(from, source, syntax)
        } else {
            Ok(None)
        }
    }

    pub(super) fn indexed_element(
        &mut self,
        ty: TypeIdentity<'w>,
    ) -> Result<Option<TypeIdentity<'w>>> {
        Ok(self.index_types(ty)?.map(|(element, _)| element))
    }

    fn string_byte(&mut self, package: &'w Package) -> Result<Option<TypeIdentity<'w>>> {
        match self.builtin_type(package, "byte")? {
            Some(byte) => Ok(Some(byte)),
            None => self.builtin_type(package, "uint8"),
        }
    }

    /// The optional key distinguishes a map from a sequence. String bytes
    /// are read-only and do not make strings general-purpose containers.
    pub(super) fn index_types(
        &mut self,
        ty: TypeIdentity<'w>,
    ) -> Result<Option<(TypeIdentity<'w>, Option<TypeIdentity<'w>>)>> {
        if ty.type_expression {
            return Ok(None);
        }
        let Some(base) = self.underlying_type(ty)? else {
            return Ok(None);
        };
        if base.pointers == 0
            && matches!(&base.kind, TypeKind::Named { name, .. } if name == "string")
            && self.type_info(base.package, "string")?.is_none()
        {
            return Ok(self.string_byte(base.package)?.map(|byte| (byte, None)));
        }
        let TypeKind::Container(container, _) = base.kind else {
            return Ok(None);
        };
        let (mut element, addressable, key) = match (*container, base.pointers) {
            (Container::Slice(element), 0) => (element, true, None),
            (Container::Array { element, .. }, 0 | 1) => {
                (element, base.addressable || base.pointers == 1, None)
            }
            (Container::Map { key, value }, 0) => (value, false, Some(key)),
            _ => return Ok(None),
        };
        element.addressable = addressable;
        Ok(Some((element, key)))
    }

    pub(super) fn specialize_function<'a>(
        &mut self,
        caller: &'w Package,
        source: &Source,
        mut ty: TypeIdentity<'w>,
        arguments: impl IntoIterator<Item = Node<'a>>,
    ) -> Result<Option<TypeIdentity<'w>>> {
        let TypeKind::Function {
            signature,
            substitutions,
            ..
        } = &mut ty.kind
        else {
            return Ok(None);
        };
        let mut parameters = signature.type_parameters.iter();
        for argument in arguments {
            self.check_cancelled()?;
            let Some(parameter) = parameters.next() else {
                return Ok(None);
            };
            let Some(actual) = self.type_argument(caller, source, argument)? else {
                return Ok(None);
            };
            substitutions.push((parameter.name.clone(), Some(actual)));
        }
        Ok(Some(ty))
    }

    fn instantiate_type_expression<'a>(
        &mut self,
        caller: &'w Package,
        source: &Source,
        mut ty: TypeIdentity<'w>,
        arguments: impl IntoIterator<Item = Node<'a>>,
    ) -> Result<Option<TypeIdentity<'w>>> {
        let TypeKind::Named {
            name,
            arguments: actual,
        } = &mut ty.kind
        else {
            return Ok(None);
        };
        let Some((_, details)) = self.type_info(ty.package, name)? else {
            return Ok(None);
        };
        for argument in arguments {
            self.check_cancelled()?;
            let Some(argument) = self.type_argument(caller, source, argument)? else {
                return Ok(None);
            };
            actual.push(Some(argument));
        }
        Ok((!actual.is_empty() && actual.len() == details.parameters.len()).then_some(ty))
    }

    fn type_argument(
        &mut self,
        caller: &'w Package,
        source: &Source,
        argument: Node<'_>,
    ) -> Result<Option<TypeIdentity<'w>>> {
        if argument.has_error() {
            self.inference_memo.transient();
            return Ok(None);
        }
        let Some(ty) = self.source_type_checked(caller, source, argument)? else {
            return Ok(None);
        };
        if let TypeKind::Named { name, .. } = &ty.kind
            && !is_predeclared_type(name)
            && self.type_info(ty.package, name)?.is_none()
        {
            return Ok(None);
        }
        Ok(Some(ty))
    }

    fn result_of_call(
        &mut self,
        caller: &'w Package,
        source: &Source,
        mut ty: TypeIdentity<'w>,
        arguments: CallArguments<'_>,
        depth: usize,
        result_index: usize,
    ) -> Result<Option<TypeIdentity<'w>>> {
        if ty.type_expression {
            ty.type_expression = false;
            ty.addressable = false;
            return Ok((result_index == 0).then_some(ty));
        }
        let Some(TypeIdentity {
            package,
            pointers: 0,
            kind:
                TypeKind::Function {
                    file,
                    signature,
                    mut substitutions,
                    ..
                },
            ..
        }) = self.underlying_type(ty)?
        else {
            return Ok(None);
        };
        let Some(Some(reference)) = signature.results.get(result_index) else {
            return Ok(None);
        };
        if !signature.type_parameters.is_empty() {
            let arguments = arguments.expressions();
            let call = GenericCall {
                caller,
                source,
                arguments: &arguments,
                depth,
                allow_partial: false,
            };
            let origin = TypeOrigin {
                package,
                file: &file,
            };
            let Some(inferred) =
                self.infer_type_arguments(call, origin, &signature, &substitutions)?
            else {
                return Ok(None);
            };
            substitutions = inferred;
        }
        let cancelled = self.indexes.cancelled;
        let imports = &self.indexes.file_index(&file)?.imports;
        let materialize = || {
            Ok(materialize_type(
                self.workspace,
                package,
                &file,
                imports,
                reference.clone(),
                &substitutions,
            ))
        };
        // The caller's syntax is evaluated in its lexical environment. The
        // substituted callee result has its own immutable context.
        if depth >= MAX_TYPE_DEPTH {
            return materialize();
        }
        let Some(subst) =
            self.inference_memo
                .substitution_id(package, &file, &signature, &substitutions)
        else {
            return materialize();
        };
        let key = InferenceKey::InstantiatedResult(subst, result_index);
        match self.inference_memo.start(key, depth, true, cancelled)? {
            Lookup::Ready(value) => Ok(value),
            Lookup::Evaluate(evaluation) => {
                let value = materialize();
                self.inference_memo.finish(evaluation, value, cancelled)
            }
        }
    }

    pub(super) fn infer_type_arguments(
        &mut self,
        call: GenericCall<'w, '_, '_>,
        origin: TypeOrigin<'w, '_>,
        signature: &FunctionSignature,
        explicit: &Substitutions<'w>,
    ) -> Result<Option<Substitutions<'w>>> {
        self.check_cancelled()?;
        let count = signature.parameters.len();
        let variadic = signature.variadic && count > 0;
        if !call.allow_partial
            && if variadic {
                call.arguments.len() < count - 1
            } else {
                call.arguments.len() != count
            }
        {
            return Ok(None);
        }
        let parameters = &signature.type_parameters;
        let placeholders: Substitutions<'w> = parameters
            .iter()
            .enumerate()
            .map(|(i, param)| {
                (
                    param.name.clone(),
                    Some(TypeIdentity::new(origin.package, TypeKind::Parameter(i), 0)),
                )
            })
            .collect();
        let mut bindings: Vec<_> = parameters
            .iter()
            .map(|param| {
                explicit
                    .iter()
                    .find(|(name, _)| name == &param.name)
                    .and_then(|(_, ty)| ty.clone())
            })
            .collect();

        let imports = self.indexes.file_index(origin.file)?.imports.clone();
        let workspace = self.workspace;
        let pattern = |reference| {
            materialize_type(
                workspace,
                origin.package,
                origin.file,
                &imports,
                reference,
                &placeholders,
            )
        };
        let mut untyped = Vec::new();
        for (index, argument) in call.arguments.iter().copied().enumerate() {
            self.check_cancelled()?;
            let Some(parameter) = signature
                .parameters
                .get(index)
                .or_else(|| variadic.then(|| &signature.parameters[count - 1]))
            else {
                break;
            };
            let Some(expected) = parameter.clone().and_then(pattern) else {
                return Ok(None);
            };
            let (argument, expected) = if argument.kind() == "variadic_argument"
                && let Some(operand) = argument
                    .named_children(&mut argument.walk())
                    .find(|node| !node.is_extra())
            {
                (
                    operand,
                    TypeIdentity::new(
                        origin.package,
                        TypeKind::Container(Box::new(Container::Slice(expected)), None),
                        0,
                    ),
                )
            } else {
                (argument, expected)
            };
            if argument.has_error() {
                self.inference_memo.transient();
                if call.allow_partial {
                    continue;
                }
                return Ok(None);
            }
            if let Some(actual) =
                self.infer_type(call.caller, call.source, argument, call.depth + 1, 0)?
            {
                if actual.type_expression
                    || !self.unify_types(expected, actual, &mut bindings, true)?
                {
                    return Ok(None);
                }
            } else if let Some(default) = untyped_default(argument) {
                untyped.push((expected, default));
            } else if !call.allow_partial {
                return Ok(None);
            }
        }

        let approximations: Vec<_> = parameters
            .iter()
            .map(|param| param.constraint.approximation.clone().and_then(pattern))
            .collect();
        if !self.apply_approximations(&approximations, &mut bindings)? {
            return Ok(None);
        }
        for (expected, default) in untyped {
            self.check_cancelled()?;
            if let TypeKind::Parameter(index) = expected.kind
                && let Some(bound) = bindings.get(index).and_then(Clone::clone)
                && expected.pointers == 0
                && bound.pointers == 0
                && let Some(underlying) = self.underlying_type(bound)?
                && let TypeKind::Named { name, .. } = underlying.kind
                && name == default
                && self.type_info(underlying.package, &name)?.is_none()
            {
                continue;
            }
            let actual = TypeIdentity::named(call.caller, default);
            if !self.unify_types(expected, actual, &mut bindings, true)? {
                return Ok(None);
            }
        }
        if !self.apply_approximations(&approximations, &mut bindings)?
            || (!call.allow_partial && bindings.iter().any(Option::is_none))
        {
            return Ok(None);
        }
        let substitutions = parameters
            .iter()
            .zip(&bindings)
            .filter(|(_, ty)| ty.is_some())
            .map(|(param, ty)| (param.name.clone(), ty.clone()))
            .collect::<Vec<_>>();
        for (param, actual) in parameters.iter().zip(bindings) {
            self.check_cancelled()?;
            if let (Some(reference), Some(mut actual)) = (param.constraint.methods.clone(), actual)
                && let Some(required) = materialize_type(
                    workspace,
                    origin.package,
                    origin.file,
                    &imports,
                    reference,
                    &substitutions,
                )
            {
                let mut names = Vec::new();
                self.collect_constraint_methods(required, &mut names, &[])?;
                // A pointer method on an addressable variable alone does not
                // satisfy a constraint for the variable's non-pointer type.
                actual.addressable = false;
                actual.type_expression = true;
                for (package, name) in names {
                    if self.member(package, &actual, &name, true)?.is_none() {
                        return Ok(None);
                    }
                }
            }
        }
        Ok(Some(substitutions))
    }

    fn apply_approximations(
        &mut self,
        approximations: &[Option<TypeIdentity<'w>>],
        bindings: &mut [Option<TypeIdentity<'w>>],
    ) -> Result<bool> {
        // A typed S with S ~[]E (or ~map[K]V) supplies the remaining
        // arguments through its underlying container shape.
        for _ in 0..bindings.len() {
            self.check_cancelled()?;
            let previous_len = bindings.iter().filter(|slot| slot.is_some()).count();
            for (i, expected) in approximations.iter().enumerate() {
                self.check_cancelled()?;
                if let (Some(expected), Some(actual)) = (expected.clone(), bindings[i].clone()) {
                    let Some(underlying) = self.underlying_type(actual)? else {
                        return Ok(false);
                    };
                    if !self.unify_types(expected, underlying, bindings, false)? {
                        return Ok(false);
                    }
                }
            }
            if previous_len == bindings.iter().filter(|slot| slot.is_some()).count() {
                break;
            }
        }
        Ok(true)
    }

    fn constraint_interface(
        &mut self,
        mut ty: TypeIdentity<'w>,
    ) -> Result<Option<(TypeIdentity<'w>, PathBuf, TypeDetails, Substitutions<'w>)>> {
        let mut expansion = TypeExpansion::default();
        for _ in 0..MAX_TYPE_DEPTH {
            self.check_cancelled()?;
            let Some((file, details, substitutions)) = self.type_context(&ty)? else {
                return Ok(None);
            };
            if details.interface && ty.pointers == 0 {
                return Ok(Some((ty, file, details, substitutions)));
            }
            let Some(reference) = details.alias.or(details.underlying) else {
                return Ok(None);
            };
            let Some(mut next) =
                self.follow_type(&ty, &file, reference, &substitutions, &mut expansion)?
            else {
                return Ok(None);
            };
            next.project_properties(&ty);
            ty = next;
        }
        self.inference_memo.transient();
        Ok(None)
    }

    fn collect_constraint_methods(
        &mut self,
        constraint: TypeIdentity<'w>,
        names: &mut Vec<(&'w Package, String)>,
        ancestors: &[TypeKey],
    ) -> Result<()> {
        self.check_cancelled()?;
        if ancestors.len() >= MAX_TYPE_DEPTH {
            self.inference_memo.transient();
            return Ok(());
        }
        let Some((ty, file, details, substitutions)) = self.constraint_interface(constraint)?
        else {
            return Ok(());
        };
        let Some(key) = ty.key() else {
            return Ok(());
        };
        if ancestors.contains(&key) {
            self.inference_memo.transient();
            return Ok(());
        }
        names.extend(
            details
                .method_names
                .into_iter()
                .map(|name| (ty.package, name)),
        );
        let mut ancestors = ancestors.to_vec();
        ancestors.push(key);
        let imports = self.indexes.file_index(&file)?.imports.clone();
        for embedded in details.embedded {
            self.check_cancelled()?;
            if let Some(interface) = materialize_type(
                self.workspace,
                ty.package,
                &file,
                &imports,
                embedded,
                &substitutions,
            ) {
                self.collect_constraint_methods(interface, names, &ancestors)?;
            }
        }
        Ok(())
    }

    fn unify_types(
        &mut self,
        expected: TypeIdentity<'w>,
        mut actual: TypeIdentity<'w>,
        bindings: &mut [Option<TypeIdentity<'w>>],
        loose: bool,
    ) -> Result<bool> {
        self.check_cancelled()?;
        if let TypeKind::Parameter(index) = expected.kind {
            // Lexically bound parameters are opaque types, not unification
            // variables from this call's signature.
            if let Some(name) = &expected.type_parameter_name {
                return Ok(matches!(actual.kind, TypeKind::Parameter(i) if i == index)
                    && actual.type_parameter_name.as_ref() == Some(name)
                    && actual.pointers == expected.pointers);
            }
            let Some(pointers) = actual.pointers.checked_sub(expected.pointers) else {
                return Ok(false);
            };
            actual.pointers = pointers;
            actual.addressable = false;
            let Some(bound) = bindings.get_mut(index) else {
                return Ok(false);
            };
            if let Some(previous) = bound.clone() {
                return self.unify_types(previous, actual, bindings, false);
            }
            *bound = Some(actual);
            return Ok(true);
        }
        let Some(expected) = self.resolve_alias(expected)? else {
            return Ok(false);
        };
        let Some(actual) = self.resolve_alias(actual)? else {
            return Ok(false);
        };
        let actual = if loose
            && matches!(
                &expected.kind,
                TypeKind::Container(..) | TypeKind::Function { .. }
            ) {
            self.underlying_type(actual)?
        } else {
            Some(actual)
        };
        let Some(actual) = actual.filter(|actual| actual.pointers == expected.pointers) else {
            return Ok(false);
        };
        match (expected.kind, actual.kind) {
            (
                TypeKind::Named {
                    name: left,
                    arguments: left_args,
                },
                TypeKind::Named {
                    name: right,
                    arguments: right_args,
                },
            ) => {
                if left != right || left_args.len() != right_args.len() {
                    return Ok(false);
                }
                if !std::ptr::eq(expected.package, actual.package)
                    && (!is_predeclared_type(&left)
                        || self.type_info(expected.package, &left)?.is_some()
                        || self.type_info(actual.package, &right)?.is_some())
                {
                    return Ok(false);
                }
                for (left, right) in left_args.into_iter().zip(right_args) {
                    if let (Some(left), Some(right)) = (left, right)
                        && self.unify_types(left, right, bindings, false)?
                    {
                        continue;
                    }
                    return Ok(false);
                }
                Ok(true)
            }
            (TypeKind::Container(left, _), TypeKind::Container(right, _)) => {
                match (*left, *right) {
                    (Container::Slice(left), Container::Slice(right)) => {
                        self.unify_types(left, right, bindings, false)
                    }
                    (
                        Container::Array {
                            element: left,
                            length: Some(n),
                        },
                        Container::Array {
                            element: right,
                            length: Some(m),
                        },
                    ) if n == m => self.unify_types(left, right, bindings, false),
                    (
                        Container::Map { key: lk, value: lv },
                        Container::Map { key: rk, value: rv },
                    ) => Ok(self.unify_types(lk, rk, bindings, false)?
                        && self.unify_types(lv, rv, bindings, false)?),
                    (
                        Container::Channel {
                            element: left,
                            receive: a,
                            ..
                        },
                        Container::Channel {
                            element: right,
                            receive: b,
                            ..
                        },
                    ) if a == b => self.unify_types(left, right, bindings, false),
                    _ => Ok(false),
                }
            }
            (left @ TypeKind::Function { .. }, right @ TypeKind::Function { .. }) => self
                .unify_function_types(
                    TypeIdentity {
                        kind: left,
                        ..expected
                    },
                    TypeIdentity {
                        kind: right,
                        ..actual
                    },
                    bindings,
                ),
            (
                TypeKind::Inline {
                    file: a,
                    shape: left,
                    ..
                },
                TypeKind::Inline {
                    file: b,
                    shape: right,
                    ..
                },
            ) => Ok(a == b && left.origin == right.origin),
            _ => Ok(false),
        }
    }

    pub(super) fn resolve_alias(
        &mut self,
        mut ty: TypeIdentity<'w>,
    ) -> Result<Option<TypeIdentity<'w>>> {
        let mut seen = TypeExpansion::default();
        for _ in 0..MAX_TYPE_DEPTH {
            self.check_cancelled()?;
            let TypeKind::Named { name, .. } = &ty.kind else {
                return Ok(Some(ty));
            };
            let Some((file, details)) = self.type_info(ty.package, name)? else {
                return Ok(Some(ty));
            };
            let Some(reference) = details.alias else {
                return Ok(Some(ty));
            };
            let substitutions = type_substitutions(&ty, &details.parameters, &[]);
            let Some(mut underlying) =
                self.follow_type(&ty, &file, reference, &substitutions, &mut seen)?
            else {
                return Ok(None);
            };
            underlying.project_properties(&ty);
            ty = underlying;
        }
        if self.slice_types.is_some() {
            return Err(Unproven("type_depth_limit").into());
        }
        self.inference_memo.transient();
        Ok(None)
    }

    pub(super) fn source_type(
        &mut self,
        from: &'w Package,
        source: &Source,
        ty: Node<'_>,
    ) -> Option<TypeIdentity<'w>> {
        debug_assert!(self.indexes.foreground.is_none());
        self.source_type_checked(from, source, ty).ok().flatten()
    }

    pub(super) fn source_type_unscoped(
        &mut self,
        from: &'w Package,
        source: &Source,
        ty: Node<'_>,
    ) -> Option<TypeIdentity<'w>> {
        self.source_type_with_scope(from, source, ty, TypeScope::Unscoped)
            .expect("unscoped type syntax does not read dependencies")
    }

    fn source_type_checked(
        &mut self,
        from: &'w Package,
        source: &Source,
        ty: Node<'_>,
    ) -> Result<Option<TypeIdentity<'w>>> {
        self.source_type_with_scope(from, source, ty, TypeScope::Lexical)
    }

    fn source_type_with_scope(
        &mut self,
        from: &'w Package,
        source: &Source,
        ty: Node<'_>,
        scope: TypeScope,
    ) -> Result<Option<TypeIdentity<'w>>> {
        let lexical = scope != TypeScope::Unscoped;
        let cancelled = if lexical {
            self.indexes.cancelled
        } else {
            None
        };
        check_optional_cancelled(cancelled)?;
        if !clean_inference_node(ty) {
            self.inference_memo.transient();
        }
        let parse = |node| {
            symbols::type_ref_inner(node, &source.text, &|node| source.range(node), cancelled)
        };
        let Some(mut reference) = parse(ty) else {
            return Ok(None);
        };
        let mut syntax = ty;
        let mut constrained = false;
        if lexical
            && let TypeRefKind::Named(named) = &reference.kind
            && named.qualifier.is_none()
            && let Some(binding) =
                lexical_binding_cancellable(ty, &named.name, &source.text, cancelled)
        {
            let Some(owner) = binding.name.parent() else {
                return Ok(None);
            };
            if !clean_inference_node(owner)
                || binding
                    .scope
                    .is_some_and(|scope| !clean_inference_node(scope))
            {
                self.inference_memo.transient();
            }
            // 类型实参保留声明身份与指针深度，约束只用于查找方法。
            if scope == TypeScope::Lexical
                && matches!(owner.kind(), "type_parameter_declaration" | "type_elem")
            {
                if !named.arguments.is_empty() {
                    return Ok(None);
                }
                let mut parameter = self.lexical_parameter(from, source, binding.name, true)?;
                parameter.pointers = reference.pointers;
                return Ok(Some(parameter));
            }
            if owner.kind() == "type_elem" && reference.pointers == 0 {
                return self.receiver_constraint(from, source, binding.name);
            }
            if is_type_declaration(owner) {
                let mut remaining = MAX_TYPE_DEPTH;
                let Some(mut ty) = self.local_declared_type(from, source, owner, &mut remaining)?
                else {
                    return Ok(None);
                };
                let Some(pointers) = ty.pointers.checked_add(reference.pointers) else {
                    return Ok(None);
                };
                ty.pointers = pointers;
                return Ok(Some(ty));
            }
            let Some(explicit) = binding.explicit_type else {
                return Ok(None);
            };
            syntax = explicit;
            if owner.kind() == "type_parameter_declaration" && reference.pointers == 0 {
                constrained = true;
                let Some(constraint) = symbols::type_constraint(
                    syntax,
                    &source.text,
                    &|node| source.range(node),
                    cancelled,
                )
                .methods
                else {
                    return Ok(None);
                };
                reference = constraint;
            } else {
                return Ok(None);
            }
        }
        // Function results and inline members are materialized later, after
        // their lexical scope is gone. Capture from the defining syntax.
        let substitutions = if lexical
            && !matches!(&reference.kind, TypeRefKind::Named(n) if n.arguments.is_empty())
        {
            self.lexical_type_arguments(from, source, syntax)?
        } else {
            Vec::new()
        };
        let ty = materialize_type_cancellable(
            self.workspace,
            from,
            &source.path,
            &source.imports,
            reference,
            &substitutions,
            cancelled,
        );
        check_optional_cancelled(cancelled)?;
        let Some(ty) = ty else {
            return Ok(None);
        };
        if !constrained {
            return Ok(Some(ty));
        }
        let result = self.constraint_interface(ty);
        Ok(self.type_dependency(result)?.flatten().map(|(ty, ..)| ty))
    }

    fn lexical_parameter(
        &mut self,
        from: &'w Package,
        source: &Source,
        binding: Node<'_>,
        capture_constraint: bool,
    ) -> Result<TypeIdentity<'w>> {
        let mut parameter = TypeIdentity::new(from, TypeKind::Parameter(binding.start_byte()), 0);
        parameter.type_parameter_name = Some(node_text(binding, &source.text).into());
        if capture_constraint {
            parameter.parameter_constraint = self
                .source_type_with_scope(from, source, binding, TypeScope::Constraint)?
                .map(Arc::new);
        }
        Ok(parameter)
    }

    // Resolve at the declaration so a later declaration in an inner block
    // cannot change the meaning of a key or element. Bound the total work
    // even for branching chains of local aliases.
    fn local_declared_type(
        &mut self,
        from: &'w Package,
        source: &Source,
        owner: Node<'_>,
        remaining: &mut usize,
    ) -> Result<Option<TypeIdentity<'w>>> {
        if *remaining == 0
            || !clean_inference_node(owner)
            || owner.child_by_field_name("type_parameters").is_some()
        {
            return Ok(None);
        }
        *remaining -= 1;
        let Some(syntax) = owner.child_by_field_name("type") else {
            return Ok(None);
        };
        let cancelled = self.indexes.cancelled;
        let Some(reference) =
            symbols::type_ref_inner(syntax, &source.text, &|node| source.range(node), cancelled)
        else {
            return Ok(None);
        };
        let substitutions = self.lexical_substitutions(from, source, syntax, remaining)?;
        let result = materialize_type_cancellable(
            self.workspace,
            from,
            &source.path,
            &source.imports,
            reference,
            &substitutions,
            cancelled,
        );
        self.check_cancelled()?;
        Ok(result)
    }

    /// Capture local types and parameters before resolving members by
    /// package name. A qualified name never denotes a local T.
    pub(super) fn lexical_type_arguments(
        &mut self,
        from: &'w Package,
        source: &Source,
        ty: Node<'_>,
    ) -> Result<Substitutions<'w>> {
        let mut remaining = MAX_TYPE_DEPTH;
        self.lexical_substitutions(from, source, ty, &mut remaining)
    }

    fn lexical_substitutions(
        &mut self,
        from: &'w Package,
        source: &Source,
        ty: Node<'_>,
        remaining: &mut usize,
    ) -> Result<Substitutions<'w>> {
        let mut substitutions = Substitutions::new();
        let mut pending = vec![ty];
        while let Some(node) = pending.pop() {
            self.check_cancelled()?;
            match node.kind() {
                // Only the signature contributes types to a function literal.
                "qualified_type" | "block" => continue,
                "type_identifier" => {
                    let name = node_text(node, &source.text);
                    if !substitutions.iter().any(|(bound, _)| bound == name)
                        && let Some(binding) = lexical_binding_cancellable(
                            node,
                            name,
                            &source.text,
                            self.indexes.cancelled,
                        )
                        && let Some(owner) =
                            binding.name.parent().filter(|n| is_lexical_type_owner(*n))
                    {
                        let replacement = if is_type_declaration(owner) {
                            // A local type is visible in its own definition.
                            // Keep recursive references unresolved, never
                            // resolving through a same-named package type.
                            if owner.byte_range().contains(&node.start_byte()) {
                                None
                            } else {
                                self.local_declared_type(from, source, owner, remaining)?
                            }
                        } else {
                            // 解析 P Cloner[P] 的约束时只捕获 P 本身，避免无限展开。
                            Some(self.lexical_parameter(
                                from,
                                source,
                                binding.name,
                                ty.kind() != "type_constraint",
                            )?)
                        };
                        substitutions.push((name.to_owned(), replacement));
                    }
                }
                _ => pending.extend(node.named_children(&mut node.walk())),
            }
        }
        Ok(substitutions)
    }

    fn receiver_constraint(
        &mut self,
        from: &'w Package,
        source: &Source,
        parameter: Node<'_>,
    ) -> Result<Option<TypeIdentity<'w>>> {
        let Some((base, index)) = receiver_parameter_origin(parameter) else {
            return Ok(None);
        };
        let name = node_text(base, &source.text);
        let result = self.type_info(from, name);
        let Some((file, details)) = self.type_dependency(result)?.flatten() else {
            return Ok(None);
        };
        let Some(reference) = details
            .parameters
            .get(index)
            .and_then(|parameter| parameter.constraint.methods.clone())
        else {
            return Ok(None);
        };
        // 接收者可以重命名类型参数。按声明顺序绑定，防止把约束里的 T 解析为同名包级类型。
        let Some(list) = base
            .parent()
            .and_then(|ty| ty.child_by_field_name("type_arguments"))
        else {
            return Ok(None);
        };
        let arguments = explicit_type_arguments(list);
        if arguments.len() != details.parameters.len() {
            return Ok(None);
        }
        let mut substitutions = Vec::with_capacity(arguments.len());
        for (formal, name) in details.parameters.iter().zip(arguments) {
            if name.kind() != "type_identifier" {
                return Ok(None);
            }
            let value = if node_text(name, &source.text) == "_" {
                None
            } else {
                Some(self.lexical_parameter(from, source, name, false)?)
            };
            substitutions.push((formal.name.clone(), value));
        }
        let foreground = self.indexes.foreground.is_some();
        let imports = match self.indexes.file_index(&file) {
            Ok(index) => &index.imports,
            Err(error) if foreground => return Err(error),
            Err(_) => {
                self.inference_memo.transient();
                return Ok(None);
            }
        };
        let Some(ty) = materialize_type(
            self.workspace,
            from,
            &file,
            imports,
            reference,
            &substitutions,
        ) else {
            return Ok(None);
        };
        let result = self.constraint_interface(ty);
        Ok(self.type_dependency(result)?.flatten().map(|(ty, ..)| ty))
    }

    fn type_dependency<T>(&mut self, result: Result<T>) -> Result<Option<T>> {
        match result {
            Ok(value) => Ok(Some(value)),
            Err(error) if self.indexes.foreground.is_some() => Err(error),
            Err(_) => {
                self.inference_memo.transient();
                Ok(None)
            }
        }
    }

    pub(super) fn symbol_type(
        &mut self,
        source: &Source,
        resolved: &ResolvedSymbol<'w>,
        name: &str,
        depth: usize,
    ) -> Result<Option<TypeIdentity<'w>>> {
        self.symbol_type_with_imports(source, resolved, name, depth, None)
    }

    pub(super) fn symbol_type_with_imports(
        &mut self,
        source: &Source,
        resolved: &ResolvedSymbol<'w>,
        name: &str,
        depth: usize,
        imports: Option<&[Import]>,
    ) -> Result<Option<TypeIdentity<'w>>> {
        match &resolved.symbol.kind {
            SymbolKind::Value(Some(reference)) => {
                let addressable = resolved.symbol.addressable
                    && resolved
                        .receiver
                        .as_ref()
                        .is_none_or(|ty| ty.addressable || ty.pointers > 0);
                self.type_from_symbol_with_imports(
                    resolved,
                    reference.clone(),
                    addressable,
                    imports,
                )
            }
            SymbolKind::InferredValue {
                initializer,
                result_index,
            } => {
                let documents = self.indexes.documents;
                let cached;
                let key = path_key(&resolved.file);
                self.indexes.observe_completion_path(&key);
                let source = if source.path == resolved.file {
                    source
                } else if let Some(document) = documents.get(&key) {
                    document
                } else {
                    cached = self
                        .indexes
                        .declaration_syntax(&resolved.file)?
                        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))?;
                    cached.as_ref()
                };
                let Some(expression) = source
                    .tree
                    .root_node()
                    .named_descendant_for_byte_range(initializer.start, initializer.end)
                    .filter(|node| node.byte_range() == *initializer)
                else {
                    self.inference_memo.transient();
                    return Ok(None);
                };
                let mut ty = self.variable_initializer(
                    resolved.package,
                    source,
                    expression,
                    depth,
                    *result_index,
                )?;
                if let Some(ty) = &mut ty {
                    ty.addressable = true;
                    ty.type_expression = false;
                }
                Ok(ty)
            }
            SymbolKind::Function(signature) => self.type_from_symbol_with_imports(
                resolved,
                TypeRef {
                    pointers: 0,
                    kind: TypeRefKind::Function(signature.clone()),
                },
                false,
                imports,
            ),
            SymbolKind::Type => {
                let mut ty = TypeIdentity::named(resolved.package, name);
                ty.type_expression = true;
                Ok(Some(ty))
            }
            _ => Ok(None),
        }
    }

    pub(super) fn type_from_symbol(
        &mut self,
        resolved: &ResolvedSymbol<'w>,
        reference: TypeRef,
        addressable: bool,
    ) -> Result<Option<TypeIdentity<'w>>> {
        self.type_from_symbol_with_imports(resolved, reference, addressable, None)
    }

    fn type_from_symbol_with_imports(
        &mut self,
        resolved: &ResolvedSymbol<'w>,
        reference: TypeRef,
        addressable: bool,
        imports: Option<&[Import]>,
    ) -> Result<Option<TypeIdentity<'w>>> {
        let substitutions = match resolved.receiver.as_ref().map(|receiver| &receiver.kind) {
            Some(TypeKind::Named { name, arguments }) if !arguments.is_empty() => {
                let receiver = resolved.receiver.as_ref().expect("named receiver");
                match self.type_info(receiver.package, name)? {
                    Some((_, details)) => type_substitutions(
                        receiver,
                        &details.parameters,
                        &resolved.symbol.receiver_parameters,
                    ),
                    None => Vec::new(),
                }
            }
            Some(TypeKind::Inline { substitutions, .. }) => substitutions.clone(),
            _ => Vec::new(),
        };
        let imports = match imports {
            Some(imports) => imports,
            None => &self.indexes.file_index(&resolved.file)?.imports,
        };
        Ok(materialize_type(
            self.workspace,
            resolved.package,
            &resolved.file,
            imports,
            reference,
            &substitutions,
        )
        .map(|mut ty| {
            ty.addressable = addressable;
            if let TypeKind::Function {
                method_receiver, ..
            } = &mut ty.kind
            {
                *method_receiver = resolved.method_receiver.clone();
            }
            ty
        }))
    }
}
pub(super) struct TypeOrigin<'w, 'path> {
    pub(super) package: &'w Package,
    pub(super) file: &'path Path,
}

/// The extra boolean exists only in a two-variable binding with one RHS.
pub(super) fn is_second_ok_slot(mut expr: Node<'_>) -> bool {
    while let Some(parent) = expr.parent() {
        match parent.kind() {
            "parenthesized_expression" => expr = parent,
            "expression_list" if symbols::only_named_child(parent) == Some(expr) => expr = parent,
            "var_spec" => {
                return parent
                    .children_by_field_name("name", &mut parent.walk())
                    .filter(|n| n.is_named() && !n.is_extra())
                    .take(3)
                    .count()
                    == 2;
            }
            "short_var_declaration" | "receive_statement" => {
                return parent.child_by_field_name("left").is_some_and(|left| {
                    left.named_children(&mut left.walk())
                        .filter(|n| !n.is_extra())
                        .take(3)
                        .count()
                        == 2
                });
            }
            _ => break,
        }
    }
    false
}

pub(super) fn clean_inference_node(node: Node<'_>) -> bool {
    !node.has_error() && !node.is_error() && !node.is_missing()
}

pub(super) fn explicit_type_arguments(list: Node<'_>) -> Vec<Node<'_>> {
    list.named_children(&mut list.walk())
        .filter(|element| element.kind() == "type_elem")
        .filter_map(|element| element.named_child(0))
        .collect()
}

pub(super) struct GenericCall<'w, 's, 'tree> {
    pub(super) caller: &'w Package,
    pub(super) source: &'s Source,
    pub(super) arguments: &'s [Node<'tree>],
    pub(super) depth: usize,
    pub(super) allow_partial: bool,
}

#[derive(Clone, Copy)]
pub(super) enum CallArguments<'tree> {
    List(Option<Node<'tree>>),
    Single(Node<'tree>),
}

impl<'tree> CallArguments<'tree> {
    pub(super) fn expressions(self) -> Vec<Node<'tree>> {
        match self {
            Self::List(Some(list)) => list
                .named_children(&mut list.walk())
                .filter(|node| !node.is_extra())
                .collect(),
            Self::List(None) => Vec::new(),
            Self::Single(node) => vec![node],
        }
    }
}

pub(super) fn untyped_default(mut argument: Node<'_>) -> Option<&'static str> {
    loop {
        argument = match argument.kind() {
            "parenthesized_expression" => argument
                .named_children(&mut argument.walk())
                .find(|node| !node.is_extra())?,
            "unary_expression"
                if argument
                    .child_by_field_name("operator")
                    .is_some_and(|operator| matches!(operator.kind(), "+" | "-" | "^")) =>
            {
                argument.child_by_field_name("operand")?
            }
            _ => break,
        };
    }
    match argument.kind() {
        "int_literal" => Some("int"),
        "rune_literal" => Some("rune"),
        "float_literal" => Some("float64"),
        "imaginary_literal" => Some("complex128"),
        "interpreted_string_literal" | "raw_string_literal" => Some("string"),
        "true" | "false" => Some("bool"),
        _ => None,
    }
}

pub(super) fn is_predeclared_type(name: &str) -> bool {
    matches!(
        name,
        "any"
            | "bool"
            | "byte"
            | "comparable"
            | "complex64"
            | "complex128"
            | "error"
            | "float32"
            | "float64"
            | "int"
            | "int8"
            | "int16"
            | "int32"
            | "int64"
            | "rune"
            | "string"
            | "uint"
            | "uint8"
            | "uint16"
            | "uint32"
            | "uint64"
            | "uintptr"
    )
}

fn type_substitutions<'w>(
    owner: &TypeIdentity<'w>,
    parameters: &[GenericParameter],
    receiver_parameters: &[Option<String>],
) -> Substitutions<'w> {
    let TypeKind::Named { arguments, .. } = &owner.kind else {
        return Vec::new();
    };
    arguments
        .iter()
        .enumerate()
        .filter_map(|(index, argument)| {
            let name = if receiver_parameters.is_empty() {
                &parameters.get(index)?.name
            } else {
                receiver_parameters.get(index)?.as_ref()?
            };
            Some((name.clone(), argument.clone()))
        })
        .collect()
}

pub(super) fn materialize_type<'w>(
    workspace: &'w Workspace,
    from: &'w Package,
    file: &Path,
    imports: &[Import],
    reference: TypeRef,
    substitutions: &[(String, Option<TypeIdentity<'w>>)],
) -> Option<TypeIdentity<'w>> {
    materialize_type_cancellable(
        workspace,
        from,
        file,
        imports,
        reference,
        substitutions,
        None,
    )
}

// Depth alone cannot bound A[T] -> B[Pair[T,T]]. Charge every copied
// subtree before cloning and share the allowance across the complete chain.
#[derive(Default)]
struct TypeExpansion {
    seen: Vec<String>,
    nodes: std::cell::Cell<usize>,
}

impl TypeExpansion {
    const LIMIT: usize = 4096;

    fn exhausted(&self) -> bool {
        self.nodes.get() > Self::LIMIT
    }

    fn charge(&self, depth: usize) -> Option<()> {
        if depth >= 2 * MAX_TYPE_DEPTH || self.nodes.get() >= Self::LIMIT {
            self.nodes.set(Self::LIMIT + 1);
            return None;
        }
        self.nodes.set(self.nodes.get() + 1);
        Some(())
    }

    fn copies(
        &self,
        substitutions: &[(String, Option<TypeIdentity<'_>>)],
        depth: usize,
    ) -> Option<()> {
        for (_, ty) in substitutions {
            match ty {
                Some(ty) => self.copy(ty, depth)?,
                None => self.charge(depth)?,
            }
        }
        Some(())
    }

    fn copy(&self, ty: &TypeIdentity<'_>, depth: usize) -> Option<()> {
        self.charge(depth)?;
        let next = depth + 1;
        match &ty.kind {
            TypeKind::Named { arguments, .. } => {
                for arg in arguments {
                    match arg {
                        Some(ty) => self.copy(ty, next)?,
                        None => self.charge(next)?,
                    }
                }
            }
            TypeKind::Container(shape, _) => match shape.as_ref() {
                Container::Map { key, value } => {
                    self.copy(key, next)?;
                    self.copy(value, next)?;
                }
                Container::Slice(t)
                | Container::Channel { element: t, .. }
                | Container::Array { element: t, .. } => self.copy(t, next)?,
            },
            TypeKind::Function {
                substitutions,
                method_receiver,
                ..
            } => {
                self.copies(substitutions, next)?;
                if let Some(receiver) = method_receiver {
                    self.copy(receiver, next)?;
                }
            }
            TypeKind::Inline { substitutions, .. } => self.copies(substitutions, next)?,
            TypeKind::Parameter(_) => {}
        }
        Some(())
    }
}

pub(super) fn materialize_type_cancellable<'w>(
    workspace: &'w Workspace,
    from: &'w Package,
    file: &Path,
    imports: &[Import],
    reference: TypeRef,
    substitutions: &[(String, Option<TypeIdentity<'w>>)],
    cancelled: Option<&AtomicBool>,
) -> Option<TypeIdentity<'w>> {
    materialize_bounded(
        workspace,
        from,
        file,
        imports,
        reference,
        substitutions,
        cancelled,
        &TypeExpansion::default(),
        0,
    )
}

fn materialize_bounded<'w>(
    workspace: &'w Workspace,
    from: &'w Package,
    file: &Path,
    imports: &[Import],
    reference: TypeRef,
    substitutions: &[(String, Option<TypeIdentity<'w>>)],
    cancelled: Option<&AtomicBool>,
    expansion: &TypeExpansion,
    depth: usize,
) -> Option<TypeIdentity<'w>> {
    expansion.charge(depth)?;
    let is_cancelled = || cancelled.is_some_and(|flag| flag.load(Ordering::Relaxed));
    if is_cancelled() {
        return None;
    }
    let resolve = |reference| {
        materialize_bounded(
            workspace,
            from,
            file,
            imports,
            reference,
            substitutions,
            cancelled,
            expansion,
            depth + 1,
        )
    };
    let (package, kind) = match reference.kind {
        TypeRefKind::Named(named) => {
            if named.qualifier.is_none()
                && let Some((_, argument)) =
                    substitutions.iter().find(|(name, _)| *name == named.name)
            {
                let argument = argument.as_ref()?;
                expansion.copy(argument, depth)?;
                let mut ty = argument.clone();
                ty.pointers = ty.pointers.saturating_add(reference.pointers);
                return Some(ty);
            }
            let package = match named.qualifier {
                Some(qualifier) => imported_package(imports, workspace, from, &qualifier)?.1,
                None => from,
            };
            let arguments = named
                .arguments
                .into_iter()
                .take_while(|_| !is_cancelled() && !expansion.exhausted())
                .map(|arg| match arg {
                    Some(arg) => resolve(arg),
                    None => {
                        expansion.charge(depth + 1)?;
                        None
                    }
                })
                .collect();
            if expansion.exhausted() || is_cancelled() {
                return None;
            }
            (
                package,
                TypeKind::Named {
                    name: named.name,
                    arguments,
                },
            )
        }
        TypeRefKind::Container(container, origin) => {
            let container = match *container {
                Container::Slice(element) => Container::Slice(resolve(element)?),
                Container::Array { element, length } => Container::Array {
                    element: resolve(element)?,
                    length,
                },
                Container::Map { key, value } => Container::Map {
                    key: resolve(key)?,
                    value: resolve(value)?,
                },
                Container::Channel {
                    element,
                    receive,
                    send,
                } => Container::Channel {
                    element: resolve(element)?,
                    receive,
                    send,
                },
            };
            (
                from,
                TypeKind::Container(Box::new(container), Some((file.to_owned(), origin))),
            )
        }
        TypeRefKind::Function(signature) => (
            from,
            TypeKind::Function {
                file: file.to_owned(),
                signature,
                substitutions: {
                    expansion.copies(substitutions, depth + 1)?;
                    substitutions.to_vec()
                },
                method_receiver: None,
            },
        ),
        TypeRefKind::Inline(shape) => (
            from,
            TypeKind::Inline {
                file: file.to_owned(),
                shape,
                substitutions: {
                    expansion.copies(substitutions, depth + 1)?;
                    substitutions.to_vec()
                },
            },
        ),
    };
    Some(TypeIdentity::new(package, kind, reference.pointers))
}

impl Source {
    pub(super) fn imported_package<'a>(
        &self,
        workspace: &'a Workspace,
        from: &Package,
        qualifier: &str,
    ) -> Option<(&Import, &'a Package)> {
        imported_package(&self.imports, workspace, from, qualifier)
    }
}

pub(super) fn imported_package<'a, 'w>(
    imports: &'a [Import],
    workspace: &'w Workspace,
    from: &Package,
    qualifier: &str,
) -> Option<(&'a Import, &'w Package)> {
    imports.iter().find_map(|import| {
        let package = workspace.resolve_import(from, &import.path)?;
        let name = import.alias.as_deref().unwrap_or(package.name());
        (name == qualifier).then_some((import, package))
    })
}

fn lexical_expression_type<'tree>(
    source: &Source,
    mut expression: Node<'tree>,
) -> Option<Node<'tree>> {
    for _ in 0..MAX_TYPE_DEPTH {
        expression = match expression.kind() {
            "composite_literal" | "type_assertion_expression" | "type_conversion_expression" => {
                return lexical_type_declaration(source, expression.child_by_field_name("type")?);
            }
            "parenthesized_expression" => expression.named_child(0)?,
            "unary_expression"
                if expression
                    .child_by_field_name("operator")
                    .is_some_and(|operator| matches!(operator.kind(), "&" | "*")) =>
            {
                expression.child_by_field_name("operand")?
            }
            "identifier" => {
                let binding = lexical_binding(
                    expression,
                    node_text(expression, &source.text),
                    &source.text,
                )?;
                if let Some(explicit) = binding.explicit_type {
                    return lexical_type_declaration(source, explicit);
                }
                if binding.result_index != 0 {
                    return None;
                }
                binding.initializer?
            }
            _ => return None,
        };
    }
    None
}

fn lexical_type_declaration<'tree>(source: &Source, mut node: Node<'tree>) -> Option<Node<'tree>> {
    loop {
        node = match node.kind() {
            "pointer_type" | "parenthesized_type" => node.named_child(0)?,
            "generic_type" => node.child_by_field_name("type")?,
            "type_identifier" => {
                let binding = lexical_binding(node, node_text(node, &source.text), &source.text)?;
                return binding
                    .name
                    .parent()
                    .filter(|owner| is_lexical_type_owner(*owner))
                    .map(|_| binding.name);
            }
            _ => return None,
        };
    }
}

fn is_lexical_type_owner(node: Node<'_>) -> bool {
    is_type_declaration(node) || matches!(node.kind(), "type_parameter_declaration" | "type_elem")
}

pub(super) fn is_predeclared(name: &str) -> bool {
    matches!(
        name,
        "any"
            | "bool"
            | "byte"
            | "comparable"
            | "complex64"
            | "complex128"
            | "error"
            | "float32"
            | "float64"
            | "int"
            | "int8"
            | "int16"
            | "int32"
            | "int64"
            | "rune"
            | "string"
            | "uint"
            | "uint8"
            | "uint16"
            | "uint32"
            | "uint64"
            | "uintptr"
            | "true"
            | "false"
            | "iota"
            | "nil"
            | "append"
            | "cap"
            | "clear"
            | "close"
            | "complex"
            | "copy"
            | "delete"
            | "imag"
            | "len"
            | "make"
            | "max"
            | "min"
            | "new"
            | "panic"
            | "print"
            | "println"
            | "real"
            | "recover"
    )
}

pub(super) fn is_exported(symbol: &str) -> bool {
    symbol.chars().next().is_some_and(char::is_uppercase)
}

impl<'w> Resolver<'w, '_> {
    fn unify_function_types(
        &mut self,
        expected: TypeIdentity<'w>,
        actual: TypeIdentity<'w>,
        bindings: &mut [Option<TypeIdentity<'w>>],
    ) -> Result<bool> {
        let (Some(expected), Some(actual)) = (
            self.callable_components(expected)?,
            self.callable_components(actual)?,
        ) else {
            return Ok(false);
        };
        if expected.variadic != actual.variadic
            || expected.parameters.len() != actual.parameters.len()
            || expected.results.len() != actual.results.len()
        {
            return Ok(false);
        }
        for (left, right) in expected
            .parameters
            .into_iter()
            .chain(expected.results)
            .zip(actual.parameters.into_iter().chain(actual.results))
        {
            if !self.unify_types(left, right, bindings, false)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn callable_components(
        &mut self,
        ty: TypeIdentity<'w>,
    ) -> Result<Option<CallableComponents<'w>>> {
        let TypeKind::Function {
            file,
            signature,
            substitutions,
            method_receiver,
        } = ty.kind
        else {
            return Ok(None);
        };
        let imports = &self.indexes.file_index(&file)?.imports;
        let materialize = |reference: &Option<TypeRef>| {
            materialize_type(
                self.workspace,
                ty.package,
                &file,
                imports,
                reference.clone()?,
                &substitutions,
            )
        };
        let parameters = method_receiver
            .into_iter()
            .map(|receiver| Some(*receiver))
            .chain(signature.parameters.iter().map(materialize))
            .collect::<Option<Vec<_>>>();
        let results = signature
            .results
            .iter()
            .map(materialize)
            .collect::<Option<Vec<_>>>();
        Ok(parameters
            .zip(results)
            .map(|(parameters, results)| CallableComponents {
                parameters,
                results,
                variadic: signature.variadic,
            }))
    }
}

struct CallableComponents<'w> {
    parameters: Vec<TypeIdentity<'w>>,
    results: Vec<TypeIdentity<'w>>,
    variadic: bool,
}

#[cfg(test)]
mod enumeration_tests {
    use serde_json::json;

    use super::*;
    use crate::semantic::Engine;
    use crate::semantic::index::CompletionRead;
    use crate::semantic::snapshot::DocumentSnapshot;
    use crate::test_support::TestProject;

    fn with_resolver(
        text: &str,
        test: impl for<'w> Fn(&mut Resolver<'w, '_>, &'w Package, &DocumentSnapshot<'_>),
    ) {
        let project = TestProject::new();
        let path = project.write("types.go", text);
        let mut engine = Engine::new(project.root.clone());
        assert!(engine.install_workspace(
            engine.workspace_load(),
            project.workspace(&["types.go"], false)
        ));
        let mut snapshot = engine.snapshot();
        let workspace = snapshot.workspace().unwrap();
        let package = workspace.package_of_file(&path).unwrap();
        let document = snapshot.document(&path).unwrap().unwrap();
        test(&mut snapshot.resolver(workspace), package, &document);
        let mut request = CompletionRead::new(None);
        test(
            &mut snapshot.completion_resolver(workspace, &mut request),
            package,
            &document,
        );
    }

    fn names<'a>(members: &'a [VisibleMember<'_>]) -> Vec<&'a str> {
        members.iter().map(|member| member.name.as_str()).collect()
    }

    #[test]
    fn review_generic_doubling_stops_in_full_and_completion_resolvers() {
        use std::fmt::Write;
        let mut text = String::from("package sample\ntype Pair[X, Y any] struct{}\n");
        for n in 0..24 {
            writeln!(text, "type A{n}[T any] = A{}[Pair[T,T]]", n + 1).unwrap();
        }
        text.push_str("type A24[T any] = T\ntype Root = A0[int]\ntype Short = A23[int]\n");
        with_resolver(&text, |resolver, package, _| {
            assert!(
                resolver
                    .resolve_alias(TypeIdentity::named(package, "Root"))
                    .unwrap()
                    .is_none()
            );
            assert!(
                resolver
                    .underlying_type(TypeIdentity::named(package, "Root"))
                    .unwrap()
                    .is_none()
            );
            assert!(
                resolver
                    .resolve_alias(TypeIdentity::named(package, "Short"))
                    .unwrap()
                    .is_some()
            );
        });
    }

    #[test]
    fn foreground_resolver_reuses_member_hits_and_completed_misses() {
        let project = TestProject::new();
        let text = "package sample\ntype Node interface { Next() Node }\n";
        let path = project.write("types.go", text);
        let mut engine = Engine::new(project.root.clone());
        assert!(engine.install_workspace(
            engine.workspace_load(),
            project.workspace(&["types.go"], false)
        ));
        engine.open(path.clone(), text.into(), 1).unwrap();
        let document = engine.snapshot().document(&path).unwrap().unwrap();
        let _ = document.declarations();

        let memo = super::super::QueryReadMemo::default();
        let mut snapshot = engine.snapshot().with_foreground(&memo);
        let workspace = snapshot.workspace().unwrap();
        let package = workspace.package_of_file(&path).unwrap();
        let ty = TypeIdentity::named(package, "Node");
        let mut resolver = snapshot.resolver(workspace);
        let next = resolver
            .direct_member(&ty, "Next", true)
            .unwrap()
            .unwrap()
            .location();
        assert_eq!(next.0, path);
        assert_eq!(
            resolver
                .direct_member(&ty, "Next", true)
                .unwrap()
                .unwrap()
                .location(),
            next
        );
        assert!(
            resolver
                .direct_member(&ty, "Missing", true)
                .unwrap()
                .is_none()
        );
        assert!(
            resolver
                .direct_member(&ty, "Missing", true)
                .unwrap()
                .is_none()
        );
        assert_eq!(resolver.symbol_memo_hits, 2);
        let types = resolver.indexes.diagnostic_types.as_ref().unwrap();
        assert!(types[package.id()]["Node"].as_ref().unwrap().1.interface);
    }

    #[test]
    fn completion_symbol_memo_keeps_test_variants_overlay_and_cancellation_separate() {
        let project = TestProject::new();
        let regular = project.write("sample.go", "package sample\nvar Ordinary int\n");
        let test = project.write("sample_test.go", "package sample\nvar Choice bool\n");
        let listing = [
            json!({"Dir": project.root, "Name": "sample", "ImportPath": "example.test/sample", "GoFiles": ["sample.go"]}),
            json!({"Dir": project.root, "Name": "sample", "ImportPath": "example.test/sample [example.test/sample.test]", "ForTest": "example.test/sample", "GoFiles": ["sample.go", "sample_test.go"]}),
        ]
        .map(|entry| entry.to_string())
        .join("\n");
        let mut engine = Engine::new(project.root.clone());
        assert!(engine.install_workspace(
            engine.workspace_load(),
            Workspace::from_test_listing(std::slice::from_ref(&project.root), &listing, true),
        ));
        {
            let cancelled = AtomicBool::new(false);
            let mut snapshot = engine.snapshot().with_completion_cancelled(&cancelled);
            let workspace = snapshot.workspace().unwrap();
            let ordinary = workspace.package_of_file(&regular).unwrap();
            let with_tests = workspace.package_of_file(&test).unwrap();
            assert_ne!(ordinary.id(), with_tests.id());
            let mut request = CompletionRead::new(None);
            let mut resolver = snapshot.completion_resolver(workspace, &mut request);

            for _ in 0..2 {
                assert!(
                    resolver
                        .find_symbol(ordinary, "Choice", None)
                        .unwrap()
                        .is_none()
                );
                let choice = resolver
                    .find_symbol(with_tests, "Choice", None)
                    .unwrap()
                    .unwrap();
                assert_eq!(choice.file, test);
            }
            assert_eq!(resolver.symbol_memo_hits, 2);
            cancelled.store(true, Ordering::Relaxed);
            assert!(resolver.find_symbol(ordinary, "Choice", None).is_err());
            assert!(resolver.find_symbol(with_tests, "Choice", None).is_err());
            assert_eq!(resolver.symbol_memo_hits, 2);
        }

        engine
            .open(
                regular.clone(),
                "package sample\nvar Choice string\n".into(),
                2,
            )
            .unwrap();
        let mut snapshot = engine.snapshot();
        let workspace = snapshot.workspace().unwrap();
        let ordinary = workspace.package_of_file(&regular).unwrap();
        let mut request = CompletionRead::new(None);
        let mut resolver = snapshot.completion_resolver(workspace, &mut request);
        let choice = resolver
            .find_symbol(ordinary, "Choice", None)
            .unwrap()
            .unwrap();
        assert_eq!(choice.file, regular);
        assert!(matches!(
            choice.completion_revision,
            Some(SourceRev::Overlay { .. })
        ));
    }

    #[test]
    fn completion_symbol_memo_does_not_store_pending_or_missing_sources() {
        let project = TestProject::new();
        let main = project.write("sample.go", "package sample\nvar Ordinary int\n");
        let pending = project.write("pending.go", "package sample\nvar OnDisk int\n");
        let mut engine = Engine::new(project.root.clone());
        assert!(engine.install_workspace(
            engine.workspace_load(),
            project.workspace(&["sample.go", "pending.go"], false),
        ));
        let text = format!(
            "package sample\nvar OverlayOnly int\n/*{}*/\n",
            "x".repeat(crate::semantic::source::LARGE_OPEN_BYTES),
        );
        engine.open(pending.clone(), text, 1).unwrap();
        assert!(engine.document_parse_pending(&pending));
        {
            let mut snapshot = engine.snapshot();
            let workspace = snapshot.workspace().unwrap();
            let package = workspace.package_of_file(&main).unwrap();
            let mut request = CompletionRead::new(None);
            let mut resolver = snapshot.completion_resolver(workspace, &mut request);
            for _ in 0..2 {
                let result = resolver.find_symbol(package, "NotAvailable", None);
                assert!(
                    result.is_err_and(|error| error.is::<crate::semantic::SharedLoadPending>())
                );
            }
            assert!(resolver.symbols.as_ref().unwrap().is_empty());
        }

        engine.close(&pending);
        std::fs::remove_file(&pending).unwrap();
        let mut snapshot = engine.snapshot();
        let workspace = snapshot.workspace().unwrap();
        let package = workspace.package_of_file(&main).unwrap();
        let mut request = CompletionRead::new(None);
        let mut resolver = snapshot.completion_resolver(workspace, &mut request);
        for _ in 0..2 {
            assert!(resolver.find_symbol(package, "NotAvailable", None).is_err());
        }
        assert!(resolver.symbols.as_ref().unwrap().is_empty());
    }

    #[test]
    fn enumerates_value_pointer_and_method_expression_selectors() {
        with_resolver(
            concat!(
                "package sample\n",
                "type T struct { Field int; Callback func() }\n",
                "func (T) Value() {}\nfunc (*T) Pointer() {}\n",
                "type Alias = T\ntype PtrAlias = *T\ntype Defined T\ntype DefinedPtr *T\n",
                "type I interface { Invoke() }\ntype IAlias = I\ntype DerivedI I\n",
                "type WithI struct { I }\n",
                "type WithT struct { T }\ntype WithPtr struct { *T }\n",
            ),
            |resolver, package, source| {
                for (name, pointers, addressable, type_expression, expected) in [
                    ("T", 0, false, false, &["Callback", "Field", "Value"][..]),
                    (
                        "T",
                        0,
                        true,
                        false,
                        &["Callback", "Field", "Pointer", "Value"],
                    ),
                    (
                        "T",
                        1,
                        false,
                        false,
                        &["Callback", "Field", "Pointer", "Value"],
                    ),
                    ("T", 2, true, false, &[]),
                    ("T", 0, false, true, &["Value"]),
                    ("T", 1, false, true, &["Pointer", "Value"]),
                    ("Alias", 0, false, true, &["Value"]),
                    ("PtrAlias", 0, false, true, &["Pointer", "Value"]),
                    ("PtrAlias", 1, false, false, &[]),
                    ("Defined", 0, true, false, &["Callback", "Field"]),
                    ("DefinedPtr", 0, true, false, &["Callback", "Field"]),
                    ("I", 0, false, false, &["Invoke"]),
                    ("I", 1, true, false, &[]),
                    ("IAlias", 1, false, true, &[]),
                    ("DerivedI", 0, false, true, &["Invoke"]),
                    ("WithI", 1, false, false, &["I", "Invoke"]),
                    ("WithI", 1, false, true, &["Invoke"]),
                    ("WithT", 0, false, true, &["Value"]),
                    ("WithT", 1, false, true, &["Pointer", "Value"]),
                    ("WithPtr", 0, false, true, &["Pointer", "Value"]),
                ] {
                    let ty = TypeIdentity {
                        pointers,
                        addressable,
                        type_expression,
                        ..TypeIdentity::named(package, name)
                    };
                    let members = resolver.visible_members(package, &ty).unwrap();
                    assert_eq!(
                        names(&members),
                        expected,
                        "{name}, {pointers}, {addressable}, {type_expression}"
                    );
                    let filtered = resolver
                        .visible_members_matching(package, &ty, |name| name.starts_with("Poi"))
                        .unwrap();
                    let expected_pointers = expected
                        .iter()
                        .copied()
                        .filter(|name| name.starts_with("Poi"))
                        .collect::<Vec<_>>();
                    assert_eq!(names(&filtered), expected_pointers);
                    assert!(filtered.iter().all(|member| {
                        member.resolved.method_receiver.is_some() == type_expression
                    }));
                    if type_expression {
                        for member in &members {
                            let function = resolver
                                .symbol_type(source.indexed(), &member.resolved, &member.name, 0)
                                .unwrap()
                                .unwrap();
                            assert!(matches!(
                                function.kind,
                                TypeKind::Function { method_receiver: Some(receiver), .. }
                                    if receiver.pointers == pointers
                                        && matches!(&receiver.kind, TypeKind::Named { name: actual, .. } if actual == name)
                            ));
                        }
                    }
                }
            },
        );
    }

    #[test]
    fn shadows_deeper_members_and_cancels_distinct_same_depth_paths() {
        with_resolver(
            concat!(
                "package sample\n",
                "type Shared struct { Collision int; Closest int }\n",
                "func (Shared) Blocked() {}\nfunc (Shared) Ambiguous() {}\n",
                "type Left struct{ Shared }\ntype Right struct{ Shared }\n",
                "type Both struct { Left; Right; Closest bool }\n",
                "type Block struct { Shared; Blocked bool }\n",
                "type PointerBlock struct { Shared }\nfunc (*PointerBlock) Blocked() {}\n",
                "type Cycle struct{ *Cycle; Own int }\n",
            ),
            |resolver, package, _| {
                for (name, type_expression, expected) in [
                    ("Both", false, &["Closest", "Left", "Right"][..]),
                    (
                        "Block",
                        false,
                        &["Ambiguous", "Blocked", "Closest", "Collision", "Shared"],
                    ),
                    ("Block", true, &["Ambiguous"]),
                    (
                        "PointerBlock",
                        false,
                        &["Ambiguous", "Closest", "Collision", "Shared"],
                    ),
                    ("Cycle", false, &["Cycle", "Own"]),
                ] {
                    let ty = TypeIdentity {
                        type_expression,
                        ..TypeIdentity::named(package, name)
                    };
                    let members = resolver.visible_members(package, &ty).unwrap();
                    assert_eq!(names(&members), expected, "{name}");
                    if let Some(member) = members.iter().find(|member| member.name == "Closest") {
                        assert_eq!(member.embedded_path.is_empty(), name == "Both");
                    }
                    for prefix in ["Am", "Bl", "Cl", "Coll"] {
                        let filtered = resolver
                            .visible_members_matching(package, &ty, |name| name.starts_with(prefix))
                            .unwrap();
                        let expected = members
                            .iter()
                            .filter(|member| member.name.starts_with(prefix))
                            .collect::<Vec<_>>();
                        assert_eq!(
                            names(&filtered),
                            expected
                                .iter()
                                .map(|member| member.name.as_str())
                                .collect::<Vec<_>>()
                        );
                        for (actual, expected) in filtered.iter().zip(expected) {
                            assert_eq!(actual.embedded_path, expected.embedded_path);
                            assert_eq!(
                                actual.resolved.symbol.range,
                                expected.resolved.symbol.range
                            );
                        }
                    }
                }
            },
        );
    }

    #[test]
    fn combines_interface_methods_and_enumerates_type_parameter_constraints() {
        with_resolver(
            concat!(
                "package sample\n",
                "type Base interface { Shared(); BaseOnly() }\n",
                "type Other interface { Shared(); OtherOnly() }\n",
                "type Combined interface { Base; Other }\n",
                "type Pair struct { Base; Other }\n",
                "type Term struct { Field int }\nfunc (Term) TermOnly() {}\n",
                "type Constraint interface { Term; Combined; Extra() }\n",
                "func use[T Constraint](value T) { value.Probe() }\n",
            ),
            |resolver, package, document| {
                for (ty, expected) in [
                    ("Combined", &["BaseOnly", "OtherOnly", "Shared"][..]),
                    ("Pair", &["Base", "BaseOnly", "Other", "OtherOnly"]),
                ] {
                    let owner = TypeIdentity::named(package, ty);
                    let members = resolver.visible_members(package, &owner).unwrap();
                    assert_eq!(names(&members), expected);
                    let filtered = resolver
                        .visible_members_matching(package, &owner, |name| name.starts_with("Sha"))
                        .unwrap();
                    assert_eq!(
                        names(&filtered),
                        if ty == "Combined" {
                            &["Shared"][..]
                        } else {
                            &[]
                        }
                    );
                }
                let start = document.text().find("value.Probe").unwrap();
                let receiver = document
                    .root_node()
                    .named_descendant_for_byte_range(start, start + "value".len())
                    .unwrap();
                let ty = resolver
                    .infer_type(package, document.indexed(), receiver, 0, 0)
                    .unwrap()
                    .unwrap();
                let members = resolver.visible_members(package, &ty).unwrap();
                assert_eq!(
                    names(&members),
                    ["BaseOnly", "Extra", "OtherOnly", "Shared"]
                );
                assert!(members.iter().all(|member| member.embedded_path.is_empty()));
                let filtered = resolver
                    .visible_members_matching(package, &ty, |name| name.starts_with("Sha"))
                    .unwrap();
                assert_eq!(names(&filtered), ["Shared"]);
            },
        );
    }

    #[test]
    fn resolves_interface_diamonds_without_collapsing_struct_selectors() {
        with_resolver(
            concat!(
                "package sample\n",
                "type Base interface { Run() }\n",
                "type Left interface { Base }\ntype Right interface { Base }\n",
                "type Combined interface { Left; Right }\n",
                "type Ambiguous struct { Combined; Base }\n",
                "type A struct { Base }\ntype B struct { Base }\n",
                "type DistinctPaths struct { A; B }\n",
                "func use(c Combined) { c.Run() }\n",
                "type One interface { Match(byte) }\n",
                "type Two interface { Match(uint8) }\n",
                "type SameSignature interface { One; Two }\n",
                "type Generic[T any] interface { Pick(T) }\n",
                "type Conflicting interface { Generic[int]; Generic[string] }\n",
            ),
            |resolver, package, document| {
                let source = document.indexed();
                let selector = document.text().find("c.Run()").unwrap() + 2;
                let name = document
                    .root_node()
                    .named_descendant_for_byte_range(selector, selector + "Run".len())
                    .unwrap();
                let query = source.reference_at(source.range(name).start).unwrap();
                let base = resolver
                    .direct_member(&TypeIdentity::named(package, "Base"), "Run", false)
                    .unwrap()
                    .unwrap()
                    .location();
                assert_eq!(
                    resolver
                        .reference_location(package, source, query, package.directory_and_name().0)
                        .unwrap(),
                    Some(base)
                );
                let one = resolver
                    .direct_member(&TypeIdentity::named(package, "One"), "Match", false)
                    .unwrap()
                    .unwrap()
                    .location();
                assert_eq!(
                    resolver
                        .member(
                            package,
                            &TypeIdentity::named(package, "SameSignature"),
                            "Match",
                            true
                        )
                        .unwrap()
                        .map(ResolvedSymbol::location),
                    Some(one)
                );
                for (owner, name) in [
                    ("Ambiguous", "Run"),
                    ("DistinctPaths", "Run"),
                    ("Conflicting", "Pick"),
                ] {
                    assert!(
                        resolver
                            .member(package, &TypeIdentity::named(package, owner), name, true)
                            .unwrap()
                            .is_none(),
                        "{owner}.{name}"
                    );
                }
            },
        );
    }

    #[test]
    fn resolves_embedded_methods_with_deep_slice_arguments() {
        let argument = format!("{}int", "[]".repeat(33));
        let text = format!(
            "package sample\n\
             type Base[T any] interface {{ M(T) }}\n\
             type Alias = Base[{argument}]\n\
             type Direct interface {{ Base[{argument}] }}\n\
             type Aliased interface {{ Alias }}\n"
        );
        with_resolver(&text, |resolver, package, document| {
            assert!(!document.root_node().has_error());
            let expected = resolver
                .direct_member(&TypeIdentity::named(package, "Base"), "M", false)
                .unwrap()
                .unwrap()
                .location();
            for owner in ["Direct", "Aliased"] {
                let actual = resolver
                    .member(package, &TypeIdentity::named(package, owner), "M", true)
                    .unwrap()
                    .unwrap();
                assert_eq!(actual.location(), expected, "{owner}");
            }
        });
    }

    #[test]
    fn resolves_deep_generic_diamonds_with_one_visit_per_interface_instance() {
        use std::fmt::Write;

        const LAYERS: usize = 29;
        let mut text = String::from(concat!(
            "package sample\n",
            "type Left0[T any] interface { Run(T) }\n",
            "type Right0[T any] interface { Left0[T] }\n",
        ));
        for layer in 1..=LAYERS {
            let previous = layer - 1;
            for arm in ["Left", "Right"] {
                writeln!(
                    text,
                    "type {arm}{layer}[T any] interface {{ Left{previous}[T]; Right{previous}[T] }}"
                )
                .unwrap();
            }
        }
        let instances = [
            ("Slice", "[]int"),
            ("Array", "[2]int"),
            ("Map", "map[string]*int"),
            ("Channel", "chan<- []string"),
            ("Function", "func(int) string"),
            ("Struct", "struct{ Number int }"),
        ];
        for (name, argument) in instances {
            writeln!(text, "type {name} = Left{LAYERS}[{argument}]").unwrap();
        }
        writeln!(text, "type Direct interface {{ Run([]int) }}").unwrap();
        writeln!(
            text,
            "type Shallow interface {{ Left{LAYERS}[[]int]; Direct }}"
        )
        .unwrap();
        writeln!(
            text,
            "type ConflictingSlices interface {{ Left0[[]int]; Left0[[]string] }}"
        )
        .unwrap();

        with_resolver(&text, |resolver, package, document| {
            assert!(!document.root_node().has_error());
            let base = resolver
                .direct_member(&TypeIdentity::named(package, "Left0"), "Run", false)
                .unwrap()
                .unwrap()
                .location();
            for (owner, _) in instances {
                resolver.embedded_interface_visits = 0;
                let resolved = resolver
                    .member(package, &TypeIdentity::named(package, owner), "Run", true)
                    .unwrap()
                    .unwrap();
                assert_eq!(resolved.location(), base, "{owner}");
                assert_eq!(
                    resolver.embedded_interface_visits,
                    1 + 2 * LAYERS,
                    "{owner}"
                );
            }

            let direct = resolver
                .direct_member(&TypeIdentity::named(package, "Direct"), "Run", false)
                .unwrap()
                .unwrap()
                .location();
            resolver.embedded_interface_visits = 0;
            assert_eq!(
                resolver
                    .member(
                        package,
                        &TypeIdentity::named(package, "Shallow"),
                        "Run",
                        true
                    )
                    .unwrap()
                    .map(ResolvedSymbol::location),
                Some(direct)
            );
            assert_eq!(resolver.embedded_interface_visits, 3);
            assert!(
                resolver
                    .member(
                        package,
                        &TypeIdentity::named(package, "ConflictingSlices"),
                        "Run",
                        true
                    )
                    .unwrap()
                    .is_none()
            );
        });
    }

    #[test]
    fn method_expressions_with_generic_receivers_resolve_to_their_declarations() {
        let text = concat!(
            "package sample\n",
            "type Box[T any] struct{}\n",
            "func (*Box[T]) Run() {}\n",
            "func (Box[T]) Read() {}\n",
            "type Pair[A, B any] struct{}\n",
            "func (*Pair[A, B]) Write() {}\n",
            "func (Pair[A, B]) Read() {}\n",
            "func use[P, Q any]() {\n",
            "    _ = (*Box[P]).Run; _ = Box[Q].Read\n",
            "    _ = (*Box[int]).Run; _ = Box[int].Run\n",
            "    _ = (*Pair[P, int]).Write; _ = Pair[int, P].Read\n",
            "    _ = (*Pair[P, Q]).Write; _ = (*Pair[int, string]).Write\n",
            "    _ = Pair[P, int].Write; _ = (*Pair[P]).Write\n",
            "    _ = (*Box[Missing]).Run; _ = (*Pair[int, Missing]).Write; _ = Box[*Missing].Read\n",
            "    { P := 1; _ = (*Pair[int, P]).Write; _ = Box[P].Read }\n",
            "    { P := new(int); _ = Box[*P].Read; _ = (*Pair[*P, int]).Write }\n",
            "}\n",
            "func (Box[U]) check() { _ = (*Box[U]).Run }\n",
        );
        with_resolver(text, |resolver, package, document| {
            for (expr, declaration) in [
                ("(*Box[P]).Run", Some("(*Box[T]) Run")),
                ("Box[Q].Read", Some("(Box[T]) Read")),
                ("(*Box[int]).Run", Some("(*Box[T]) Run")),
                ("(*Box[U]).Run", Some("(*Box[T]) Run")),
                ("(*Pair[P, int]).Write", Some("(*Pair[A, B]) Write")),
                ("Pair[int, P].Read", Some("(Pair[A, B]) Read")),
                ("(*Pair[P, Q]).Write", Some("(*Pair[A, B]) Write")),
                ("(*Pair[int, string]).Write", Some("(*Pair[A, B]) Write")),
                ("Pair[P, int].Write", None),
                ("Box[int].Run", None),
                ("(*Pair[P]).Write", None),
                ("(*Box[Missing]).Run", None),
                ("(*Pair[int, Missing]).Write", None),
                ("Box[*Missing].Read", None),
                ("(*Pair[int, P]).Write", None),
                ("Box[P].Read", None),
                ("Box[*P].Read", None),
                ("(*Pair[*P, int]).Write", None),
            ] {
                let method = expr.rsplit_once('.').unwrap().1;
                let end = text.find(expr).unwrap() + expr.len();
                let source = document.indexed();
                let query = source.reference_at_offset(end - method.len()).unwrap();
                let hit = resolver
                    .declaration_location(package, source, query, document.path().parent().unwrap())
                    .unwrap();
                let expected = declaration.map(|decl| {
                    let end = text.find(decl).unwrap() + decl.len();
                    (
                        document.path().to_owned(),
                        document.byte_range(end - method.len()..end),
                    )
                });
                assert_eq!(hit, expected, "{expr}");
            }
        });
    }

    #[test]
    fn method_expressions_keep_lexical_arguments_and_their_constraint_methods() {
        let text = concat!(
            "package sample\n",
            "type Reader interface { Read() }\n",
            "type Box[T any] struct{}\n",
            "func (Box[T]) Get() T { panic(\"stub\") }\n",
            "type Pair[A, B any] struct{}\n",
            "func (*Pair[A, B]) Get() B { panic(\"stub\") }\n",
            "func use[P Reader]() {\n",
            "    _ = Box[P].Get; _ = Box[*P].Get; _ = (*Pair[int, **P]).Get\n",
            "}\n",
        );
        with_resolver(text, |resolver, package, document| {
            let source = document.indexed();
            for (expr, receiver, result) in [
                ("Box[P].Get", "Box[P]", "P"),
                ("Box[*P].Get", "Box[*P]", "*P"),
                ("(*Pair[int, **P]).Get", "*Pair[int, **P]", "**P"),
            ] {
                let start = text.find(expr).unwrap();
                let node = document
                    .root_node()
                    .named_descendant_for_byte_range(start, start + expr.len())
                    .unwrap();
                let ty = resolver
                    .infer_type(package, source, node, 0, 0)
                    .unwrap()
                    .expect(expr);
                let signature = resolver.callable_components(ty).unwrap().unwrap();
                assert_eq!(
                    resolver
                        .type_text(package, source, &signature.parameters[0])
                        .unwrap()
                        .as_deref(),
                    Some(receiver),
                );
                let actual = &signature.results[0];
                assert_eq!(
                    resolver
                        .type_text(package, source, actual)
                        .unwrap()
                        .as_deref(),
                    Some(result)
                );
                assert!(
                    matches!(actual.kind, TypeKind::Parameter(offset) if offset == text.find("P Reader").unwrap())
                );
                let method = resolver.member(package, actual, "Read", true).unwrap();
                assert_eq!(method.is_some(), result == "P", "{expr}");
                let members = resolver.visible_members(package, actual).unwrap();
                assert_eq!(names(&members).contains(&"Read"), result == "P", "{expr}");
            }
        });
    }

    #[test]
    fn explicit_calls_preserve_parameter_identity_and_nested_constraint_methods() {
        let text = concat!(
            "package sample\n",
            "type Reader interface { Read() }\n",
            "type Box[T any] struct{}\n",
            "func (Box[T]) Get() T { panic(\"stub\") }\n",
            "func identity[T any](v T) T { return v }\n",
            "func use[P, Q Reader](p P, q Q, ptr *P, b Box[[]P]) {\n",
            "    identity[P](p).Read()\n",
            "    identity[P](q).Read()\n",
            "    identity(p).Read()\n",
            "    identity[*P](ptr).Read()\n",
            "    (*identity[*P](ptr)).Read()\n",
            "    Box[[]P].Get(b)[0].Read()\n",
            "}\n",
            "type Cloner[T any] interface { Read() T }\n",
            "func recursive[P Cloner[P]](s []P) { s[0].Read() }\n",
        );
        with_resolver(text, |resolver, package, document| {
            let source = document.indexed();
            for (expr, pointers, declaration) in [
                ("identity[P](p)", Some(0), "Read()"),
                ("identity[P](q)", None, "Read()"),
                ("identity(p)", Some(0), "Read()"),
                ("identity[*P](ptr)", Some(1), "Read()"),
                ("(*identity[*P](ptr))", Some(0), "Read()"),
                ("Box[[]P].Get(b)[0]", Some(0), "Read()"),
                ("s[0]", Some(0), "Read() T"),
            ] {
                let decl = text.find(declaration).unwrap();
                let target = (
                    document.path().to_owned(),
                    document.byte_range(decl..decl + 4),
                );
                let start = text.find(&format!("{expr}.Read")).unwrap();
                let end = start + expr.len();
                let query = source.reference_at_offset(end + 1).unwrap();
                let hit = resolver
                    .declaration_location(package, source, query, document.path().parent().unwrap())
                    .unwrap();
                assert_eq!(hit, (pointers == Some(0)).then_some(target), "{expr}");
                let node = document
                    .root_node()
                    .named_descendant_for_byte_range(start, end)
                    .unwrap();
                let result = resolver.infer_type(package, source, node, 0, 0).unwrap();
                if pointers.is_none() {
                    assert!(result.is_none(), "{expr}");
                    continue;
                }
                let result = result.expect(expr);
                assert_eq!(Some(result.pointers), pointers, "{expr}");
                assert_eq!(result.type_parameter_name.as_deref(), Some("P"));
                let members = resolver.visible_members(package, &result).unwrap();
                assert_eq!(
                    names(&members).contains(&"Read"),
                    pointers == Some(0),
                    "{expr}"
                );
            }
        });
    }

    #[test]
    fn parameter_values_and_recursive_results_keep_their_method_sets() {
        let text = concat!(
            "package sample\n",
            "type Reader interface { Read() }\n",
            "func identity[T any](v T) T { return v }\n",
            "func use[P, Q Reader](p P, ptr *P, v any) {\n",
            "    identity[P](P(p)).Read()\n",
            "    identity[P](v.(P)).Read()\n",
            "    identity[P](v.(Q)).Read()\n",
            "    identity[P](*new(P)).Read()\n",
            "    new(P).Read()\n",
            "    (*new(P)).Read()\n",
            "    (*identity[*P](new(P))).Read()\n",
            "    (*identity[*P](v.(*P))).Read()\n",
            "    (*identity[*P]((*P)(ptr))).Read()\n",
            "}\n",
            "type Source[T any] interface { Next() T }\n",
            "func projected[P Reader, Q Source[P]](q Q) { q.Next().Read(); identity[Q](q).Next().Read() }\n",
            "type Cloner[T any] interface { Next() T; Read() }\n",
            "func recursive[P Cloner[P]](p P, s []P) {\n",
            "    p.Next().Read(); p.Next().Next().Read(); P.Next(p).Read()\n",
            "    s[0].Next().Read(); identity[P](p).Next().Read()\n",
            "}\n",
            "type Factory[T any] interface { Next() *T; Read() }\n",
            "func pointer[P Factory[P]](f P) { (*f.Next()).Read(); f.Next().Read() }\n",
            "type T struct { Read int }\n",
            "type Holder[T Cloner[T]] struct{}\n",
            "func (Holder[U]) use(u U) { u.Next().Next().Read(); U.Next(u).Read() }\n",
            "type Duo[A Reader, B Source[A]] struct{}\n",
            "func (*Duo[X,Y]) use(y Y) { identity[Y](y).Next().Read() }\n",
            "type Bare[T Source[T]] struct{}\n",
            "func (Bare[V]) use(v V) { _ = v.Next().Read }\n",
        );
        with_resolver(text, |resolver, package, document| {
            let source = document.indexed();
            for (expr, owner) in [
                ("identity[P](P(p))", Some("Reader")),
                ("identity[P](v.(P))", Some("Reader")),
                ("identity[P](v.(Q))", None),
                ("identity[P](*new(P))", Some("Reader")),
                ("new(P)", None),
                ("(*new(P))", Some("Reader")),
                ("(*identity[*P](new(P)))", Some("Reader")),
                ("(*identity[*P](v.(*P)))", Some("Reader")),
                ("(*identity[*P]((*P)(ptr)))", Some("Reader")),
                ("q.Next()", Some("Reader")),
                ("identity[Q](q).Next()", Some("Reader")),
                ("p.Next()", Some("Cloner")),
                ("p.Next().Next()", Some("Cloner")),
                ("P.Next(p)", Some("Cloner")),
                ("s[0].Next()", Some("Cloner")),
                ("identity[P](p).Next()", Some("Cloner")),
                ("(*f.Next())", Some("Factory")),
                ("f.Next()", None),
                ("u.Next().Next()", Some("Cloner")),
                ("U.Next(u)", Some("Cloner")),
                ("identity[Y](y).Next()", Some("Reader")),
                ("v.Next()", None),
            ] {
                let start = text.find(&format!("{expr}.Read")).unwrap();
                let end = start + expr.len();
                let target = owner.map(|name| {
                    let offset = text.find(&format!("type {name}")).unwrap();
                    let decl = offset + text[offset..].find("Read()").unwrap();
                    (
                        document.path().to_owned(),
                        document.byte_range(decl..decl + 4),
                    )
                });
                let query = source.reference_at_offset(end + 1).unwrap();
                let hit = resolver
                    .declaration_location(package, source, query, document.path().parent().unwrap())
                    .unwrap();
                assert_eq!(hit, target, "{expr}");
                let node = document
                    .root_node()
                    .named_descendant_for_byte_range(start, end)
                    .unwrap();
                let result = resolver.infer_type(package, source, node, 0, 0).unwrap();
                let members = result
                    .map(|ty| resolver.visible_members(package, &ty).unwrap())
                    .unwrap_or_default();
                assert_eq!(names(&members).contains(&"Read"), owner.is_some(), "{expr}");
            }
        });
    }

    #[test]
    fn type_parameter_method_expressions_retain_their_explicit_receiver() {
        with_resolver(
            concat!(
                "package sample\n",
                "type Contract interface { Run(n int) string }\n",
                "type Box[T Contract] struct{}\n",
                "func use[T Contract](t T) { _ = T.Run(t, 0); _ = t.Run(0) }\n",
                "func (Box[U]) use(t U) { _ = U.Run(t, 0) }\n",
                "func unsupported[S ~int](s S) { _ = S.Run(s, 0) }\n",
                "func shadow[T Contract](t T) { { T := struct{}{}; _ = T.Run(t, 1) } }\n",
            ),
            |resolver, package, document| {
                let source = document.indexed();
                let contract = resolver
                    .direct_member(&TypeIdentity::named(package, "Contract"), "Run", false)
                    .unwrap()
                    .unwrap()
                    .location();
                for (spelling, expected) in [
                    ("T.Run(t, 0)", Some(true)),
                    ("t.Run(0)", Some(false)),
                    ("U.Run(t, 0)", Some(true)),
                    ("S.Run(s, 0)", None),
                    ("T.Run(t, 1)", None),
                ] {
                    let start = document.text().find(spelling).unwrap();
                    let receiver = document
                        .root_node()
                        .named_descendant_for_byte_range(start, start + 1)
                        .unwrap();
                    let resolved = resolver
                        .selector(package, source, receiver, "Run", 0)
                        .unwrap();
                    let Some(method_expression) = expected else {
                        assert!(resolved.is_none(), "{spelling}");
                        continue;
                    };
                    let resolved = resolved.expect(spelling);
                    assert_eq!(resolved.clone().location(), contract);
                    let callable = resolver
                        .symbol_type(source, &resolved, "Run", 0)
                        .unwrap()
                        .unwrap();
                    let TypeKind::Function {
                        method_receiver, ..
                    } = callable.kind
                    else {
                        panic!("expected a callable for {spelling}");
                    };
                    assert_eq!(method_receiver.is_some(), method_expression);
                    if let Some(receiver) = method_receiver {
                        assert_eq!(
                            receiver.type_parameter_name.as_deref(),
                            Some(&spelling[..1])
                        );
                        assert!(matches!(&receiver.kind, TypeKind::Parameter(_)));
                        assert!(
                            matches!(&receiver.member_owner().kind, TypeKind::Named { name, .. } if name == "Contract")
                        );
                    }
                }
            },
        );
    }

    #[test]
    fn retains_generic_field_types_owners_paths_and_package_visibility() {
        let project = TestProject::new();
        let decl = project.write(
            "sample.go",
            concat!(
                "package sample\nimport foreign \"example.test/foreign\"\n",
                "type Wrap struct { foreign.Box[string]; Direct bool }\n",
                "type Local struct { private bool }\n",
                "type Choice struct { Local; foreign.Leaf[string] }\n",
            ),
        );
        let dependency = project.write(
            "foreign/types.go",
            concat!(
                "package foreign\n",
                "type Leaf[T any] struct { Value T; private T }\n",
                "type hidden struct{ Exported int }\n",
                "type Box[T any] struct { Leaf[T]; Callback func(T); hidden }\n",
                "func (Box[U]) Get() U { panic(\"stub\") }\n",
                "func (Box[U]) privateMethod() {}\n",
            ),
        );
        let listing = format!(
            "{}\n{}",
            json!({"Dir": project.root, "ImportPath": "example.test/sample", "Name": "sample", "GoFiles": ["sample.go"]}),
            json!({"Dir": dependency.parent(), "ImportPath": "example.test/foreign", "Name": "foreign", "GoFiles": ["types.go"]})
        );
        let workspace =
            Workspace::from_test_listing(std::slice::from_ref(&project.root), &listing, false);
        let mut engine = Engine::new(project.root.clone());
        assert!(engine.install_workspace(engine.workspace_load(), workspace));
        let mut snapshot = engine.snapshot();
        let workspace = snapshot.workspace().unwrap();
        let package = workspace.package_of_file(&decl).unwrap();
        let dependency = workspace.package_of_file(&dependency).unwrap();
        let source = snapshot.document(&decl).unwrap().unwrap();
        let mut resolver = snapshot.resolver(workspace);
        let ty = TypeIdentity::named(package, "Wrap");
        let members = resolver.visible_members(package, &ty).unwrap();
        assert_eq!(
            names(&members),
            [
                "Box", "Callback", "Direct", "Exported", "Get", "Leaf", "Value"
            ]
        );
        let filtered = resolver
            .visible_members_matching(package, &ty, |name| {
                matches!(name, "Get" | "Value" | "private" | "privateMethod")
            })
            .unwrap();
        assert_eq!(names(&filtered), ["Get", "Value"]);
        let get = &filtered[0];
        assert_eq!(get.embedded_path, ["Box"]);
        let method_ty = resolver
            .symbol_type(source.indexed(), &get.resolved, &get.name, 0)
            .unwrap()
            .unwrap();
        let components = resolver.callable_components(method_ty).unwrap().unwrap();
        assert!(
            matches!(&components.results[0].kind, TypeKind::Named { name, .. } if name == "string")
        );
        let choice = resolver
            .visible_members_matching(package, &TypeIdentity::named(package, "Choice"), |name| {
                name.starts_with("priv")
            })
            .unwrap();
        assert_eq!(names(&choice), ["private"]);
        assert_eq!(choice[0].embedded_path, ["Local"]);

        let fields = resolver.struct_fields(package, &ty).unwrap();
        assert_eq!(
            fields
                .iter()
                .map(|field| field.member.name.as_str())
                .collect::<Vec<_>>(),
            [
                "Box", "Direct", "Callback", "Leaf", "hidden", "Value", "private", "Exported"
            ]
        );
        let value = &fields[5];
        assert_eq!(value.member.embedded_path, ["Box", "Leaf"]);
        assert!(value.visible);
        assert!(!fields[6].visible);
        assert_eq!(fields[7].member.embedded_path, ["Box", "hidden"]);
        assert!(!fields[7].visible);
        let owner = value.member.resolved.receiver.as_ref().unwrap();
        assert!(std::ptr::eq(owner.package, dependency));
        assert!(matches!(&owner.kind, TypeKind::Named { name, .. } if name == "Leaf"));
        assert!(
            matches!(&value.ty.as_ref().unwrap().kind, TypeKind::Named { name, .. } if name == "string")
        );
    }

    #[test]
    fn enumerates_package_declarations_from_the_selected_test_view_and_overlay() {
        let project = TestProject::new();
        let regular = project.write("sample.go", "package sample\nvar Disk int\n");
        let internal = project.write("sample_test.go", "package sample\nvar InternalTest int\n");
        let external = project.write(
            "external_test.go",
            "package sample_test\nvar ExternalTest int\n",
        );
        let listing = [
            json!({"Dir": project.root, "Name": "sample", "ImportPath": "example.test/sample", "GoFiles": ["sample.go"]}),
            json!({"Dir": project.root, "Name": "sample", "ImportPath": "example.test/sample [example.test/sample.test]", "ForTest": "example.test/sample", "GoFiles": ["sample.go", "sample_test.go"]}),
            json!({"Dir": project.root, "Name": "sample_test", "ImportPath": "example.test/sample_test [example.test/sample.test]", "ForTest": "example.test/sample", "GoFiles": ["external_test.go"]}),
        ].into_iter().map(|value| value.to_string()).collect::<Vec<_>>().join("\n");
        let mut engine = Engine::new(project.root.clone());
        engine
            .open(
                regular.clone(),
                "package sample\nvar Overlay int\nvar private int\nfunc init() {}\n".into(),
                1,
            )
            .unwrap();
        assert!(engine.install_workspace(
            engine.workspace_load(),
            Workspace::from_test_listing(std::slice::from_ref(&project.root), &listing, true)
        ));
        let mut snapshot = engine.snapshot();
        let workspace = snapshot.workspace().unwrap();
        let regular = workspace.package_of_file(&regular).unwrap();
        let internal = workspace.package_of_file(&internal).unwrap();
        let external = workspace.package_of_file(&external).unwrap();
        let mut resolver = snapshot.resolver(workspace);
        for (from, target, expected) in [
            (regular, regular, &["Overlay", "private"][..]),
            (internal, internal, &["InternalTest", "Overlay", "private"]),
            (external, external, &["ExternalTest"]),
            (external, regular, &["Overlay"]),
        ] {
            let declarations = resolver.package_declarations(from, target).unwrap();
            assert_eq!(
                declarations
                    .iter()
                    .map(|(name, _)| name.as_str())
                    .collect::<Vec<_>>(),
                expected
            );
            assert!(
                declarations
                    .iter()
                    .all(|(_, declaration)| std::ptr::eq(declaration.package, target))
            );
        }
    }
}
