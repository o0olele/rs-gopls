use std::ops::Range as Bytes;
use std::sync::atomic::AtomicBool;

use anyhow::Result;
use lsp_types::Range;
use tree_sitter::Node;

use super::{
    DiagnosticCode, DiagnosticItem, DiagnosticSeverity, DocumentSnapshot, checkpoint, node_text,
};
use crate::symbols::package_identifier;

pub(super) mod lists;

pub(in crate::semantic) fn has_reliable_declarations(
    root: Node<'_>,
    cancelled: Option<&AtomicBool>,
) -> Result<bool> {
    if !root.has_error() {
        return Ok(true);
    }
    if root.is_error() {
        return Ok(false);
    }
    for decl in root.children(&mut root.walk()) {
        checkpoint(cancelled)?;
        if !decl.has_error() {
            continue;
        }
        let Some(body) = decl
            .child_by_field_name("body")
            .filter(|_| matches!(decl.kind(), "function_declaration" | "method_declaration"))
        else {
            return Ok(false);
        };
        let brace = |node: Option<Node<'_>>, kind| {
            node.is_some_and(|node| !node.is_missing() && node.kind() == kind)
        };
        if !brace(body.child(0), "{")
            || !brace(body.child(body.child_count().saturating_sub(1)), "}")
            || decl
                .children(&mut decl.walk())
                .any(|part| part != body && part.has_error())
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn is_file_declaration(kind: &str) -> bool {
    matches!(
        kind,
        "function_declaration"
            | "method_declaration"
            | "type_declaration"
            | "var_declaration"
            | "const_declaration"
    )
}

pub(in crate::semantic) fn has_reliable_package_scope(
    root: Node<'_>,
    cancelled: Option<&AtomicBool>,
) -> Result<bool> {
    if !has_reliable_declarations(root, cancelled)? {
        return Ok(false);
    }
    let mut seen_package = false;
    let mut seen_declaration = false;
    for node in root
        .named_children(&mut root.walk())
        .filter(|node| !node.is_extra())
    {
        checkpoint(cancelled)?;
        match node.kind() {
            "package_clause" if !seen_package => seen_package = true,
            "import_declaration" if seen_package && !seen_declaration => {}
            kind if seen_package && is_file_declaration(kind) => seen_declaration = true,
            // The grammar also accepts snippets with statements at file scope.
            _ => return Ok(false),
        }
    }
    Ok(seen_package)
}

// Only parser errors can corroborate a parse failure from the on-disk package graph.
pub(super) struct SyntaxDiagnostics {
    structure: Vec<DiagnosticItem>,
    pub(super) parser: Vec<DiagnosticItem>,
}

impl SyntaxDiagnostics {
    pub(super) fn into_items(mut self) -> Vec<DiagnosticItem> {
        if self.structure.is_empty() {
            return self.parser;
        }
        self.structure.extend(self.parser);
        self.structure
    }
}

fn syntax_error(
    document: &DocumentSnapshot<'_>,
    bytes: Bytes<usize>,
    message: impl Into<String>,
) -> DiagnosticItem {
    DiagnosticItem::new(
        DiagnosticCode::SyntaxError,
        DiagnosticSeverity::Error,
        visible_range(document, bytes),
        message,
    )
}

fn first_token<'t>(mut node: Node<'t>, cancelled: Option<&AtomicBool>) -> Result<Option<Node<'t>>> {
    while !node.is_missing() && !node.is_error() {
        checkpoint(cancelled)?;
        let Some(child) = node.child(0) else {
            return Ok(Some(node));
        };
        node = child;
    }
    Ok(None)
}

fn file_structure<'t>(
    root: Node<'t>,
    document: &DocumentSnapshot<'_>,
    cancelled: Option<&AtomicBool>,
) -> Result<(Vec<DiagnosticItem>, Option<Node<'t>>)> {
    let mut items = Vec::new();
    let mut recovered_header = None;
    if root.kind() != "source_file" {
        return Ok((items, None));
    }
    let mut at_start = true;
    let mut seen_package = false;
    let mut seen_declaration = false;
    for mut node in root.named_children(&mut root.walk()) {
        checkpoint(cancelled)?;
        // Without a final newline the grammar can wrap a complete leading
        // declaration (e.g. `var x int`) in ERROR. Diagnose its keyword once.
        if at_start
            && node.is_error()
            && node.child_count() == 1
            && let Some(decl) = node.child(0)
            && is_file_declaration(decl.kind())
            && !decl.has_error()
        {
            recovered_header = Some(node);
            node = decl;
        }
        // ERROR is itself extra. A damaged header must not look like an empty
        // file or make the next recovered declaration a missing-package error.
        if node.is_error() || node.is_missing() {
            at_start = false;
            continue;
        }
        if node.is_extra() {
            continue;
        }
        if at_start
            && node.kind() != "package_clause"
            && let Some(token) = first_token(node, cancelled)?
        {
            let found = node_text(token, document.text())
                .chars()
                .take(36)
                .collect::<String>();
            items.push(syntax_error(
                document,
                token.byte_range(),
                format!("Expected 'package', found '{found}'"),
            ));
        }
        at_start = false;
        match node.kind() {
            "package_clause" => {
                let Some(name) = package_identifier(node) else {
                    continue;
                };
                if seen_package {
                    items.push(syntax_error(
                        document,
                        node.byte_range(),
                        "Expected declaration, found 'package'",
                    ));
                }
                seen_package = true;
                if node_text(name, document.text()) == "_" {
                    items.push(syntax_error(
                        document,
                        name.byte_range(),
                        "Invalid package name",
                    ));
                }
            }
            "import_declaration" if seen_declaration => {
                if let Some(keyword) = node
                    .child(0)
                    .filter(|n| n.kind() == "import" && !n.is_missing())
                {
                    items.push(syntax_error(
                        document,
                        keyword.byte_range(),
                        "Imports must appear before other declarations",
                    ));
                }
            }
            kind if is_file_declaration(kind) => seen_declaration = true,
            _ => {}
        }
    }
    if at_start && !root.has_error() {
        items.push(syntax_error(
            document,
            0..0,
            "Expected 'package', found 'EOF'",
        ));
    }
    Ok((items, recovered_header))
}

pub(super) fn collect_syntax_diagnostics(
    document: &DocumentSnapshot<'_>,
    cancelled: Option<&AtomicBool>,
) -> Result<SyntaxDiagnostics> {
    let root = document.root_node();
    let (mut structure, recovered_header) = file_structure(root, document, cancelled)?;
    lists::collect(document, &mut structure, cancelled, |_| {})?;
    if !root.has_error() {
        return Ok(SyntaxDiagnostics {
            structure,
            parser: Vec::new(),
        });
    }
    let mut errors: Vec<(Bytes<usize>, String)> = Vec::new();
    let mut pending = vec![(root, "")];
    while let Some((node, parent_kind)) = pending.pop() {
        checkpoint(cancelled)?;
        if Some(node) == recovered_header {
            continue;
        }
        let before = pending.len();
        for (i, child) in node.children(&mut node.walk()).enumerate() {
            if i & 255 == 0 {
                checkpoint(cancelled)?;
            }
            if child.has_error() {
                pending.push((child, node.kind()));
            }
        }
        pending[before..].reverse();
        if before != pending.len() || !(node.is_error() || node.is_missing()) {
            continue;
        }
        let (bytes, message) = if node.is_missing() {
            (
                node.byte_range(),
                match node.kind() {
                    "identifier" if parent_kind == "package_clause" => {
                        "Missing package name".into()
                    }
                    "identifier" => "Expected an identifier or expression".into(),
                    token => format!("Missing {token:?}"),
                },
            )
        } else {
            unexpected(node, document.text(), cancelled)?
        };
        if let Some((last, _)) = errors.last_mut()
            && bytes.start >= last.start
            && (bytes.start <= last.end
                || document.text()[last.end..bytes.start]
                    .bytes()
                    .all(|b| matches!(b, b' ' | b'\t')))
        {
            last.end = last.end.max(bytes.end);
        } else {
            errors.push((bytes, message));
        }
    }
    let parser = errors
        .into_iter()
        .map(|(bytes, message)| syntax_error(document, bytes, message))
        .collect();
    Ok(SyntaxDiagnostics { structure, parser })
}

fn unexpected(
    node: Node<'_>,
    text: &str,
    cancelled: Option<&AtomicBool>,
) -> Result<(Bytes<usize>, String)> {
    let mut closers = Vec::new();
    for (i, child) in node.children(&mut node.walk()).enumerate() {
        if i & 255 == 0 {
            checkpoint(cancelled)?;
        }
        match child.kind() {
            "(" => closers.push(")"),
            "[" => closers.push("]"),
            "{" => closers.push("}"),
            token @ (")" | "]" | "}") if closers.pop() != Some(token) => {
                return Ok((
                    child.byte_range(),
                    format!("Unexpected {token:?}, expected an expression or declaration"),
                ));
            }
            _ => {}
        }
    }
    if let Some(token) = closers.last() {
        let end = node.start_byte() + text[node.byte_range()].trim_end().len();
        return Ok((end..end, format!("Missing {token:?}")));
    }
    let fragment = text[node.byte_range()]
        .trim()
        .chars()
        .take(36)
        .collect::<String>();
    Ok((
        node.byte_range(),
        format!("Unexpected Go syntax near {fragment:?}"),
    ))
}

pub(super) fn visible_range(document: &DocumentSnapshot<'_>, bytes: Bytes<usize>) -> Range {
    let text = document.text();
    let start = text.floor_char_boundary(bytes.start.min(text.len()));
    let end = text.ceil_char_boundary(bytes.end.min(text.len()));
    if end > start {
        let trimmed = text[start..end].trim_end_matches(['\r', '\n']);
        if !trimmed.is_empty() {
            return document.byte_range(start..start + trimmed.len());
        }
    }
    if let Some(ch) = text[start..]
        .chars()
        .next()
        .filter(|ch| !matches!(ch, '\r' | '\n'))
    {
        return document.byte_range(start..start + ch.len_utf8());
    }
    let prefix = text[..start].trim_end_matches(['\r', '\n']);
    if let Some((offset, _)) = prefix.char_indices().next_back() {
        return document.byte_range(offset..prefix.len());
    }
    let newline = text[start..].starts_with("\r\n");
    document.byte_range(start..(start + if newline { 2 } else { 1 }).min(text.len()))
}
