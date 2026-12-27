//! Go inserts semicolons at some newlines that tree-sitter-go accepts as trivia.
//! Check the gaps at list boundaries without changing the tree used by completion.

use std::sync::atomic::AtomicBool;

use anyhow::Result;
use tree_sitter::Node;

use super::super::{WalkControl, WalkMode, walk};
use super::{DiagnosticItem, DocumentSnapshot, checkpoint, syntax_error};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    Children,
    Token,
    Gap,
}

pub fn collect(
    document: &DocumentSnapshot<'_>,
    items: &mut Vec<DiagnosticItem>,
    cancelled: Option<&AtomicBool>,
    mut on_progress: impl FnMut(Progress),
) -> Result<()> {
    let mut poll = |step| {
        on_progress(step);
        checkpoint(cancelled)
    };
    let holes = document.indexed().scalar_holes();
    visit_lists(
        document.root_node(),
        document.text(),
        cancelled,
        &mut poll,
        |start| {
            holes
                .binary_search_by_key(&start, |hole| hole.range.start)
                .is_ok()
        },
        |range, message| items.push(syntax_error(document, range, message)),
    )
}

pub(in crate::semantic) fn valid_list_boundaries(
    root: Node<'_>,
    text: &str,
    cancelled: Option<&AtomicBool>,
) -> Result<bool> {
    let mut valid = true;
    visit_lists(
        root,
        text,
        cancelled,
        &mut |_| checkpoint(cancelled),
        |_| false,
        |_, _| valid = false,
    )?;
    Ok(valid)
}

fn visit_lists(
    root: Node<'_>,
    text: &str,
    cancelled: Option<&AtomicBool>,
    poll: &mut impl FnMut(Progress) -> Result<()>,
    cropped: impl Fn(usize) -> bool,
    mut report: impl FnMut(std::ops::Range<usize>, &'static str),
) -> Result<()> {
    // A parser error elsewhere in the same declaration must not hide intact lists.
    walk(
        root,
        cancelled,
        WalkMode::Recover {
            dirty: None,
            damaged_only: false,
        },
        |node, kind, _, _| {
            match kind {
                "literal_value" if cropped(node.start_byte() + 1) => {
                    // The cropped body retains its braces and possibly comments.
                    // Its closing brace is still a real token for the outer list.
                    return Ok(WalkControl::Skip);
                }
                "literal_value"
                | "keyed_element"
                | "argument_list"
                | "variadic_argument"
                | "type_conversion_expression"
                | "parameter_list"
                | "parameter_declaration"
                | "variadic_parameter_declaration"
                | "type_parameter_list"
                | "type_parameter_declaration"
                | "type_arguments"
                | "type_instantiation_expression"
                | "index_expression"
                | "slice_expression"
                | "parenthesized_expression" => {
                    check_boundaries(text, node, &mut report, poll)?;
                }
                "interpreted_string_literal" | "raw_string_literal" => {
                    return Ok(WalkControl::Skip);
                }
                _ => {}
            }
            Ok(WalkControl::Children)
        },
    )
}

fn check_boundaries(
    text: &str,
    node: Node<'_>,
    report: &mut impl FnMut(std::ops::Range<usize>, &'static str),
    poll: &mut impl FnMut(Progress) -> Result<()>,
) -> Result<()> {
    let kind = node.kind();
    // On one line only the two grammars admitting an empty list followed
    // by a comma can produce a finding. Avoid rescanning ordinary calls.
    if node.start_position().row == node.end_position().row
        && !matches!(kind, "literal_value" | "parameter_list")
    {
        return Ok(());
    }
    if node.has_error()
        && node
            .child(node.child_count().saturating_sub(1))
            .is_some_and(|last| last.is_missing())
    {
        return Ok(());
    }
    let mut previous = None;
    for (i, child) in node.children(&mut node.walk()).enumerate() {
        if i & 255 == 0 {
            poll(Progress::Children)?;
        }
        // ERROR is also extra. Never look through a recovery site for a token.
        if child.is_error() || child.is_missing() {
            previous = None;
            continue;
        }
        if child.is_extra() {
            continue;
        }
        let Some(left) = previous.replace(child) else {
            continue;
        };
        let marker = child.kind();
        if marker == ","
            && matches!(
                (kind, left.kind()),
                ("literal_value", "{") | ("parameter_list", "(")
            )
            && !node.has_error()
        {
            report(child.byte_range(), "Unexpected ','");
            continue;
        }
        if !left.is_named() || left.start_position().row == child.start_position().row {
            continue;
        }
        let message = match (kind, marker) {
            (_, ",") => "Unexpected newline before ','",
            ("keyed_element" | "slice_expression", ":") => "Unexpected newline before ':'",
            ("variadic_argument" | "variadic_parameter_declaration", "...") => {
                "Unexpected newline before '...'"
            }
            ("literal_value", "}") => "Missing ',' before newline in composite literal",
            ("argument_list", ")") => "Missing ',' before newline in argument list",
            ("type_conversion_expression", ")") => "Missing ',' before newline in type conversion",
            ("parameter_list", ")") => "Missing ',' before newline in parameter list",
            ("type_parameter_list", "]") => "Missing ',' before newline in type parameter list",
            ("type_arguments" | "type_instantiation_expression", "]") => {
                "Missing ',' before newline in type argument list"
            }
            // A single type argument such as f[int] can also parse as an index.
            ("index_expression" | "slice_expression", "]") => "Unexpected newline before ']'",
            ("parenthesized_expression", ")") => "Unexpected newline before ')'",
            _ => continue,
        };
        let Some(token) = semicolon_token(left, poll)? else {
            continue;
        };
        // Include trailing comments, even when attached to the element, but
        // exclude the contents of the token itself (e.g. a multiline raw string).
        let gap = &text.as_bytes()[token.end_byte()..child.start_byte()];
        for chunk in gap.chunks(4096) {
            poll(Progress::Gap)?;
            if chunk.contains(&b'\n') {
                report(token.byte_range(), message);
                break;
            }
        }
    }
    Ok(())
}

fn semicolon_token<'t>(
    mut node: Node<'t>,
    poll: &mut impl FnMut(Progress) -> Result<()>,
) -> Result<Option<Node<'t>>> {
    // An error in a key or an earlier operand leaves the right edge intact.
    // Stop only if recovery affects the path to the last non-comment token.
    loop {
        if node.is_error() || node.is_missing() {
            return Ok(None);
        }
        // Strings have quote/content children but form one atomic Go token.
        if matches!(
            node.kind(),
            "interpreted_string_literal" | "raw_string_literal"
        ) {
            return Ok((!node.has_error()).then_some(node));
        }
        if node.child_count() == 0 {
            break;
        }
        poll(Progress::Token)?;
        let mut last = node.child(node.child_count() - 1).expect("last child");
        while last.kind() == "comment" {
            poll(Progress::Token)?;
            let Some(previous) = last.prev_sibling() else {
                return Ok(None);
            };
            last = previous;
        }
        node = last;
    }
    let inserts = matches!(
        node.kind(),
        "identifier"
            | "blank_identifier"
            | "field_identifier"
            | "type_identifier"
            | "package_identifier"
            | "label_name"
            | "true"
            | "false"
            | "nil"
            | "iota"
            | "int_literal"
            | "float_literal"
            | "imaginary_literal"
            | "rune_literal"
            | "break"
            | "continue"
            | "fallthrough"
            | "return"
            | "++"
            | "--"
            | ")"
            | "]"
            | "}"
    );
    Ok(inserts.then_some(node))
}
