use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use anyhow::Result;
use lsp_types::Position;
use tree_sitter::Node;

use super::is_package_type_declaration;
use crate::scope::{lexical_binding_cancellable, receiver_type_parameters};
use crate::semantic::resolver::{
    MAX_TYPE_DEPTH, Resolver, Substitutions, TypeIdentity, TypeKind, materialize_type_cancellable,
};
use crate::semantic::source::{Source, is_type_declaration, node_text};
use crate::symbols::{
    self, GenericParameter, TypeRef, TypeRefKind, only_named_child, unparenthesized_type,
};
use crate::workspace::Package;

pub(super) struct ImplementationScope<'w> {
    file: PathBuf,
    pub(super) parameters: Vec<ImplementationParameter<'w>>,
    embeddings: HashMap<Position, HashMap<String, Option<TypeIdentity<'w>>>>,
}

pub(super) struct ImplementationParameter<'w> {
    pub(super) declaration: GenericParameter,
    pub(super) file: PathBuf,
    pub(super) substitutions: Arc<Substitutions<'w>>,
}

struct ScopedTypes<'w> {
    scope: ImplementationScope<'w>,
    parameter_indices: HashMap<Position, usize>,
    types: HashMap<Position, Option<TypeIdentity<'w>>>,
    signature_aliases: HashMap<Position, Option<TypeIdentity<'w>>>,
}

impl<'w> ImplementationScope<'w> {
    pub(super) fn embedded_type(
        &self,
        owner: &TypeIdentity<'w>,
        reference: &TypeRef,
    ) -> Option<Option<TypeIdentity<'w>>> {
        let TypeKind::Inline { file, shape, .. } = &owner.kind else {
            return None;
        };
        let TypeRefKind::Named(named) = &reference.kind else {
            return None;
        };
        if file != &self.file || named.qualifier.is_some() {
            return None;
        }
        self.embeddings
            .get(&shape.origin.start)?
            .get(&named.name)
            .cloned()
    }
}

impl<'w> Resolver<'w, '_> {
    pub(super) fn implementation_scoped_type(
        &mut self,
        package: &'w Package,
        source: &Source,
        node: Node<'_>,
        scope: &mut Option<ImplementationScope<'w>>,
    ) -> Result<Option<TypeIdentity<'w>>> {
        let mut context = ScopedTypes {
            scope: ImplementationScope {
                file: source.path.clone(),
                parameters: Vec::new(),
                embeddings: HashMap::new(),
            },
            parameter_indices: HashMap::new(),
            types: HashMap::new(),
            signature_aliases: HashMap::new(),
        };
        let owner = self.scoped_implementation_type(package, source, node, &mut context, 0)?;
        *scope = Some(context.scope);
        Ok(owner)
    }

    fn scoped_implementation_type(
        &mut self,
        package: &'w Package,
        source: &Source,
        node: Node<'_>,
        context: &mut ScopedTypes<'w>,
        depth: usize,
    ) -> Result<Option<TypeIdentity<'w>>> {
        self.check_cancelled()?;
        if depth >= MAX_TYPE_DEPTH {
            return Ok(None);
        }
        let Some(node) = unparenthesized_type(node) else {
            return Ok(None);
        };
        let key = source.range(node).start;
        if let Some(ty) = context.types.get(&key) {
            return Ok(ty.clone());
        }
        // An in-progress declaration also stops recursive local alias chains.
        context.types.insert(key, None);
        let cancelled = self.indexes.cancelled;
        let Some(reference) = symbols::type_ref_with_local_results(
            node,
            &source.text,
            &|node| source.range(node),
            cancelled,
        ) else {
            return Ok(None);
        };
        let owner = if let TypeRefKind::Named(named) = &reference.kind
            && named.qualifier.is_none()
            && let Some(binding) = lexical_type_binding(node, &named.name, source, cancelled)
        {
            match binding {
                Some(ty) if reference.pointers == 0 && named.arguments.is_empty() => {
                    self.scoped_implementation_type(package, source, ty, context, depth + 1)?
                }
                _ => None,
            }
        } else {
            let substitutions =
                self.scoped_signature_substitutions(package, source, node, context, depth)?;
            let owner = materialize_type_cancellable(
                self.workspace,
                package,
                &source.path,
                &source.imports,
                reference,
                &substitutions,
                cancelled,
            );
            if node.kind() == "interface_type" {
                self.capture_implementation_embeddings(package, source, node, context, depth)?;
            }
            owner
        };
        context.types.insert(key, owner.clone());
        Ok(owner)
    }

    fn scoped_signature_substitutions(
        &mut self,
        package: &'w Package,
        source: &Source,
        ty: Node<'_>,
        context: &mut ScopedTypes<'w>,
        depth: usize,
    ) -> Result<Substitutions<'w>> {
        let mut substitutions =
            self.scoped_implementation_parameters(package, source, ty, context)?;
        let mut checked = HashSet::new();
        let mut nodes = vec![ty];
        while let Some(node) = nodes.pop() {
            self.check_cancelled()?;
            nodes.extend(
                node.named_children(&mut node.walk())
                    .filter(|node| !node.is_extra()),
            );
            if node.kind() != "type_identifier"
                || node
                    .parent()
                    .is_some_and(|parent| parent.kind() == "qualified_type")
            {
                continue;
            }
            let name = node_text(node, &source.text);
            if !checked.insert(name) || substitutions.iter().any(|(parameter, _)| parameter == name)
            {
                continue;
            }
            let Some(binding) = lexical_type_binding(node, name, source, self.indexes.cancelled)
            else {
                continue;
            };
            // A local defined type has its own identity and cannot be
            // denoted by a package-level method's signature.
            let alias = binding.filter(|node| {
                node.parent().is_some_and(|owner| {
                    owner.kind() == "type_alias"
                        && owner.child_by_field_name("type_parameters").is_none()
                })
            });
            let value = match alias {
                Some(alias) => {
                    self.scoped_signature_alias(package, source, alias, context, depth + 1)?
                }
                None => None,
            };
            substitutions.push((name.to_owned(), value));
        }
        Ok(substitutions)
    }

    fn scoped_signature_alias(
        &mut self,
        package: &'w Package,
        source: &Source,
        alias: Node<'_>,
        context: &mut ScopedTypes<'w>,
        depth: usize,
    ) -> Result<Option<TypeIdentity<'w>>> {
        if depth >= MAX_TYPE_DEPTH {
            return Ok(None);
        }
        let key = source.range(alias).start;
        if let Some(value) = context.signature_aliases.get(&key) {
            return Ok(value.clone());
        }
        context.signature_aliases.insert(key, None);
        let cancelled = self.indexes.cancelled;
        let reference = symbols::type_ref_with_local_results(
            alias,
            &source.text,
            &|node| source.range(node),
            cancelled,
        );
        let substitutions =
            self.scoped_signature_substitutions(package, source, alias, context, depth)?;
        let value = reference.and_then(|reference| {
            materialize_type_cancellable(
                self.workspace,
                package,
                &source.path,
                &source.imports,
                reference,
                &substitutions,
                cancelled,
            )
        });
        context.signature_aliases.insert(key, value.clone());
        Ok(value)
    }

    fn capture_implementation_embeddings(
        &mut self,
        package: &'w Package,
        source: &Source,
        interface: Node<'_>,
        context: &mut ScopedTypes<'w>,
        depth: usize,
    ) -> Result<()> {
        if depth >= MAX_TYPE_DEPTH {
            return Ok(());
        }
        let position = source.range(interface).start;
        for element in interface
            .named_children(&mut interface.walk())
            .filter(|node| node.kind() == "type_elem")
        {
            self.check_cancelled()?;
            let Some(node) = only_named_child(element).and_then(unparenthesized_type) else {
                continue;
            };
            if node.kind() == "interface_type" {
                self.capture_implementation_embeddings(package, source, node, context, depth + 1)?;
                continue;
            }
            let name = if node.kind() == "generic_type" {
                node.child_by_field_name("type")
            } else {
                Some(node)
            };
            let Some(name) = name.filter(|name| name.kind() == "type_identifier") else {
                continue;
            };
            let name = node_text(name, &source.text);
            if lexical_type_binding(node, name, source, self.indexes.cancelled).is_some() {
                let ty =
                    self.scoped_implementation_type(package, source, node, context, depth + 1)?;
                context
                    .scope
                    .embeddings
                    .entry(position)
                    .or_default()
                    .insert(name.to_owned(), ty);
            }
        }
        Ok(())
    }

    fn scoped_implementation_parameters(
        &mut self,
        package: &'w Package,
        source: &Source,
        node: Node<'_>,
        context: &mut ScopedTypes<'w>,
    ) -> Result<Substitutions<'w>> {
        let cancelled = self.indexes.cancelled;
        let mut substitutions = Vec::new();
        for scope in std::iter::successors(node.parent(), |node| node.parent()) {
            let (file, declarations) = if scope.kind() == "method_declaration"
                && let Some((receiver, arguments)) = receiver_type_parameters(scope)
                && let Some((file, details)) =
                    self.type_info(package, node_text(receiver, &source.text))?
            {
                // A method can rename its receiver's parameters. Constraints
                // still use the original names and imports of the receiver type.
                let declarations = arguments
                    .named_children(&mut arguments.walk())
                    .filter(|arg| arg.kind() == "type_elem")
                    .zip(details.parameters)
                    .filter_map(|(arg, declaration)| {
                        let name = only_named_child(arg)?;
                        Some((
                            node_text(name, &source.text).to_owned(),
                            source.range(name),
                            declaration,
                        ))
                    })
                    .collect::<Vec<_>>();
                (file, declarations)
            } else {
                let declarations = symbols::type_parameters(
                    scope,
                    &source.text,
                    &|name| source.range(name),
                    cancelled,
                )
                .into_iter()
                .map(|declaration| {
                    (
                        declaration.name.clone(),
                        declaration.name_range,
                        declaration,
                    )
                })
                .collect();
                (source.path.clone(), declarations)
            };
            if declarations.is_empty() {
                continue;
            }
            let mut group = Vec::new();
            let start = context.scope.parameters.len();
            for (name, range, declaration) in declarations {
                let index = *context
                    .parameter_indices
                    .entry(range.start)
                    .or_insert_with(|| {
                        let index = context.scope.parameters.len();
                        context.scope.parameters.push(ImplementationParameter {
                            declaration: declaration.clone(),
                            file: file.clone(),
                            substitutions: Arc::default(),
                        });
                        index
                    });
                let ty = Some(TypeIdentity::new(package, TypeKind::Parameter(index), 0));
                group.push((declaration.name, ty.clone()));
                if lexical_binding_cancellable(node, &name, &source.text, cancelled)
                    .is_some_and(|binding| source.range(binding.name) == range)
                {
                    substitutions.push((name, ty));
                }
            }
            let group = Arc::new(group);
            for parameter in &mut context.scope.parameters[start..] {
                parameter.substitutions = group.clone();
            }
        }
        Ok(substitutions)
    }
}

// Package-level bindings keep their named identity. A local non-type can
// shadow an otherwise valid package-level type, so distinguish it from a miss.
fn lexical_type_binding<'a>(
    node: Node<'a>,
    name: &str,
    source: &Source,
    cancelled: Option<&AtomicBool>,
) -> Option<Option<Node<'a>>> {
    let binding = lexical_binding_cancellable(node, name, &source.text, cancelled)?;
    let owner = binding.name.parent()?;
    if is_type_declaration(owner) && is_package_type_declaration(owner) {
        return None;
    }
    Some(binding.explicit_type.filter(|_| is_type_declaration(owner)))
}
