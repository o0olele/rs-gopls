use std::collections::{HashMap, HashSet, hash_map::Entry};
use std::path::{Path, PathBuf};
use std::sync::{Arc, atomic::AtomicBool};

use anyhow::Result;
use lsp_types::{
    CompletionItem, CompletionItemKind, CompletionItemLabelDetails, CompletionItemTag,
    CompletionList, CompletionResponse, CompletionTextEdit, Documentation, InsertReplaceEdit,
    InsertTextFormat, MarkupContent, MarkupKind, Position, Range, TextEdit, Uri,
};
use serde::{Deserialize, Serialize};
use tree_sitter::Node;

use crate::protocol::path_uri;
use crate::semantic::{
    actions::{ImportEditError, ImportOperation, import_edits_cancellable},
    index::CompletionRead,
    presentation::{documentation, function_signature, syntax_text},
    snapshot::{DocumentSnapshot, EngineSnapshot},
    source::{Source, check_optional_cancelled, node_at_range},
};
use crate::workspace::path_key;

use super::cursor::{Edit, ancestors, identifier_char, identifier_start, is_keyword};
use super::ranking::{Candidate, Insert, compare_candidates, rank};
use super::{CompletionClientCapabilities, StaleCompletion, stale_presentation};

pub(in crate::semantic) use crate::semantic::index::SourceRev;

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Target {
    pub(super) file: PathBuf,
    pub(super) range: Range,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) revision: Option<SourceRev>,
}

impl SourceRev {
    pub(super) fn document(document: &DocumentSnapshot<'_>) -> Option<Self> {
        Self::overlay(document.indexed()).or_else(|| {
            document
                .read_ticket()
                .map(|ticket| Self::Disk(ticket.source_revision()))
        })
    }
}

impl Target {
    pub(super) fn key(&self) -> (&Path, u32, u32) {
        (
            &self.file,
            self.range.start.line,
            self.range.start.character,
        )
    }
}

#[derive(Clone, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub(super) struct PendingImport {
    pub(super) path: String,
    pub(super) alias: Option<String>,
}

#[derive(Deserialize, Serialize)]
pub(super) struct ItemData {
    pub(super) uri: Uri,
    pub(super) document_version: Option<i32>,
    pub(super) document_fingerprint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) document_revision: Option<SourceRev>,
    pub(super) graph_generation: Option<u64>,
    pub(super) target: Option<Target>,
    pub(super) detail: Option<String>,
    pub(super) pending_import: Option<PendingImport>,
}

#[derive(Clone)]
pub(in crate::semantic) struct Description {
    pub(in crate::semantic) kind: CompletionItemKind,
    pub(in crate::semantic) detail: Option<String>,
    pub(in crate::semantic) label_suffix: Option<String>,
    pub(in crate::semantic) deprecated: bool,
    pub(in crate::semantic) has_parameters: bool,
}

impl Description {
    pub(super) fn without_detail(kind: CompletionItemKind) -> Self {
        Self {
            kind,
            detail: None,
            label_suffix: None,
            deprecated: false,
            has_parameters: false,
        }
    }
}

pub(in crate::semantic) fn describe_with_docs(
    source: &Source,
    range: Range,
    name: &str,
    default_kind: CompletionItemKind,
) -> (Description, String) {
    let owner = node_at_range(source, range).and_then(owner);
    let mut description = describe_owner(owner, &source.text, name, default_kind);
    let docs = owner.map_or_else(String::new, |node| documentation(node, &source.text));
    description.deprecated = docs.contains("Deprecated:");
    (description, docs)
}

// Disk ranges can arrive from the client. An identifier in an initializer,
// signature or function body is not a declaration in SharedPresentation.
pub(in crate::semantic) fn target_documentation(token: Node<'_>, text: &str) -> Option<String> {
    let decl = owner(token)?;
    let member = matches!(decl.kind(), "field_declaration" | "method_elem");
    if !member
        && !matches!(
            decl.kind(),
            "function_declaration"
                | "method_declaration"
                | "type_spec"
                | "type_alias"
                | "var_spec"
                | "const_spec"
        )
    {
        return None;
    }
    if !token.is_named()
        || token.is_missing()
        || (!member && &text[token.byte_range()] == "_")
        || ancestors(decl).any(|parent| parent.kind() == "block")
    {
        return None;
    }
    let embedded = decl.kind() == "field_declaration"
        && decl.child_by_field_name("name").is_none()
        && decl
            .child_by_field_name("type")
            .and_then(crate::symbols::named_type_name)
            == Some(token);
    if !embedded
        && !decl
            .children_by_field_name("name", &mut decl.walk())
            .any(|n| n == token)
    {
        return None;
    }
    Some(documentation(decl, text))
}

pub(super) fn owner(token: Node<'_>) -> Option<Node<'_>> {
    ancestors(token).find(|node| {
        matches!(
            node.kind(),
            "function_declaration"
                | "method_declaration"
                | "method_elem"
                | "type_spec"
                | "type_alias"
                | "field_declaration"
                | "var_spec"
                | "const_spec"
                | "parameter_declaration"
                | "variadic_parameter_declaration"
                | "type_parameter_declaration"
                | "short_var_declaration"
                | "range_clause"
                | "receive_statement"
                | "labeled_statement"
                | "package_clause"
                | "import_spec"
        )
    })
}

pub(in crate::semantic) fn describe(
    source: &Source,
    range: Range,
    name: &str,
    default_kind: CompletionItemKind,
    detect_deprecation: bool,
) -> Description {
    let owner = node_at_range(source, range).and_then(owner);
    let mut description = describe_owner(owner, &source.text, name, default_kind);
    if detect_deprecation && let Some(owner) = owner {
        description.deprecated = documentation(owner, &source.text).contains("Deprecated:");
    }
    description
}

pub(super) fn describe_owner(
    owner: Option<Node<'_>>,
    text: &str,
    name: &str,
    default_kind: CompletionItemKind,
) -> Description {
    let mut description = Description::without_detail(default_kind);
    let Some(owner) = owner else {
        return description;
    };
    let ty = owner.child_by_field_name("type");
    let prefix = match owner.kind() {
        "function_declaration" | "method_declaration" | "method_elem" => {
            description.detail = Some(function_signature(owner, text, None));
            if let Some(parameters) = owner.child_by_field_name("parameters") {
                description.label_suffix = Some(syntax_text(parameters, text));
                description.has_parameters = parameters
                    .named_children(&mut parameters.walk())
                    .any(|parameter| !parameter.is_extra());
            }
            None
        }
        "type_spec" | "type_alias" => {
            if let Some(ty) = ty {
                let parameters = owner
                    .child_by_field_name("type_parameters")
                    .map_or_else(String::new, |list| syntax_text(list, text));
                let equals = if owner.kind() == "type_alias" {
                    " ="
                } else {
                    ""
                };
                description.detail = Some(format!(
                    "type {name}{parameters}{equals} {}",
                    syntax_text(ty, text)
                ));
            }
            None
        }
        "const_spec" => {
            description.kind = CompletionItemKind::CONSTANT;
            Some("const")
        }
        "var_spec" | "short_var_declaration" => Some("var"),
        "type_parameter_declaration" => Some("type"),
        "field_declaration" => Some("field"),
        _ => None,
    };
    if description.detail.is_none()
        && let Some(prefix) = prefix
    {
        description.detail = Some(ty.map_or_else(
            || format!("{prefix} {name}"),
            |ty| format!("{prefix} {name} {}", syntax_text(ty, text)),
        ));
    }
    description
}

pub(in crate::semantic) fn package_name(source: &Source) -> Option<&str> {
    let root = source.tree.root_node();
    root.named_children(&mut root.walk())
        .find_map(|node| crate::symbols::package_clause_name(node, &source.text))
}

pub(in crate::semantic) fn valid_package_name(name: &str) -> bool {
    let mut chars = name.chars();
    name != "_"
        && !is_keyword(name)
        && chars.next().is_some_and(identifier_start)
        && chars.all(identifier_char)
}

#[derive(Default)]
pub(super) struct CompletionEdits {
    imports: HashMap<PendingImport, Option<Vec<TextEdit>>>,
}

impl CompletionEdits {
    fn additional<'a>(
        &'a mut self,
        document: &DocumentSnapshot<'_>,
        replace: Range,
        pending: Option<&PendingImport>,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Option<&'a [TextEdit]>> {
        let Some(import) = pending else {
            return Ok(Some(&[]));
        };
        let edits = match self.imports.entry(import.clone()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                entry.insert(build_import_edits_cancellable(document, import, cancelled)?)
            }
        };
        Ok(edits
            .as_deref()
            .filter(|edits| range_nonoverlapping(replace, edits)))
    }

    pub(super) fn allows(
        &mut self,
        document: &DocumentSnapshot<'_>,
        edit: &Edit,
        replace_start: Option<usize>,
        pending: Option<&PendingImport>,
        cancelled: Option<&AtomicBool>,
    ) -> Result<bool> {
        let Some(start) = replacement_start(document, edit, replace_start) else {
            return Ok(false);
        };
        Ok(pending.is_none()
            || self
                .additional(
                    document,
                    document.byte_range(start..edit.replace.end),
                    pending,
                    cancelled,
                )?
                .is_some())
    }

    pub(super) fn protected_keys(
        &mut self,
        document: &DocumentSnapshot<'_>,
        edit: &Edit,
        candidates: &[Candidate],
        cancelled: Option<&AtomicBool>,
    ) -> Result<HashSet<(String, Option<String>)>> {
        // Rank normally deduplicates before validating edits. Only compare
        // candidates when their delivery keys collide to find those winners.
        let mut winners: HashMap<(&str, Option<&str>), &Candidate> = HashMap::new();
        for candidate in candidates {
            check_optional_cancelled(cancelled)?;
            match winners.entry(candidate.delivery_key()) {
                Entry::Occupied(mut entry) => {
                    if compare_candidates(candidate, entry.get()).is_lt() {
                        entry.insert(candidate);
                    }
                }
                Entry::Vacant(entry) => {
                    entry.insert(candidate);
                }
            }
        }
        let mut keys = HashSet::with_capacity(winners.len());
        for ((label, path), candidate) in winners {
            check_optional_cancelled(cancelled)?;
            if self.allows(
                document,
                edit,
                candidate.replace_start,
                candidate.pending_import.as_ref(),
                cancelled,
            )? {
                keys.insert((label.to_owned(), path.map(str::to_owned)));
            }
        }
        Ok(keys)
    }
}

pub(super) fn response(
    snapshot: &mut EngineSnapshot<'_>,
    document: &DocumentSnapshot<'_>,
    edit: &Edit,
    candidates: Vec<Candidate>,
    caps: &CompletionClientCapabilities,
    graph_generation: Option<u64>,
    request: &mut CompletionRead,
    omitted: bool,
    edits: &mut CompletionEdits,
) -> Result<CompletionResponse> {
    let cancelled = snapshot.completion_cancelled();
    let candidates = {
        let _phase = request.trace.as_ref().map(|trace| trace.phase("rank"));
        rank(candidates, cancelled)?
    };
    let _phase = request.trace.as_ref().map(|trace| trace.phase("render"));
    #[cfg(test)]
    if let Some(trace) = &request.trace {
        trace.checkpoint("render", cancelled);
    }
    check_optional_cancelled(cancelled)?;
    let mut items = Vec::new();
    let mut docs = HashMap::new();
    let uri = path_uri(document.path())?;
    let version = document.version();
    let fingerprint = format!(
        "{:016x}",
        document.indexed().fingerprint_cancellable(cancelled)?
    );
    let document_revision = SourceRev::document(document);
    let defer_detail = caps.resolve_detail && version.is_some();
    let defer_docs = caps.resolve_documentation && version.is_some();
    let defer_import = caps.resolve_additional_text_edits && version.is_some();
    for candidate in candidates {
        let (sort_text, candidate) = candidate?;
        let Some(start) = replacement_start(document, edit, candidate.replace_start) else {
            continue;
        };
        let replace = document.byte_range(start..edit.replace.end);
        #[cfg(test)]
        if let Some(trace) = &request.trace
            && candidate
                .pending_import
                .as_ref()
                .is_some_and(|import| !edits.imports.contains_key(import))
        {
            trace.checkpoint("import_edit", cancelled);
        }
        let Some(additional) = edits.additional(
            document,
            replace,
            candidate.pending_import.as_ref(),
            cancelled,
        )?
        else {
            continue;
        };
        let additional_text_edits =
            (!defer_import && !additional.is_empty()).then(|| additional.to_vec());
        let (primary, format) = primary_edit(document, edit, start, replace, &candidate, caps);
        if !defer_docs && let Some(target) = &candidate.target {
            docs.entry((path_key(&target.file), target.revision.clone()))
                .or_insert_with(|| (target.file.clone(), Vec::new()))
                .1
                .push((items.len(), target.range));
        }
        check_optional_cancelled(cancelled)?;
        let detail = candidate.detail.or_else(|| candidate.import_path.clone());
        let data = ItemData {
            uri: uri.clone(),
            document_version: version,
            document_fingerprint: fingerprint.clone(),
            document_revision: document_revision.clone(),
            graph_generation,
            target: candidate.target,
            detail: defer_detail.then(|| detail.clone()).flatten(),
            pending_import: if defer_import {
                candidate.pending_import
            } else {
                None
            },
        };
        let label_details = if caps.label_details_support
            && (candidate.label_suffix.is_some() || candidate.import_path.is_some())
        {
            Some(CompletionItemLabelDetails {
                detail: candidate.label_suffix,
                description: candidate.import_path,
            })
        } else {
            None
        };
        let tags = (caps.deprecated_support && candidate.deprecated)
            .then(|| vec![CompletionItemTag::DEPRECATED]);
        items.push(CompletionItem {
            kind: Some(candidate.kind),
            label_details,
            detail: if defer_detail { None } else { detail },
            deprecated: (caps.deprecated_support && candidate.deprecated).then_some(true),
            tags,
            sort_text: Some(sort_text),
            filter_text: Some(candidate.filter.unwrap_or_else(|| candidate.label.clone())),
            label: candidate.label,
            text_edit: Some(primary),
            insert_text_format: Some(format),
            additional_text_edits,
            data: Some(serde_json::to_value(data)?),
            ..CompletionItem::default()
        });
    }
    for ((key, revision), (file, ranges)) in docs {
        check_optional_cancelled(cancelled)?;
        let group = EagerDocs {
            file,
            key,
            revision,
            ranges,
        };
        group.fill(snapshot, document, caps, request, &mut items)?;
    }
    check_optional_cancelled(cancelled)?;
    let _phase = request
        .trace
        .as_ref()
        .map(|trace| trace.phase("validate_scan"));
    #[cfg(test)]
    if let Some(trace) = &request.trace {
        trace.checkpoint("validate_scan", cancelled);
    }
    if !request
        .completion_disk_is_current(snapshot.shared_disk(), snapshot.completion_cancel_token())?
    {
        return Err(StaleCompletion.into());
    }
    Ok(if omitted {
        CompletionResponse::List(CompletionList {
            is_incomplete: true,
            items,
        })
    } else {
        CompletionResponse::Array(items)
    })
}

fn replacement_start(
    document: &DocumentSnapshot<'_>,
    edit: &Edit,
    replace_start: Option<usize>,
) -> Option<usize> {
    let Some(start) = replace_start else {
        return Some(edit.replace.start);
    };
    if document
        .text()
        .get(start..edit.replace.start)?
        .contains('\n')
    {
        return None;
    }
    Some(start)
}

fn primary_edit(
    document: &DocumentSnapshot<'_>,
    edit: &Edit,
    start: usize,
    replace: Range,
    candidate: &Candidate,
    caps: &CompletionClientCapabilities,
) -> (CompletionTextEdit, InsertTextFormat) {
    let right = document.text()[edit.replace.end..].trim_start_matches([' ', '\t']);
    let mut new_text = match &candidate.qualifier {
        Some(qualifier) => format!("{qualifier}.{}", candidate.label),
        None => candidate.label.clone(),
    };
    let mut snippet = false;
    match &candidate.insert {
        Insert::Name => {}
        Insert::Call { has_parameters } if !right.starts_with(['(', '[', '.']) => {
            new_text.push_str(match (caps.snippet_support, has_parameters) {
                (true, true) => "($1)$0",
                (true, false) => "()$0",
                _ => "()",
            });
            snippet = caps.snippet_support;
        }
        Insert::Braces if !right.starts_with(['{', '(', '[', '.']) => {
            new_text.push_str(if caps.snippet_support { "{$0}" } else { "{}" });
            snippet = caps.snippet_support;
        }
        Insert::Package if !right.starts_with('.') => new_text.push('.'),
        Insert::Field { nesting } if !right.starts_with(':') => {
            let value = if caps.snippet_support { "$0" } else { "" };
            new_text.push_str(": ");
            new_text.push_str(value);
            for (field, ty) in nesting.iter().rev() {
                new_text = format!("{field}: {ty}{{{new_text}}}");
            }
            snippet = caps.snippet_support;
        }
        Insert::ImportPath { close } => {
            new_text.extend(*close);
            if caps.insert_replace_support {
                return (
                    InsertReplaceEdit {
                        new_text,
                        insert: document.byte_range(start..edit.offset),
                        replace,
                    }
                    .into(),
                    InsertTextFormat::PLAIN_TEXT,
                );
            }
        }
        _ => {}
    }
    let format = if snippet {
        InsertTextFormat::SNIPPET
    } else {
        InsertTextFormat::PLAIN_TEXT
    };
    (TextEdit::new(replace, new_text).into(), format)
}

pub(super) fn build_import_edits(
    document: &DocumentSnapshot<'_>,
    import: &PendingImport,
) -> Option<Vec<TextEdit>> {
    build_import_edits_cancellable(document, import, None)
        .ok()
        .flatten()
}

fn build_import_edits_cancellable(
    document: &DocumentSnapshot<'_>,
    import: &PendingImport,
    cancelled: Option<&AtomicBool>,
) -> Result<Option<Vec<TextEdit>>> {
    match import_edits_cancellable(
        document,
        ImportOperation::CompleteImport {
            path: &import.path,
            alias: import.alias.as_deref(),
        },
        cancelled,
    ) {
        Ok(edits) => Ok(Some(edits)),
        Err(error @ ImportEditError::Cancelled) => Err(error.into()),
        Err(_) => Ok(None),
    }
}

pub(super) fn nonoverlapping(primary: &CompletionTextEdit, edits: &[TextEdit]) -> bool {
    let main = match primary {
        CompletionTextEdit::Edit(edit) => edit.range,
        CompletionTextEdit::InsertAndReplace(edit) => edit.replace,
    };
    range_nonoverlapping(main, edits)
}

fn range_nonoverlapping(main: Range, edits: &[TextEdit]) -> bool {
    let position = |pos: Position| (pos.line, pos.character);
    edits.iter().all(|edit| {
        let other = edit.range;
        main.start != other.start
            && (position(main.end) <= position(other.start)
                || position(other.end) <= position(main.start))
    })
}

pub(super) fn markup(
    source: &Source,
    range: Range,
    caps: &CompletionClientCapabilities,
) -> Option<Documentation> {
    crate::telemetry::completion_doc(crate::telemetry::CompletionDocPath::TargetSyntax);
    let value = documentation(owner(node_at_range(source, range)?)?, &source.text);
    (!value.is_empty()).then(|| documentation_markup(value, caps))
}

struct EagerDocs {
    file: PathBuf,
    key: PathBuf,
    revision: Option<SourceRev>,
    ranges: Vec<(usize, Range)>,
}

impl EagerDocs {
    fn fill(
        &self,
        snapshot: &mut EngineSnapshot<'_>,
        document: &DocumentSnapshot<'_>,
        caps: &CompletionClientCapabilities,
        request: &mut CompletionRead,
        items: &mut [CompletionItem],
    ) -> Result<()> {
        let cancelled = snapshot.completion_cancelled();
        if self.key == path_key(document.path()) && self.revision == SourceRev::document(document) {
            return self.fill_from(document.indexed(), caps, items, cancelled);
        }
        if let Some(source) = snapshot.docs().get(&self.key) {
            if self.revision == SourceRev::overlay(source) {
                self.fill_from(source, caps, items, cancelled)?;
            }
            return Ok(());
        }
        let Some(SourceRev::Disk(expected)) = &self.revision else {
            return Ok(());
        };
        let disk = Arc::clone(snapshot.shared_disk());
        let prepared = request.declarations(&self.key).filter(|source| {
            source
                .ticket
                .as_ref()
                .is_some_and(|ticket| ticket.source_revision() == *expected)
        });
        let cached = prepared
            .as_ref()
            .and_then(|source| source.text.clone())
            .or_else(|| request.projected_text(&self.key))
            .filter(|text| request.validates_completion_text(&disk, &self.file, &self.key, text));
        let mut text = match cached {
            Some(text) => text,
            None => match disk.read(&self.file, cancelled, None) {
                Ok(text) => text,
                Err(error) if stale_presentation(&error) => return Err(error),
                Err(_) => return check_optional_cancelled(cancelled),
            },
        };
        let Some(ticket) = text.read_ticket.as_ref() else {
            return Ok(());
        };
        if ticket.source_revision() != *expected {
            return Err(StaleCompletion.into());
        }
        if let Some(saved) = prepared.as_ref().and_then(|source| source.ticket.as_ref()) {
            if !ticket.same_revision(saved) {
                return Err(StaleCompletion.into());
            }
            disk.attach_presentation_proof(&self.file, &mut text, saved)?;
        }
        disk.recover_presentation_proof(&self.file, &mut text, cancelled)?;
        request.remember_text(&self.key, &text)?;
        let cached_syntax = request.get_syntax(&self.key, &text.text);
        let file_docs = crate::semantic::shared_disk::EagerFileDocs::new(
            request.export_locators.take(expected),
        );
        let mut docs = HashMap::new();
        for &(item, range) in &self.ranges {
            check_optional_cancelled(cancelled)?;
            let doc = match docs.entry(range) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    let value = match disk.eager_completion_doc_with_locator(
                        &self.file,
                        &text,
                        range,
                        cached_syntax.as_ref(),
                        prepared.is_some(),
                        cancelled,
                        Some(&file_docs),
                    ) {
                        Ok(value) => value,
                        Err(error) if stale_presentation(&error) => return Err(error),
                        Err(_) => return check_optional_cancelled(cancelled),
                    };
                    entry.insert(value.map(|s| documentation_markup(s.to_string(), caps)))
                }
            };
            items[item].documentation = doc.clone();
        }
        if !request.validates_completion_text(&disk, &self.file, &self.key, &text) {
            return Err(StaleCompletion.into());
        }
        Ok(())
    }

    fn fill_from(
        &self,
        source: &Source,
        caps: &CompletionClientCapabilities,
        items: &mut [CompletionItem],
        cancelled: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<()> {
        let mut docs = HashMap::new();
        for &(item, range) in &self.ranges {
            check_optional_cancelled(cancelled)?;
            items[item].documentation = docs
                .entry(range)
                .or_insert_with(|| markup(source, range, caps))
                .clone();
        }
        Ok(())
    }
}

pub(super) fn documentation_markup(
    value: String,
    caps: &CompletionClientCapabilities,
) -> Documentation {
    Documentation::MarkupContent(MarkupContent {
        kind: if caps.markdown_docs {
            MarkupKind::Markdown
        } else {
            MarkupKind::PlainText
        },
        value,
    })
}
