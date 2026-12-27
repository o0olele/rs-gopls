use std::ops::Range as Bytes;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, OnceLock};

use anyhow::Result;
use sha2::{Digest, Sha256};
use tree_sitter::Node;

use crate::semantic::diagnostics::{has_reliable_declarations, has_reliable_package_scope};
use crate::semantic::index::{DeclarationSummary, FileIndex, IndexedSource};
use crate::semantic::resolver::untyped_default;
use crate::semantic::source::{DiagnosticImport, EditorNames, Import, check_cancelled};
use crate::symbols::{WorkspaceSymbolProjection, collect_workspace_symbol_projection};
use crate::telemetry::DeclarationWeights;

/// File declarations for the exact disk content or overlay syntax revision.
/// Offsets refer to that input, including when function interiors were elided.
pub(in crate::semantic) struct DeclarationCore {
    pub(in crate::semantic) index: Arc<FileIndex>,
    pub(in crate::semantic) summary: Option<Arc<DeclarationSummary>>,
    pub(in crate::semantic) scalar_elided: bool,
    pub(in crate::semantic) reliable_declarations: bool,
    pub(in crate::semantic) reliable_package_scope: bool,
    pub(in crate::semantic) editor_names: Arc<EditorNames>,
    pub(in crate::semantic) diagnostic_imports: Arc<[DiagnosticImport]>,
    pub(in crate::semantic) workspace_symbols: Option<Arc<WorkspaceSymbolProjection>>,
    pub(super) source_digest: OnceLock<[u8; 32]>,
    pub(super) initializers: Box<[InitStub]>,
    pub(super) cache_weight: usize,
}

pub(in crate::semantic) type SharedDeclarations = DeclarationCore;

pub(in crate::semantic) struct InitStub {
    pub(in crate::semantic) expression: Bytes<usize>,
    pub(in crate::semantic) untyped_default: Option<&'static str>,
}

pub(super) const ARC_HEADER: usize = 2 * size_of::<usize>();

impl DeclarationCore {
    pub(in crate::semantic) fn collect(
        source: &IndexedSource,
        cancelled: &AtomicBool,
    ) -> Result<Self> {
        let scalar_elided = !source.scalar_holes().is_empty();
        // The declaration flight already has the same elided tree that a cold
        // workspace symbol search would parse again for shared presentation.
        let workspace_symbols = (scalar_elided && source.document_version.is_none())
            .then(|| {
                collect_workspace_symbol_projection(&source.tree, &source.text, cancelled, |at| {
                    source.lines.position(&source.text, at)
                })
                .map(Arc::new)
            })
            .transpose()?;
        let index = source.declaration_index(cancelled)?;
        let root = source.tree.root_node();
        let reliable_declarations = has_reliable_declarations(root, Some(cancelled))?;
        let reliable_package_scope =
            reliable_declarations && has_reliable_package_scope(root, Some(cancelled))?;
        let mut initializers = Vec::new();
        collect_initializers(root, cancelled, &mut initializers)?;
        let summary = source.declaration_summary().cloned();
        check_cancelled(cancelled)?;
        let mut declarations = Self {
            index,
            summary,
            scalar_elided,
            reliable_declarations,
            reliable_package_scope,
            editor_names: source.editor_names.clone(),
            diagnostic_imports: source.diagnostic_imports.clone(),
            workspace_symbols,
            source_digest: OnceLock::new(),
            initializers: initializers.into_boxed_slice(),
            cache_weight: 0,
        };
        declarations.cache_weight = declarations.measure();
        check_cancelled(cancelled)?;
        Ok(declarations)
    }

    pub(in crate::semantic) fn initializer(&self, expression: &Bytes<usize>) -> Option<&InitStub> {
        let index = self
            .initializers
            .binary_search_by_key(&expression.start, |stub| stub.expression.start)
            .ok()?;
        self.initializers
            .get(index)
            .filter(|stub| stub.expression == *expression)
    }

    pub(in crate::semantic) fn cache_weight(&self) -> usize {
        self.cache_weight
    }

    pub(in crate::semantic) fn source_digest(&self, text: &str) -> [u8; 32] {
        *self
            .source_digest
            .get_or_init(|| Sha256::digest(text.as_bytes()).into())
    }

    pub(super) fn measure(&self) -> usize {
        let weights = self.weights();
        weights.index + weights.remaining
    }

    pub(in crate::semantic) fn weights(&self) -> DeclarationWeights {
        let symbols = self.index.symbols.heap_weight();
        let completion_metadata = self.index.completion.heap_weight();
        let export_names = self.index.export_names.as_ref().map_or(0, |names| {
            ARC_HEADER + size_of_val(names.as_ref()) + names.heap_weight()
        });
        let other_index = size_of::<FileIndex>()
            + ARC_HEADER
            + self.index.package_name.as_ref().map_or(0, String::capacity)
            + self
                .index
                .package_selection
                .as_ref()
                .map_or(0, |selection| selection.heap_weight())
            + import_weight(&self.index.imports);
        let remaining = size_of::<Self>()
            + ARC_HEADER
            + self.summary.as_ref().map_or(0, |summary| {
                ARC_HEADER + size_of::<DeclarationSummary>() + summary.heap_weight()
            })
            + self.editor_names.cache_weight()
            + diagnostic_import_weight(&self.diagnostic_imports)
            + self.workspace_symbols.as_ref().map_or(0, |projection| {
                ARC_HEADER + size_of::<WorkspaceSymbolProjection>() + projection.heap_weight()
            })
            + size_of_val(self.initializers.as_ref());
        DeclarationWeights {
            index: symbols + completion_metadata + export_names + other_index,
            symbols,
            completion_metadata,
            export_names,
            other_index,
            remaining,
        }
    }
}

fn collect_initializers(
    declaration: Node<'_>,
    cancelled: &AtomicBool,
    initializers: &mut Vec<InitStub>,
) -> Result<()> {
    check_cancelled(cancelled)?;
    match declaration.kind() {
        "source_file" | "var_declaration" | "var_spec_list" | "const_declaration" => {
            for child in declaration.named_children(&mut declaration.walk()) {
                collect_initializers(child, cancelled, initializers)?;
            }
        }
        "var_spec" | "const_spec" => {
            if let Some(list) = declaration.child_by_field_name("value") {
                for expression in list
                    .named_children(&mut list.walk())
                    .filter(|node| !node.is_extra() && !node.is_missing())
                {
                    check_cancelled(cancelled)?;
                    initializers.push(InitStub {
                        expression: expression.byte_range(),
                        untyped_default: untyped_default(expression),
                    });
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn import_weight(imports: &[Import]) -> usize {
    ARC_HEADER
        + size_of_val(imports)
        + imports
            .iter()
            .map(|import| {
                import.path.capacity() + import.alias.as_ref().map_or(0, String::capacity)
            })
            .sum::<usize>()
}

fn diagnostic_import_weight(imports: &[DiagnosticImport]) -> usize {
    ARC_HEADER
        + size_of_val(imports)
        + imports
            .iter()
            .map(|import| {
                [&import.alias, &import.path, &import.decoded_path]
                    .into_iter()
                    .flatten()
                    .map(String::capacity)
                    .sum::<usize>()
            })
            .sum::<usize>()
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use lsp_types::{CompletionItemKind, Position, Range};
    use tree_sitter::Parser;

    use super::super::presentation::SharedPresentation;
    use super::*;
    use crate::semantic::completion::{render::describe, sdk_names::scan_function_bodies};
    use crate::semantic::source::Source;
    use crate::symbols::SymbolKind;

    #[test]
    fn elided_projection_preserves_docs_signature_and_initializer_ranges() {
        let text = concat!(
            "package sample\n",
            "// Transform returns its first argument.\n",
            "// Deprecated: use Convert.\n",
            "func Transform[A any](first A, rest ...A) (A, error) {\n",
            "    ignored := 42\n",
            "    _ = ignored\n",
            "    return first, nil\n",
            "}\n",
            "const (\n",
            "    // Count is a documented constant.\n",
            "    Count = 5 // inline documentation\n",
            ")\n",
            "type Envelope struct { Left, Right struct { Nested string } }\n",
            "type Filter interface { io.Reader; Keep() bool }\n",
            "var Inline interface { InlineMethod(left, right int) (result string) }\n",
            "var Repeat, Repeat int\n",
            "var First, Second = (\"🙂\"), -2; var Tail int\n",
        );
        let path = Path::new("sample.go");
        let cancelled = AtomicBool::new(false);
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_go::LANGUAGE.into())
            .unwrap();
        let full = Source::parse(&mut parser, PathBuf::from(path), text.to_owned(), None).unwrap();
        let full_source = IndexedSource::new(full, None);
        let full = SharedDeclarations::collect(&full_source, &cancelled).unwrap();
        let full_display = SharedPresentation::collect(&full_source, &cancelled).unwrap();
        let bodies = scan_function_bodies(text).unwrap();
        assert_eq!(bodies.len(), 1);
        let elided = Source::try_parse_dependency_declarations(
            &mut parser,
            path,
            Arc::new(text.to_owned()),
            &bodies,
            &cancelled,
            Default::default(),
        )
        .unwrap()
        .unwrap();
        let elided_source = IndexedSource::new(elided, None);
        let elided = SharedDeclarations::collect(&elided_source, &cancelled).unwrap();
        let elided_display = SharedPresentation::collect(&elided_source, &cancelled).unwrap();
        assert!(elided.reliable_declarations && elided.reliable_package_scope);
        assert_eq!(elided.summary, full.summary);
        assert_eq!(
            elided_display.workspace_symbols,
            full_display.workspace_symbols
        );
        let nested = elided_display
            .workspace_symbols
            .entries
            .iter()
            .find(|entry| elided_display.workspace_symbols.name(entry.name) == "Nested")
            .unwrap();
        assert_eq!(
            nested
                .owner
                .map(|owner| elided_display.workspace_symbols.name(owner)),
            Some("Envelope")
        );
        let outline = crate::symbols::collect_diagnostic_outline(
            &elided_source.tree,
            &elided_source.text,
            Some(&cancelled),
        )
        .unwrap();
        let envelope = outline
            .declarations
            .iter()
            .find(|entry| entry.name == "Envelope")
            .unwrap();
        assert_eq!(&*envelope.direct_fields, &["Left", "Right"]);
        assert_eq!(&text[envelope.selection_range.clone()], "Envelope");
        let repeated: Vec<_> = outline
            .declarations
            .iter()
            .filter(|entry| entry.name == "Repeat")
            .collect();
        assert_eq!(repeated.len(), 2);
        assert!(repeated[0].selection_range.end < repeated[1].selection_range.start);
        assert!(
            repeated
                .iter()
                .all(|entry| &text[entry.selection_range.clone()] == "Repeat")
        );

        let projected = |name, default_kind| {
            let (elided_symbol, full_symbol) = (
                elided.index.symbols.declaration(name).unwrap(),
                full.index.symbols.declaration(name).unwrap(),
            );
            assert_eq!(elided_symbol.range, full_symbol.range);
            let stored = &elided_display.presentation[&elided_symbol.range];
            let full_entry = &full_display.presentation[&full_symbol.range];
            let actual = elided
                .index
                .completion_description(elided_symbol.range, name, default_kind, true)
                .unwrap();
            let expected = describe(&full_source, full_symbol.range, name, default_kind, true);
            assert_eq!(actual.kind, expected.kind);
            assert_eq!(actual.detail, expected.detail);
            assert_eq!(actual.label_suffix, expected.label_suffix);
            assert_eq!(actual.deprecated, expected.deprecated);
            assert_eq!(actual.has_parameters, expected.has_parameters);
            assert_eq!(stored.documentation, full_entry.documentation);
            assert_eq!(stored.hover(), full_entry.hover());
            (stored, actual)
        };
        let (_, description) = projected("Transform", CompletionItemKind::FUNCTION);
        let SymbolKind::Function(signature) =
            &elided.index.symbols.declaration("Transform").unwrap().kind
        else {
            panic!("expected a function");
        };
        assert!(signature.variadic);
        assert_eq!(
            description.detail.as_deref(),
            Some("func Transform[A any](first A, rest ...A) (A, error)")
        );
        assert_eq!(
            description.label_suffix.as_deref(),
            Some("(first A, rest ...A)")
        );
        assert!(description.deprecated && description.has_parameters);
        let (constant, description) = projected("Count", CompletionItemKind::VARIABLE);
        assert_eq!(description.kind, CompletionItemKind::CONSTANT);
        assert_eq!(
            constant.documentation.as_deref(),
            Some("Count is a documented constant.\n\ninline documentation")
        );
        for (name, kind, expected_detail) in [
            ("Nested", CompletionItemKind::FIELD, "field Nested string"),
            (
                "InlineMethod",
                CompletionItemKind::METHOD,
                "func InlineMethod(left int, right int) (result string)",
            ),
        ] {
            let start = text.find(name).unwrap();
            let range = Range::new(
                full_source.lines.position(text, start),
                full_source.lines.position(text, start + name.len()),
            );
            let actual = elided
                .index
                .completion_description(range, name, kind, true)
                .unwrap();
            let expected = describe(&full_source, range, name, kind, true);
            assert_eq!(actual.detail, expected.detail);
            assert_eq!(actual.detail.as_deref(), Some(expected_detail));
            assert_eq!(actual.label_suffix, expected.label_suffix);
            assert_eq!(actual.has_parameters, expected.has_parameters);
        }

        for (expression, default_type) in [("(\"🙂\")", "string"), ("-2", "int"), ("5", "int")] {
            let start = text.find(expression).unwrap();
            let bytes = start..start + expression.len();
            let stub = elided.initializer(&bytes).unwrap();
            assert_eq!(stub.expression, bytes);
            assert_eq!(stub.untyped_default, Some(default_type));
        }
        let body_local = text.find("42").unwrap();
        assert!(elided.initializer(&(body_local..body_local + 2)).is_none());
        let tail = elided.index.symbols.declaration("Tail").unwrap();
        let last_line = text.lines().last().unwrap();
        let tail_column = last_line[..last_line.find("Tail").unwrap()]
            .encode_utf16()
            .count();
        let tail_line = text.lines().count() - 1;
        assert_eq!(
            tail.range.start,
            Position::new(tail_line as u32, tail_column as u32)
        );
    }
}
