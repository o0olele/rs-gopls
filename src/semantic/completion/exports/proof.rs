//! A balanced token stream is not a reliable package scope. Check the
//! declarations with Go's parser before negative name lookups or doc delivery.
//! Generated files often have thousands of identical declaration tails.
use super::*;
use crate::semantic::diagnostics::{has_reliable_package_scope, valid_list_boundaries};
use std::collections::HashSet;

mod subset;
pub(super) use subset::{Form, body_end};

// Keep seeks within a small range table. Leave room for a repeated
// package clause and the suffix after the last omission.
const RANGE_LIMIT: usize = if crate::semantic::source::MAX_INCLUDED_RANGES < 1024 {
    crate::semantic::source::MAX_INCLUDED_RANGES
} else {
    1024
};
const TARGET_GAPS: usize = 254;

#[derive(Default)]
pub(super) struct Proof<'a> {
    tails: HashSet<(Decl, Option<usize>, &'a str)>,
    // A single proved body can be represented by its empty brace pair.
    // Keep exact bytes on both sides, including the braces themselves.
    shapes: HashSet<(Decl, Option<usize>, &'a str, Form, &'a str)>,
    omit: Vec<Range<usize>>,
    pub(super) package_clause: Range<usize>,
    // (exclusive byte end, exclusive omission index), recorded only
    // between complete top-level declarations, never within a group.
    cuts: Vec<(usize, usize)>,
    blocks: Vec<Range<usize>>,
    folded: Vec<(Range<usize>, Form)>,
}

impl<'a> Proof<'a> {
    fn batch_start(&self) -> usize {
        self.cuts.last().map_or(0, |&(_, index)| index)
    }

    pub(super) fn declaration_boundary(&mut self, at: usize) {
        if self.omit.len() - self.batch_start() >= TARGET_GAPS.min(RANGE_LIMIT - 2) {
            self.cuts.push((at, self.omit.len()));
        }
    }

    pub(super) fn observe(
        &mut self,
        text: &'a str,
        kind: Decl,
        group: Option<usize>,
        name: Option<Range<usize>>,
        declaration: Range<usize>,
        trailing: usize,
        bodies: &[Range<usize>],
        folds: &[(Range<usize>, Form)],
    ) {
        // A single enormous grouped declaration is indivisible. Keep
        // excess bodies in the parser input, with no omission witnesses.
        let gaps = self.omit.len() - self.batch_start();
        if bodies.len().max(folds.len()).max(1) > RANGE_LIMIT - 2 - gaps {
            return;
        }
        if kind == Decl::Func {
            // Verify every omission against the actual parser block below.
            self.blocks.extend_from_slice(bodies);
            self.omit.extend_from_slice(bodies);
            return;
        }
        let Some(name) = name.filter(|name| text[name.clone()].is_ascii()) else {
            return;
        };
        if !matches!(kind, Decl::Var | Decl::Const | Decl::Type) {
            return;
        }
        // The lexer already required a single, non-keyword identifier here.
        // Keep one representative per group and identical parser input. A
        // decimal initializer needs no evidence beyond its lexical form.
        let suffix = &text[name.end..declaration.end];
        let tail = if matches!(kind, Decl::Var | Decl::Const)
            && let Some(value) = suffix.trim_start_matches([' ', '\t']).strip_prefix('=')
            && let digits = value.trim_start_matches([' ', '\t'])
            && !digits.is_empty()
            && (digits == "0" || !digits.starts_with('0'))
            && digits.bytes().all(|c| c.is_ascii_digit())
        {
            "=0"
        } else {
            suffix
        };
        let first = if let [(span, form)] = folds {
            // Each body was recognized independently. Only share the outer
            // grammar witness if the remaining suffix and hole kind match.
            self.shapes.insert((
                kind,
                group,
                &text[name.end..span.start],
                *form,
                &text[span.end..declaration.end],
            ))
        } else {
            self.tails.insert((kind, group, tail))
        };
        if first {
            // A repeated suffix is skipped as a whole. Never record nested
            // gaps or require witnesses for a declaration absent from the tree.
            for (span, form) in folds {
                self.omit.push(span.clone());
                self.folded.push((span.clone(), *form));
            }
        } else {
            let start = declaration.start;
            if gaps > 0
                && let Some(previous) = self.omit.last_mut()
                && text[previous.end..start]
                    .bytes()
                    .all(|b| b.is_ascii_whitespace())
            {
                previous.end = trailing;
            } else {
                self.omit.push(start..trailing);
            }
        }
    }

    pub(super) fn verify(
        mut self,
        parser: &mut Parser,
        lines: &LineIndex,
        text: &str,
        cancelled: Option<&AtomicBool>,
        metrics: &mut ScanMetrics,
    ) -> Result<Option<tree_sitter::Tree>> {
        metrics.proof_omitted_count = self.omit.len();
        self.cuts.push((text.len(), self.omit.len()));
        let mut first_tree = None;
        let (mut start, mut index) = (0, 0);
        let mut blocks = self.blocks.as_slice();
        let mut folded = self.folded.as_slice();
        let mut ranges = Vec::new();
        for (end, next) in self.cuts {
            check_optional_cancelled(cancelled)?;
            ranges.clear();
            let mut include = |span: Range<usize>| {
                if !span.is_empty() {
                    ranges.push(tree_sitter::Range {
                        start_byte: span.start,
                        end_byte: span.end,
                        start_point: lines.point(span.start),
                        end_point: lines.point(span.end),
                    });
                }
            };
            // The first batch owns every byte up to its cut, including
            // imports. Subsequent batches replay just the package clause.
            if start != 0 {
                include(self.package_clause.clone());
            }
            for gap in &self.omit[index..next] {
                if gap.start < start || gap.end > end {
                    return Ok(None);
                }
                include(start..gap.start);
                start = gap.end;
            }
            include(start..end);
            start = end;
            index = next;
            debug_assert!(ranges.len() <= RANGE_LIMIT);
            #[cfg(test)]
            {
                metrics.proof_ranges = metrics.proof_ranges.max(ranges.len());
            }
            metrics.proof_batches += 1;
            if metrics.flight_id.is_some() || cfg!(test) {
                metrics.proof_bytes = metrics.proof_bytes.saturating_add(
                    ranges
                        .iter()
                        .map(|r| r.end_byte - r.start_byte)
                        .sum::<usize>(),
                );
            }
            let Some(tree) = parse_included(parser, text, &ranges, None, cancelled)? else {
                return Ok(None);
            };
            let root = tree.root_node();
            let (here, rest) =
                folded.split_at(folded.iter().take_while(|(r, _)| r.start < end).count());
            folded = rest;
            let (bodies, rest) =
                blocks.split_at(blocks.iter().take_while(|r| r.start < end).count());
            blocks = rest;
            if root.has_error()
                || !has_reliable_package_scope(root, cancelled)?
                || !valid_list_boundaries(root, text, cancelled)?
                || !witnesses(root, here, cancelled)?
                || !block_witnesses(root, bodies, cancelled)?
            {
                return Ok(None);
            }
            if first_tree.is_none() {
                first_tree = Some(tree);
            }
        }
        debug_assert!(blocks.is_empty() && folded.is_empty());
        Ok(first_tree)
    }
}

fn block_witnesses(
    root: tree_sitter::Node<'_>,
    bodies: &[Range<usize>],
    cancelled: Option<&AtomicBool>,
) -> Result<bool> {
    let mut blocks = bodies.iter().peekable();
    for decl in root.named_children(&mut root.walk()) {
        if blocks.peek().is_none() {
            break;
        }
        check_optional_cancelled(cancelled)?;
        if matches!(decl.kind(), "function_declaration" | "method_declaration")
            && let Some(body) = decl.child_by_field_name("body")
            && blocks
                .peek()
                .is_some_and(|b| b.start == body.start_byte() + 1)
        {
            let skipped = blocks.next().unwrap();
            if skipped.end + 1 != body.end_byte() || body.named_child_count() != 0 {
                return Ok(false);
            }
        }
    }
    Ok(blocks.next().is_none())
}

// The surrounding grammar is authoritative. A balanced brace pair after "="
// might be a function literal block. Check both original offsets and the
// actual parent kind of every retained pair with a single ordered cursor walk.
fn witnesses(
    root: tree_sitter::Node<'_>,
    folded: &[(Range<usize>, Form)],
    cancelled: Option<&AtomicBool>,
) -> Result<bool> {
    if folded.is_empty() {
        return Ok(true);
    }
    let mut cursor = root.walk();
    let mut pending = folded.iter();
    let mut target = pending.next().unwrap();
    loop {
        check_optional_cancelled(cancelled)?;
        let node = cursor.node();
        let (span, form) = target;
        if node.start_byte() >= span.start {
            return Ok(false);
        }
        if node.end_byte() > span.start {
            if node.end_byte() == span.end + 1 && node.kind() == form.node_kind() {
                let n = node.child_count();
                if n < 2
                    || !node
                        .child(n - 2)
                        .is_some_and(|open| open.kind() == "{" && open.end_byte() == span.start)
                    || !node
                        .child(n - 1)
                        .is_some_and(|close| close.kind() == "}" && close.start_byte() == span.end)
                {
                    return Ok(false);
                }
                let Some(next) = pending.next() else {
                    return Ok(true);
                };
                target = next;
            } else if cursor.goto_first_child() {
                continue;
            } else {
                return Ok(false);
            }
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return Ok(false);
            }
        }
    }
}
