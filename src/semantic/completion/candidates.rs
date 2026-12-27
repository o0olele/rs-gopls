use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use anyhow::Result;
use lsp_types::CompletionItemKind as Kind;
use tree_sitter::Node;

use crate::scope::{VisibleBinding, VisibleBindingKind, visible_bindings_cancellable};
use crate::semantic::{
    SharedLoadPending,
    index::IndexedSource,
    presentation::{builtin_function, parameter_labels_with, result_label_with, syntax_text_with},
    resolver::{
        ResolvedSymbol, Resolver, TypeIdentity, TypeKind, is_predeclared_type, untyped_default,
    },
    shared_disk::SharedDiskCache,
    snapshot::DocumentSnapshot,
    source::{Source, check_optional_cancelled, is_test_source, node_at_range, node_text},
};
use crate::symbols::{Container, Symbol, SymbolKind, TypeDetails, TypeRef, TypeRefKind};
use crate::telemetry::{ExpectedWeightPhase, expected_weight_phase};
use crate::workspace::{Package, is_symbol_source, path_key};

use super::cursor::{
    Expression, LabelKind, LiteralMode, Probe, SelectorArgument, Site, ancestors, identifier_char,
    identifier_start, is_function, is_keyword, selector_argument,
};
use super::expected::{Expected, argument_or_result, is_interface, literal_type};
use super::exports::CompletionExport;
use super::imports::{
    CandidateData, FileImport, Selection, SymbolSearch, assumed_package_name, package_weight,
};
use super::ranking::{
    Candidate, FIELD, Insert, KEYWORD, Match, SYMBOL, match_name, match_start, package_priority,
};
use super::render::{SourceRev, Target, describe, package_name};
use super::{CompletionClientCapabilities, Trace, stale_presentation};

const FILE_KEYWORDS: &[&str] = &["package", "import", "func", "type", "const", "var"];
const STMT_KEYWORDS: &[&str] = &[
    "if",
    "for",
    "switch",
    "select",
    "return",
    "go",
    "defer",
    "var",
    "const",
    "type",
    "fallthrough",
    "break",
    "continue",
    "goto",
];
const TYPE_KEYWORDS: &[&str] = &["struct", "interface", "map", "chan", "func"];
const BUILTIN_TYPES: &[&str] = &[
    "any",
    "bool",
    "byte",
    "comparable",
    "complex64",
    "complex128",
    "error",
    "float32",
    "float64",
    "int",
    "int8",
    "int16",
    "int32",
    "int64",
    "rune",
    "string",
    "uint",
    "uint8",
    "uint16",
    "uint32",
    "uint64",
    "uintptr",
];
const BUILTIN_VALUES: &[&str] = &[
    "true", "false", "nil", "append", "cap", "clear", "close", "complex", "copy", "delete", "imag",
    "len", "make", "max", "min", "new", "panic", "print", "println", "real", "recover",
];

pub(super) fn syntax_candidates(
    site: &Site<'_>,
    source: &Source,
    anchor: Node<'_>,
    prefix: &str,
    docs: &HashMap<PathBuf, IndexedSource>,
    disk: &SharedDiskCache,
    cancelled: Option<&AtomicBool>,
) -> Result<Option<Vec<Candidate>>> {
    check_optional_cancelled(cancelled)?;
    let candidates = match site {
        Site::Suppressed => Vec::new(),
        Site::PackageClause => package_names(&source.path, docs, prefix, disk, cancelled)?,
        Site::FileTopLevel => keywords(FILE_KEYWORDS, prefix).collect(),
        Site::CaseClause => keywords(&["case", "default"], prefix).collect(),
        Site::Label(kind) => labels(source, anchor, *kind, prefix, cancelled)?,
        _ => return Ok(None),
    };
    Ok(Some(candidates))
}

pub(super) struct Collection {
    pub(super) candidates: Vec<Candidate>,
    pub(super) search: Option<SymbolSearch>,
}

pub(super) fn collect<'w>(
    document: &DocumentSnapshot<'_>,
    source: &Source,
    anchor: Node<'_>,
    site: Site<'_>,
    probe: &Probe,
    graph: Option<(&mut Resolver<'w, '_>, &'w Package)>,
    caps: &CompletionClientCapabilities,
    cancelled: Option<&AtomicBool>,
    trace: Option<&Trace>,
) -> Result<Collection> {
    let prefix = probe.edit.prefix(document.text());
    let visible_bindings = trace.map(|trace| trace.phase("visible_bindings"));
    let bindings = visible_bindings_cancellable(
        source.tree.root_node(),
        anchor.start_byte(),
        &source.text,
        cancelled,
    )?;
    drop(visible_bindings);
    let mut collector = Collector {
        document,
        source,
        probe,
        anchor,
        prefix,
        followed_by_selector: document.text()[probe.edit.replace.end..]
            .trim_start_matches([' ', '\t'])
            .starts_with('.'),
        caps,
        cancelled,
        trace,
        bindings,
        items: Vec::new(),
        declared: HashSet::new(),
        skipped_package_names: HashSet::new(),
        imports: Vec::new(),
        expected: None,
    };
    let search = if let Some((resolver, package)) = graph {
        let expected_type = resolver
            .indexes
            .trace()
            .map(|trace| trace.phase("expected_type"));
        collector.expected = Expected::from_cursor(resolver, package, source, anchor)?;
        drop(expected_type);
        collector.semantic(resolver, package, site)?
    } else {
        collector.local_only(site)?;
        None
    };
    check_optional_cancelled(cancelled)?;
    Ok(Collection {
        candidates: collector.items,
        search,
    })
}

struct Collector<'a> {
    document: &'a DocumentSnapshot<'a>,
    source: &'a Source,
    probe: &'a Probe,
    anchor: Node<'a>,
    prefix: &'a str,
    followed_by_selector: bool,
    caps: &'a CompletionClientCapabilities,
    cancelled: Option<&'a AtomicBool>,
    trace: Option<&'a Trace>,
    bindings: Vec<VisibleBinding<'a>>,
    items: Vec<Candidate>,
    declared: HashSet<String>,
    skipped_package_names: HashSet<String>,
    imports: Vec<FileImport>,
    expected: Option<Expected>,
}

#[derive(Clone, Copy, Default)]
struct Names {
    types_only: bool,
    receiver: bool,
    literal: bool,
    address_of: bool,
    const_spec: bool,
}

impl Collector<'_> {
    fn semantic<'w>(
        &mut self,
        resolver: &mut Resolver<'w, '_>,
        package: &'w Package,
        site: Site<'_>,
    ) -> Result<Option<SymbolSearch>> {
        let imported_scope = self.trace.map(|trace| trace.phase("imported_scope"));
        let imports = resolver.indexes.trace().map(|trace| trace.phase("imports"));
        for import in self.document.raw_imports() {
            check_optional_cancelled(self.cancelled)?;
            let target = resolver.workspace.resolve_import(package, &import.path);
            let qualifier = import
                .alias
                .or_else(|| target.map(|package| package.name().to_owned()))
                .unwrap_or_else(|| assumed_package_name(&import.path));
            self.imports.push(FileImport {
                path: import.path,
                qualifier,
                in_graph: target.is_some(),
            });
        }
        drop(imports);
        drop(imported_scope);
        match site {
            Site::Selector {
                receiver,
                types_only,
                type_switch_guard,
                is_address_of,
            } => self.selector(
                resolver,
                package,
                receiver,
                types_only,
                type_switch_guard,
                is_address_of,
            ),
            Site::TypePosition {
                is_receiver_type,
                is_type_arg,
                type_switch_guard,
            } => {
                let receiver = is_receiver_type && !is_type_arg;
                let names = Names {
                    types_only: true,
                    receiver,
                    ..Names::default()
                };
                self.unqualified(resolver, package, names)?;
                if type_switch_guard {
                    self.items.extend(keywords(&["type"], self.prefix));
                }
                let in_case = ancestors(self.anchor).any(|node| node.kind() == "type_case");
                if in_case
                    && !self.declared.contains("nil")
                    && let Some(matched) = match_name(self.prefix, "nil")
                {
                    self.items
                        .push(Candidate::new("nil", Kind::CONSTANT, matched, SYMBOL));
                }
                Ok((!receiver && (!in_case || !self.prefix.is_empty()))
                    .then(|| self.search_names(names, in_case))
                    .flatten())
            }
            Site::StructLiteral { body, mode } => {
                let fields = self.fields(resolver, package, body, mode)?;
                if !fields || mode != LiteralMode::KeysOnly {
                    let names = Names {
                        literal: true,
                        ..Names::default()
                    };
                    self.unqualified(resolver, package, names)?;
                    return Ok(self.search_names(names, false));
                }
                Ok(None)
            }
            Site::Expression(expression) => {
                let names = expression_names(&expression);
                self.unqualified(resolver, package, names)?;
                self.expression_keywords(&expression);
                Ok(self.search_names(names, expression.is_case_value))
            }
            _ => Ok(None),
        }
    }

    fn local_only(&mut self, site: Site<'_>) -> Result<()> {
        let names = match &site {
            Site::TypePosition {
                is_receiver_type,
                is_type_arg,
                ..
            } => Names {
                types_only: true,
                receiver: *is_receiver_type && !*is_type_arg,
                ..Names::default()
            },
            Site::Expression(expression) => expression_names(expression),
            Site::StructLiteral { .. } => Names {
                literal: true,
                ..Names::default()
            },
            _ => return Ok(()),
        };
        let _phase = self.trace.map(|trace| trace.phase("unqualified_locals"));
        if !names.receiver {
            for binding in &self.bindings {
                check_optional_cancelled(self.cancelled)?;
                self.declared.insert(binding.name.clone());
                if (!names.types_only || is_type_binding(binding))
                    && binding.name != "init"
                    && let Some(matched) = match_name(self.prefix, &binding.name)
                {
                    self.items.push(self.local_candidate(binding, matched));
                }
            }
        }
        for (name, symbol) in self.document.declarations().declarations() {
            check_optional_cancelled(self.cancelled)?;
            if name == "init"
                || name == "_"
                || !self.declared.insert(name.to_owned())
                || (names.types_only && !matches!(symbol.kind, SymbolKind::Type))
            {
                continue;
            }
            if let Some(matched) = match_name(self.prefix, name) {
                self.items.push(indexed_candidate(
                    self.document,
                    name,
                    symbol,
                    matched,
                    self.caps,
                ));
            }
        }
        self.builtins(&names)?;
        if let Site::Expression(expression) = site {
            self.expression_keywords(&expression);
        }
        Ok(())
    }

    fn unqualified<'w>(
        &mut self,
        resolver: &mut Resolver<'w, '_>,
        package: &'w Package,
        names: Names,
    ) -> Result<()> {
        let unqualified_locals = self.trace.map(|trace| trace.phase("unqualified_locals"));
        for binding in &self.bindings {
            check_optional_cancelled(self.cancelled)?;
            self.declared.insert(binding.name.clone());
            if names.receiver
                || binding.name == "init"
                || (names.types_only && !is_type_binding(binding))
            {
                continue;
            }
            let Some(matched) = match_name(self.prefix, &binding.name) else {
                continue;
            };
            let mut candidate = self.local_candidate(binding, matched);
            let ty = if let Some(explicit) = binding.binding.explicit_type {
                resolver.source_type(package, self.source, explicit)
            } else if let Some(initializer) = binding.binding.initializer {
                resolver
                    .infer_type(
                        package,
                        self.source,
                        initializer,
                        0,
                        binding.binding.result_index,
                    )?
                    .or_else(|| {
                        untyped_default(initializer).map(|name| TypeIdentity::named(package, name))
                    })
            } else {
                None
            };
            if let Some(ty) = ty {
                if names.literal && is_type_binding(binding) && composite_type(resolver, &ty)? {
                    candidate.insert = Insert::Braces;
                }
                if !is_type_binding(binding)
                    && let Some(type_text) =
                        resolver.type_text(package, self.document.indexed(), &ty)?
                {
                    let declaration = if binding.kind == VisibleBindingKind::Const {
                        "const"
                    } else {
                        "var"
                    };
                    candidate.detail = Some(format!("{declaration} {} {type_text}", binding.name));
                }
                if let Some(expected) = &self.expected {
                    candidate.weight.priority += expected.weight(resolver, &ty)?;
                }
            }
            self.items.push(candidate);
        }
        drop(unqualified_locals);

        // Include the current document first, including a new test draft that
        // has not appeared in go list yet. Package declarations are a separate
        // scope, so a value binding can hide a type even in a type position.
        let same_package = resolver
            .indexes
            .trace()
            .map(|trace| trace.phase("same_package"));
        let mut package_names = HashSet::new();
        for (name, symbol) in self.document.declarations().declarations() {
            check_optional_cancelled(self.cancelled)?;
            package_names.insert(name.to_owned());
            let resolved = ResolvedSymbol {
                package,
                file: self.document.path().to_owned(),
                symbol: symbol.clone(),
                receiver: None,
                method_receiver: None,
                completion_revision: SourceRev::document(self.document),
            };
            self.add_package_symbol(resolver, package, name, &resolved, names)?;
        }
        for (name, resolved) in resolver.local_declarations(
            package,
            |name| match_name(self.prefix, name).is_some(),
            &mut self.skipped_package_names,
        )? {
            check_optional_cancelled(self.cancelled)?;
            if package_names.insert(name.clone())
                && (is_test_source(self.document.path()) || !is_test_source(&resolved.file))
            {
                self.add_package_symbol(resolver, package, &name, &resolved, names)?;
            }
        }
        drop(same_package);
        if names.receiver {
            return Ok(());
        }
        let _imported_scope = self.trace.map(|trace| trace.phase("imported_scope"));
        let imports = resolver.indexes.trace().map(|trace| trace.phase("imports"));
        let mut seen = self.declared.clone();
        for import in self
            .imports
            .iter()
            .filter(|import| import.qualifier != ".")
            .chain(self.imports.iter().filter(|import| import.qualifier == "."))
        {
            check_optional_cancelled(self.cancelled)?;
            let target = resolver.workspace.resolve_import(package, &import.path);
            match import.qualifier.as_str() {
                "_" => {}
                "." => {
                    if let Some(target) = target {
                        for (name, resolved) in resolver.package_declarations(package, target)? {
                            check_optional_cancelled(self.cancelled)?;
                            if seen.insert(name.clone())
                                && (!names.types_only
                                    || matches!(resolved.symbol.kind, SymbolKind::Type))
                                && let Some(matched) = match_name(self.prefix, &name)
                            {
                                let mut candidate = resolved_candidate(
                                    resolver,
                                    package,
                                    self.document,
                                    &name,
                                    &resolved,
                                    matched,
                                    self.expected.as_ref(),
                                    names.literal,
                                    self.caps,
                                )?;
                                candidate.import_path = Some(import.path.clone());
                                self.items.push(candidate);
                            }
                        }
                    }
                }
                name => {
                    if seen.insert(name.to_owned())
                        && let Some(matched) = match_name(self.prefix, name)
                    {
                        let mut candidate = Candidate::new(
                            name,
                            Kind::MODULE,
                            matched,
                            package_priority(package.import_path(), &import.path),
                        );
                        candidate.insert = Insert::Package;
                        candidate.import_path = Some(import.path.clone());
                        if let Some(target) = target {
                            package_weight(
                                resolver.workspace,
                                Some(package),
                                target,
                                &mut candidate.weight,
                            );
                        }
                        self.items.push(candidate);
                    }
                }
            }
        }
        // Dot imports that are already in the graph also shadow predeclared
        // names and participate in collision checks.
        let mut qualifiers = HashSet::new();
        for import in &self.imports {
            check_optional_cancelled(self.cancelled)?;
            qualifiers.insert(import.qualifier.as_str());
        }
        for name in seen {
            check_optional_cancelled(self.cancelled)?;
            if !qualifiers.contains(name.as_str()) {
                self.declared.insert(name);
            }
        }
        drop(imports);
        self.builtins(&names)?;
        Ok(())
    }

    fn add_package_symbol<'w>(
        &mut self,
        resolver: &mut Resolver<'w, '_>,
        package: &'w Package,
        name: &str,
        resolved: &ResolvedSymbol<'w>,
        names: Names,
    ) -> Result<()> {
        if name == "_" || name == "init" {
            return Ok(());
        }
        let unshadowed = self.declared.insert(name.to_owned());
        let ty = matches!(resolved.symbol.kind, SymbolKind::Type);
        if (!names.receiver && !unshadowed) || (names.types_only && !ty) {
            return Ok(());
        }
        let Some(matched) = match_name(self.prefix, name) else {
            return Ok(());
        };
        if names.receiver {
            let ty = TypeIdentity::named(package, name);
            let underlying = resolver.underlying_type(ty)?;
            if underlying.is_none_or(|ty| ty.pointers != 0)
                || resolver
                    .type_info(package, name)?
                    .is_some_and(|(_, details)| details.alias.is_some())
            {
                return Ok(());
            }
            let ty = TypeIdentity::named(package, name);
            if let Some(underlying) = resolver.underlying_type(ty)?
                && is_interface(resolver, &underlying)?
            {
                return Ok(());
            }
        }
        let mut candidate = resolved_candidate(
            resolver,
            package,
            self.document,
            name,
            resolved,
            matched,
            self.expected.as_ref(),
            names.literal,
            self.caps,
        )?;
        candidate.weight.same_package = true;
        self.items.push(candidate);
        Ok(())
    }

    // Go parses both F[T]() and m[key]() without knowing the declaration
    // of F or m. Reuse this collection's bindings before consulting the
    // document overlay and then the rest of the package.
    fn selector_types_only<'w>(
        &self,
        resolver: &mut Resolver<'w, '_>,
        package: &'w Package,
        fallback: bool,
    ) -> Result<bool> {
        let Some(argument) = selector_argument(self.anchor, &self.source.text) else {
            return Ok(fallback);
        };
        let (operand, builtin) = match argument {
            SelectorArgument::Bracket(node) => (node, false),
            SelectorArgument::Builtin(node) => (node, true),
        };
        if !matches!(operand.kind(), "identifier" | "type_identifier") {
            // Package selectors, fields and call results all use the same
            // resolver as ordinary expressions, including aliases and
            // parentheses. An unresolved operand leaves the grammar in charge.
            let Some(ty) = resolver.infer_type(package, self.source, operand, 0, 0)? else {
                return Ok(fallback);
            };
            if ty.type_expression {
                if let TypeKind::Named { name, arguments } = &ty.kind
                    && arguments.is_empty()
                    && resolver
                        .type_info(ty.package, name)?
                        .is_some_and(|(_, info)| !info.parameters.is_empty())
                {
                    return Ok(true);
                }
            } else if let TypeKind::Function { signature, .. } = &ty.kind {
                if !signature.type_parameters.is_empty() {
                    return Ok(true);
                }
            } else if resolver.indexed_element(ty)?.is_some() {
                return Ok(false);
            }
            return Ok(fallback);
        }
        let name = node_text(operand, &self.source.text);
        for binding in &self.bindings {
            check_optional_cancelled(self.cancelled)?;
            if binding.name == name {
                return Ok(!builtin && is_type_binding(binding));
            }
        }
        let resolved;
        let symbol = if let Some(local) = self.document.declarations().declaration(name) {
            Some(local)
        } else {
            resolved = resolver.find_symbol(package, name, None)?;
            resolved.as_ref().map(|s| &s.symbol)
        };
        Ok(match symbol.map(|s| &s.kind) {
            Some(SymbolKind::Value(_) | SymbolKind::InferredValue { .. }) => false,
            Some(_) if builtin => false,
            Some(SymbolKind::Function(sig)) if !sig.type_parameters.is_empty() => true,
            Some(SymbolKind::Type) => true,
            None if builtin => true,
            _ => fallback,
        })
    }

    fn selector<'w>(
        &mut self,
        resolver: &mut Resolver<'w, '_>,
        package: &'w Package,
        receiver: Node<'_>,
        types_only: bool,
        type_switch_guard: bool,
        address_of: bool,
    ) -> Result<Option<SymbolSearch>> {
        let selector_receiver = self.trace.map(|trace| trace.phase("selector_receiver"));
        let types_only = self.selector_types_only(resolver, package, types_only)?;
        if types_only
            && ancestors(self.anchor).any(|node| {
                node.kind() == "parameter_list"
                    && node
                        .parent()
                        .is_some_and(|owner| owner.child_by_field_name("receiver") == Some(node))
            })
        {
            return Ok(None);
        }
        let qualifier = matches!(
            receiver.kind(),
            "identifier" | "package_identifier" | "type_identifier"
        )
        .then(|| node_text(receiver, &self.source.text));
        let same_package = resolver
            .indexes
            .trace()
            .map(|trace| trace.phase("same_package"));
        let shadowed = if let Some(name) = qualifier {
            let mut shadowed = false;
            for binding in &self.bindings {
                check_optional_cancelled(self.cancelled)?;
                if binding.name == name {
                    shadowed = true;
                    break;
                }
            }
            shadowed
                || self.document.declarations().declaration(name).is_some()
                || resolver.find_symbol(package, name, None)?.is_some()
        } else {
            false
        };
        // A newly imported package can be present only in the overlay.
        // It still needs the SDK search and cannot be a type switch guard.
        let imported = type_switch_guard
            && !shadowed
            && qualifier
                .is_some_and(|name| self.imports.iter().any(|import| import.qualifier == name));
        let type_switch_guard = type_switch_guard && !types_only && !imported;
        if type_switch_guard && let Some(matched) = match_name(self.prefix, "type") {
            let mut item = Candidate::new("(type)", Kind::KEYWORD, matched, KEYWORD);
            item.filter = Some("type".into());
            self.items.push(item);
        }
        drop(same_package);
        drop(selector_receiver);
        let imported_scope = self.trace.map(|trace| trace.phase("imported_scope"));
        let imports = resolver.indexes.trace().map(|trace| trace.phase("imports"));
        if let Some(qualifier) = qualifier.filter(|_| !shadowed)
            && let Some((import, target)) =
                self.source
                    .imported_package(resolver.workspace, package, qualifier)
        {
            for (name, resolved) in resolver.matching_exports(package, target, |name| {
                match_name(self.prefix, name).is_some()
            })? {
                check_optional_cancelled(self.cancelled)?;
                if (types_only && !matches!(resolved.symbol.kind, SymbolKind::Type))
                    || name == "_"
                    || !crate::semantic::resolver::is_exported(&name)
                {
                    continue;
                }
                let Some(matched) = match_name(self.prefix, &name) else {
                    continue;
                };
                let mut candidate = resolved_candidate(
                    resolver,
                    package,
                    self.document,
                    &name,
                    &resolved,
                    matched,
                    self.expected.as_ref(),
                    !types_only,
                    self.caps,
                )?;
                candidate.import_path = Some(import.path.clone());
                self.items.push(candidate);
            }
            return Ok(None);
        }
        drop(imports);
        drop(imported_scope);
        let ty = if types_only {
            None
        } else {
            let _phase = self.trace.map(|trace| trace.phase("selector_receiver"));
            resolver.infer_type(package, self.source, receiver, 0, 0)?
        };
        if let Some(ty) = ty {
            let _phase = self.trace.map(|trace| trace.phase("selector_members"));
            for member in resolver.visible_members_matching(package, &ty, |name| {
                match_name(self.prefix, name).is_some()
            })? {
                check_optional_cancelled(self.cancelled)?;
                let Some(matched) = match_name(self.prefix, &member.name) else {
                    continue;
                };
                let candidate = resolved_candidate(
                    resolver,
                    package,
                    self.document,
                    &member.name,
                    &member.resolved,
                    matched,
                    self.expected.as_ref(),
                    false,
                    self.caps,
                )?;
                self.items.push(candidate);
            }
            return Ok(None);
        }
        let Some(qualifier) = qualifier else {
            return Ok(None);
        };
        if type_switch_guard {
            return Ok(None);
        }
        for binding in &self.bindings {
            check_optional_cancelled(self.cancelled)?;
            self.declared.insert(binding.name.clone());
        }
        let same_package = resolver
            .indexes
            .trace()
            .map(|trace| trace.phase("same_package"));
        for (name, _) in resolver.package_declarations(package, package)? {
            check_optional_cancelled(self.cancelled)?;
            self.declared.insert(name);
        }
        drop(same_package);
        let names = Names {
            types_only,
            address_of,
            literal: !types_only,
            ..Names::default()
        };
        Ok(Some(self.search(
            Selection::Qualifier {
                name: qualifier.to_owned(),
                start: receiver.start_byte(),
            },
            names,
        )))
    }

    fn fields<'w>(
        &mut self,
        resolver: &mut Resolver<'w, '_>,
        package: &'w Package,
        body: Node<'_>,
        mode: LiteralMode,
    ) -> Result<bool> {
        let _phase = self.trace.map(|trace| trace.phase("struct_literal_fields"));
        let Some(ty) = literal_type(resolver, package, self.source, body)? else {
            return Ok(false);
        };
        if resolver.container(ty.clone())?.is_some() || is_interface(resolver, &ty)? {
            return Ok(false);
        }
        if mode == LiteralMode::ValuesOnly {
            return Ok(true);
        }
        let fields = resolver.struct_fields(package, &ty)?;
        let mut used = HashSet::new();
        for node in body.named_children(&mut body.walk()) {
            check_optional_cancelled(self.cancelled)?;
            if let Some(key) = node.child_by_field_name("key")
                && (self.anchor.start_byte() < key.start_byte()
                    || key.end_byte() < self.anchor.end_byte())
            {
                used.insert(node_text(key, &self.source.text));
            }
        }
        let has_colon = self.source.text[self.anchor.end_byte()..]
            .trim_start_matches([' ', '\t'])
            .starts_with(':');
        let mut types = HashMap::new();
        for field in fields.iter().filter(|field| field.visible) {
            check_optional_cancelled(self.cancelled)?;
            let path = &field.member.embedded_path;
            if let Some(ty) = &field.ty
                && let Some(ty) =
                    nested_literal_name(resolver, package, self.document.indexed(), ty)?
            {
                let mut path = path.clone();
                path.push(field.member.name.clone());
                types.insert(path, ty);
            }
        }
        for field in fields {
            check_optional_cancelled(self.cancelled)?;
            let member = field.member;
            if !field.visible
                || if member.embedded_path.is_empty() {
                    used.contains(member.name.as_str())
                } else {
                    has_colon || used.contains(member.embedded_path[0].as_str())
                }
            {
                continue;
            }
            let Some(matched) = match_name(self.prefix, &member.name) else {
                continue;
            };
            let mut path = Vec::new();
            let nesting = member
                .embedded_path
                .iter()
                .map(|name| {
                    path.push(name.clone());
                    Some((name.clone(), types.get(&path)?.clone()))
                })
                .collect::<Option<Vec<_>>>();
            let Some(nesting) = nesting else { continue };
            let mut candidate = resolved_candidate(
                resolver,
                package,
                self.document,
                &member.name,
                &member.resolved,
                matched,
                None,
                false,
                self.caps,
            )?;
            candidate.weight.depth = Some(nesting.len());
            candidate.insert = Insert::Field { nesting };
            self.items.push(candidate);
        }
        Ok(true)
    }

    fn builtins(&mut self, names: &Names) -> Result<()> {
        if names.receiver {
            return Ok(());
        }
        let constants = if names.const_spec { &["iota"][..] } else { &[] };
        let values = if names.types_only {
            &[]
        } else {
            BUILTIN_VALUES
        };
        for name in BUILTIN_TYPES.iter().chain(values).chain(constants) {
            check_optional_cancelled(self.cancelled)?;
            if self.declared.contains(*name)
                || self.imports.iter().any(|import| import.qualifier == *name)
            {
                continue;
            }
            let Some(matched) = match_name(self.prefix, name) else {
                continue;
            };
            let function = builtin_function(name);
            let kind = if is_predeclared_type(name) {
                Kind::CLASS
            } else if function.is_some() {
                Kind::FUNCTION
            } else {
                Kind::CONSTANT
            };
            let mut candidate = Candidate::new(*name, kind, matched, SYMBOL);
            if let Some(signature) = function {
                candidate.detail = Some(signature.into());
                candidate.insert = Insert::Call {
                    has_parameters: *name != "recover",
                };
            }
            // Untyped constants and nil receive their contextual type.
            if let Some(expected) = &self.expected {
                candidate.weight.priority += match *name {
                    "nil" if expected.accepts_nil() => 4,
                    "true" | "false" => {
                        i32::from(expected.keys_weight("bool", Some("bool")) > 0) * 5
                    }
                    "iota" => i32::from(expected.keys_weight("int", Some("int")) > 0) * 5,
                    "cap" | "copy" | "len" => expected.keys_weight("int", Some("int")),
                    _ => 0,
                };
            }
            self.items.push(candidate);
        }
        if names.types_only {
            self.items.extend(keywords(TYPE_KEYWORDS, self.prefix));
        }
        Ok(())
    }

    fn expression_keywords(&mut self, expression: &Expression) {
        if expression.is_stmt_start {
            self.items.extend(keywords(STMT_KEYWORDS, self.prefix));
        }
        if expression.is_for_range_pos {
            self.items.extend(keywords(&["range"], self.prefix));
        }
    }

    fn search_names(&mut self, names: Names, skip_auto_import: bool) -> Option<SymbolSearch> {
        let skip_auto_import = skip_auto_import || self.followed_by_selector;
        let unresolved_dot = self
            .imports
            .iter()
            .any(|import| import.qualifier == "." && !import.in_graph);
        if (skip_auto_import || self.prefix.is_empty()) && !unresolved_dot {
            return None;
        }
        Some(self.search(
            Selection::Name {
                auto_import: !skip_auto_import && !self.prefix.is_empty(),
            },
            names,
        ))
    }

    fn search(&mut self, selection: Selection, names: Names) -> SymbolSearch {
        SymbolSearch {
            selection,
            types_only: names.types_only,
            address_of: names.address_of,
            literal: names.literal,
            declared: std::mem::take(&mut self.declared),
            skipped_package_names: std::mem::take(&mut self.skipped_package_names),
            imports: std::mem::take(&mut self.imports),
            expected: self.expected.take(),
        }
    }
}

fn expression_names(expression: &Expression) -> Names {
    Names {
        literal: true,
        address_of: expression.is_address_of,
        const_spec: expression.is_const_spec,
        ..Names::default()
    }
}

fn is_type_binding(binding: &VisibleBinding<'_>) -> bool {
    matches!(
        binding.kind,
        VisibleBindingKind::Type | VisibleBindingKind::TypeParameter
    )
}

impl Collector<'_> {
    fn local_candidate(&self, binding: &VisibleBinding<'_>, matched: Match) -> Candidate {
        let kind = match binding.kind {
            VisibleBindingKind::Type => Kind::CLASS,
            VisibleBindingKind::TypeParameter => Kind::TYPE_PARAMETER,
            VisibleBindingKind::Const => Kind::CONSTANT,
            _ => Kind::VARIABLE,
        };
        let range = self.source.range(binding.binding.name);
        let description = describe(
            self.source,
            range,
            &binding.name,
            kind,
            self.caps.deprecated_support,
        );
        let mut candidate = Candidate::new(&binding.name, kind, matched, SYMBOL);
        candidate.detail = description.detail;
        candidate.deprecated = description.deprecated;
        candidate.target = self
            .probe
            .original_range(self.document, binding.binding.name.byte_range())
            .map(|range| Target {
                file: self.document.path().to_owned(),
                range,
                revision: SourceRev::document(self.document),
            });
        candidate.weight.same_package = true;
        candidate.weight.depth = Some(binding.scope_depth);
        candidate
    }
}

fn symbol_kind(symbol: &Symbol, member: bool) -> Kind {
    match symbol.kind {
        SymbolKind::Type => Kind::CLASS,
        SymbolKind::Function(_) if member => Kind::METHOD,
        SymbolKind::Function(_) => Kind::FUNCTION,
        _ if member => Kind::FIELD,
        _ => Kind::VARIABLE,
    }
}

fn indexed_candidate(
    document: &DocumentSnapshot<'_>,
    name: &str,
    symbol: &Symbol,
    matched: Match,
    caps: &CompletionClientCapabilities,
) -> Candidate {
    let source = document.indexed();
    let kind = symbol_kind(symbol, false);
    let description = source
        .declarations()
        .completion_description(symbol.range, name, kind, caps.deprecated_support)
        .unwrap_or_else(|| describe(source, symbol.range, name, kind, caps.deprecated_support));
    let mut candidate = Candidate::new(name, description.kind, matched, SYMBOL);
    candidate.detail = description.detail;
    candidate.label_suffix = description.label_suffix;
    candidate.deprecated = description.deprecated;
    candidate.target = Some(Target {
        file: source.path.clone(),
        range: symbol.range,
        revision: SourceRev::document(document),
    });
    if let SymbolKind::Function(signature) = &symbol.kind {
        candidate.insert = Insert::Call {
            has_parameters: description.has_parameters || !signature.parameters.is_empty(),
        };
    }
    candidate.weight.same_package = true;
    candidate
}

pub(super) fn resolved_candidate<'w>(
    resolver: &mut Resolver<'w, '_>,
    from: &'w Package,
    document: &DocumentSnapshot<'_>,
    name: &str,
    resolved: &ResolvedSymbol<'w>,
    matched: Match,
    expected: Option<&Expected>,
    literal: bool,
    caps: &CompletionClientCapabilities,
) -> Result<Candidate> {
    resolved_export_candidate(
        resolver, from, document, name, resolved, matched, expected, literal, caps, None,
    )
}

pub(super) fn export_kind(export: &CompletionExport) -> &'static str {
    match export.symbol.kind {
        SymbolKind::Type => "type",
        SymbolKind::Function(_) => "function",
        SymbolKind::InferredValue { .. } => "inferred_value",
        _ => "value",
    }
}

pub(super) fn export_fallback(
    export: &CompletionExport,
    expected: Option<&Expected>,
    package: &Package,
) -> Option<(crate::telemetry::ExportRoute, &'static str)> {
    use crate::telemetry::ExportRoute as Route;
    if package.load_error {
        return Some((Route::ComplexType, "package_error"));
    }
    if matches!(export.symbol.kind, SymbolKind::Type)
        && !export.details.as_ref().is_some_and(|d| {
            d.structure || d.interface || d.alias.is_some() || d.underlying.is_some()
        })
    {
        return Some((Route::ComplexType, "insufficient_type_head"));
    }
    let expected = expected?;
    if matches!(export.symbol.kind, SymbolKind::Value(None)) {
        // No type identity is scored on the full path, even for interfaces.
        return None;
    }
    if expected.needs_methods() {
        return Some((Route::MethodSet, "required_methods"));
    }
    match &export.symbol.kind {
        SymbolKind::InferredValue { .. }
            if export.default.is_none_or(|name| name == "bool") && export.initializer.is_none() =>
        {
            Some((Route::Inference, "untyped_value_init"))
        }
        SymbolKind::Function(_) if expected.callable() => {
            Some((Route::ComplexType, "callable_signature"))
        }
        SymbolKind::Function(signature) if matches!(signature.results.as_ref(), [None]) => {
            Some((Route::ComplexType, "single_result_underlying"))
        }
        // Materialize the full TypeRef, including pointer depth and arguments.
        // Name resolution is confined to the file while building the candidate.
        _ => None,
    }
}

pub(super) fn resolved_export_candidate<'w>(
    resolver: &mut Resolver<'w, '_>,
    from: &'w Package,
    document: &DocumentSnapshot<'_>,
    name: &str,
    resolved: &ResolvedSymbol<'w>,
    matched: Match,
    expected: Option<&Expected>,
    literal: bool,
    caps: &CompletionClientCapabilities,
    imported: Option<(&Path, &CandidateData<'_>)>,
) -> Result<Candidate> {
    resolver.check_cancelled()?;
    let _origin = crate::telemetry::declaration_scope(
        crate::telemetry::DeclarationOrigin::CandidateSemantics,
        false,
    );
    let source = document.indexed();
    let symbol = &resolved.symbol;
    let member = resolved.receiver.is_some();
    let kind = symbol_kind(symbol, member);
    let mut candidate = Candidate::new(
        name,
        kind,
        matched,
        if kind == Kind::FIELD { FIELD } else { SYMBOL },
    );
    candidate.weight.same_package = from.import_path() == resolved.package.import_path();
    let local_key;
    let (key, export, known) = match imported {
        Some((key, CandidateData::Sliced(export))) => (key, Some(export), None),
        Some((key, CandidateData::Full(_, index, _))) => (key, None, Some(*index)),
        None => {
            local_key = path_key(&resolved.file);
            (local_key.as_path(), None, None)
        }
    };
    // An open caller cannot be its own closed disk dependency.
    let same_file = !(document.version().is_some()
        && matches!(resolved.completion_revision, Some(SourceRev::Disk(_))))
        && path_key(&source.path) == key;
    candidate.target = Some(Target {
        file: resolved.file.clone(),
        range: symbol.range,
        revision: resolved
            .completion_revision
            .clone()
            .or_else(|| same_file.then(|| SourceRev::document(document)).flatten()),
    });
    let indexed = if export.is_some() {
        None
    } else if same_file {
        Some(source.declarations())
    } else if let Some(index) = known
        && resolver.indexes.has_completion_index(key, index)
    {
        Some(index)
    } else {
        match resolver.indexes.file_index(&resolved.file) {
            Ok(index) => Some(index),
            Err(error) if error.is::<SharedLoadPending>() || stale_presentation(&error) => {
                return Err(error);
            }
            Err(_) => None,
        }
    };
    let description = indexed
        .and_then(|index| {
            index.completion_description(symbol.range, name, kind, caps.deprecated_support)
        })
        .or_else(|| export.map(|export| export.describe(kind, caps.deprecated_support)));
    let type_head = if matches!(symbol.kind, SymbolKind::Type) && !resolved.package.load_error {
        indexed
            .filter(|index| {
                index
                    .symbols
                    .declaration(name)
                    .is_some_and(|head| head.range == symbol.range)
            })
            .and_then(|index| index.symbols.type_details(name))
            .or_else(|| export.and_then(|export| export.details.as_ref()))
            .map(TypeHead::from_details)
    } else {
        None
    };
    if !same_file && export.is_none() {
        resolver
            .indexes
            .validate_completion_declaration(&resolved.file, key)?;
    }
    let description = if description.is_some() {
        description
    } else if same_file {
        Some(describe(
            source,
            symbol.range,
            name,
            kind,
            caps.deprecated_support,
        ))
    } else {
        match resolver.indexes.declaration_syntax(&resolved.file) {
            Ok(syntax) => syntax.map(|syntax| {
                describe(
                    syntax.as_ref(),
                    symbol.range,
                    name,
                    kind,
                    caps.deprecated_support,
                )
            }),
            Err(error) if error.is::<SharedLoadPending>() || stale_presentation(&error) => {
                return Err(error);
            }
            Err(_) => None,
        }
    };
    let mut has_parameters = false;
    if let Some(description) = description {
        candidate.kind = description.kind;
        candidate.detail = description.detail;
        candidate.label_suffix = description.label_suffix;
        candidate.deprecated = description.deprecated;
        has_parameters = description.has_parameters;
    }
    if matches!(symbol.kind, SymbolKind::Type) {
        let _phase = resolver
            .indexes
            .trace()
            .map(|trace| trace.phase("type_classification"));
        let (kind, braces) = type_presentation(resolver, resolved.package, name, type_head)?;
        if let Some(kind) = kind {
            candidate.kind = kind;
        }
        if literal && braces {
            candidate.insert = Insert::Braces;
        }
    }
    if let SymbolKind::Function(signature) = &symbol.kind {
        candidate.insert = Insert::Call {
            has_parameters: has_parameters
                || !signature.parameters.is_empty()
                || resolved.method_receiver.is_some(),
        };
    }
    let want_type = kind == Kind::FIELD || kind == Kind::METHOD || expected.is_some();
    if let Some(expected) = expected
        && matches!(symbol.kind, SymbolKind::InferredValue { .. })
    {
        let _phase = resolver
            .indexes
            .trace()
            .map(|trace| trace.phase("inferred_weight"));
        candidate.weight.priority +=
            expected.inferred_weight(resolver, source, resolved, name, export)?;
        return Ok(candidate);
    }
    let ty = if want_type {
        let _phase = resolver
            .indexes
            .trace()
            .map(|trace| trace.phase("symbol_type"));
        let ty = resolver.symbol_type_with_imports(
            source,
            resolved,
            name,
            0,
            export.map(|e| e.imports.as_ref()),
        )?;
        // The full resolver also returns no type for Value(None), including
        // untyped constants. Its zero weight needs no initializer lookup.
        if export.is_some() && ty.is_none() && !matches!(symbol.kind, SymbolKind::Value(None)) {
            return Err(super::exports::Unproven("value_type_uninstantiated").into());
        }
        ty
    } else {
        None
    };
    if let Some(ty) = ty {
        if kind == Kind::FIELD
            && let Some(label) = resolver.type_text(from, source, &ty)?
        {
            candidate.detail = Some(format!("field {name} {label}"));
            candidate.label_suffix = Some(format!(" {label}"));
        }
        if let TypeKind::Function {
            substitutions,
            method_receiver,
            ..
        } = &ty.kind
            && (!substitutions.is_empty() || method_receiver.is_some())
            && let definition = if same_file {
                None
            } else {
                resolver
                    .indexes
                    .declaration_syntax(&resolved.file)
                    .ok()
                    .flatten()
            }
            && let Some(declaration_source) = if same_file {
                Some(&**source)
            } else {
                definition.as_ref().map(|source| &**source.as_ref())
            }
            && let Some((detail, suffix)) = specialized_signature(
                resolver,
                from,
                source,
                declaration_source,
                symbol,
                name,
                &ty,
            )?
        {
            candidate.detail = Some(detail);
            candidate.label_suffix = Some(suffix);
        }
        if let Some(expected) = expected {
            let _scoring = expected_weight_phase(ExpectedWeightPhase::Scoring);
            let _phase = resolver
                .indexes
                .trace()
                .map(|trace| trace.phase("expected_weight"));
            let weight = expected.weight(resolver, &ty)?;
            if let TypeKind::Function {
                signature,
                file,
                substitutions,
                ..
            } = &ty.kind
                && matches!(symbol.kind, SymbolKind::Function(_))
            {
                if weight == 5 {
                    candidate.insert = Insert::Name;
                } else if signature.results.len() == 1 {
                    let result = {
                        let _result = expected_weight_phase(ExpectedWeightPhase::SingleResult);
                        argument_or_result(
                            resolver,
                            ty.package,
                            file,
                            substitutions,
                            signature.results[0].as_ref(),
                            export.map(|e| e.imports.as_ref()),
                        )?
                    };
                    if let Some(result) = result {
                        candidate.weight.priority += expected.weight(resolver, &result)?;
                    } else if export.is_some() {
                        return Err(super::exports::Unproven("single_result_underlying").into());
                    }
                }
            }
            candidate.weight.priority += weight;
        }
    }
    Ok(candidate)
}

struct TypeHead {
    form: TypeForm,
    generic_arity: usize,
}

enum TypeForm {
    Struct,
    Interface,
    Composite,
    Plain,
    Follow,
}

impl TypeHead {
    fn from_details(details: &TypeDetails) -> Self {
        let generic_arity = details.parameters.len();
        let form = match details.alias.as_ref().or(details.underlying.as_ref()) {
            None if details.interface => TypeForm::Interface,
            None if details.structure => TypeForm::Struct,
            Some(reference) if reference.pointers != 0 => TypeForm::Plain,
            Some(reference) => match &reference.kind {
                TypeRefKind::Inline(shape) if shape.interface => TypeForm::Interface,
                TypeRefKind::Inline(_) => TypeForm::Struct,
                TypeRefKind::Function(_) => TypeForm::Plain,
                TypeRefKind::Container(container, _) => match container.as_ref() {
                    Container::Channel { .. } => TypeForm::Plain,
                    _ if generic_arity != 0 => TypeForm::Plain,
                    _ if composite_head_is_local(reference) => TypeForm::Composite,
                    _ => TypeForm::Follow,
                },
                TypeRefKind::Named(_) => TypeForm::Follow,
            },
            None => TypeForm::Follow,
        };
        Self {
            form,
            generic_arity,
        }
    }

    fn presentation(self) -> Option<(Option<Kind>, bool)> {
        let braces = self.generic_arity == 0;
        Some(match self.form {
            TypeForm::Struct => (Some(Kind::STRUCT), braces),
            TypeForm::Interface => (Some(Kind::INTERFACE), false),
            TypeForm::Composite => (None, braces),
            TypeForm::Plain => (None, false),
            TypeForm::Follow => return None,
        })
    }
}

// With no type parameters, the resolver can materialize these pieces without
// looking up an import. A qualified container element may still fail to bind.
fn composite_head_is_local(reference: &TypeRef) -> bool {
    match &reference.kind {
        TypeRefKind::Named(named) => named.qualifier.is_none(),
        TypeRefKind::Container(container, _) => match container.as_ref() {
            Container::Slice(element)
            | Container::Array { element, .. }
            | Container::Channel { element, .. } => composite_head_is_local(element),
            Container::Map { key, value } => {
                composite_head_is_local(key) && composite_head_is_local(value)
            }
        },
        TypeRefKind::Inline(_) | TypeRefKind::Function(_) => true,
    }
}

fn type_presentation<'w>(
    resolver: &mut Resolver<'w, '_>,
    package: &'w Package,
    name: &str,
    head: Option<TypeHead>,
) -> Result<(Option<Kind>, bool)> {
    if let Some(presentation) = head.and_then(TypeHead::presentation) {
        return Ok(presentation);
    }
    let key = resolver
        .indexes
        .completion
        .as_ref()
        .map(|_| (package.id().to_owned(), name.to_owned()));
    if let Some(cached) = key
        .as_ref()
        .and_then(|key| resolver.indexes.completion.as_ref()?.type_kinds.get(key))
    {
        return Ok(*cached);
    }
    let ty = TypeIdentity::named(package, name);
    let mut presentation = (None, false);
    if let Some(underlying) = resolver.underlying_type(ty)? {
        if is_interface(resolver, &underlying)? {
            presentation.0 = Some(Kind::INTERFACE);
        } else if composite_underlying(resolver, &underlying)? {
            if !matches!(underlying.kind, TypeKind::Container(..)) {
                presentation.0 = Some(Kind::STRUCT);
            }
            presentation.1 = !resolver
                .type_info(package, name)?
                .is_some_and(|(_, details)| !details.parameters.is_empty());
        }
    }
    if let Some(key) = key
        && let Some(read) = &mut resolver.indexes.completion
    {
        read.type_kinds.insert(key, presentation);
    }
    Ok(presentation)
}

fn specialized_signature<'w>(
    resolver: &mut Resolver<'w, '_>,
    from: &'w Package,
    source: &IndexedSource,
    declaration_source: &Source,
    symbol: &Symbol,
    name: &str,
    ty: &TypeIdentity<'w>,
) -> Result<Option<(String, String)>> {
    let TypeKind::Function {
        substitutions,
        method_receiver,
        ..
    } = &ty.kind
    else {
        return Ok(None);
    };
    let Some(function) =
        node_at_range(declaration_source, symbol.range).and_then(|token| token.parent())
    else {
        return Ok(None);
    };
    let Some(parameters) = function.child_by_field_name("parameters") else {
        return Ok(None);
    };
    let mut types = Vec::new();
    for (name, value) in substitutions {
        if let Some(value) = value
            && let Some(label) = resolver.type_text(from, source, value)?
        {
            types.push((name.clone(), label));
        }
    }
    let text = &declaration_source.text;
    let render = |node| syntax_text_with(node, text, &types);
    let mut labels = parameter_labels_with(parameters, text, render);
    if let Some(receiver) = method_receiver
        && let Some(receiver) = resolver.type_text(from, source, receiver)?
    {
        labels.insert(0, receiver);
    }
    let result = result_label_with(function, text, render)
        .map_or_else(String::new, |result| format!(" {result}"));
    let suffix = format!("({}){result}", labels.join(", "));
    Ok(Some((format!("func {name}{suffix}"), suffix)))
}

pub(super) fn composite_type<'w>(
    resolver: &mut Resolver<'w, '_>,
    ty: &TypeIdentity<'w>,
) -> Result<bool> {
    let Some(ty) = resolver.underlying_type(ty.clone())? else {
        return Ok(false);
    };
    composite_underlying(resolver, &ty)
}

fn composite_underlying<'w>(
    resolver: &mut Resolver<'w, '_>,
    ty: &TypeIdentity<'w>,
) -> Result<bool> {
    if ty.pointers != 0 {
        return Ok(false);
    }
    Ok(match &ty.kind {
        TypeKind::Container(container, _) => {
            !matches!(container.as_ref(), Container::Channel { .. })
        }
        TypeKind::Inline { shape, .. } => !shape.interface,
        TypeKind::Named { .. } => resolver.type_context(ty)?.is_some_and(|(_, details, _)| {
            !details.interface && details.underlying.is_none() && details.alias.is_none()
        }),
        _ => false,
    })
}

fn nested_literal_name<'w>(
    resolver: &mut Resolver<'w, '_>,
    from: &'w Package,
    source: &IndexedSource,
    ty: &TypeIdentity<'w>,
) -> Result<Option<String>> {
    if ty.pointers != 0 || !matches!(ty.kind, TypeKind::Named { .. }) {
        return Ok(None);
    }
    if !composite_type(resolver, ty)? {
        return Ok(None);
    }
    let mut label = resolver.type_text(from, source, ty)?;
    if from.import_path() != ty.package.import_path() {
        let Some(import) = source.imports.iter().find(|import| {
            resolver
                .workspace
                .resolve_import(from, &import.path)
                .is_some_and(|target| target.import_path() == ty.package.import_path())
        }) else {
            return Ok(None);
        };
        if import.alias.as_deref() == Some(".")
            && let Some(label) = &mut label
        {
            if let Some(unqualified) = label.strip_prefix(&format!("{}.", ty.package.name())) {
                *label = unqualified.to_owned();
            }
        }
    }
    Ok(label)
}

fn keywords<'a>(words: &'a [&'a str], prefix: &'a str) -> impl Iterator<Item = Candidate> + 'a {
    words.iter().filter_map(move |word| {
        let matched = match_start(prefix, word)?;
        Some(Candidate::new(*word, Kind::KEYWORD, matched, KEYWORD))
    })
}

fn labels(
    source: &Source,
    anchor: Node<'_>,
    kind: LabelKind,
    prefix: &str,
    cancelled: Option<&AtomicBool>,
) -> Result<Vec<Candidate>> {
    let mut candidates = Vec::new();
    let mut add = |statement: Node<'_>| {
        if let Some(label) = statement.child_by_field_name("label") {
            let name = node_text(label, &source.text);
            if name != "_"
                && let Some(matched) = match_name(prefix, name)
            {
                candidates.push(Candidate::new(name, Kind::REFERENCE, matched, FIELD));
            }
        }
    };
    for scope in ancestors(anchor) {
        check_optional_cancelled(cancelled)?;
        if is_function(scope) {
            break;
        }
        if kind == LabelKind::Goto
            && matches!(
                scope.kind(),
                "block" | "expression_case" | "type_case" | "default_case" | "communication_case"
            )
        {
            for list in scope
                .named_children(&mut scope.walk())
                .filter(|node| node.kind() == "statement_list")
            {
                for mut label in list.named_children(&mut list.walk()) {
                    check_optional_cancelled(cancelled)?;
                    if label.kind() != "labeled_statement" {
                        continue;
                    }
                    loop {
                        check_optional_cancelled(cancelled)?;
                        add(label);
                        if let Some(next) =
                            labeled_body(label).filter(|node| node.kind() == "labeled_statement")
                        {
                            label = next;
                        } else {
                            break;
                        }
                    }
                }
            }
        } else if kind != LabelKind::Goto
            && scope.kind() == "labeled_statement"
            && let Some(statement) = labeled_body(scope)
            && (statement.kind() == "for_statement"
                || kind == LabelKind::Break
                    && matches!(
                        statement.kind(),
                        "expression_switch_statement"
                            | "type_switch_statement"
                            | "select_statement"
                    ))
        {
            add(scope);
        }
    }
    Ok(candidates)
}

fn labeled_body(statement: Node<'_>) -> Option<Node<'_>> {
    statement
        .named_children(&mut statement.walk())
        .find(|node| !node.is_extra() && node.kind() != "label_name")
}

fn package_names(
    path: &Path,
    docs: &HashMap<PathBuf, IndexedSource>,
    prefix: &str,
    disk: &SharedDiskCache,
    cancelled: Option<&AtomicBool>,
) -> Result<Vec<Candidate>> {
    let Some(directory) = path.parent() else {
        return Ok(Vec::new());
    };
    let directory_key = path_key(directory);
    let current = path_key(path);
    let test = is_test_source(path);
    let mut names = HashSet::new();
    let acceptable = |sibling: &Path| {
        sibling != current && is_symbol_source(sibling) && (test || !is_test_source(sibling))
    };
    for (sibling, source) in docs {
        check_optional_cancelled(cancelled)?;
        if sibling.parent() == Some(&directory_key)
            && acceptable(sibling)
            && let Some(name) = package_name(source)
        {
            names.insert(name.to_owned());
        }
    }
    if let Ok(entries) = fs::read_dir(directory) {
        for entry in entries.flatten() {
            check_optional_cancelled(cancelled)?;
            let sibling = entry.path();
            let key = path_key(&sibling);
            if acceptable(&key)
                && !docs.contains_key(&key)
                && let Ok(text) = disk.read(&sibling, cancelled, None)
                && let Some(name) = declared_package(&text.text)
            {
                names.insert(name.to_owned());
            }
        }
    }
    if let Some(name) = directory.file_name().and_then(|name| name.to_str()) {
        let mut name: String = name
            .chars()
            .map(|ch| if identifier_char(ch) { ch } else { '_' })
            .collect();
        if is_keyword(&name) || name.chars().next().is_some_and(|ch| !identifier_start(ch)) {
            name.insert(0, '_');
        }
        if !name.is_empty() && name != "_" {
            names.insert(name);
        }
    }
    if test {
        let tests = names
            .iter()
            .filter(|name| !name.ends_with("_test"))
            .map(|name| format!("{name}_test"))
            .collect::<Vec<_>>();
        names.extend(tests);
    }
    names.insert("main".into());
    let mut candidates = Vec::new();
    for name in names {
        check_optional_cancelled(cancelled)?;
        let Some(matched) = match_name(prefix, &name) else {
            continue;
        };
        let priority = if name == "main" {
            37
        } else if test && name.ends_with("_test") {
            39
        } else {
            38
        };
        candidates.push(Candidate::new(name, Kind::MODULE, matched, priority));
    }
    check_optional_cancelled(cancelled)?;
    Ok(candidates)
}

fn declared_package(mut text: &str) -> Option<&str> {
    text = text.trim_start_matches('\u{feff}');
    loop {
        text = text.trim_start();
        if let Some(line) = text.strip_prefix("//") {
            text = line.split_once('\n')?.1;
        } else if let Some(block) = text.strip_prefix("/*") {
            text = block.split_once("*/")?.1;
        } else {
            break;
        }
    }
    let rest = text.strip_prefix("package")?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let rest = rest.trim_start();
    let name = &rest[..rest.find(|ch| !identifier_char(ch)).unwrap_or(rest.len())];
    name.chars()
        .next()
        .filter(|ch| identifier_start(*ch))
        .map(|_| name)
}
