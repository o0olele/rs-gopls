//! A positive lookup accelerator for closed Go files. Offsets always refer to
//! the original bytes. Neither the locator nor a sliced tree is a file index.
use std::{
    collections::HashMap,
    ops::Range,
    path::Path,
    rc::Rc,
    sync::{Arc, atomic::AtomicBool},
    time::Instant,
};

use anyhow::Result;
use lsp_types::CompletionItemKind as Kind;
use tree_sitter::Parser;

use super::{
    cursor::is_keyword,
    render::{Description, describe_with_docs, target_documentation, valid_package_name},
    sdk_names::{Token, Tokens},
};
use crate::{
    semantic::{
        index::{ExportNames, SourceRev},
        resolver::{is_exported, untyped_default},
        source::{Import, LineIndex, Source, check_optional_cancelled, parse_included},
    },
    symbols::{self, Symbol, SymbolKind, TypeDetails},
    telemetry::ExportRoute as Route,
};

mod proof;
mod request;
mod types;
pub(in crate::semantic) use request::{RequestLocator, RequestLocators};
pub(in crate::semantic) use types::{SliceTypes, Unproven};
#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
enum Decl {
    Package,
    Import,
    Func,
    Type,
    Var,
    Const,
}

struct Group {
    // Include the group's own leading comments and '(' for doc fallback.
    head: Range<u32>,
    close: Range<u32>,
}

struct Spec {
    kind: Decl,
    name: Range<u32>,
    // Both trivia intervals matter: a trailing comment belongs to the
    // preceding spec, and a blank line can detach a doc comment.
    source: Range<u32>,
    group: Option<std::num::NonZeroU32>,
    inherited: bool,
}

fn bytes(span: &Range<u32>) -> Range<usize> {
    span.start as usize..span.end as usize
}

#[derive(Default)]
pub(in crate::semantic) struct ScanMetrics {
    #[cfg(test)]
    pub(in crate::semantic) proof_ranges: usize,
    pub(in crate::semantic) scan_ms: f64,
    pub(in crate::semantic) verify_ms: f64,
    pub(in crate::semantic) proof_bytes: usize,
    pub(in crate::semantic) proof_batches: usize,
    pub(in crate::semantic) proof_omitted_count: usize,
    pub(in crate::semantic) flight_id: Option<u64>,
}

pub(in crate::semantic) struct Locator {
    pub(in crate::semantic) flight_id: Option<u64>,
    lines: LineIndex,
    pub(super) package: Box<str>,
    package_end: usize,
    header_end: usize,
    imports: Arc<[Import]>,
    weight: usize,
    #[cfg(test)]
    pub(super) proof_bytes: usize,
    #[cfg(test)]
    pub(super) proof_batches: usize,
    #[cfg(test)]
    pub(super) proof_omitted_count: usize,
    #[cfg(test)]
    pub(super) proof_ms: f64,
    #[cfg(test)]
    pub(super) scan_ms: f64,
    groups: Vec<Group>,
    // Private operands are not export candidates. Keep only compact offsets,
    // without allocating a string or a hash bucket per generated variable.
    private_operands: Vec<Spec>,
    entries: HashMap<Box<str>, Spec>,
}

fn entry_bucket_bytes(capacity: usize) -> usize {
    // Account for the table's spare buckets and one control byte per bucket.
    capacity
        .saturating_mul(8)
        .div_ceil(7)
        .saturating_mul(size_of::<(Box<str>, Spec)>() + 1)
}

fn start(token: &Token<'_>, end: usize) -> usize {
    match token {
        Token::Word(s) | Token::Literal(s) => end - s.len(),
        Token::Punct(_, at) => *at,
        _ => end,
    }
}

fn significant<'a>(tokens: &mut Tokens<'a>) -> Option<Token<'a>> {
    tokens.find(|token| !matches!(token, Token::Newline))
}

impl Locator {
    #[cfg(test)]
    pub(in crate::semantic) fn scan(
        parser: &mut Parser,
        text: &str,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Option<Self>> {
        Self::scan_measured(parser, text, cancelled, &mut ScanMetrics::default())
    }

    pub(in crate::semantic) fn scan_measured(
        parser: &mut Parser,
        text: &str,
        cancelled: Option<&AtomicBool>,
        metrics: &mut ScanMetrics,
    ) -> Result<Option<Self>> {
        let started = (cfg!(test) || metrics.flight_id.is_some()).then(Instant::now);
        // Bounds every stored byte offset and the number of declaration groups.
        let Some(lines) = LineIndex::for_locator(text, cancelled)? else {
            return Ok(None);
        };
        let mut locator = Self {
            flight_id: metrics.flight_id,
            lines,
            package: "".into(),
            package_end: 0,
            header_end: 0,
            imports: Arc::default(),
            weight: 0,
            #[cfg(test)]
            proof_bytes: 0,
            #[cfg(test)]
            proof_batches: 0,
            #[cfg(test)]
            proof_omitted_count: 0,
            #[cfg(test)]
            proof_ms: 0.0,
            #[cfg(test)]
            scan_ms: 0.0,
            groups: Vec::new(),
            private_operands: Vec::new(),
            entries: HashMap::new(),
        };
        let mut proof = proof::Proof::default();
        let complete = locator.locate(text, cancelled, &mut proof).is_some();
        if let Some(start) = started {
            metrics.scan_ms = crate::telemetry::elapsed(start);
        }
        check_optional_cancelled(cancelled)?;
        // A lexical hit alone must never authorize a negative name lookup or
        // bypass the recovery guard in the document path.
        if !complete {
            return Ok(None);
        }
        let verifying = started.map(|_| Instant::now());
        let verified = proof.verify(parser, &locator.lines, text, cancelled, metrics);
        if let Some(start) = verifying {
            metrics.verify_ms = crate::telemetry::elapsed(start);
        }
        let Some(tree) = verified? else {
            return Ok(None);
        };
        #[cfg(test)]
        {
            locator.proof_bytes = metrics.proof_bytes;
            locator.proof_batches = metrics.proof_batches;
            locator.proof_omitted_count = metrics.proof_omitted_count;
            locator.proof_ms = metrics.verify_ms;
            locator.scan_ms = metrics.scan_ms;
        }
        if locator.has_imports() {
            locator.imports = crate::semantic::source::source_names(
                tree.root_node(),
                text,
                &locator.lines,
                Some(locator.header_end),
                cancelled,
            )?
            .0
            .into();
        }
        // Weigh the finished product outside the shared cache lock.
        locator.weight = locator.heap_weight();
        check_optional_cancelled(cancelled)?;
        Ok(Some(locator))
    }

    pub(in crate::semantic) fn has_imports(&self) -> bool {
        self.header_end > self.package_end
    }

    fn locate<'a>(
        &mut self,
        text: &'a str,
        cancelled: Option<&AtomicBool>,
        proof: &mut proof::Proof<'a>,
    ) -> Option<()> {
        let mut tokens = Tokens::cancellable(text, cancelled);
        let mut stack = Vec::new();
        let mut names = Vec::new();
        let mut folds = Vec::new();
        let mut leading = 0;
        let mut header = true;
        while let Some(token) = significant(&mut tokens) {
            let begin = start(&token, tokens.offset());
            let kind = match token {
                Token::Word("package") if self.package.is_empty() => Decl::Package,
                _ if self.package.is_empty() => return None,
                Token::Word("import") if header => Decl::Import,
                Token::Word("func") => Decl::Func,
                Token::Word("type") => Decl::Type,
                Token::Word("var") => Decl::Var,
                Token::Word("const") => Decl::Const,
                _ => return None,
            };
            header = matches!(kind, Decl::Package | Decl::Import);
            // Only a real separator can end a batch. In particular a newline
            // inside a block comment cannot be substituted by parser EOF.
            if !header && leading > 0 && matches!(text.as_bytes()[leading - 1], b'\n' | b';') {
                proof.declaration_boundary(leading);
            }
            let mut first = significant(&mut tokens)?;
            let group = if matches!(kind, Decl::Var | Decl::Const | Decl::Type)
                && matches!(first, Token::Punct(b'(', _))
            {
                let id = self.groups.len();
                self.groups.push(Group {
                    head: leading as u32..tokens.offset() as u32,
                    close: 0..0,
                });
                leading = tokens.offset();
                first = significant(&mut tokens)?;
                Some(id)
            } else {
                None
            };
            loop {
                if let (Some(id), Token::Punct(b')', at)) = (group, &first) {
                    self.groups[id].close.start = *at as u32;
                    leading = tokens.offset();
                    break;
                }
                let spec_start = if group.is_some() {
                    start(&first, tokens.offset())
                } else {
                    begin
                };
                let method = kind == Decl::Func && matches!(first, Token::Punct(b'(', _));
                names.clear();
                let mut first_name = None;
                let mut want_name = !method && kind != Decl::Import;
                let mut after_name = false;
                let mut spec_content = false;
                let mut equal = false;
                let mut anonymous = None;
                folds.clear();
                let mut open_body = None;
                let mut bodies = Vec::new();
                let mut end = spec_start;
                let mut may_end = false;
                let mut next = Some(first);
                let mut closing = None;
                let mut function_type = false;
                let mut numeric_end = None;
                while let Some(token) = next.take().or_else(|| tokens.next()) {
                    let offset = tokens.offset();
                    let top = stack.is_empty();
                    if matches!(token, Token::Invalid) {
                        return None;
                    }
                    // A nested named function can be a top-level declaration
                    // swallowed by malformed input. Only a function type or
                    // literal can use the keyword inside an existing spec.
                    if !matches!(token, Token::Newline) {
                        if function_type && !matches!(token, Token::Punct(b'(', _)) {
                            return None;
                        }
                        function_type = matches!(token, Token::Word("func"));
                    }
                    if top {
                        match token {
                            Token::Newline if !may_end => continue,
                            Token::Newline | Token::Punct(b';', _) => break,
                            Token::Punct(b')', at) if group.is_some() => {
                                closing = Some(at);
                                break;
                            }
                            Token::Word("package" | "import" | "var" | "type" | "const") => {
                                return None;
                            }
                            _ => {}
                        }
                        if want_name {
                            let Token::Word(name) = token else {
                                return None;
                            };
                            if !valid_package_name(name) && name != "_" {
                                return None;
                            }
                            first_name.get_or_insert(offset - name.len()..offset);
                            if kind == Decl::Package {
                                if name == "_" {
                                    return None;
                                }
                                self.package = name.into();
                            } else if name != "_" && !(kind == Decl::Func && name == "init") {
                                // Private bindings can shadow builtins or supply initializers.
                                // Only names() decides which declarations are exported.
                                names.push((name, offset - name.len()..offset));
                            }
                            after_name = true;
                            want_name = false;
                        } else if after_name
                            && matches!(kind, Decl::Const | Decl::Var)
                            && matches!(token, Token::Punct(b',', _))
                        {
                            want_name = true;
                            after_name = false;
                        } else {
                            if kind == Decl::Package {
                                return None;
                            }
                            after_name = false;
                            spec_content = true;
                            if matches!(token, Token::Punct(b'=', _)) {
                                equal = true;
                            }
                        }
                        if matches!(token, Token::Punct(b'{', _)) {
                            if kind == Decl::Func && anonymous.is_none() {
                                open_body = Some(offset);
                            }
                            let form = match kind {
                                Decl::Type => anonymous,
                                Decl::Var if equal => anonymous.or(Some(proof::Form::Literal)),
                                _ => None,
                            };
                            if let Some(form) = form
                                && let Some(close) =
                                    proof::body_end(text, offset, form, cancelled).ok()?
                            {
                                // The recognizer consumed the entire region, including
                                // its closing brace. A miss leaves the main lexer intact.
                                if close > offset {
                                    folds.push((offset..close, form));
                                }
                                tokens.advance_to(close + 1);
                                end = close + 1;
                                anonymous = None;
                                may_end = true;
                                numeric_end = None;
                                continue;
                            }
                        }
                        anonymous = match token {
                            Token::Word("struct") => Some(proof::Form::Struct),
                            Token::Word("interface") => Some(proof::Form::Interface),
                            _ => None,
                        };
                    }
                    match token {
                        Token::Punct(b'(', _) => stack.push(b')'),
                        Token::Punct(b'[', _) => stack.push(b']'),
                        Token::Punct(b'{', _) => stack.push(b'}'),
                        Token::Punct(p @ (b')' | b']' | b'}'), at) => {
                            if stack.pop()? != p {
                                return None;
                            }
                            if stack.is_empty()
                                && let Some(open) = open_body.take()
                            {
                                // Only function blocks follow the pre-existing
                                // block check. Literal bodies need a grammar proof.
                                if open < at {
                                    bodies.push(open..at);
                                }
                            }
                        }
                        _ => {}
                    }
                    // Tokens splits off the dot of a floating literal. Unlike
                    // a selector's dot, the one in "1." can end a Go spec.
                    may_end = matches!(token,Token::Punct(b'.', at) if numeric_end==Some(at))
                        || matches!(token, Token::Word(word) if !is_keyword(word))
                        || matches!(
                            token,
                            Token::Literal(_) | Token::Punct(b')' | b']' | b'}', _)
                        );
                    numeric_end =
                        matches!(token,Token::Word(word) if word.as_bytes()[0].is_ascii_digit())
                            .then_some(offset);
                    end = offset;
                }
                if !stack.is_empty()
                    || want_name
                    || !may_end
                    || (!spec_content
                        && kind != Decl::Package
                        && !(kind == Decl::Const && group.is_some()))
                    || (kind == Decl::Const && !equal && (group.is_none() || spec_content))
                {
                    return None;
                }
                let trailing = closing.unwrap_or(tokens.offset());
                proof.observe(
                    text,
                    kind,
                    group,
                    // The last spec can lack the separator required by the
                    // parser. Keep it even when its suffix is a duplicate.
                    first_name.filter(|_| closing.is_none()),
                    spec_start..end,
                    trailing,
                    &bodies,
                    &folds,
                );
                for (name, range) in names.drain(..) {
                    let spec = Spec {
                        kind,
                        name: range.start as u32..range.end as u32,
                        source: leading as u32..trailing as u32,
                        group: group.and_then(|id| std::num::NonZeroU32::new(id as u32 + 1)),
                        inherited: kind == Decl::Const && !equal,
                    };
                    if kind != Decl::Type && !is_exported(name) {
                        self.private_operands.push(spec);
                    } else if self.entries.insert(name.into(), spec).is_some() {
                        return None;
                    }
                }
                leading = tokens.offset();
                if header {
                    self.header_end = leading;
                    if kind == Decl::Package {
                        self.package_end = leading;
                        proof.package_clause = begin..leading;
                    }
                }
                let Some(id) = group else { break };
                if let Some(at) = closing {
                    self.groups[id].close.start = at as u32;
                    break;
                }
                first = significant(&mut tokens)?;
            }
            // Consume the separator following a grouped declaration, including
            // its own trailing comment. Never attach it to the next spec.
            if let Some(id) = group {
                match tokens.next() {
                    Some(Token::Newline | Token::Punct(b';', _)) | None => {
                        leading = tokens.offset()
                    }
                    _ => return None,
                }
                self.groups[id].close.end = leading as u32;
            }
        }
        (!self.package.is_empty()).then_some(())
    }

    pub(in crate::semantic) fn weight(&self) -> usize {
        self.weight
    }

    fn heap_weight(&self) -> usize {
        let base = size_of::<Self>()
            .saturating_add(size_of_val(self.imports.as_ref()))
            .saturating_add(2 * size_of::<usize>())
            .saturating_add(self.lines.heap_weight())
            .saturating_add(self.package.len())
            .saturating_add(self.groups.capacity().saturating_mul(size_of::<Group>()))
            .saturating_add(
                self.private_operands
                    .capacity()
                    .saturating_mul(size_of::<Spec>()),
            )
            .saturating_add(entry_bucket_bytes(self.entries.capacity()));
        let weight = self.imports.iter().fold(base, |n, import| {
            n.saturating_add(import.path.capacity())
                .saturating_add(import.alias.as_ref().map_or(0, String::capacity))
        });
        self.entries
            .keys()
            .fold(weight, |n, name| n.saturating_add(name.len()))
    }

    pub(super) fn names(&self) -> Option<ExportNames> {
        let mut names: Vec<_> = self
            .entries
            .iter()
            .filter(|(name, _)| is_exported(name))
            .map(|(name, spec)| (&**name, spec.kind == Decl::Type))
            .collect();
        names.sort_unstable_by_key(|&(name, _)| name);
        ExportNames::from_sorted(names)
    }

    fn slice(
        &self,
        parser: &mut Parser,
        path: &Path,
        text: &Arc<String>,
        specs: &[&Spec],
        cancelled: Option<&AtomicBool>,
    ) -> Result<Option<Source>> {
        let mut ranges = Vec::with_capacity(5);
        let mut include = |bytes: Range<usize>| {
            if !bytes.is_empty() {
                ranges.push(tree_sitter::Range {
                    start_byte: bytes.start,
                    end_byte: bytes.end,
                    start_point: self.lines.point(bytes.start),
                    end_point: self.lines.point(bytes.end),
                });
            }
        };
        // The imports environment was validated once, with the locator.
        include(0..self.package_end);
        let group = specs[0].group.map(|id| &self.groups[id.get() as usize - 1]);
        if let Some(group) = group {
            include(bytes(&group.head));
        }
        let mut previous = None;
        for spec in specs {
            debug_assert_eq!(spec.group, specs[0].group);
            if previous == Some(spec.source.start) {
                continue;
            }
            previous = Some(spec.source.start);
            // Omission is only for the scope proof. Parse every byte of the
            // selected spec, shared by all names in a multi-value declaration.
            include(bytes(&spec.source));
        }
        if let Some(group) = group {
            include(bytes(&group.close));
        }
        #[cfg(test)]
        let start = crate::telemetry::completion_stats_active().then(Instant::now);
        let parsed = parse_included(parser, text, &ranges, None, cancelled);
        #[cfg(test)]
        if let Some(start) = start {
            let elapsed = crate::telemetry::elapsed(start);
            crate::telemetry::completion_stats(|stats| {
                stats.slice_parse.0 += 1;
                stats.slice_parse.1 += ranges
                    .iter()
                    .map(|r| r.end_byte - r.start_byte)
                    .sum::<usize>();
                stats.slice_parse.2 += elapsed;
            });
        }
        let Some(tree) = parsed? else {
            return Ok(None);
        };
        if tree.root_node().has_error()
            || !crate::semantic::diagnostics::valid_list_boundaries(
                tree.root_node(),
                text,
                cancelled,
            )?
        {
            return Ok(None);
        }
        Source::from_tree(
            path.to_owned(),
            text.clone(),
            self.lines.clone(),
            tree,
            cancelled,
        )
        .map(Some)
    }

    pub(in crate::semantic) fn documentation(
        &self,
        parser: &mut Parser,
        path: &Path,
        text: &Arc<String>,
        range: lsp_types::Range,
    ) -> Result<Option<String>> {
        let Some(start) = self.lines.offset(text, range.start) else {
            return Ok(None);
        };
        let Some(end) = self.lines.offset(text, range.end) else {
            return Ok(None);
        };
        let Some(spec) = text
            .get(start..end)
            .and_then(|name| self.entries.get(name))
            .filter(|spec| {
                bytes(&spec.name) == (start..end)
                    && !spec.inherited
                    && self.lines.position(text, start) == range.start
                    && self.lines.position(text, end) == range.end
            })
        else {
            return Ok(None);
        };
        let Some(source) = self.slice(parser, path, text, &[spec], None)? else {
            return Ok(None);
        };
        Ok(self
            .lines
            .node_at_range(&source.tree, text, range)
            .filter(|node| node.byte_range() == bytes(&spec.name))
            .and_then(|node| target_documentation(node, text)))
    }
}

#[derive(Clone)]
pub(super) struct ExportFile {
    pub(super) locator: Arc<Locator>,
    pub(super) revision: SourceRev,
    pub(super) text: Arc<String>,
    pub(super) keep_docs: bool,
}

pub(super) struct CompletionExport {
    pub(super) doc: Option<Arc<str>>,
    pub(super) symbol: Symbol,
    pub(super) revision: SourceRev,
    pub(super) imports: Arc<[Import]>,
    pub(super) details: Option<TypeDetails>,
    pub(super) default: Option<&'static str>,
    // Scoped to one sliced spec or group, never cached by the locator.
    pub(super) initializer: Option<Rc<Source>>,
    description: Description,
}

// Restrict inference to one local operand. Calls must resolve to a type.
fn local_initializer(mut node: tree_sitter::Node<'_>, text: &str) -> bool {
    for _ in 0..32 {
        match node.kind() {
            "parenthesized_expression" => {
                let Some(child) = symbols::only_named_child(node) else {
                    return false;
                };
                node = child;
            }
            "unary_expression"
                if node
                    .child_by_field_name("operator")
                    .is_some_and(|op| matches!(op.kind(), "&" | "*")) =>
            {
                let Some(operand) = node.child_by_field_name("operand") else {
                    return false;
                };
                node = operand;
            }
            "identifier" | "true" | "false" => return true,
            "call_expression" => {
                return node.child_by_field_name("type_arguments").is_none()
                    && node.child_by_field_name("function").is_some_and(|callee| {
                        callee.kind() == "identifier"
                            && !matches!(&text[callee.byte_range()], "new" | "make")
                    });
            }
            "type_conversion_expression" => {
                return node
                    .child_by_field_name("type")
                    .is_some_and(|ty| !matches!(ty.kind(), "generic_type" | "parenthesized_type"));
            }
            _ => return false,
        }
    }
    false
}

impl CompletionExport {
    pub(super) fn describe(&self, kind: Kind, deprecated: bool) -> Description {
        let mut description = self.description.clone();
        if description.kind != Kind::CONSTANT {
            description.kind = kind;
        }
        description.deprecated &= deprecated;
        description
    }
}

impl ExportFile {
    pub(super) fn get(
        &self,
        parser: &mut Parser,
        path: &Path,
        name: &str,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Result<CompletionExport, Route>> {
        let Some(spec) = self.locator.entries.get(name) else {
            return Ok(Err(Route::MissingName));
        };
        self.get_spec(parser, path, name, spec, cancelled)
    }

    fn get_spec(
        &self,
        parser: &mut Parser,
        path: &Path,
        name: &str,
        spec: &Spec,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Result<CompletionExport, Route>> {
        // Implicit const expressions must be evaluated with the previous full
        // spec (and iota position). Never treat an isolated one as untyped.
        if spec.inherited {
            return Ok(Err(Route::InheritedConst));
        }
        let Some(source) = self
            .locator
            .slice(parser, path, &self.text, &[spec], cancelled)?
        else {
            return Ok(Err(Route::UnreliableSyntax));
        };
        let symbols = symbols::collect_cancellable(
            &source.tree,
            &source.text,
            |node| source.range(node),
            cancelled.unwrap_or(&AtomicBool::new(false)),
        )?;
        self.extract(
            &self.initializer_source(source),
            &symbols,
            spec,
            name,
            None,
            cancelled,
        )
    }

    /// Parse only selected siblings in source order. One contiguous spec can
    /// declare multiple names, so include its bytes just once. A damaged batch
    /// is retried per name through the same conservative fallback as before.
    pub(super) fn grouped<'a>(
        &self,
        parser: &mut Parser,
        path: &Path,
        names: impl Iterator<Item = &'a str>,
        cancelled: Option<&AtomicBool>,
    ) -> Result<HashMap<String, CompletionExport>> {
        let mut groups = HashMap::<usize, Vec<(&str, &Spec)>>::new();
        for name in names {
            check_optional_cancelled(cancelled)?;
            if let Some(spec) = self.locator.entries.get(name)
                && let Some(id) = spec.group
                && !spec.inherited
            {
                groups
                    .entry(id.get() as usize)
                    .or_default()
                    .push((name, spec));
            }
        }
        let mut exports = HashMap::new();
        for mut group in groups.into_values().filter(|group| group.len() > 1) {
            check_optional_cancelled(cancelled)?;
            group.sort_unstable_by_key(|(_, spec)| spec.name.start);
            let mut fallback = None;
            for batch in group.chunks(64) {
                let specs = batch.iter().map(|(_, spec)| *spec).collect::<Vec<_>>();
                let Some(source) = self
                    .locator
                    .slice(parser, path, &self.text, &specs, cancelled)?
                else {
                    continue;
                };
                let symbols = symbols::collect_cancellable(
                    &source.tree,
                    &source.text,
                    |node| source.range(node),
                    cancelled.unwrap_or(&AtomicBool::new(false)),
                )?;
                let source = self.initializer_source(source);
                crate::telemetry::export_route(Route::GroupBatch);
                for &(name, spec) in batch {
                    if let Ok(export) = self.extract(
                        &source,
                        &symbols,
                        spec,
                        name,
                        Some(&mut fallback),
                        cancelled,
                    )? {
                        exports.insert(name.to_owned(), export);
                    }
                }
            }
        }
        Ok(exports)
    }

    fn initializer_source(&self, mut source: Source) -> Rc<Source> {
        source.imports = self.locator.imports.clone();
        Rc::new(source)
    }

    fn extract(
        &self,
        source: &Rc<Source>,
        symbols: &symbols::FileSymbols,
        spec: &Spec,
        name: &str,
        group: Option<&mut Option<Arc<str>>>,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Result<CompletionExport, Route>> {
        let Some(symbol) = symbols.declaration(name).cloned() else {
            return Ok(Err(Route::MissingName));
        };
        let Some(node) = source
            .lines
            .node_at_range(&source.tree, &source.text, symbol.range)
            .filter(|node| node.byte_range() == bytes(&spec.name))
        else {
            return Ok(Err(Route::UnreliableSyntax));
        };
        if node.is_missing() || node.has_error() {
            return Ok(Err(Route::UnreliableSyntax));
        }
        let expression = match &symbol.kind {
            SymbolKind::InferredValue {
                initializer,
                result_index: 0,
            } => source
                .tree
                .root_node()
                .named_descendant_for_byte_range(initializer.start, initializer.end)
                .filter(|node| node.byte_range() == *initializer),
            _ => None,
        };
        // The full declaration InitStub uses this exact literal classification.
        let default = expression.and_then(untyped_default);
        let initializer = expression
            .filter(|node| default.is_some() || local_initializer(*node, &source.text))
            .map(|_| Rc::clone(source));
        let (description, doc) = if let Some(fallback) = group {
            let Some(owner) = super::render::owner(node) else {
                return Ok(Err(Route::UnreliableSyntax));
            };
            let mut description =
                super::render::describe_owner(Some(owner), &source.text, name, Kind::TEXT);
            let doc =
                crate::semantic::presentation::grouped_documentation(owner, &source.text, fallback);
            description.deprecated = doc.contains("Deprecated:");
            (
                description,
                (self.keep_docs && !doc.is_empty()).then_some(doc),
            )
        } else {
            let (description, doc) = describe_with_docs(source, symbol.range, name, Kind::TEXT);
            (
                description,
                (self.keep_docs && !doc.is_empty()).then(|| Arc::from(doc)),
            )
        };
        check_optional_cancelled(cancelled)?;
        Ok(Ok(CompletionExport {
            doc,
            symbol,
            revision: self.revision.clone(),
            imports: self.locator.imports.clone(),
            details: symbols.type_details(name).cloned(),
            default,
            initializer,
            description,
        }))
    }
}
