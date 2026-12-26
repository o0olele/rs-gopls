use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};

use lsp_types::{
    CompletionItem, CompletionItemKind as Kind, CompletionResponse, CompletionTextEdit, Position,
    TextEdit,
};
use serde_json::{Value, json};

use crate::semantic::source::{LineIndex, Source, node_text};
use crate::test_support::{TestProject, TestSession};
use crate::workspace::Workspace;

use super::cursor::{LiteralMode, Probe, Site};
use super::*;

mod perf_auto_import_resolve;
mod perf_p0;
mod perf_p1;
mod perf_p1_imports;
mod perf_p1_snapshot;

fn marked(text: &str) -> (String, Position) {
    let (left, right) = text.split_once('¦').expect("source needs a cursor");
    let line = left.bytes().filter(|byte| *byte == b'\n').count();
    let column = left.rsplit('\n').next().unwrap().encode_utf16().count();
    (
        format!("{left}{right}"),
        Position::new(line as u32, column as u32),
    )
}

fn install(engine: &mut Engine, workspace: Workspace, use_sdk: bool) {
    assert!(engine.install_workspace(engine.workspace_load(), workspace));
    if !use_sdk {
        engine.completion_imports.use_empty_sdk(
            engine.state.completion_graph_generation,
            engine.state.workspace.as_ref().unwrap(),
        );
    }
}

fn engine() -> (TestProject, Engine, PathBuf) {
    let project = TestProject::new();
    let path = project.write("sample.go", "package sample\n");
    let mut engine = Engine::new(project.root.clone());
    install(&mut engine, project.workspace(&["sample.go"], false), false);
    (project, engine, path)
}

fn open(engine: &mut Engine, path: &Path, text: &str, version: i32) -> (String, Position) {
    let (text, position) = marked(text);
    engine.open(path.to_owned(), text.clone(), version).unwrap();
    (text, position)
}

fn items(
    engine: &mut Engine,
    path: &Path,
    position: Position,
    caps: &CompletionClientCapabilities,
) -> Vec<CompletionItem> {
    let result = match engine.complete(path, position, None, caps).unwrap() {
        QueryProgress::Ready(result) => result,
        QueryProgress::Pending(load) => panic!("unexpected workspace load {load:?}"),
        QueryProgress::Searching(mut task) => {
            while !task.advance(engine).unwrap() {}
            task.finish()
        }
    };
    let CompletionResponse::Array(items) = result else {
        panic!("expected a complete response")
    };
    items
}

fn profiled_items(
    engine: &mut Engine,
    path: &Path,
    position: Position,
) -> (Vec<CompletionItem>, (usize, usize)) {
    let trace = Trace::for_test(path, position);
    let generation = engine.state.completion_graph_generation;
    let caps = CompletionClientCapabilities {
        resolve_documentation: true,
        ..Default::default()
    };
    let progress = {
        let mut snapshot = engine.snapshot();
        let document = completion_document(&mut snapshot, path, Some(&trace))
            .unwrap()
            .unwrap();
        snapshot
            .complete_document(document, position, &caps, Some(generation), Some(&trace))
            .unwrap()
    };
    let response = match progress {
        QueryProgress::Ready((response, _)) => response,
        QueryProgress::Searching(mut task) => {
            while !task.advance(engine).unwrap() {}
            task.finish()
        }
        QueryProgress::Pending(load) => panic!("unexpected workspace load {load:?}"),
    };
    let CompletionResponse::Array(items) = response else {
        panic!("expected full completion")
    };
    (items, trace.body_reads())
}

fn complete(engine: &mut Engine, path: &Path, text: &str) -> Vec<CompletionItem> {
    let (_, position) = open(engine, path, text, 1);
    items(
        engine,
        path,
        position,
        &CompletionClientCapabilities::default(),
    )
}

fn item<'a>(items: &'a [CompletionItem], label: &str) -> &'a CompletionItem {
    items
        .iter()
        .find(|item| item.label == label)
        .unwrap_or_else(|| panic!("missing {label:?} in {:?}", labels(items)))
}

fn labels(items: &[CompletionItem]) -> Vec<&str> {
    items.iter().map(|item| item.label.as_str()).collect()
}

fn assert_labels(items: &[CompletionItem], present: &[&str], absent: &[&str]) {
    let labels = labels(items);
    for name in present {
        assert!(labels.contains(name), "missing {name:?} in {labels:?}");
    }
    for name in absent {
        assert!(!labels.contains(name), "unexpected {name:?} in {labels:?}");
    }
}

fn edit(item: &CompletionItem) -> TextEdit {
    match item.text_edit.as_ref().unwrap() {
        CompletionTextEdit::Edit(edit) => edit.clone(),
        CompletionTextEdit::InsertAndReplace(edit) => {
            TextEdit::new(edit.replace, edit.new_text.clone())
        }
    }
}

fn apply(text: &str, item: &CompletionItem) -> String {
    let lines = LineIndex::new(text);
    let mut edits = item.additional_text_edits.clone().unwrap_or_default();
    edits.push(edit(item));
    let mut edits: Vec<_> = edits
        .into_iter()
        .map(|edit| {
            (
                lines.offset(text, edit.range.start).unwrap()
                    ..lines.offset(text, edit.range.end).unwrap(),
                edit.new_text,
            )
        })
        .collect();
    edits.sort_by_key(|(range, _)| std::cmp::Reverse(range.start));
    let mut text = text.to_owned();
    let mut last = text.len();
    for (range, insert) in edits {
        assert!(range.end <= last);
        last = range.start;
        text.replace_range(range, &insert);
    }
    text
}

fn assert_go_syntax(engine: &mut Engine, text: String) {
    let source = Source::parse(
        engine.state.snapshot(false).parser(),
        PathBuf::new(),
        text,
        None,
    )
    .unwrap();
    let root = source.tree.root_node();
    assert!(!root.has_error(), "{}\n{}", source.text, root.to_sexp());
}

#[test]
fn unfinished_selectors_preserve_the_receiver_at_eof_before_a_closer_and_before_statements() {
    let (_project, mut engine, path) = engine();
    let header = "package sample\ntype T struct{ Bar int; Baz int }\nfunc f(foo T) {\n";
    for (suffix, expected) in [
        ("_ = foo.¦", "Bar"),
        ("_ = foo.¦\n}", "Bar"),
        ("println(foo.¦)\n}", "Bar"),
        ("_ = foo.¦\nbar()\n}", "Bar"),
        ("_ = foo.Ba¦r\n}", "Bar"),
        ("_ = foo.¦\r\nbar()\r\n}", "Bar"),
    ] {
        let text = format!("{header}{suffix}");
        let (buffer, position) = open(&mut engine, &path, &text, 1);
        let items = items(
            &mut engine,
            &path,
            position,
            &CompletionClientCapabilities::default(),
        );
        let result = item(&items, expected);
        assert_eq!(result.kind, Some(Kind::FIELD), "{text}");
        let applied = apply(&buffer, result);
        assert!(applied.contains("foo.Bar"), "{applied}");
        assert_eq!(applied.contains("bar()"), text.contains("bar()"));
        assert!(!applied.contains("foo.Barr"));
    }
}

#[test]
fn computes_utf16_replacements_in_the_middle_of_a_selector() {
    let (_project, mut engine, path) = engine();
    let source =
        "package sample\ntype T struct{ 名称 int }\nfunc f(foo T) { _ = \"😀中\"; _ = foo.名¦称 }";
    let (buffer, position) = open(&mut engine, &path, source, 1);
    let items = items(
        &mut engine,
        &path,
        position,
        &CompletionClientCapabilities::default(),
    );
    let edit = edit(item(&items, "名称"));
    assert_eq!(edit.range.start, Position::new(2, position.character - 1));
    assert_eq!(edit.range.end, Position::new(2, position.character + 1));
    assert_eq!(edit.new_text, "名称");
    assert_eq!(
        position.character as usize,
        buffer
            .lines()
            .nth(2)
            .unwrap()
            .split("称 }")
            .next()
            .unwrap()
            .encode_utf16()
            .count()
    );
}

#[test]
fn syntax_only_contexts_complete_without_an_installed_graph() {
    let project = TestProject::new();
    let path = project.root.join("go-name/future_test.go");
    project.write("go-name/old.go", "// 包\npackage real\n");
    let mut engine = Engine::new(project.root.clone());
    let caps = CompletionClientCapabilities::default();
    for (text, present) in [
        ("package ¦", &["main", "real", "real_test", "go_name"][..]),
        (
            "package sample\n¦",
            &["package", "import", "func", "type", "const", "var"][..],
        ),
        (
            "package sample\nfunc f() { goto ¦\nAfter: return }",
            &["After"][..],
        ),
    ] {
        let (_, position) = open(&mut engine, &path, text, 1);
        let QueryProgress::Ready(CompletionResponse::Array(items)) =
            engine.complete(&path, position, None, &caps).unwrap()
        else {
            panic!("syntax-only completion waited for graph at {text}");
        };
        assert_labels(&items, present, &[]);
    }
}

#[test]
fn suppresses_comments_strings_runes_and_numbers_even_in_malformed_source() {
    let project = TestProject::new();
    let path = project.root.join("sample.go");
    let mut engine = Engine::new(project.root.clone());
    let caps = CompletionClientCapabilities::default();
    for text in [
        "package sample\n// abc¦",
        "package sample\n/* abc¦ def */",
        "package sample\n/* abc\n def¦",
        "package sample\nvar _ = \"abc¦\"",
        "package sample\nvar _ = \"abc¦",
        "package sample\nvar _ = `abc\n¦def`",
        "package sample\nvar _ = `abc\n¦def",
        "package sample\nvar _ = '\\n¦'",
        "package sample\nvar _ = 42¦",
        "package sample\nvar _ = 3.14¦",
        "package sample\nvar _ = 2.5i¦",
        "package sample\nvar _ = 1.¦",
    ] {
        let (_, position) = open(&mut engine, &path, text, 1);
        assert!(
            matches!(
                engine.complete(&path, position, None, &caps).unwrap(),
                QueryProgress::Ready(CompletionResponse::Array(items)) if items.is_empty()
            ),
            "{text}"
        );
    }
}

#[test]
fn classifies_incomplete_imports_types_struct_literals_and_qualified_types() {
    let (_project, mut engine, path) = engine();
    for (text, context) in [
        ("package sample\nimport \"fmt/¦", "import"),
        ("package sample\nimport \"¦", "import"),
        ("package sample\nimport (\n  alias \"ab/¦cd\"\n)", "import"),
        ("package sample\nfunc f(a ¦", "type"),
        ("package sample\nvar t pkg.¦", "qualified type"),
        ("package sample\nvar _ = S{¦", "both"),
        (
            "package sample\nfunc f() {\n\t_ = S{¦\n\t_ = S{1, 2}\n}\n",
            "both",
        ),
        ("package sample\nvar _ = S{Fi¦: 1}", "key"),
        ("package sample\nvar _ = S{Fi: 1¦}", "suppressed"),
        ("package sample\nvar _ = S{Fi: ¦}", "value"),
        ("package sample\nvar _ = S{Fi: input.(T¦)}", "type"),
    ] {
        let (_, position) = open(&mut engine, &path, text, 1);
        let mut snapshot = engine.snapshot();
        let document = snapshot.document(&path).unwrap().unwrap();
        let probe = Probe::new(&document, snapshot.parser(), position, None, None)
            .unwrap()
            .unwrap();
        let source = probe.source(&document);
        let actual = match probe.site(source, document.text(), None).unwrap() {
            Site::ImportPath { .. } => "import",
            Site::TypePosition { .. } => "type",
            Site::Selector {
                types_only: true,
                receiver,
                ..
            } => {
                assert_eq!(node_text(receiver, &source.text), "pkg");
                "qualified type"
            }
            Site::StructLiteral {
                mode: LiteralMode::KeysOnly,
                ..
            } => "key",
            Site::StructLiteral {
                mode: LiteralMode::ValuesOnly,
                ..
            } => "value",
            Site::StructLiteral {
                mode: LiteralMode::KeysAndValues,
                ..
            } => "both",
            Site::Suppressed => "suppressed",
            _ => "other",
        };
        assert_eq!(
            actual,
            context,
            "{text}\n{}",
            source.tree.root_node().to_sexp()
        );
    }
}

fn listing(project: &TestProject, packages: &[Value], tests: bool) -> Workspace {
    Workspace::from_test_listing(
        std::slice::from_ref(&project.root),
        &packages
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
        tests,
    )
}

fn pkg(dir: impl AsRef<Path>, import_path: &str, name: &str, files: &[&str]) -> Value {
    json!({ "Dir": dir.as_ref(), "ImportPath": import_path, "Name": name, "GoFiles": files })
}

const CONTROL_HEADER: &str = concat!(
    "package sample\n\nimport \"flag\"\n\n",
    "type State struct {\n    Index bool\n    Inputs []int\n}\n\n",
    "func (State) Inspect() bool { return true }\n",
    "func mk() State { return State{} }\n",
    "func F[T any]() bool { return true }\n\n",
    "func use(s State, v any) {\n    ",
);

fn control_engine() -> (TestProject, Engine, PathBuf) {
    control_engine_with("")
}

fn control_engine_with(sibling: &str) -> (TestProject, Engine, PathBuf) {
    control_engine_with_imports(sibling, &[])
}

fn control_engine_with_imports(
    sibling: &str,
    imports: &[(&str, &str)],
) -> (TestProject, Engine, PathBuf) {
    let (project, mut engine, path) = engine();
    project.write("other.go", &format!("package sample\n{sibling}\n"));
    let flag = project.write(
        "flag/flag.go",
        concat!(
            "package flag\ntype Flag struct{ Name string }\ntype FlagSet struct{}\n",
            "type ErrorHandling int\nvar CommandLine *FlagSet\nfunc Int(name string) *int { return nil }\n",
            "func IntVar(p *int) {}\n",
        ),
    );
    let mut packages = vec![
        pkg(
            &project.root,
            "example.test/controlheader",
            "sample",
            &["sample.go", "other.go"],
        ),
        pkg(flag.parent().unwrap(), "flag", "flag", &["flag.go"]),
    ];
    for &(import, declarations) in imports {
        let name = import.rsplit('/').next().unwrap();
        let file = project.write(
            &format!("{import}/lib.go"),
            &format!("package {name}\n{declarations}\n"),
        );
        packages.push(pkg(file.parent().unwrap(), import, name, &["lib.go"]));
    }
    install(&mut engine, listing(&project, &packages, false), false);
    (project, engine, path)
}

const CONTROLS: [&str; 4] = ["if", "if true {} else if", "switch", "for"];

fn control_items(
    engine: &mut Engine,
    path: &Path,
    marked: &str,
    name: &str,
    expect_type: bool,
) -> Vec<CompletionItem> {
    let (text, position) = open(engine, path, marked, 1);
    {
        let mut snapshot = engine.snapshot();
        let document = snapshot.document(path).unwrap().unwrap();
        let probe = Probe::new(&document, snapshot.parser(), position, None, None)
            .unwrap()
            .unwrap();
        let source = probe.source(&document);
        let Site::Selector {
            receiver,
            types_only,
            ..
        } = probe.site(source, &text, None).unwrap()
        else {
            panic!("{marked}\n{}", source.tree.root_node().to_sexp());
        };
        assert_eq!(node_text(receiver, &source.text), name, "{marked}");
        // Ambiguous arguments are disambiguated during candidate collection.
        if cursor::selector_argument(probe.anchor(source), &source.text).is_none() {
            assert_eq!(
                types_only,
                expect_type,
                "{marked}\n{}",
                source.tree.root_node().to_sexp()
            );
        }
        assert_eq!(document.text(), text);
    }
    let results = items(engine, path, position, &Default::default());
    if expect_type {
        assert_labels(&results, &[], &["Int", "IntVar", "CommandLine"]);
    }
    results
}

#[test]
fn incomplete_control_header_members_and_edits() {
    let (_project, mut engine, path) = control_engine();
    for head in CONTROLS {
        for prefix in ["", "I", "In"] {
            for (receiver, expected) in [
                (
                    "flag",
                    &[("Int", Kind::FUNCTION), ("IntVar", Kind::FUNCTION)][..],
                ),
                (
                    "s",
                    &[
                        ("Index", Kind::FIELD),
                        ("Inputs", Kind::FIELD),
                        ("Inspect", Kind::METHOD),
                    ][..],
                ),
            ] {
                let start = format!("{CONTROL_HEADER}{head} {receiver}.");
                let text = format!("{start}{prefix}¦\n}}");
                let results = control_items(&mut engine, &path, &text, receiver, false);
                for &(label, kind) in expected {
                    let result = item(&results, label);
                    assert_eq!(result.kind, Some(kind), "{text}");
                    let call = if kind == Kind::FIELD { "" } else { "()" };
                    assert_eq!(
                        apply(&marked(&text).0, result),
                        format!("{start}{label}{call}\n}}")
                    );
                    assert!(result.additional_text_edits.is_none());
                }
            }
        }
    }
    for head in [
        "for range",
        "for _, v := range",
        "for _, s := range",
        "for _, s = range",
    ] {
        for prefix in ["", "In"] {
            let text = format!("{CONTROL_HEADER}{head} s.{prefix}¦\n}}");
            let results = control_items(&mut engine, &path, &text, "s", false);
            assert_eq!(item(&results, "Inputs").kind, Some(Kind::FIELD));
        }
    }
}

#[test]
fn incomplete_control_header_initializers_reuse_existing_bodies() {
    let (_project, mut engine, path) = control_engine();
    for head in CONTROLS {
        for tail in [
            "",
            "\n}",
            " {",
            " {\n}",
            " {}\n}",
            " { println(1) }\n}",
            " { // keep\nprintln(1) }\n}",
            " /* keep */ {}\n}",
        ] {
            for prefix in ["", "In"] {
                let start = format!("{CONTROL_HEADER}{head} x := flag.");
                let text = format!("{start}{prefix}¦{tail}");
                let results = control_items(&mut engine, &path, &text, "flag", false);
                for label in ["Int", "IntVar"] {
                    let result = item(&results, label);
                    assert_eq!(result.kind, Some(Kind::FUNCTION), "{text}");
                    assert_eq!(
                        apply(&marked(&text).0, result),
                        format!("{start}{label}(){tail}")
                    );
                }
            }
        }
    }
}

#[test]
fn incomplete_control_header_bindings_obey_initializer_and_body_boundaries() {
    let (_project, mut engine, path) = control_engine();
    let outer = "x := struct{ Inner int }{}\n    ";
    for head in CONTROLS {
        for prefix in ["", "In"] {
            for (receiver, statement, expected, absent) in [
                (
                    "x",
                    format!("{outer}{head} x := x.{prefix}¦"),
                    &["Inner"][..],
                    &["Index", "Inspect"][..],
                ),
                (
                    "x",
                    format!("{outer}{head} x := mk(); x.{prefix}¦"),
                    &["Index", "Inputs", "Inspect"],
                    &["Inner"],
                ),
                (
                    "flag",
                    format!("{head} flag := mk(); flag.{prefix}¦"),
                    &["Index", "Inputs", "Inspect"],
                    &["Int", "IntVar", "Flag"],
                ),
                (
                    "flag",
                    format!("{head} flag := flag.{prefix}¦"),
                    &["Int", "IntVar"],
                    &["Index", "Inspect"],
                ),
            ] {
                let text = format!("{CONTROL_HEADER}{statement}\n}}");
                let results = control_items(&mut engine, &path, &text, receiver, false);
                assert_labels(&results, expected, absent);
            }
        }
        let semicolon = if head == "for" { ";" } else { "" };
        let text = format!(
            "{CONTROL_HEADER}{outer}{head} x := mk(); x.Index{semicolon} {{}}\n_ = x.In¦\n}}"
        );
        let results = control_items(&mut engine, &path, &text, "x", false);
        assert_labels(&results, &["Inner"], &["Index", "Inspect"]);
    }
}

#[test]
fn incomplete_control_header_respects_type_positions_and_nested_expressions() {
    let (_project, mut engine, path) = control_engine();
    for pattern in [
        "var x flag.@",
        "type T flag.@",
        "var f func(x flag.@)",
        "var f func() flag.@",
        "_ = v.(flag.@)",
        "switch v.(type) { case flag.@: }",
        "if _, ok := v.(flag.@)",
        "if make(flag.@)",
        "if new(flag.@)",
        "if F[flag.@]()",
        "if func(flag.@) {}",
        "if x := (flag.@{}); x.Name != \"\" {}",
        "if true { var x flag.@ }",
        "select { default: var x flag.@ }",
        "if true {}\nvar x flag.@\n???",
    ] {
        for prefix in ["", "In"] {
            let statement = pattern.replace('@', &format!("{prefix}¦"));
            let text = format!("{CONTROL_HEADER}{statement}\n}}");
            let results = control_items(&mut engine, &path, &text, "flag", true);
            assert_labels(
                &results,
                if prefix.is_empty() {
                    &["Flag", "FlagSet"]
                } else {
                    &[]
                },
                &["Int", "IntVar", "CommandLine"],
            );
        }
    }
    let text = format!("{CONTROL_HEADER}if x := (flag.Flag¦{{}}); x.Name != \"\" {{}}\n}}");
    assert_labels(
        &control_items(&mut engine, &path, &text, "flag", true),
        &["Flag"],
        &[],
    );
    for statement in [
        "values := map[any]bool{}; if values[flag.In¦]",
        "values := map[any]func() bool{}; if values[flag.In¦]()",
        "make := func(any) bool { return true }; if make(flag.In¦)",
        "new := func(any) bool { return true }; if new(flag.In¦)",
        "if check(flag.In¦)",
        "if 变量 := flag.In¦",
        "if /* keep */ flag.In¦",
        "if true {}\n_ = flag.In¦\n???",
        "select { default: _ = flag.In¦ }",
    ] {
        let text = format!("{CONTROL_HEADER}{statement}\n}}");
        let results = control_items(&mut engine, &path, &text, "flag", false);
        assert_labels(&results, &["Int", "IntVar"], &[]);
    }
    for statement in ["// if flag.¦", "/* if flag.In¦ */", "_ = \"if flag.¦\""] {
        let text = format!("{CONTROL_HEADER}{statement}\n}}");
        assert!(complete(&mut engine, &path, &text).is_empty(), "{text}");
    }
    let text = format!(
        "{}if make(flag.In¦)\n}}",
        CONTROL_HEADER.replace("func use", "func make(any) bool { return true }\nfunc use")
    );
    let results = control_items(&mut engine, &path, &text, "flag", false);
    assert_labels(&results, &["Int", "IntVar"], &[]);
}

#[test]
fn incomplete_control_header_preserves_statement_boundaries_and_original_ranges() {
    let (_project, mut engine, path) = control_engine();
    for (head, name, word, result, insert) in [
        ("if", "s", "In¦dex", "Index", "Index"),
        ("if", "flag", "In¦t", "Int", "Int()"),
        ("if x :=", "flag", "¦", "Int", "Int()"),
        ("switch x := mk();", "x", "In¦", "Inspect", "Inspect()"),
        ("for x := mk();", "x", "¦", "Index", "Index"),
        ("for _, s := range", "s", "In¦", "Inputs", "Inputs"),
    ] {
        for tail in [
            "",
            " }",
            "\n}",
            " // keep",
            " // keep\n}",
            " /* keep */\n}",
            " /* keep\n*/ next := mk()\n}",
            " /* keep\n*/ (println)(1)\n}",
            "\n(println)(1)\n}",
            "\nprintln(s.Index)\n}",
            "\r\nnext := mk()\r\n}",
            " // keep\r\nnext := mk()\r\n}",
        ] {
            let before = format!("{CONTROL_HEADER}/*🙂*/ {head} {name}.");
            let text = format!("{before}{word}{tail}");
            let results = control_items(&mut engine, &path, &text, name, false);
            let (buffer, position) = marked(&text);
            let chosen = item(&results, result);
            assert_eq!(apply(&buffer, chosen), format!("{before}{insert}{tail}"));
            let start = marked(&format!("{before}¦")).1;
            let width = word.replace('¦', "").len() as u32;
            assert_eq!(
                edit(chosen).range,
                lsp_types::Range::new(start, Position::new(start.line, start.character + width))
            );
            let mut snapshot = engine.snapshot();
            let document = snapshot.document(&path).unwrap().unwrap();
            let probe = Probe::new(&document, snapshot.parser(), position, None, None)
                .unwrap()
                .unwrap();
            let source = probe.source(&document);
            let anchor = probe.anchor(source);
            let statement = cursor::ancestors(anchor)
                .find(|n| {
                    matches!(
                        n.kind(),
                        "if_statement" | "for_statement" | "expression_switch_statement"
                    )
                })
                .unwrap_or_else(|| panic!("{text}\n{}", source.tree.root_node().to_sexp()));
            assert!(source.text[statement.start_byte()..].starts_with(head));
            assert_eq!(
                probe.original_range(&document, 0..before.len()),
                Some(document.byte_range(0..before.len()))
            );
            assert_eq!(probe.original_range(&document, anchor.byte_range()), None);
            assert_eq!(
                probe.original_range(&document, before.len() - 1..statement.end_byte()),
                None
            );
            assert_eq!(
                probe.original_range(&document, anchor.end_byte()..statement.end_byte()),
                None
            );
            assert_eq!(
                probe.original_range(&document, source.text.len()..source.text.len()),
                tail.ends_with('}')
                    .then(|| document.byte_range(buffer.len()..buffer.len()))
            );
            if name == "x" {
                let bindings = crate::scope::visible_bindings(
                    source.tree.root_node(),
                    anchor.start_byte(),
                    &source.text,
                );
                let x = bindings.iter().find(|binding| binding.name == "x").unwrap();
                assert_eq!(
                    node_text(x.binding.initializer.unwrap(), &source.text),
                    "mk()"
                );
            }
            for token in [
                "// keep",
                "/* keep */",
                "/* keep\n*/",
                "(println)(1)",
                "println(s.Index)",
                "next := mk()",
                "}",
            ] {
                if !tail.contains(token) {
                    continue;
                }
                let offset = source.text.rfind(token).unwrap();
                let original = buffer.rfind(token).unwrap();
                assert!(offset >= statement.end_byte(), "{text}\n{}", source.text);
                assert_eq!(
                    probe.original_range(&document, offset..offset + token.len()),
                    Some(document.byte_range(original..original + token.len()))
                );
            }
        }
    }
}

#[test]
fn incomplete_control_header_keeps_calls_and_limits_probe_parses() {
    let (_project, mut engine, path) = control_engine();
    for (statement, parses) in [
        ("if s.Index¦ {}", 0),
        ("switch s.Index¦ {}", 0),
        ("for s.Index¦ {}", 0),
        ("for x := mk(); x.Index¦; {}", 0),
        ("_ = flag.In¦", 0),
        ("if true {}\n_ = flag.In¦\n???", 0),
        ("if s.¦ {}", 1),
        ("switch s.¦ {}", 1),
        ("for s.¦ {}", 1),
        ("for x := mk(); x.¦; {}", 1),
        ("_ = flag.¦", 1),
        ("for range s.¦ {}", 1),
        ("if x := (flag.Flag¦{}); x.Name != \"\" {}", 0),
        ("if new(flag.In¦) {}", 0),
        ("if F[flag.In¦]() {}", 0),
        ("if flag.In¦", 2),
        ("if x := mk(); x.In¦", 2),
    ] {
        let text = format!("{CONTROL_HEADER}{statement}\n}}");
        let (_, position) = open(&mut engine, &path, &text, 1);
        let mut snapshot = engine.snapshot();
        let document = snapshot.document(&path).unwrap().unwrap();
        cursor::PROBE_PARSES.set(0);
        let _ = Probe::new(&document, snapshot.parser(), position, None, None)
            .unwrap()
            .unwrap();
        assert_eq!(cursor::PROBE_PARSES.get(), parses, "{text}");
        let cancelled = std::sync::atomic::AtomicBool::new(true);
        assert!(
            Probe::new(
                &document,
                snapshot.parser(),
                position,
                None,
                Some(&cancelled)
            )
            .is_err()
        );
        assert_eq!(cursor::PROBE_PARSES.get(), parses);
    }
    let text = format!("{CONTROL_HEADER}if flag.In¦t() // keep\n}}");
    let results = control_items(&mut engine, &path, &text, "flag", false);
    let int = item(&results, "Int");
    assert_eq!(edit(int).new_text, "Int");
    assert_eq!(apply(&marked(&text).0, int), marked(&text).0);
}

#[test]
fn incomplete_control_header_maps_existing_delimiters_and_blocks() {
    let (_project, mut engine, path) = control_engine();
    for (statement, delimiter, inserted, name, label) in [
        (
            "if x := flag.In¦ { println(1) }",
            "{",
            "; true",
            "flag",
            "Int",
        ),
        (
            "switch x := flag.In¦ { println(1) }",
            "{",
            "default:",
            "flag",
            "Int",
        ),
        (
            "switch x := flag.In¦ { case true: println(1) }",
            "{",
            ";",
            "flag",
            "Int",
        ),
        (
            "switch x := mk(); x.In¦ { println(1) }",
            "{",
            "default:",
            "x",
            "Index",
        ),
        (
            "for x := mk(); x.In¦ { println(1) }",
            "{",
            ";",
            "x",
            "Index",
        ),
        ("for x := mk(); x.In¦;", ";", "{}", "x", "Index"),
        ("if flag.In¦t()", "()", "{}", "flag", "Int"),
        ("if x := mk(); x.In¦spect()", "()", "{}", "x", "Inspect"),
        ("if F[flag.¦]()", "]()", "{}", "flag", "Flag"),
    ] {
        let text = format!("{CONTROL_HEADER}{statement}\n    next := mk()\n}}");
        let results = control_items(&mut engine, &path, &text, name, label == "Flag");
        item(&results, label);
        let (buffer, position) = marked(&text);
        let mut snapshot = engine.snapshot();
        let document = snapshot.document(&path).unwrap().unwrap();
        let probe = Probe::new(&document, snapshot.parser(), position, None, None)
            .unwrap()
            .unwrap();
        let source = probe.source(&document);
        let anchor = probe.anchor(source);
        let find_after = |text: &str, start: usize, token: &str| {
            let at = start
                + text[start..]
                    .find(token)
                    .unwrap_or_else(|| panic!("{statement}: missing {token} in {text}"));
            at..at + token.len()
        };
        let added = find_after(&source.text, anchor.end_byte(), inserted);
        let list = cursor::ancestors(anchor)
            .find(|n| n.kind() == "statement_list")
            .unwrap();
        assert!(
            list.named_children(&mut list.walk()).any(|n| {
                n.kind() == "short_var_declaration" && node_text(n, &source.text) == "next := mk()"
            }),
            "{statement}\n{}",
            source.text
        );
        assert_eq!(
            probe.original_range(&document, added.clone()),
            None,
            "{statement}"
        );
        assert_eq!(
            probe.original_range(&document, added.start - 1..added.end + 1),
            None
        );
        for token in [delimiter, "println(1)", "next := mk()"] {
            if !buffer[probe.edit.replace.end..].contains(token) {
                continue;
            }
            let original = find_after(&buffer, probe.edit.replace.end, token);
            let repaired = find_after(&source.text, anchor.end_byte(), token);
            assert_eq!(
                probe.original_range(&document, repaired),
                Some(document.byte_range(original)),
                "{statement}"
            );
        }
    }
}

#[test]
fn incomplete_control_header_disambiguates_visible_operands() {
    let (_project, mut engine, path) = control_engine_with(concat!(
        "import \"flag\"\nvar m map[*flag.FlagSet]func() bool\n",
        "var slice []func() bool\nvar array [3]func() bool\n",
        "func G[T any]() bool { return true }\ntype Box[T any] struct{}\n",
        "func make(any) bool { return true }\nfunc new(any) bool { return true }",
    ));
    for pattern in [
        "if F[flag.@]",
        "if F[flag.@]()",
        "if !F[flag.@]()",
        "if true && F[flag.@]()",
        "if !G[flag.@]() {}",
        "if G[flag.@]",
        "if Box[flag.@]",
        "if Box[flag.@]()",
    ] {
        for prefix in ["", "In"] {
            let text = format!(
                "{CONTROL_HEADER}{}\n}}",
                pattern.replace('@', &format!("{prefix}¦"))
            );
            let results = control_items(&mut engine, &path, &text, "flag", true);
            if prefix.is_empty() {
                assert_labels(&results, &["Flag", "FlagSet"], &[]);
                assert_eq!(edit(item(&results, "Flag")).new_text, "Flag", "{text}");
            } else {
                assert_labels(&results, &["ErrorHandling"], &["Int", "IntVar"]);
            }
        }
    }
    for statement in [
        "if m[flag.Com¦]()",
        "if !m[flag.Com¦]() {}",
        "if slice[flag.Com¦]()",
        "if array[flag.Com¦]()",
        "F := m; if F[flag.Com¦]()",
        "if F := m; !F[flag.Com¦]()",
    ] {
        let text = format!("{CONTROL_HEADER}{statement}\n}}");
        let results = control_items(&mut engine, &path, &text, "flag", false);
        assert_labels(&results, &["CommandLine"], &[]);
    }
    for name in ["make", "new"] {
        let text = format!("{CONTROL_HEADER}if !{name}(flag.In¦)\n}}");
        assert_labels(
            &control_items(&mut engine, &path, &text, "flag", false),
            &["Int", "IntVar"],
            &[],
        );
    }
    // Without a declaration, keep the grammar's original type argument
    // or index interpretation even when adding the block changes it.
    let text = format!("{CONTROL_HEADER}if Unknown[flag.¦]\n}}");
    let results = control_items(&mut engine, &path, &text, "flag", true);
    assert_labels(&results, &["Flag", "FlagSet"], &[]);
    let text = format!("{CONTROL_HEADER}if !Unknown[flag.In¦]()\n}}");
    let results = control_items(&mut engine, &path, &text, "flag", false);
    assert_labels(&results, &["Int", "IntVar"], &[]);
}

#[test]
fn incomplete_control_header_resolves_shadowed_builtins() {
    let (_project, mut engine, path) = control_engine();
    for name in ["make", "new"] {
        let binding = format!("{name} := func(any) bool {{ return true }}");
        for statement in [
            format!("if {binding}; {name}(flag.In¦)"),
            format!("{binding}; if !{name}(flag.In¦) {{}}"),
            format!("{binding}; if true && {name}(flag.In¦)"),
        ] {
            let text = format!("{CONTROL_HEADER}{statement}\n}}");
            let results = control_items(&mut engine, &path, &text, "flag", false);
            assert_labels(&results, &["Int", "IntVar"], &[]);
        }
        let text = format!("{CONTROL_HEADER}if !{name}(flag.¦)\n}}");
        let results = control_items(&mut engine, &path, &text, "flag", true);
        assert_labels(&results, &["Flag", "FlagSet"], &[]);
    }
}

#[test]
fn incomplete_control_header_switch_guard_requires_a_value() {
    let (_project, mut engine, path) = control_engine();
    for head in ["switch", "switch x := mk();"] {
        let text = format!("{CONTROL_HEADER}{head} flag.¦\n}}");
        let results = control_items(&mut engine, &path, &text, "flag", false);
        assert_labels(&results, &["Int", "IntVar"], &["(type)"]);
    }
    for statement in ["switch v.¦", "switch flag := v; flag.¦", "switch v.¦ {}"] {
        let text = format!("{CONTROL_HEADER}{statement}\n}}");
        assert_labels(&complete(&mut engine, &path, &text), &["(type)"], &["Int"]);
    }
}

#[test]
fn incomplete_control_header_compound_expressions_and_for_slots() {
    let (_project, mut engine, path) = control_engine();
    let text = format!("{CONTROL_HEADER}if (flag.In¦");
    assert_labels(
        &control_items(&mut engine, &path, &text, "flag", false),
        &["Int", "IntVar"],
        &[],
    );
    for statement in [
        "if !flag.In¦",
        "if a && flag.In¦",
        "if a || flag.In¦",
        "if (flag.In¦",
        "if (flag.In¦)",
        "if a &&\n    flag.In¦",
        "if \"if\" != \"\" && flag.In¦",
        "if x := mk(); !x.In¦",
        "if x := mk(); x.In¦ == true",
        "for i := 0; i < flag.In¦",
        "for i := 0; i < 10; flag.In¦",
        "for ; flag.In¦",
        "for x := mk(); !x.In¦",
        "for x := mk(); true; x.In¦",
    ] {
        let text = format!("{CONTROL_HEADER}{statement}\n}}");
        let local = statement.contains("x.In");
        let results = control_items(
            &mut engine,
            &path,
            &text,
            if local { "x" } else { "flag" },
            false,
        );
        let expected = if local { "Inspect" } else { "Int" };
        assert!(
            labels(&results).contains(&expected),
            "{statement}\n{:?}",
            labels(&results)
        );
        let mut snapshot = engine.snapshot();
        let document = snapshot.document(&path).unwrap().unwrap();
        let probe = Probe::new(&document, snapshot.parser(), marked(&text).1, None, None)
            .unwrap()
            .unwrap();
        let source = probe.source(&document);
        assert!(
            cursor::ancestors(probe.anchor(source))
                .any(|n| matches!(n.kind(), "if_statement" | "for_statement") && !n.has_error()),
            "{statement}\n{}\n{}",
            source.text,
            source.tree.root_node().to_sexp()
        );
    }
}

#[test]
fn incomplete_control_header_maps_two_insertions_and_eof_closer() {
    let (_project, mut engine, path) = control_engine();
    let text =
        format!("{CONTROL_HEADER}/*🙂*/ x := mk(); switch x := x.In¦spect() {{ println(1) }}");
    let results = control_items(&mut engine, &path, &text, "x", false);
    let (buffer, position) = marked(&text);
    assert_eq!(apply(&buffer, item(&results, "Inspect")), buffer);
    let mut snapshot = engine.snapshot();
    let document = snapshot.document(&path).unwrap().unwrap();
    let probe = Probe::new(&document, snapshot.parser(), position, None, None)
        .unwrap()
        .unwrap();
    let source = probe.source(&document);
    let repaired = &source.text;
    assert!(
        repaired.ends_with("(); {default:  println(1) }}"),
        "{repaired}"
    );
    for token in ["()", "{", "println(1)", " }"] {
        let start = repaired.rfind(token).unwrap();
        let original = buffer.rfind(token).unwrap();
        assert_eq!(
            probe.original_range(&document, start..start + token.len()),
            Some(document.byte_range(original..original + token.len())),
            "{token}"
        );
    }
    for token in [";", "default: ", "}}"] {
        let offset = repaired.rfind(token).unwrap();
        assert_eq!(
            probe.original_range(&document, offset..offset + token.len()),
            None
        );
        assert_eq!(
            probe.original_range(&document, offset - 1..offset + token.len()),
            None
        );
    }
    let end = repaired.len();
    let emoji = repaired.find('🙂').unwrap();
    for range in [
        end - 1..end,
        end..end + 1,
        end..end - 1,
        emoji..emoji + 1,
        0..usize::MAX,
    ] {
        assert_eq!(probe.original_range(&document, range), None);
    }
}

#[test]
fn incomplete_control_header_does_not_duplicate_switch_clauses() {
    let (_project, mut engine, path) = control_engine();
    for body in [
        "println(1); default:",
        "println(1); case true:",
        "case true: println(1); default:",
    ] {
        let text = format!("{CONTROL_HEADER}switch x := flag.In¦ {{ {body} }}\n}}");
        let results = control_items(&mut engine, &path, &text, "flag", false);
        assert_labels(&results, &["Int", "IntVar"], &[]);
        let mut snapshot = engine.snapshot();
        let document = snapshot.document(&path).unwrap().unwrap();
        let probe = Probe::new(&document, snapshot.parser(), marked(&text).1, None, None)
            .unwrap()
            .unwrap();
        let source = probe.source(&document);
        assert_eq!(
            source.text.matches("default:").count(),
            body.matches("default:").count(),
            "{}",
            source.text
        );
        let control = cursor::ancestors(probe.anchor(source))
            .find(|n| n.kind() == "expression_switch_statement")
            .unwrap();
        let clauses: Vec<_> = control
            .named_children(&mut control.walk())
            .filter(|n| matches!(n.kind(), "expression_case" | "default_case"))
            .collect();
        assert_eq!(clauses.len(), 2, "{}", source.text);
        let first = clauses[0];
        let original_label = body.rsplit_once("; ").unwrap().1;
        let assert_original = |node: tree_sitter::Node<'_>, token: &str| {
            let offset = document.text().rfind(token).unwrap();
            assert_eq!(node_text(node, &source.text), token);
            assert_eq!(
                probe.original_range(&document, node.byte_range()),
                Some(document.byte_range(offset..offset + token.len()))
            );
        };
        assert_original(clauses[1], original_label);
        let statements = first
            .named_children(&mut first.walk())
            .find(|n| n.kind() == "statement_list")
            .unwrap();
        assert_original(statements.named_child(0).unwrap(), "println(1)");
        let value = first.child_by_field_name("value").unwrap();
        if body.starts_with("println") {
            assert_eq!(node_text(value, &source.text), "false");
            let label = first.start_byte()..first.start_byte() + "case false: ".len();
            assert_eq!(&source.text[label.clone()], "case false: ");
            assert_eq!(probe.original_range(&document, label), None);
            assert_eq!(probe.original_range(&document, value.byte_range()), None);
        } else {
            assert_original(value, "true");
        }
    }
}

#[test]
fn incomplete_control_header_limits_scanning_and_checks_cancellation() {
    let (_project, mut engine, path) = control_engine();
    for (count, end, stop) in [
        (4096, "F[flag.Flag¦]() {}", None),
        (4096, "flag.In¦", None),
        (512, "flag.In¦", None),
        (512, "flag.In¦", Some(12)),
    ] {
        let text = format!("{CONTROL_HEADER}if {}{end}\n}}", "/*c*/ ".repeat(count));
        let (_, position) = open(&mut engine, &path, &text, 1);
        let mut snapshot = engine.snapshot();
        let document = snapshot.document(&path).unwrap().unwrap();
        let visits = Arc::new(AtomicUsize::new(0));
        let steps = visits.clone();
        let trace = Trace::with_hook(
            None,
            path.clone(),
            Arc::new(move |_, phase, cancelled| {
                if phase == "header_token" {
                    let n = steps.fetch_add(1, Ordering::Relaxed) + 1;
                    if Some(n) == stop {
                        cancelled.store(true, Ordering::Relaxed);
                    }
                }
            }),
        );
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        cursor::PROBE_PARSES.set(0);
        let result = Probe::new(
            &document,
            snapshot.parser(),
            position,
            Some(&trace),
            Some(&cancelled),
        );
        let steps = visits.load(Ordering::Relaxed);
        assert!(steps <= cursor::HEADER_STEPS);
        if let Some(stop) = stop {
            assert!(result.is_err());
            assert_eq!(steps, stop);
        } else {
            let probe = result.unwrap().unwrap();
            if end.ends_with("{}") {
                assert_eq!(steps, 0);
                assert_eq!(cursor::PROBE_PARSES.get(), 0);
            } else {
                assert_eq!(cursor::PROBE_PARSES.get(), 1);
                assert!(
                    !probe
                        .source(&document)
                        .text
                        .contains("__rs_gopls_completion__ {}")
                );
                if count == 512 {
                    assert_eq!(steps, cursor::HEADER_STEPS);
                }
            }
        }
    }
}

#[test]
fn incomplete_control_header_resolves_qualified_generics_and_index_operands() {
    let (_project, mut engine, path) = control_engine_with_imports(
        concat!(
            "import \"flag\"\n",
            "type Dict = map[*flag.FlagSet]func() bool\n",
            "type Holder struct { Call Dict; Bool map[*flag.FlagSet]bool }\n",
            "func (h Holder) Table() Dict { return h.Call }",
        ),
        &[
            (
                "cmp",
                "func Or[T comparable](vals ...T) T { return vals[0] }",
            ),
            ("slices", "func Clone[S ~[]E, E any](s S) S { return s }"),
            ("sync/atomic", "type Pointer[T any] struct{}"),
        ],
    );
    let header = CONTROL_HEADER
        .replace(
            "import \"flag\"",
            "import (\"flag\"; \"cmp\"; \"slices\"; \"sync/atomic\")",
        )
        .replace("func use(", "func use(h Holder, ");
    let caps = CompletionClientCapabilities {
        snippet_support: true,
        ..Default::default()
    };
    for block in ["", " {}"] {
        for before in [
            "if cmp.Or",
            "switch cmp.Or",
            "if slices.Clone",
            "if atomic.Pointer",
            "if (cmp.Or)",
        ] {
            for (prefix, label) in [("", "Flag"), ("In", "ErrorHandling")] {
                let start = format!("{header}{before}[flag.");
                let end = format!("](){block}\n}}");
                let text = format!("{start}{prefix}¦{end}");
                let (buffer, position) = open(&mut engine, &path, &text, 1);
                let results = items(&mut engine, &path, position, &caps);
                assert_labels(&results, &[label], &["Int", "IntVar", "CommandLine"]);
                assert_eq!(edit(item(&results, label)).new_text, label, "{text}");
                assert_eq!(
                    apply(&buffer, item(&results, label)),
                    format!("{start}{label}{end}")
                );
            }
        }
        for (operand, call) in [
            ("h.Bool", ""),
            ("h.Call", "()"),
            ("h.Table()", "()"),
            ("(h.Call)", "()"),
            ("(h.Table())", "()"),
        ] {
            let text = format!("{header}if {operand}[flag.Com¦]{call}{block}\n}}");
            let results = control_items(&mut engine, &path, &text, "flag", false);
            assert!(
                labels(&results).contains(&"CommandLine"),
                "{text}\n{:?}",
                labels(&results)
            );
            assert_eq!(
                apply(&marked(&text).0, item(&results, "CommandLine")),
                text.replace("Com¦", "CommandLine")
            );
        }
    }
}

#[test]
fn incomplete_control_header_keeps_shadowing_across_calls_and_following_statements() {
    let (_project, mut engine, path) = control_engine();
    for (expression, tail) in [
        ("flag.In¦ == true", "\nnext := mk()"),
        ("flag.In¦ == true", "\nprintln(1)"),
        ("flag.In¦ == true", " // keep\r\nnext := mk()"),
        ("len(flag.In¦) > 0", ""),
        ("len(flag.In¦) > 0", "\nprintln(1)"),
        ("check(1, len(flag.In¦))", ""),
    ] {
        for block in ["", " {}"] {
            let text = format!("{CONTROL_HEADER}if flag := mk(); {expression}{block}{tail}\n}}");
            let results = control_items(&mut engine, &path, &text, "flag", false);
            assert_labels(
                &results,
                &["Index", "Inputs", "Inspect"],
                &["Int", "IntVar", "ErrorHandling"],
            );
            let (buffer, position) = marked(&text);
            assert_eq!(
                apply(&buffer, item(&results, "Index")),
                text.replace("In¦", "Index")
            );
            let mut snapshot = engine.snapshot();
            let document = snapshot.document(&path).unwrap().unwrap();
            let probe = Probe::new(&document, snapshot.parser(), position, None, None)
                .unwrap()
                .unwrap();
            let source = probe.source(&document);
            let control = cursor::ancestors(probe.anchor(source))
                .find(|n| n.kind() == "if_statement")
                .unwrap();
            assert!(
                !control
                    .child_by_field_name("condition")
                    .unwrap()
                    .has_error()
            );
            if let Some((_, next)) = tail.split_once('\n') {
                let list = control.parent().unwrap();
                let statement = list
                    .named_children(&mut list.walk())
                    .find(|n| node_text(*n, &source.text) == next)
                    .unwrap();
                assert!(statement.start_byte() >= control.end_byte());
                let offset = buffer.rfind(next).unwrap();
                assert_eq!(
                    probe.original_range(&document, statement.byte_range()),
                    Some(document.byte_range(offset..offset + next.len()))
                );
            }
        }
    }
}

#[test]
fn incomplete_control_header_ends_before_sibling_clauses() {
    let (_project, mut engine, path) = control_engine();
    for (outer, next, expected) in [
        ("switch { case true:", "default:", "default_case"),
        ("switch { case true:", "case false:", "expression_case"),
        ("switch v.(type) { case int:", "case string:", "type_case"),
        ("select { case <-ch:", "default:", "default_case"),
        ("select { case <-ch:", "case <-ch:", "communication_case"),
    ] {
        for block in ["", " {}"] {
            let text = format!("{CONTROL_HEADER}{outer} if x := mk(); x.In¦{block}\n{next} }}\n}}");
            let results = control_items(&mut engine, &path, &text, "x", false);
            assert_labels(
                &results,
                &["Index", "Inputs", "Inspect"],
                &["Int", "IntVar"],
            );
            let (buffer, position) = marked(&text);
            assert_eq!(
                apply(&buffer, item(&results, "Index")),
                text.replace("In¦", "Index")
            );
            let mut snapshot = engine.snapshot();
            let document = snapshot.document(&path).unwrap().unwrap();
            let probe = Probe::new(&document, snapshot.parser(), position, None, None)
                .unwrap()
                .unwrap();
            let source = probe.source(&document);
            let control = cursor::ancestors(probe.anchor(source))
                .find(|n| n.kind() == "if_statement")
                .unwrap();
            let current = control.parent().unwrap().parent().unwrap();
            let sibling = current.next_named_sibling().unwrap();
            assert_eq!(sibling.kind(), expected);
            assert_eq!(node_text(sibling, &source.text), next);
            let at = buffer.rfind(next).unwrap();
            assert_eq!(
                probe.original_range(&document, sibling.byte_range()),
                Some(document.byte_range(at..at + next.len()))
            );
        }
    }
}

fn budget_exports(package: &str, prefix: &str, count: usize) -> String {
    use std::fmt::Write;

    let mut source = format!("package {package}\n");
    for i in 0..count {
        writeln!(source, "var {prefix}{i:04} int").unwrap();
    }
    source
}

fn track_auto_import_expansion(engine: &mut Engine) -> (Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let candidates = Arc::new(AtomicUsize::new(0));
    let files = Arc::new(AtomicUsize::new(0));
    let measured_candidates = Arc::clone(&candidates);
    let measured_files = Arc::clone(&files);
    engine.set_completion_hook(Some(Arc::new(move |_, phase, _| match phase {
        "materialize_auto_import" => {
            measured_candidates.fetch_add(1, Ordering::Relaxed);
        }
        "expand_auto_import_file" => {
            measured_files.fetch_add(1, Ordering::Relaxed);
        }
        _ => {}
    })));
    (candidates, files)
}

fn budget_worker_response(
    worker: &mut worker::CompletionWorker,
    engine: &Engine,
    path: &Path,
    position: Position,
) -> CompletionResponse {
    let input = engine.capture_completion(
        path,
        position,
        CompletionClientCapabilities {
            resolve_documentation: true,
            ..Default::default()
        },
        None,
        crate::workspace::CancelToken::default(),
        false,
    );
    match worker.run(input) {
        worker::CompletionOutcome::Ready(result, _) => serde_json::from_value(result).unwrap(),
        worker::CompletionOutcome::Failed(error) => panic!("completion worker failed: {error:?}"),
        _ => panic!("completion worker should return a response"),
    }
}

#[test]
fn auto_import_budget_flags_only_a_deliverable_match_after_one_thousand() {
    for (count, duplicate, invalid, extra) in [
        (999, false, false, 0),
        (1000, false, false, 0),
        (1000, true, true, 0),
        (1000, false, false, 1),
        (1000, false, false, 6),
    ] {
        let (project, mut engine, path) = engine();
        let first = project.write("budget/a.go", &budget_exports("budget", "Result", count));
        let mut budget_files = vec!["a.go"];
        if duplicate {
            project.write("budget/b.go", "package budget\nvar Result0000 string\n");
            budget_files.push("b.go");
        }
        let mut packages = vec![
            pkg(
                &project.root,
                "example.test/sample",
                "sample",
                &["sample.go"],
            ),
            pkg(
                first.parent().unwrap(),
                "example.test/budget",
                "budget",
                &budget_files,
            ),
        ];
        if invalid {
            let file = project.write(
                "invalid/api.go",
                "package budgetbad\nvar ResultInvalid int\n",
            );
            packages.push(pkg(
                file.parent().unwrap(),
                "example.test/budget;bad",
                "budgetbad",
                &["api.go"],
            ));
        }
        if extra > 0 {
            let tail = project.write("tail/a.go", "package budgettail\nvar ResultZZLast int\n");
            packages.push(pkg(
                tail.parent().unwrap(),
                "example.test/budgettail",
                "budgettail",
                &["a.go"],
            ));
        }
        if extra > 1 {
            let mut later = budget_exports("budgettrailing", "ResultLater", extra - 2);
            later.push_str("var Result int\n");
            let later = project.write("trailing/a.go", &later);
            packages.push(pkg(
                later.parent().unwrap(),
                "example.test/budgettrailing",
                "budgettrailing",
                &["a.go"],
            ));
        }
        install(&mut engine, listing(&project, &packages, false), false);
        let (_, position) = open(
            &mut engine,
            &path,
            "package sample\nvar _ = budget.Result¦\n",
            1,
        );
        let (materialized, expanded) = track_auto_import_expansion(&mut engine);
        let mut worker = worker::CompletionWorker::default();
        let response = budget_worker_response(&mut worker, &engine, &path, position);
        let results = match &response {
            CompletionResponse::Array(items) if extra == 0 => items,
            CompletionResponse::List(list) if extra > 0 && list.is_incomplete => &list.items,
            CompletionResponse::Array(items) => panic!(
                "expected incomplete response for {count} results and {extra} extra matches, got Array with {} items",
                items.len(),
            ),
            CompletionResponse::List(list) => panic!(
                "expected complete response for {count} results, duplicate={duplicate}, invalid={invalid}; got List with {} items, isIncomplete={}",
                list.items.len(),
                list.is_incomplete,
            ),
        };
        assert_eq!(results.len(), count);
        assert_eq!(materialized.load(Ordering::Relaxed), count);
        if extra > 0 {
            assert_eq!(expanded.load(Ordering::Relaxed), 2);
        }
        assert_labels(
            results,
            &["Result0000"],
            &["ResultInvalid", "ResultZZLast", "ResultLater0000"],
        );
        assert!(results.iter().all(|item| {
            item.additional_text_edits
                .as_ref()
                .is_some_and(|edits| !edits.is_empty())
        }));
        if extra > 1 {
            assert_labels(results, &["Result"], &["Result0999"]);
            assert_eq!(
                budget_worker_response(&mut worker, &engine, &path, position),
                response
            );
        }
    }
}

#[test]
fn auto_import_budget_protects_local_same_package_and_imported_items() {
    let (project, mut engine, path) = engine();
    project.write("sibling.go", "package sample\nvar ResultSame int\n");
    let dot = project.write("dot/dot.go", "package dot\nvar ResultDot int\n");
    let budget = project.write("budget/api.go", &budget_exports("budget", "Result", 1001));
    install(
        &mut engine,
        listing(
            &project,
            &[
                pkg(
                    &project.root,
                    "example.test/sample",
                    "sample",
                    &["sample.go", "sibling.go"],
                ),
                pkg(
                    dot.parent().unwrap(),
                    "example.test/dot",
                    "dot",
                    &["dot.go"],
                ),
                pkg(
                    budget.parent().unwrap(),
                    "example.test/budget",
                    "budget",
                    &["api.go"],
                ),
            ],
            false,
        ),
        false,
    );
    let (materialized, _) = track_auto_import_expansion(&mut engine);
    let mut worker = worker::CompletionWorker::default();
    let (_, position) = open(
        &mut engine,
        &path,
        concat!(
            "package sample\nimport . \"example.test/dot\"\n",
            "func f() {\n var ResultLocal int\n _ = Result¦\n}\n",
        ),
        1,
    );
    let CompletionResponse::List(list) =
        budget_worker_response(&mut worker, &engine, &path, position)
    else {
        panic!("expected auto-import candidates to be omitted")
    };
    assert!(list.is_incomplete);
    assert_eq!(list.items.len(), 1000);
    assert_labels(
        &list.items,
        &["ResultLocal", "ResultSame", "ResultDot"],
        &[],
    );
    assert_eq!(materialized.swap(0, Ordering::Relaxed), 997);

    let mut source = budget_exports("sample", "ResultProtected", 1001);
    source.push_str("var _ = Result¦\n");
    let (_, position) = open(&mut engine, &path, &source, 2);
    let CompletionResponse::List(list) =
        budget_worker_response(&mut worker, &engine, &path, position)
    else {
        panic!("expected auto-import candidates to be omitted with a zero budget")
    };
    assert!(list.is_incomplete);
    assert_eq!(list.items.len(), 1002);
    assert_labels(
        &list.items,
        &["ResultProtected0000", "ResultProtected1000", "ResultSame"],
        &["Result0000"],
    );
    assert_eq!(materialized.load(Ordering::Relaxed), 0);

    let source = source.replace("var _ = Result¦", "var _ = ResultProtected¦");
    let (_, position) = open(&mut engine, &path, &source, 3);
    let CompletionResponse::Array(items) =
        budget_worker_response(&mut worker, &engine, &path, position)
    else {
        panic!("expected a complete response when no auto-import matches the prefix")
    };
    assert_eq!(items.len(), 1001);
    assert_eq!(materialized.load(Ordering::Relaxed), 0);

    let (_, position) = open(
        &mut engine,
        &path,
        "package sample\nimport \"example.test/budget\"\nvar _ = budget.Result¦\n",
        4,
    );
    let CompletionResponse::Array(items) =
        budget_worker_response(&mut worker, &engine, &path, position)
    else {
        panic!("expected the imported package's complete result")
    };
    assert_eq!(items.len(), 1001);
    assert!(
        items
            .iter()
            .all(|item| item.additional_text_edits.is_none())
    );
    assert_eq!(materialized.load(Ordering::Relaxed), 0);
}

#[test]
fn auto_import_budget_protects_sdk_bindings_absent_from_the_graph() {
    let (project, mut engine, path) = engine();
    let budget = project.write("budget/api.go", "package budget\nvar PrintAutoImport int\n");
    install(
        &mut engine,
        listing(
            &project,
            &[
                pkg(
                    &project.root,
                    "example.test/sample",
                    "sample",
                    &["sample.go"],
                ),
                pkg(
                    budget.parent().unwrap(),
                    "example.test/budget",
                    "budget",
                    &["api.go"],
                ),
            ],
            false,
        ),
        true,
    );
    let mut source = String::from("package sample\nimport . \"fmt\"\n");
    let declarations = budget_exports("sample", "PrintProtected", 1001);
    source.push_str(declarations.split_once('\n').unwrap().1);
    source.push_str("var _ = Print¦\n");
    let (_, position) = open(&mut engine, &path, &source, 1);
    let mut worker = worker::CompletionWorker::default();
    let (materialized, _) = track_auto_import_expansion(&mut engine);
    let CompletionResponse::List(list) =
        budget_worker_response(&mut worker, &engine, &path, position)
    else {
        panic!("expected omitted auto imports after protected SDK and same-package items")
    };
    assert!(list.is_incomplete);
    assert!(list.items.len() >= 1004);
    assert_labels(
        &list.items,
        &["Print", "Printf", "Println", "PrintProtected1000"],
        &["PrintAutoImport"],
    );
    assert!(
        list.items
            .iter()
            .all(|item| item.additional_text_edits.is_none())
    );
    assert_eq!(materialized.load(Ordering::Relaxed), 0);

    let (_, position) = open(
        &mut engine,
        &path,
        "package sample\nimport alias \"fmt\"\nvar _ = alias.Pri¦\n",
        2,
    );
    let CompletionResponse::Array(items) =
        budget_worker_response(&mut worker, &engine, &path, position)
    else {
        panic!("expected a complete response for an existing SDK import")
    };
    assert_eq!(edit(item(&items, "Print")).new_text, "Print()");
    assert!(
        items
            .iter()
            .all(|item| item.additional_text_edits.is_none())
    );
}

#[test]
fn unqualified_completion_obeys_shadowing_named_results_and_generic_scope() {
    let (_project, mut engine, path) = engine();
    let items = complete(
        &mut engine,
        &path,
        concat!(
            "package sample\n",
            "var Outer int\nvar len int\nfunc init() {}\n",
            "type Box[T any] struct{ V T }\n",
            "func (receiver *Box[T]) f(Param T) (Result string) {\n",
            "  Outer := 32\n  Available := Param\n  _ = 0\n",
            "  { Outer := \"inner\"; len := true; Self := ¦ }\n}",
        ),
    );
    assert_labels(
        &items,
        &[
            "receiver",
            "Param",
            "Result",
            "T",
            "Available",
            "Outer",
            "len",
            "append",
            "nil",
            "clear",
        ],
        &["_", "init", "Self", "iota"],
    );
    assert_eq!(items.iter().filter(|item| item.label == "Outer").count(), 1);
    assert_eq!(
        item(&items, "Outer").detail.as_deref(),
        Some("var Outer string")
    );
    assert_eq!(item(&items, "len").kind, Some(Kind::VARIABLE));
    assert_eq!(item(&items, "T").kind, Some(Kind::TYPE_PARAMETER));
}

#[test]
fn first_test_drafts_complete_in_their_own_package_scopes() {
    let project = TestProject::new();
    let production = project.write("sample.go", "package sample\nvar private, Exported int\n");
    let mut engine = Engine::new(project.root.clone());
    install(&mut engine, project.workspace(&["sample.go"], true), false);
    for (file, text) in [
        ("ordinary.go", "package sample\nvar Ordinary int\n"),
        ("inside_test.go", "package sample\nvar Internal int\n"),
        ("outside_test.go", "package sample_test\nvar External int\n"),
    ] {
        engine
            .open(project.root.join(file), text.into(), 1)
            .unwrap();
    }
    assert_labels(
        &complete(
            &mut engine,
            &production,
            "package sample\nvar private, Exported int\nfunc f() { _ = ¦ }",
        ),
        &["private", "Exported", "Ordinary"],
        &["Internal", "External"],
    );
    let path = project.root.join("new_test.go");
    assert_labels(
        &complete(&mut engine, &path, "package sample\nfunc f() { _ = ¦ }"),
        &["private", "Exported", "Ordinary", "Internal"],
        &["External"],
    );
    assert_labels(
        &complete(
            &mut engine,
            &path,
            "package sample_test\nfunc f() { _ = ¦ }",
        ),
        &["External"],
        &["private", "Exported", "Ordinary", "Internal"],
    );
    assert_labels(
        &complete(
            &mut engine,
            &path,
            "package sample_test\nimport \"example.test/sample\"\nfunc f() { _ = sample.¦ }",
        ),
        &["Exported", "Ordinary"],
        &["private", "Internal", "External"],
    );
}

#[test]
fn ordinary_in_package_tests_and_external_tests_have_distinct_package_scopes() {
    let project = TestProject::new();
    let normal = project.write("normal.go", "package p\nvar Production int\n");
    project.write("more.go", "package p\nvar Sibling int\n");
    let internal = project.write("internal_test.go", "package p\nvar Internal int\n");
    let external = project.write("external_test.go", "package p_test\nvar External int\n");
    project.write("extra_test.go", "package p_test\nvar ExternalSibling int\n");
    let mut regular = pkg(
        &project.root,
        "example.test/p",
        "p",
        &["normal.go", "more.go"],
    );
    regular["Module"] = json!({"Path": "example.test/p", "Main": true});
    let mut in_package = pkg(
        &project.root,
        "example.test/p [example.test/p.test]",
        "p",
        &["normal.go", "more.go", "internal_test.go"],
    );
    in_package["ForTest"] = json!("example.test/p");
    let mut outside = pkg(
        &project.root,
        "example.test/p_test [example.test/p.test]",
        "p_test",
        &["external_test.go", "extra_test.go"],
    );
    outside["ForTest"] = json!("example.test/p");
    let mut engine = Engine::new(project.root.clone());
    install(
        &mut engine,
        listing(&project, &[regular, in_package, outside], true),
        false,
    );
    let normal_items = complete(
        &mut engine,
        &normal,
        "package p\nvar Production int\nfunc f() { _ = ¦ }",
    );
    assert_labels(
        &normal_items,
        &["Production", "Sibling"],
        &["Internal", "External", "ExternalSibling"],
    );
    let internal_items = complete(
        &mut engine,
        &internal,
        "package p\nvar Internal int\nfunc f() { _ = ¦ }",
    );
    assert_labels(
        &internal_items,
        &["Production", "Sibling", "Internal"],
        &["External", "ExternalSibling"],
    );
    let external_items = complete(
        &mut engine,
        &external,
        "package p_test\nvar External int\nfunc f() { _ = ¦ }",
    );
    assert_labels(
        &external_items,
        &["External", "ExternalSibling"],
        &["Production", "Sibling", "Internal"],
    );

    let external_items = complete(
        &mut engine,
        &external,
        "package p_test\nimport \"example.test/¦\"",
    );
    let production = item(&external_items, "example.test/p");
    assert_eq!(edit(production).new_text, "example.test/p");
    assert!(
        !labels(&external_items)
            .iter()
            .any(|label| label.contains("p_test"))
    );
    let proposals = complete(&mut engine, &external, "package p_test\nvar _ = Prod¦\n");
    let production = item(&proposals, "Production");
    assert_eq!(edit(production).new_text, "p.Production");
    assert!(production.additional_text_edits.is_some());
    for prefix in ["p.Pr", "p.Prod"] {
        let proposals = complete(
            &mut engine,
            &external,
            &format!("package p_test\nvar _ = {prefix}¦\n"),
        );
        assert_labels(&proposals, &["Production"], &["Internal"]);
    }
    let proposals = complete(&mut engine, &external, "package p_test\nvar _ = p.Int¦\n");
    assert_labels(&proposals, &[], &["Internal"]);
}

#[test]
fn raw_imports_supply_aliased_qualifiers_and_dot_exports_beside_const_builtins() {
    let (project, mut engine, path) = engine();
    let dep = project.write(
        "dep/source.go",
        concat!(
            "package dependency\nvar Exported int\nvar lower int\n",
            "type PublicType int\nfunc PublicFunc() {}\n",
        ),
    );
    let dot = project.write(
        "dot/source.go",
        "package dot\nvar DotVisible int\nvar dotHidden int\n",
    );
    let ignored = project.write(
        "ignored/source.go",
        "package ignored\nvar BlankVisible int\n",
    );
    install(
        &mut engine,
        listing(
            &project,
            &[
                pkg(
                    &project.root,
                    "example.test/sample",
                    "sample",
                    &["sample.go"],
                ),
                pkg(
                    dep.parent().unwrap(),
                    "example.test/dependency",
                    "dependency",
                    &["source.go"],
                ),
                pkg(
                    dot.parent().unwrap(),
                    "example.test/dot",
                    "dot",
                    &["source.go"],
                ),
                pkg(
                    ignored.parent().unwrap(),
                    "example.test/ignored",
                    "ignored",
                    &["source.go"],
                ),
            ],
            false,
        ),
        false,
    );
    let header = concat!(
        "package sample\nimport alias \"example.test/dependency\"\n",
        "import . \"example.test/dot\"\nimport _ \"example.test/ignored\"\n"
    );
    let items = complete(&mut engine, &path, &format!("{header}const (\nA = ¦\n)"));
    assert_labels(
        &items,
        &["alias", "DotVisible", "iota"],
        &[
            "dependency",
            "dot",
            "dotHidden",
            "ignored",
            "BlankVisible",
            "init",
        ],
    );
    let items = complete(
        &mut engine,
        &path,
        &format!("{header}func f() {{ _ = alias.¦ }}"),
    );
    assert_labels(
        &items,
        &["Exported", "PublicType", "PublicFunc"],
        &["lower", "DotVisible"],
    );
    let items = complete(&mut engine, &path, &format!("{header}var y alias.¦"));
    assert_labels(&items, &["PublicType"], &["PublicFunc", "Exported"]);
    let items = complete(
        &mut engine,
        &path,
        &format!("{header}func f(alias int) {{ _ = alias.¦ }}"),
    );
    assert!(items.is_empty(), "{:?}", labels(&items));
    let items = complete(&mut engine, &path, &format!("{header}var _ = ¦"));
    assert_labels(&items, &["DotVisible"], &["iota"]);
}

#[test]
fn type_positions_filter_values_and_receivers_filter_interfaces_and_pointer_types() {
    let (_project, mut engine, path) = engine();
    let header = concat!(
        "package sample\ntype T struct{}\ntype P *T\ntype I interface{ M() }\n",
        "type Alias = T\nvar Value int\nfunc ValueFunc() {}\n",
    );
    let items = complete(&mut engine, &path, &format!("{header}func f(a ¦"));
    assert_labels(
        &items,
        &[
            "T",
            "I",
            "P",
            "Alias",
            "int",
            "struct",
            "interface",
            "map",
            "chan",
            "func",
        ],
        &["Value", "ValueFunc", "append", "iota"],
    );
    let items = complete(&mut engine, &path, &format!("{header}func (r ¦) M() {{}}"));
    assert_labels(
        &items,
        &["T"],
        &["I", "P", "Alias", "Value", "int", "struct", "interface"],
    );
    let items = complete(
        &mut engine,
        &path,
        &format!("{header}func f[G any]() {{ type Local string; LocalVal := 7; var v ¦ }}"),
    );
    assert_labels(&items, &["G", "Local", "T"], &["LocalVal", "ValueFunc"]);
    let items = complete(
        &mut engine,
        &path,
        &format!("{header}type Box[G any] struct{{}}\nvar box Box[¦]"),
    );
    assert_labels(&items, &["I", "T", "int"], &["Value", "ValueFunc"]);
}

#[test]
fn untyped_string_arguments_preserve_named_generic_methods() {
    let (_project, mut engine, path) = engine();
    for call in [r#"id[K]("x")"#, r#"pick(k, "x")"#] {
        let text = format!(
            r#"package sample
type K string
func (k K) Label() string {{ return string(k) }}
func id[T any](v T) T {{ return v }}
func pick[T any](x, y T) T {{ return x }}
func f(k K) {{ a := {call}; _ = a.¦ }}
"#
        );
        let items = complete(&mut engine, &path, &text);
        assert!(labels(&items).contains(&"Label"), "{call}: {items:?}");
    }
}

#[test]
fn selectors_apply_generic_types_pointer_and_method_expression_rules() {
    let (_project, mut engine, path) = engine();
    let header = concat!(
        "package sample\n",
        "type Box[T any] struct { Field T }\n",
        "func (b Box[T]) Value(x T) T { return x }\n",
        "func (b *Box[T]) Pointer(x T) T { return x }\n",
        "type I interface{ Iface() }\n",
        "func fresh() Box[int] { return Box[int]{} }\n",
    );
    let cases = [
        (
            "func f(b Box[string]) { _ = b.¦ }",
            &["Field", "Value", "Pointer"][..],
            &["Iface"][..],
        ),
        (
            "func f(b *Box[string]) { _ = b.¦ }",
            &["Field", "Value", "Pointer"][..],
            &[][..],
        ),
        (
            "func f(b **Box[string]) { _ = b.¦ }",
            &[][..],
            &["Field", "Value", "Pointer"][..],
        ),
        ("func f(b *I) { _ = b.¦ }", &[][..], &["Iface"][..]),
        (
            "func f(b I) { _ = b.¦ }",
            &["Iface"][..],
            &["Field", "Value"][..],
        ),
        (
            "func f() { _ = Box[string].¦ }",
            &["Value"][..],
            &["Field", "Pointer"][..],
        ),
        (
            "func f() { _ = (*Box[string]).¦ }",
            &["Value", "Pointer"][..],
            &["Field"][..],
        ),
        (
            "func f() { _ = fresh().¦ }",
            &["Field", "Value"][..],
            &["Pointer"][..],
        ),
    ];
    for (site, present, absent) in cases {
        let result = complete(&mut engine, &path, &format!("{header}{site}"));
        assert_labels(&result, present, absent);
        if site.contains("b Box[string]") {
            assert_eq!(
                item(&result, "Field").detail.as_deref(),
                Some("field Field string")
            );
            assert_eq!(
                item(&result, "Value").detail.as_deref(),
                Some("func Value(x string) string")
            );
        }
        if site.contains("(*Box") {
            assert!(
                item(&result, "Pointer")
                    .detail
                    .as_deref()
                    .unwrap()
                    .contains("*Box[string], x string")
            );
        }
    }
}

#[test]
fn first_responses_use_indexed_display_for_siblings_imports_and_inline_members() {
    let (project, mut engine, caller) = engine();
    let sibling = project.write(
        "siblings.go",
        concat!(
            "package sample\n",
            "// Deprecated: use a different limit.\nconst LocalLimit = 42\n",
            "type Inner struct { Promoted int }\n",
            "type Outer struct { Inner }\n",
            "type Box[T any] struct {}\n",
            "func (Box[T]) Transform(a, b T) (out T, err error) { return a, nil }\n",
        ),
    );
    let dep = project.write(
        "dep/lib.go",
        concat!(
            "package dep\n",
            "// Build returns both inputs.\n",
            "func Build(a, b int) (left, right int) { return a, b }\n",
            "var Shape struct {\n// Field stores data.\nField int\n}\n",
            "var Contract interface {\n// Read returns both results.\nRead(a, b int) (n int, err error)\n}\n",
        ),
    );
    install(
        &mut engine,
        listing(
            &project,
            &[
                pkg(
                    &project.root,
                    "example.test/sample",
                    "sample",
                    &["sample.go", "siblings.go"],
                ),
                pkg(
                    dep.parent().unwrap(),
                    "example.test/dep",
                    "dep",
                    &["lib.go"],
                ),
            ],
            false,
        ),
        false,
    );
    let cases = [
        ("var _ = Loc¦", false, "LocalLimit", "const LocalLimit"),
        (
            "var _ = Outer{}.Prom¦",
            false,
            "Promoted",
            "field Promoted int",
        ),
        (
            "func f(box Box[string]) { _ = box.Tran¦ }",
            false,
            "Transform",
            "func Transform(a string, b string) (out string, err error)",
        ),
        (
            "var _ = dep.Bu¦",
            true,
            "Build",
            "func Build(a int, b int) (left int, right int)",
        ),
        ("var _ = dep.Shape.Fi¦", true, "Field", "field Field int"),
        (
            "var _ = dep.Contract.Re¦",
            true,
            "Read",
            "func Read(a int, b int) (n int, err error)",
        ),
        (
            "var _ = Bui¦",
            false,
            "Build",
            "func Build(a int, b int) (left int, right int)",
        ),
    ];
    let cache = engine.state.shared_disk.clone();
    let caps = CompletionClientCapabilities {
        deprecated_support: true,
        label_details_support: true,
        snippet_support: true,
        ..Default::default()
    };
    for (version, (body, imported, label, detail)) in cases.into_iter().enumerate() {
        let imports = if imported {
            "import \"example.test/dep\"\n"
        } else {
            ""
        };
        let (_, position) = open(
            &mut engine,
            &caller,
            &format!("package sample\n{imports}{body}\n"),
            version as i32 + 1,
        );
        let proposals = items(&mut engine, &caller, position, &caps);
        let proposal = item(&proposals, label);
        assert_eq!(proposal.detail.as_deref(), Some(detail), "{body}");
        assert_eq!(cache.presentation_builds(&sibling), 0, "{body}");
        assert_eq!(cache.presentation_builds(&dep), 0, "{body}");
        if label == "LocalLimit" {
            assert_eq!(proposal.kind, Some(Kind::CONSTANT));
            assert_eq!(
                proposal.tags,
                Some(vec![lsp_types::CompletionItemTag::DEPRECATED])
            );
        }
        if matches!(label, "Build" | "Read") {
            assert_eq!(
                proposal.label_details.as_ref().unwrap().detail.as_deref(),
                Some("(a, b int)")
            );
            assert!(edit(proposal).new_text.ends_with("($1)$0"));
        }
        let expected_docs = match label {
            "Build" => "Build returns both inputs.",
            "Field" => "Field stores data.",
            "Read" => "Read returns both results.",
            _ => continue,
        };
        assert!(matches!(&proposal.documentation,
            Some(Documentation::MarkupContent(docs)) if docs.value == expected_docs));
    }
}

#[test]
fn type_completion_classifies_direct_forms_and_follows_cross_package_aliases() {
    let project = TestProject::new();
    let caller = project.write("main.go", "package sample\n");
    let model = project.write(
        "model/types.go",
        "package model\ntype Record struct { Id int }\ntype Contract interface { Call() }\ntype Box[T any] struct { Value T }\n",
    );
    let remote = project.write(
        "remote/types.go",
        concat!(
            "package remote\nimport \"example.test/model\"\n",
            "type DirectStruct struct{}\ntype DirectInterface interface{ Read() }\n",
            "type InlineStruct = struct{ Field int }\ntype InlineInterface = interface{ Read() }\n",
            "type StructAlias = model.Record\ntype NamedInterface model.Contract\ntype BoundBox = model.Box[string]\n",
            "type GenericStruct[T interface{}] struct{ Value T }\ntype GenericSlice[T interface{}] []T\n",
            "type Slice []int\ntype Array [2]string\ntype Map map[string][]model.Record\n",
            "type UnresolvedMap map[string]missing.Key\ntype Pointer = *model.Record\ntype Channel chan int\n",
            "type any struct{}\ntype Shadowed = any\ntype BuiltinInterface = error\n",
        ),
    );
    let mut dependency = pkg(
        remote.parent().unwrap(),
        "example.test/remote",
        "remote",
        &["types.go"],
    );
    dependency["Imports"] = json!(["example.test/model"]);
    let mut app = pkg(&project.root, "example.test/sample", "sample", &["main.go"]);
    app["Imports"] = json!(["example.test/remote"]);
    let mut engine = Engine::new(project.root.clone());
    install(
        &mut engine,
        listing(
            &project,
            &[
                app,
                dependency,
                pkg(
                    model.parent().unwrap(),
                    "example.test/model",
                    "model",
                    &["types.go"],
                ),
            ],
            false,
        ),
        false,
    );
    let proposals = complete(
        &mut engine,
        &caller,
        "package sample\nimport \"example.test/remote\"\nvar _ = remote.¦\n",
    );
    for (label, kind, braces) in [
        ("DirectStruct", Kind::STRUCT, true),
        ("DirectInterface", Kind::INTERFACE, false),
        ("InlineStruct", Kind::STRUCT, true),
        ("InlineInterface", Kind::INTERFACE, false),
        ("StructAlias", Kind::STRUCT, true),
        ("NamedInterface", Kind::INTERFACE, false),
        ("BoundBox", Kind::STRUCT, true),
        ("GenericStruct", Kind::STRUCT, false),
        ("GenericSlice", Kind::CLASS, false),
        ("Slice", Kind::CLASS, true),
        ("Array", Kind::CLASS, true),
        ("Map", Kind::CLASS, true),
        ("UnresolvedMap", Kind::CLASS, false),
        ("Pointer", Kind::CLASS, false),
        ("Channel", Kind::CLASS, false),
        ("Shadowed", Kind::STRUCT, true),
        ("BuiltinInterface", Kind::INTERFACE, false),
    ] {
        let item = item(&proposals, label);
        assert_eq!(item.kind, Some(kind), "{label}");
        let suffix = if braces { "{}" } else { "" };
        assert_eq!(edit(item).new_text, format!("{label}{suffix}"));
    }
}

#[test]
fn large_disk_core_is_reused_by_completion_and_stage2_until_the_revision_changes() {
    use std::sync::{Arc, atomic::AtomicBool};

    use crate::semantic::diagnostics::{DiagnosticCode, DiagnosticStage};
    use lsp_types::FileChangeType;

    let project = TestProject::new();
    let (text, position) = marked(concat!(
        "package sample\n",
        "/*🙂*/ var Duplicate int\n",
        "var Use int = GiantGo¦Value\n",
    ));
    let caller = project.write("z.go", &text);
    let mut generated =
        String::from("package sample\nvar Duplicate string\nconst GiantGoValue = 41\n");
    for record in 0..128 {
        generated.push_str(&format!("type Generated{record:03} struct {{\n"));
        for field in 0..128 {
            generated.push_str(&format!("Field{field:03} int\n"));
        }
        generated.push_str("}\n");
    }
    generated.push_str("var payload = `");
    generated.push_str(&"x".repeat(5 * 1024 * 1024));
    generated.push_str("`\n");
    let path = project.write("a_generated.go", &generated);
    let mut engine = Engine::new(project.root.clone());
    install(
        &mut engine,
        project.workspace(&["a_generated.go", "z.go"], false),
        false,
    );
    engine.open(caller.clone(), text, 1).unwrap();
    let cache = engine.state.shared_disk.clone();
    let caps = CompletionClientCapabilities {
        resolve_documentation: true,
        ..Default::default()
    };
    let completion = |engine: &mut Engine| items(engine, &caller, position, &caps);
    let first = completion(&mut engine);
    assert_eq!(item(&first, "GiantGoValue").kind, Some(Kind::CONSTANT));
    let key = path_key(&path);
    let prepared = cache
        .load_cached_core(&path, &key, None, None)
        .unwrap()
        .unwrap();
    assert!(prepared.text.is_none());
    let initial = prepared.declarations.clone();
    let core_productions = cache.projection_counts(&path);
    assert_eq!(core_productions.1, 1);

    let mut previous = None;
    for _ in 0..3 {
        let diagnostic_key = engine.diagnostic_key(&caller).unwrap();
        let report = engine
            .capture_diagnostics(&caller, diagnostic_key)
            .analyze(&AtomicBool::new(false))
            .unwrap()
            .unwrap();
        assert_eq!(report.diagnostic_stage, DiagnosticStage::Stage2);
        let duplicate = report
            .items
            .iter()
            .find(|item| item.code == DiagnosticCode::NameRedeclared)
            .unwrap();
        assert_eq!(
            duplicate.range,
            lsp_types::Range::new(Position::new(1, 11), Position::new(1, 20))
        );
        if let Some(previous) = &previous {
            assert_eq!(&report.items, previous);
        } else {
            previous = Some(report.items);
        }
        assert_eq!(completion(&mut engine), first);
        let warm = cache
            .load_cached_core(&path, &key, None, None)
            .unwrap()
            .unwrap();
        assert!(warm.text.is_none());
        assert!(Arc::ptr_eq(&initial, &warm.declarations));
        assert_eq!(cache.projection_counts(&path), core_productions);
    }

    let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
    let changed = generated.replace("GiantGoValue", "GiantGoLater");
    assert_eq!(changed.len(), generated.len());
    project.write("a_generated.go", &changed);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    assert_labels(
        &completion(&mut engine),
        &["GiantGoLater"],
        &["GiantGoValue"],
    );
    let updated = cache
        .load_cached_core(&path, &key, None, None)
        .unwrap()
        .unwrap();
    assert_ne!(
        prepared.ticket.unwrap().source_sha256(),
        updated.ticket.unwrap().source_sha256()
    );
    assert_eq!(cache.projection_counts(&path).1, core_productions.1 + 1);

    let open_large = |engine: &mut Engine, text| {
        engine.open(path.clone(), text, 1).unwrap();
        while engine.document_parse_pending(&path) {
            let result = engine
                .open_parse_wake()
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
            engine.complete_open_parse(result).unwrap();
        }
    };
    let draft = changed.replace("GiantGoLater", "GiantGoDraft");
    open_large(&mut engine, draft);
    assert_labels(
        &completion(&mut engine),
        &["GiantGoDraft"],
        &["GiantGoLater"],
    );
    let overlay_text = Arc::downgrade(&engine.state.documents[&key].text);
    engine.close(&path);
    assert!(overlay_text.upgrade().is_none());

    let saved = changed.replace("GiantGoLater", "GiantGoSaved");
    open_large(&mut engine, saved.clone());
    assert_labels(
        &completion(&mut engine),
        &["GiantGoSaved"],
        &["GiantGoLater"],
    );
    project.write("a_generated.go", &saved);
    engine.file_changed_from(&path, FileChangeType::CHANGED, "didSave", 1);
    engine.persist_saved_declarations(&path);
    engine.close(&path);
    install(
        &mut engine,
        project.workspace(&["a_generated.go", "z.go"], false),
        false,
    );
    assert_labels(
        &completion(&mut engine),
        &["GiantGoSaved"],
        &["GiantGoLater"],
    );

    let renamed = project.root.join("b_generated.go");
    std::fs::rename(&path, &renamed).unwrap();
    engine.watched_files_changed(&[
        (path.clone(), FileChangeType::DELETED),
        (renamed.clone(), FileChangeType::CREATED),
    ]);
    install(
        &mut engine,
        project.workspace(&["b_generated.go", "z.go"], false),
        false,
    );
    assert!(
        cache
            .load_cached_core(&path, &key, None, None)
            .unwrap()
            .is_none()
    );
    let renamed_items = completion(&mut engine);
    let data = serde_json::from_value::<ItemData>(
        item(&renamed_items, "GiantGoSaved").data.clone().unwrap(),
    )
    .unwrap();
    assert_eq!(data.target.unwrap().file, renamed);
}

#[test]
fn promoted_selectors_keep_the_shallowest_unambiguous_visible_member() {
    let (project, mut engine, path) = engine();
    let dep = project.write(
        "dep/lib.go",
        concat!(
            "package dep\ntype Base struct { Shared int; Exported int; hidden int }\n",
            "func (Base) Public() {}\nfunc (Base) private() {}\n",
        ),
    );
    install(
        &mut engine,
        listing(
            &project,
            &[
                pkg(
                    &project.root,
                    "example.test/sample",
                    "sample",
                    &["sample.go"],
                ),
                pkg(
                    dep.parent().unwrap(),
                    "example.test/dep",
                    "dep",
                    &["lib.go"],
                ),
            ],
            false,
        ),
        false,
    );
    let header = concat!(
        "package sample\nimport \"example.test/dep\"\n",
        "type A struct{ dep.Base }\ntype B struct{ Shared int; Ambiguous int }\n",
        "type C struct{ Ambiguous int }\n",
        "type S struct{ A; B; C; Exported string }\n",
    );
    let items = complete(
        &mut engine,
        &path,
        &format!("{header}func f(s S) {{ _ = s.¦ }}"),
    );
    assert_labels(
        &items,
        &["Shared", "Exported", "Public", "A", "B", "C"],
        &["Ambiguous", "hidden", "private"],
    );
    assert_eq!(
        item(&items, "Exported").detail.as_deref(),
        Some("field Exported string")
    );
    for (prefix, expected) in [
        ("exp", &["Exported"][..]),
        ("Pub", &["Public"]),
        ("Amb", &[]),
        ("hid", &[]),
    ] {
        let items = complete(
            &mut engine,
            &path,
            &format!("{header}func f(s S) {{ _ = s.{prefix}¦ }}"),
        );
        assert_eq!(labels(&items), expected, "{prefix}");
    }
}

#[test]
fn multiline_literal_diagnostics_preserve_key_and_value_edits() {
    let (_project, mut engine, path) = engine();
    let header =
        "package sample\ntype S struct{ val uint32 }\nvar value uint32\nfunc f(){ _ = S{\n\t";
    for (i, (input, label, start, expected)) in [
        ("va¦", "val", 1, "val: "),
        ("va¦: 1", "val", 1, "val: 1"),
        ("val: va¦", "value", 6, "val: value"),
        ("val: ¦", "value", 6, "val: value"),
    ]
    .into_iter()
    .enumerate()
    {
        let (text, cursor) = open(
            &mut engine,
            &path,
            &format!("{header}{input}\n}} }}\n"),
            i as i32 + 1,
        );
        let report = engine.diagnostics_report(&path).unwrap().0;
        assert!(
            report
                .items
                .iter()
                .any(|d| d.code.as_str() == "syntax.error")
        );
        let candidates = items(&mut engine, &path, cursor, &Default::default());
        let completion = item(&candidates, label);
        let range = edit(completion).range;
        assert_eq!(range.start, Position::new(4, start));
        assert_eq!(range.end, cursor);
        assert_eq!(
            apply(&text, completion),
            format!("{header}{expected}\n}} }}\n")
        );
    }
}

#[test]
fn struct_literals_distinguish_keys_values_and_mixed_states_and_apply_legal_edits() {
    let (_project, mut engine, path) = engine();
    let header = concat!(
        "package sample\n",
        "type Inner struct{ Promoted int; Same string }\n",
        "type S struct{ First string; Fi int; Inner; Same int }\n",
        "var Value = 1\n",
    );
    for (suffix, present, absent) in [
        (
            "var _ = S{¦",
            &["First", "Fi", "Value", "Promoted"][..],
            &[][..],
        ),
        (
            "func f() {\n\t_ = S{¦\n\t_ = S{Fi: 1, First: \"\"}\n}\n",
            &["First", "Fi", "Value", "Promoted"][..],
            &[][..],
        ),
        (
            "var _ = S{First: \"\", ¦}",
            &["Fi", "Promoted", "Same"][..],
            &["First", "Value"][..],
        ),
        (
            "var _ = S{\"\", ¦}",
            &["Value"][..],
            &["Fi", "Promoted"][..],
        ),
        (
            "var _ = S{First: \"\", 1, ¦}",
            &["Fi", "Value"][..],
            &["First"][..],
        ),
        ("var _ = S{Fi: ¦}", &["Value"][..], &["Fi", "Promoted"][..]),
        (
            "var _ = S{Inner: Inner{}, ¦}",
            &["Same", "Fi"][..],
            &["Inner", "Promoted"][..],
        ),
    ] {
        let items = complete(&mut engine, &path, &format!("{header}{suffix}"));
        assert_labels(&items, present, absent);
        if suffix.contains("Inner: Inner{}") {
            assert_eq!(edit(item(&items, "Same")).new_text, "Same: ");
        }
    }

    let (text, position) = open(
        &mut engine,
        &path,
        &format!("{header}var _ = S{{Fi¦: 1}}"),
        2,
    );
    let caps = CompletionClientCapabilities {
        snippet_support: true,
        ..CompletionClientCapabilities::default()
    };
    let items = self::items(&mut engine, &path, position, &caps);
    let field = item(&items, "Fi");
    assert_eq!(edit(field).new_text, "Fi");
    assert_eq!(apply(&text, field), text);
    assert_go_syntax(&mut engine, apply(&text, field));

    let (text, position) = open(&mut engine, &path, &format!("{header}var _ = S{{Pro¦}}"), 3);
    let items = self::items(&mut engine, &path, position, &caps);
    let field = item(&items, "Promoted");
    assert_eq!(edit(field).new_text, "Inner: Inner{Promoted: $0}");
    assert_go_syntax(&mut engine, apply(&text, field).replace("$0", "1"));
}

#[test]
fn struct_literals_hide_other_packages_private_fields_and_handle_elided_elements() {
    let (project, mut engine, path) = engine();
    let dep = project.write(
        "data/lib.go",
        "package data\ntype S struct{ K int; hidden int }\n",
    );
    install(
        &mut engine,
        listing(
            &project,
            &[
                pkg(
                    &project.root,
                    "example.test/sample",
                    "sample",
                    &["sample.go"],
                ),
                pkg(
                    dep.parent().unwrap(),
                    "example.test/data",
                    "data",
                    &["lib.go"],
                ),
            ],
            false,
        ),
        false,
    );
    for suffix in ["var _ = data.S{¦}", "var _ = []data.S{{¦}}"] {
        let items = complete(
            &mut engine,
            &path,
            &format!("package sample\nimport \"example.test/data\"\n{suffix}"),
        );
        assert_labels(&items, &["K"], &["hidden"]);
    }
}

#[test]
fn keywords_labels_and_type_switch_guards_follow_go_statement_boundaries() {
    let (_project, mut engine, path) = engine();
    let header = "package sample\nfunc f(x any) {\n";
    let cases = [
        (
            "¦\n}",
            &[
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
            ][..],
            &["package", "case", "range"][..],
        ),
        ("for _, v := ¦ {}\n}", &["range"][..], &["case"][..]),
        (
            "switch x {\n¦\n}\n}",
            &["case", "default"][..],
            &["range", "cap", "int"][..],
        ),
        (
            "select {\n¦\n}\n}",
            &["case", "default"][..],
            &["range"][..],
        ),
        ("switch x.¦ {}\n}", &["(type)"][..], &[][..]),
        ("switch x.¦(int) {}\n}", &[][..], &["(type)"][..]),
        ("switch x.¦() {}\n}", &[][..], &["(type)"][..]),
        ("switch y := x.(¦) {}\n}", &["type"][..], &[][..]),
        ("switch x.(¦int) {}\n}", &["type"][..], &[][..]),
        (
            "Loop: for { Switch: switch x { case 1: break ¦ } }\n}",
            &["Loop", "Switch"][..],
            &[][..],
        ),
        (
            "Loop: for { Switch: switch x { case 1: continue ¦ } }\n}",
            &["Loop"][..],
            &["Switch"][..],
        ),
        (
            "Loop: for { Select: select { default: break ¦ } }\n}",
            &["Loop", "Select"][..],
            &[][..],
        ),
        (
            "Loop: for { _ = func(){ break ¦ }; break }\n}",
            &[][..],
            &["Loop"][..],
        ),
        (
            "{ goto ¦; Here: return }; Elsewhere: return; { Child: return }\n}",
            &["Here", "Elsewhere"][..],
            &["Child"][..],
        ),
        (
            "Outer: for { _ = func(){ goto ¦; Local: return }; break }\n}",
            &["Local"][..],
            &["Outer"][..],
        ),
    ];
    for (suffix, present, absent) in cases {
        let text = format!("{header}{suffix}");
        let items = complete(&mut engine, &path, &text);
        assert_labels(&items, present, absent);
    }
}

#[test]
fn expected_types_rank_assignment_call_return_case_and_literal_candidates() {
    let (_project, mut engine, path) = engine();
    let header = concat!(
        "package sample\nvar ChooseA int\nvar ChooseZ string\n",
        "func accept(x string){}\nfunc acceptGeneric[T any](first, second T) {}\n",
        "type S struct{ Value string }\n",
    );
    for suffix in [
        "var _ string = Cho¦",
        "func f() { var text string; text = Cho¦ }",
        "func f() string { return Cho¦ }",
        "func f() { accept(Cho¦) }",
        "func f() { acceptGeneric(\"seed\", Cho¦) }",
        "func f() { acceptGeneric[string](\"seed\", Cho¦) }",
        "var _ = S{Value: Cho¦}",
        "var _ = []S{{Cho¦}}",
        "var _ = map[int]string{1: Cho¦}",
        "func f(text string) { switch text { case Cho¦: } }",
    ] {
        let values = complete(&mut engine, &path, &format!("{header}{suffix}"));
        let a = item(&values, "ChooseA");
        let z = item(&values, "ChooseZ");
        assert!(
            z.sort_text < a.sort_text,
            "{suffix}: {:?} >= {:?}",
            z.sort_text,
            a.sort_text
        );
    }
}

#[test]
fn type_assertions_and_type_cases_weigh_matching_method_sets() {
    let (_project, mut engine, path) = engine();
    let header = concat!(
        "package sample\ntype Contract interface{ Method() int }\n",
        "type ChoiceA struct{}\nfunc (ChoiceA) Method() string { return \"\" }\n",
        "type ChoiceZ struct{}\nfunc (ChoiceZ) Method() int { return 0 }\n",
    );
    for suffix in [
        "func f(x Contract) { _ = x.(Cho¦) }",
        "func f(x Contract) { switch x.(type) { case Cho¦: } }",
    ] {
        let values = complete(&mut engine, &path, &format!("{header}{suffix}"));
        let a = item(&values, "ChoiceA");
        let z = item(&values, "ChoiceZ");
        assert!(
            z.sort_text < a.sort_text,
            "{suffix}: {:?} >= {:?}",
            z.sort_text,
            a.sort_text
        );
    }
}

#[test]
fn expected_type_adds_four_for_nil_and_conversions_and_five_for_exact_matches() {
    let (_project, mut engine, path) = engine();
    let values = complete(
        &mut engine,
        &path,
        concat!(
            "package sample\ntype Distinct int\nvar Number int\nvar Name Distinct\nvar Noon string\n",
            "var _ int = N¦",
        ),
    );
    let score = |item: &CompletionItem| {
        item.sort_text.as_ref().unwrap()[1..4]
            .parse::<i32>()
            .unwrap()
    };
    assert_eq!(
        score(item(&values, "Noon")) - score(item(&values, "Number")),
        5
    );
    assert_eq!(
        score(item(&values, "Noon")) - score(item(&values, "Name")),
        4
    );
    let values = complete(
        &mut engine,
        &path,
        "package sample\nvar nilSymbol int\nvar _ []int = ni¦",
    );
    assert_eq!(
        score(item(&values, "nilSymbol")) - score(item(&values, "nil")),
        4
    );
}

#[test]
fn rank_matches_exact_prefix_folded_and_camel_humps_before_other_weights() {
    let (_project, mut engine, path) = engine();
    let text = concat!(
        "package sample\nvar HS int\nvar HSTail int\nvar hsTail int\nvar HTTPServer int\n",
        "var _ = HS¦",
    );
    let (_, position) = open(&mut engine, &path, text, 1);
    let caps = CompletionClientCapabilities::default();
    let values = items(&mut engine, &path, position, &caps);
    assert_eq!(labels(&values), ["HS", "HSTail", "hsTail", "HTTPServer"]);
    assert!(
        values
            .windows(2)
            .all(|items| items[0].sort_text < items[1].sort_text)
    );
    let again = items(&mut engine, &path, position, &caps);
    assert_eq!(values, again);
    assert!(ranking::match_start("rece", "RequestClientCert").is_some());
    assert!(ranking::match_start("para", "ParseRawPrivateKey").is_some());
    assert!(ranking::match_start("sqr", "ELF_ARM64_RELOC_ADDEND").is_none());
    assert!(ranking::match_start("NewI", "NewUserId").is_some());
    assert!(ranking::match_start("NewI", "NewRequestWithContext").is_none());
    assert!(ranking::match_name("u", "Document").is_none());
    assert!(ranking::match_member_hump("Mar", "JoinMarshalers").is_some());
    assert!(ranking::match_member_hump("Mar", "Unmarshal").is_none());
}

#[test]
fn import_paths_apply_utf16_insert_replace_ranges_preserving_quotes_and_alias() {
    let (project, mut engine, path) = engine();
    let lib = project.write("lib/json/lib.go", "package json\n");
    install(
        &mut engine,
        listing(
            &project,
            &[
                pkg(
                    &project.root,
                    "example.test/sample",
                    "sample",
                    &["sample.go"],
                ),
                pkg(
                    lib.parent().unwrap(),
                    "example.test/lib/json",
                    "json",
                    &["lib.go"],
                ),
            ],
            false,
        ),
        false,
    );
    let (source, position) = open(
        &mut engine,
        &path,
        "package sample\r\nimport /*😀中*/ alias \"example.test/lib/js¦unrelated\"\r\n",
        1,
    );
    let caps = CompletionClientCapabilities {
        insert_replace_support: true,
        ..CompletionClientCapabilities::default()
    };
    let values = items(&mut engine, &path, position, &caps);
    let path_item = item(&values, "example.test/lib/json");
    let Some(CompletionTextEdit::InsertAndReplace(edit)) = &path_item.text_edit else {
        panic!("missing insert/replace edit");
    };
    assert_eq!(edit.insert.start, Position::new(1, 22));
    assert_eq!(edit.insert.start, edit.replace.start);
    assert_eq!(edit.insert.end, position);
    assert_eq!(edit.replace.end.character, position.character + 9);
    let applied = apply(&source, path_item);
    assert_eq!(
        applied,
        "package sample\r\nimport /*😀中*/ alias \"example.test/lib/json\"\r\n"
    );
    assert_go_syntax(&mut engine, applied);
    let values = items(
        &mut engine,
        &path,
        position,
        &CompletionClientCapabilities::default(),
    );
    assert!(matches!(
        item(&values, "example.test/lib/json").text_edit,
        Some(CompletionTextEdit::Edit(_))
    ));

    let (source, position) = open(
        &mut engine,
        &path,
        "package sample\nimport alias \"json¦",
        2,
    );
    let values = items(&mut engine, &path, position, &caps);
    let selected = item(&values, "example.test/lib/json");
    assert_eq!(selected.filter_text.as_deref(), Some("json"));
    assert_eq!(
        apply(&source, selected),
        "package sample\nimport alias \"example.test/lib/json\""
    );
    let (source, position) = open(
        &mut engine,
        &path,
        "package sample\r\nimport (\r\n\talias \"example.test/lib/js¦\r\n\t\"fmt\"\r\n)\r\n",
        3,
    );
    let values = items(&mut engine, &path, position, &caps);
    assert_eq!(
        apply(&source, item(&values, "example.test/lib/json")),
        "package sample\r\nimport (\r\n\talias \"example.test/lib/json\"\r\n\t\"fmt\"\r\n)\r\n",
    );
    for input in ["./", "../"] {
        let values = complete(
            &mut engine,
            &path,
            &format!("package sample\nimport \"{input}¦\""),
        );
        assert!(values.is_empty());
    }
}

#[test]
fn import_catalog_filters_hidden_main_internal_vendor_and_self_and_prefers_nearest_vendor() {
    let (project, mut engine, path) = engine();
    let outer = TestProject::new();
    let from = pkg(
        &project.root,
        "example.test/sample",
        "sample",
        &["sample.go"],
    );
    let dependencies = [
        (
            "internal/yes",
            "example.test/sample/internal/yes",
            "yes",
            &project,
            "Allowed",
        ),
        (
            "internal/no",
            "example.test/outside/internal/no",
            "no",
            &outer,
            "Outside",
        ),
        (
            "cmd/program",
            "example.test/program",
            "main",
            &project,
            "MainValue",
        ),
        (
            "testdata/example",
            "example.test/testdata/example",
            "example",
            &project,
            "Fixture",
        ),
        (
            "_private",
            "example.test/_private",
            "private",
            &project,
            "Hidden",
        ),
        (
            ".hidden",
            "example.test/.hidden",
            "hidden",
            &project,
            "Hidden",
        ),
        (
            "vendor/foo.test/lib",
            "foo.test/lib",
            "lib",
            &project,
            "VendorValue",
        ),
        (
            "cache/lib",
            "foo.test/lib [cache]",
            "lib",
            &outer,
            "VendorOutside",
        ),
        (
            "vendor/foo.test/private",
            "outside.test/vendor/foo.test/private",
            "private",
            &outer,
            "VendorPrivate",
        ),
    ];
    let mut packages = vec![from];
    for (dir, import, name, root, symbol) in dependencies {
        let file = root.write(
            &format!("{dir}/lib.go"),
            &format!("package {name}\nfunc {symbol}() {{}}"),
        );
        packages.push(pkg(file.parent().unwrap(), import, name, &["lib.go"]));
    }
    install(&mut engine, listing(&project, &packages, false), false);
    let values = complete(&mut engine, &path, "package sample\nimport \"¦\"");
    assert_labels(
        &values,
        &["example.test/sample/internal/yes", "foo.test/lib"],
        &[
            "example.test/outside/internal/no",
            "example.test/program",
            "example.test/testdata/example",
            "example.test/_private",
            "example.test/.hidden",
            "foo.test/private",
            "example.test/sample",
        ],
    );
    let values = complete(&mut engine, &path, "package sample\nvar _ = Vendor¦");
    assert_labels(
        &values,
        &["VendorValue"],
        &["VendorOutside", "VendorPrivate"],
    );
    assert_eq!(
        edit(item(&values, "VendorValue")).new_text,
        "lib.VendorValue()"
    );
}

#[test]
fn auto_import_uses_the_replacement_selected_by_each_workspace_folder() {
    let project = TestProject::new();
    let roots = ["left", "right"].map(|name| project.root.join(name));
    for (name, symbol) in [("left", "WitnessLeft"), ("right", "WitnessRight")] {
        project.write(&format!("{name}/go.mod"), &format!(
            "module example.test/{name}\n\ngo 1.22\n\nrequire example.test/lib v0.0.0\nreplace example.test/lib => ./lib\n"
        ));
        project.write(
            &format!("{name}/lib/go.mod"),
            "module example.test/lib\n\ngo 1.22\n",
        );
        project.write(
            &format!("{name}/lib/lib.go"),
            &format!("package lib\nconst {symbol} = 1\n"),
        );
        project.write(
            &format!("{name}/use/use.go"),
            "package use\nimport _ \"example.test/lib\"\n",
        );
        project.write(&format!("{name}/sample.go"), "package sample\n");
    }
    let mut engine = Engine::with_roots(roots.to_vec());
    install(
        &mut engine,
        Workspace::load_roots(&roots, false).unwrap(),
        false,
    );
    for (root, expected, other) in [
        (&roots[0], "WitnessLeft", "WitnessRight"),
        (&roots[1], "WitnessRight", "WitnessLeft"),
    ] {
        let path = root.join("sample.go");
        let source = "package sample\nvar _ = Witness¦";
        let items = complete(&mut engine, &path, source);
        assert_labels(&items, &[expected], &[other]);
        assert_eq!(
            apply(&marked(source).0, item(&items, expected)),
            format!("package sample\n\nimport \"example.test/lib\"\n\nvar _ = lib.{expected}")
        );
    }
}

#[test]
fn auto_imports_prioritize_existing_aliases_and_apply_nonoverlapping_crlf_edits() {
    let (project, mut engine, path) = engine();
    let old = project.write(
        "existing/lib.go",
        "package existing\nfunc Marshal() int { return 1 }",
    );
    let new = project.write(
        "json/lib.go",
        "package json\nfunc Marshal() int { return 2 }\nfunc Encode() {}\nfunc BinaryMarshaler() {}",
    );
    install(
        &mut engine,
        listing(
            &project,
            &[
                pkg(
                    &project.root,
                    "example.test/sample",
                    "sample",
                    &["sample.go"],
                ),
                pkg(
                    old.parent().unwrap(),
                    "example.test/existing",
                    "existing",
                    &["lib.go"],
                ),
                pkg(
                    new.parent().unwrap(),
                    "example.test/json",
                    "json",
                    &["lib.go"],
                ),
            ],
            false,
        ),
        false,
    );
    let (source, position) = open(
        &mut engine,
        &path,
        concat!(
            "package sample\r\nimport old \"example.test/existing\"\r\n",
            "var json, json2 int\r\nfunc f() { _, _ = \"😀中\", Mar¦ }\r\n",
        ),
        1,
    );
    let values = items(
        &mut engine,
        &path,
        position,
        &CompletionClientCapabilities::default(),
    );
    let matches = values
        .iter()
        .filter(|item| item.label == "Marshal")
        .collect::<Vec<_>>();
    assert_eq!(matches.len(), 2);
    assert_eq!(edit(matches[0]).new_text, "old.Marshal()");
    assert!(matches[0].additional_text_edits.is_none());
    assert_eq!(edit(matches[1]).new_text, "json3.Marshal()");
    assert_eq!(
        edit(matches[1]).range.start.character,
        position.character - 3
    );
    let applied = apply(&source, matches[1]);
    assert!(applied.contains("json3 \"example.test/json\""));
    assert!(applied.contains("old \"example.test/existing\""));
    assert!(applied.contains("\"😀中\", json3.Marshal()"));
    assert!(!applied.replace("\r\n", "").contains('\n'));
    assert_go_syntax(&mut engine, applied);

    let values = complete(&mut engine, &path, "package sample\nfunc f() { js¦ }");
    let encode = item(&values, "Encode");
    assert_eq!(edit(encode).new_text, "json.Encode()");
    assert_eq!(encode.filter_text.as_deref(), Some("json.Encode"));
    let values = complete(&mut engine, &path, "package sample\nfunc f() { Mar¦ }");
    assert_labels(&values, &["Marshal"], &["BinaryMarshaler"]);
    let values = complete(
        &mut engine,
        &path,
        "package sample\nfunc f() { js¦.Encode() }",
    );
    assert!(
        !values
            .iter()
            .any(|value| value.additional_text_edits.is_some())
    );

    let values = complete(
        &mut engine,
        &path,
        "package sample\nimport _ \"example.test/json\"\nvar _ = Mar¦",
    );
    let selected = values
        .iter()
        .find(|item| edit(item).new_text == "json.Marshal()")
        .unwrap();
    let (source, _) = marked("package sample\nimport _ \"example.test/json\"\nvar _ = Mar¦");
    let applied = apply(&source, selected);
    assert!(applied.contains("_ \"example.test/json\""));
    assert!(applied.contains("\n\t\"example.test/json\""));
    assert_go_syntax(&mut engine, applied);

    let values = complete(
        &mut engine,
        &path,
        "package sample\nimport . \"example.test/json\"\nvar _ = Mar¦",
    );
    assert_labels(&values, &["Marshal"], &[]);
    assert!(
        !values
            .iter()
            .any(|item| edit(item).new_text == "json.Marshal()")
    );
}

#[test]
fn completion_worker_preserves_order_and_edits_for_current_snapshots() {
    use crate::workspace::CancelToken;

    let (project, mut engine, path) = engine();
    let dep = project.write(
        "codec/lib.go",
        "package codec\n// Marshal encodes the value.\nfunc Marshal(value int) int { return value }\n",
    );
    install(
        &mut engine,
        listing(
            &project,
            &[
                pkg(
                    &project.root,
                    "example.test/sample",
                    "sample",
                    &["sample.go"],
                ),
                pkg(
                    dep.parent().unwrap(),
                    "example.test/codec",
                    "codec",
                    &["lib.go"],
                ),
            ],
            false,
        ),
        false,
    );
    let caps = CompletionClientCapabilities {
        label_details_support: true,
        resolve_documentation: true,
        resolve_detail: true,
        resolve_additional_text_edits: true,
        ..CompletionClientCapabilities::default()
    };
    let mut worker = CompletionWorker::default();
    for (version, input) in [
        (1, "package sample\r\nfunc f() { _ = \"😀\"; Ma¦rshal }\r\n"),
        (2, "package sample\r\nvar Sample int\r\nvar _ = Sa¦\r\n"),
        (
            3,
            "package sample\r\nimport . \"example.test/codec\"\r\nfunc f() { _ = \"😀\"; Ma¦rshal }\r\n",
        ),
        (
            4,
            "package sample\r\nimport . \"example.test/codec\"\r\nfunc f() { Marshal := 1; _ = \"😀\"; _ = Ma¦rshal }\r\n",
        ),
    ] {
        let (text, position) = open(&mut engine, &path, input, version);
        let expected = items(&mut engine, &path, position, &caps);
        let input =
            engine.capture_completion(&path, position, caps, None, CancelToken::default(), false);
        let CompletionOutcome::Ready(value, _) = worker.run(input) else {
            panic!("expected completion from the current snapshot");
        };
        assert_eq!(value, serde_json::to_value(&expected).unwrap());
        let produced: Vec<CompletionItem> = serde_json::from_value(value).unwrap();
        if version == 1 {
            let resolve = |engine: &mut Engine, item: &CompletionItem| {
                let request = CompletionResolve::new(item.clone()).unwrap();
                let memo = QueryReadMemo::default();
                loop {
                    match engine.resolve_completion_item(&request, &caps, &memo) {
                        Ok(ResolveCompletionResult::Item(item)) => return item,
                        Err(error) if error.is::<super::super::SharedLoadPending>() => {
                            let _ = engine
                                .shared_disk_wake()
                                .recv_timeout(Duration::from_secs(1));
                        }
                        _ => panic!("expected resolved item"),
                    }
                }
            };
            let expected = resolve(&mut engine, item(&expected, "Marshal"));
            let produced = resolve(&mut engine, item(&produced, "Marshal"));
            assert_eq!(produced, expected);
            let accepted = apply(&text, &produced);
            assert!(accepted.contains("import \"example.test/codec\""));
            assert!(accepted.contains("codec.Marshal()"));
        } else if version == 2 {
            assert_labels(&produced, &["Sample"], &[]);
        } else {
            let proposal = &produced[0];
            assert_eq!(proposal.label, "Marshal");
            assert_eq!(
                produced
                    .iter()
                    .filter(|item| item.label == "Marshal")
                    .count(),
                1
            );
            let data = ItemData::deserialize(proposal.data.as_ref().unwrap()).unwrap();
            let (kind, new_text, target) = if version == 3 {
                (Kind::FUNCTION, "Marshal()", &dep)
            } else {
                (Kind::VARIABLE, "Marshal", &path)
            };
            assert_eq!(proposal.kind, Some(kind));
            let replacement = edit(proposal);
            assert_eq!(replacement.new_text, new_text);
            assert_eq!(
                replacement.range.start,
                Position::new(position.line, position.character - 2)
            );
            assert_eq!(
                replacement.range.end,
                Position::new(position.line, position.character + 5)
            );
            assert_eq!(path_key(&data.target.unwrap().file), path_key(target));
            assert!(data.pending_import.is_none());
        }
    }
}

#[test]
fn auto_imports_rewrite_unresolved_qualifiers_and_preserve_type_position_rules() {
    let (project, mut engine, path) = engine();
    let lib = project.write("codec/lib.go", concat!(
        "package codec\nfunc Marshal() int { return 2 }\ntype Marshaler struct{}\nvar Marshaled int\n",
    ));
    install(
        &mut engine,
        listing(
            &project,
            &[
                pkg(
                    &project.root,
                    "example.test/sample",
                    "sample",
                    &["sample.go"],
                ),
                pkg(
                    lib.parent().unwrap(),
                    "example.test/go-json/v2",
                    "codec",
                    &["lib.go"],
                ),
            ],
            false,
        ),
        false,
    );
    assert_eq!(
        imports::assumed_package_name("example.test/go-json/v2"),
        "json"
    );
    assert_eq!(
        imports::assumed_package_name("example.test/json.api/v10"),
        "json_api"
    );
    for suffix in ["var _ = json.¦", "var _ = json.Mar¦"] {
        let (source, position) = open(
            &mut engine,
            &path,
            &format!("package sample\nvar codec, codec2 int\n{suffix}"),
            1,
        );
        let values = items(
            &mut engine,
            &path,
            position,
            &CompletionClientCapabilities::default(),
        );
        let marshal = item(&values, "Marshal");
        assert_eq!(edit(marshal).range.start, Position::new(2, 8));
        assert_eq!(edit(marshal).new_text, "codec3.Marshal()");
        assert_eq!(marshal.filter_text.as_deref(), Some("json.Marshal"));
        let applied = apply(&source, marshal);
        assert!(applied.contains("import codec3 \"example.test/go-json/v2\""));
        assert!(applied.ends_with("var _ = codec3.Marshal()"));
        assert_go_syntax(&mut engine, applied);
    }
    let values = complete(&mut engine, &path, "package sample\nvar _ json.Mar¦");
    assert_labels(&values, &["Marshaler"], &["Marshal", "Marshaled"]);
    assert_eq!(edit(item(&values, "Marshaler")).new_text, "codec.Marshaler");
    let values = complete(&mut engine, &path, "package sample\nvar _ = &Mar¦");
    assert_labels(&values, &["Marshaler"], &["Marshal", "Marshaled"]);
    assert_eq!(
        edit(item(&values, "Marshaler")).new_text,
        "codec.Marshaler{}"
    );
    let values = complete(
        &mut engine,
        &path,
        "package sample\nfunc f(x int) { switch x { case Mar¦: } }",
    );
    assert!(!labels(&values).contains(&"Marshal"));
}

#[test]
fn sdk_inventory_loads_only_the_qualified_packages_and_reuses_exported_symbols() {
    let (project, mut engine, path) = engine();
    install(&mut engine, project.workspace(&["sample.go"], false), true);
    let (source, position) = open(
        &mut engine,
        &path,
        "package sample\nvar _, _ = json.Mar¦",
        1,
    );
    let values = items(
        &mut engine,
        &path,
        position,
        &CompletionClientCapabilities::default(),
    );
    let marshal = item(&values, "Marshal");
    let data = serde_json::from_value::<ItemData>(marshal.data.clone().unwrap()).unwrap();
    assert!(matches!(
        data.target.unwrap().revision,
        Some(SourceRev::Disk(_))
    ));
    let applied = apply(&source, marshal);
    assert!(applied.contains("import \"encoding/json\""));
    assert!(applied.ends_with("var _, _ = json.Marshal()"));
    assert_go_syntax(&mut engine, applied);
    let files: Vec<_> = engine
        .completion_imports
        .sdk_files()
        .map(Path::to_owned)
        .collect();
    assert!(!files.is_empty());
    assert!(
        files
            .iter()
            .all(|path| engine.state.shared_disk.presentation_builds(path) == 0)
    );
    assert!(marshal.documentation.is_some());
    assert!(files.iter().all(|path| {
        let directory = path.parent().unwrap();
        directory.ends_with("encoding/json") || directory.ends_with("encoding/json/v2")
    }));
    assert_eq!(files.len(), engine.completion_imports.sdk_files().count());
    let again = items(
        &mut engine,
        &path,
        position,
        &CompletionClientCapabilities::default(),
    );
    assert_eq!(values, again);
    assert_eq!(files.len(), engine.completion_imports.sdk_files().count());
    let values = complete(
        &mut engine,
        &path,
        "package sample\nimport alias \"encoding/json\"\nvar _, _ = alias.Mar¦",
    );
    assert_eq!(edit(item(&values, "Marshal")).new_text, "Marshal()");
    assert!(item(&values, "Marshal").additional_text_edits.is_none());
    let values = complete(&mut engine, &path, "package sample\nvar _, _ = Mar¦");
    assert!(
        values
            .iter()
            .any(|item| edit(item).new_text == "json.Marshal()")
    );
    assert!(engine.completion_imports.sdk_files().count() > files.len());
    let values = complete(&mut engine, &path, "package sample\nimport \"enc¦\"");
    assert_labels(
        &values,
        &["encoding/json", "encoding/base64"],
        &["internal/abi", "cmd/go"],
    );

    let parsed_files = engine.completion_imports.sdk_files().count();
    install(&mut engine, project.workspace(&["sample.go"], false), true);
    let values = complete(&mut engine, &path, "package sample\nvar _, _ = json.Mar¦");
    assert_labels(&values, &["Marshal"], &[]);
    assert_eq!(engine.completion_imports.sdk_files().count(), parsed_files);
}

#[test]
fn native_inventory_selects_the_same_sdk_packages_and_files_as_go_list() {
    let project = TestProject::new();
    super::sdk::compare_current_sdk(&project.root).unwrap();
}

#[test]
fn lightweight_sdk_names_cover_go_declaration_groups_and_skip_nested_syntax() {
    let names = super::sdk_names::scan_names(concat!(
        "\u{feff}package sdk\n",
        "// func Comment()\n/* var Hidden int */\n",
        "func Exported[T any](value T) {}\nfunc (t T) Method() {}\n",
        "var lower, ExportedVar int\n",
        "var ( GroupA,\n GroupB = 1, 2; GroupC = `func Decoy(){}`\n )\n",
        "const ( A = '\\''; B = \"var String int\" )\n",
        "type ( Named struct { Field int }; Alias = int )\n",
        "type Étage int\n",
    ))
    .unwrap()
    .exported;
    assert_eq!(
        names,
        [
            "A",
            "Alias",
            "B",
            "Exported",
            "ExportedVar",
            "GroupA",
            "GroupB",
            "GroupC",
            "Named",
            "Étage"
        ]
    );
}

#[test]
fn warm_export_summaries_skip_nonmatching_sources_and_follow_narrowing_edits() {
    use std::sync::Arc;

    use crate::semantic::shared_disk::SharedDiskCache;

    let project = TestProject::new();
    let caller = project.write("main.go", "package sample\n");
    let mut names = Vec::new();
    let mut paths = Vec::new();
    for ordinal in 0..32 {
        let name = format!("part{ordinal:02}.go");
        let symbol = if ordinal == 0 {
            "NeedleTarget".to_owned()
        } else {
            format!("Unrelated{ordinal:02}")
        };
        paths.push(project.write(
            &format!("remote/{name}"),
            &format!("package remote\nconst {symbol} = {ordinal}\n"),
        ));
        names.push(name);
    }
    let workspace = |files: &[String]| {
        listing(
            &project,
            &[
                pkg(&project.root, "example.test/sample", "sample", &["main.go"]),
                pkg(
                    paths[0].parent().unwrap(),
                    "example.test/remote",
                    "remote",
                    &files.iter().map(String::as_str).collect::<Vec<_>>(),
                ),
            ],
            false,
        )
    };
    let make_engine = |cache| {
        let mut engine = Engine::new(project.root.clone());
        install(&mut engine, workspace(&names), false);
        // A synthetic workspace has no Go toolchain fingerprint. Supply the
        // fixture's independently seeded Stub cache after graph installation.
        engine.state.shared_disk = Arc::new(cache);
        engine
    };
    let mut cold = make_engine(SharedDiskCache::default());
    let (_, position) = open(
        &mut cold,
        &caller,
        "package sample\nvar _ = remote.Needle¦\n",
        1,
    );
    let (cold_items, cold_reads) = profiled_items(&mut cold, &caller, position);
    assert_labels(&cold_items, &["NeedleTarget"], &[]);
    assert!(
        cold_reads.1 >= paths.len() - 1,
        "cold body reads {cold_reads:?}"
    );

    let directory = project.root.join("stubs");
    let persisted = || SharedDiskCache::with_test_stubs(directory.clone(), [29; 32]);
    let writer = persisted();
    for path in &paths {
        writer
            .load_declarations(&mut cold.state.parser, path, None, None, None)
            .unwrap();
    }
    assert!(writer.flush_test_stubs());
    drop(writer);
    drop(cold);

    let mut warm = make_engine(persisted());
    let (_, position) = open(
        &mut warm,
        &caller,
        "package sample\nvar _ = remote.Needle¦\n",
        1,
    );
    let (warm_items, warm_reads) = profiled_items(&mut warm, &caller, position);
    assert_eq!(warm_items, cold_items);
    // Filesystems without a strong source proof safely use the cold scanner.
    if warm_reads.1 < cold_reads.1
        || std::env::var_os("RS_GOPLS_TEST_EXPECT_STRONG_STUB_STAMP").is_some()
    {
        assert_eq!(warm_reads.1, 0, "warm prefilter body reads {warm_reads:?}");
        assert!(
            warm_reads.0 <= 1,
            "warm completion expanded nonmatching sources {warm_reads:?}"
        );
    }
    eprintln!("export summary body reads: cold={cold_reads:?}, warm={warm_reads:?}");

    let (_, position) = open(
        &mut warm,
        &caller,
        "package sample\nvar _ = remote.NeedleTa¦\n",
        2,
    );
    let (narrowed, reads) = profiled_items(&mut warm, &caller, position);
    assert_labels(&narrowed, &["NeedleTarget"], &["NeedleTango"]);
    assert_eq!(
        reads.1, 0,
        "narrowing rescanned known source files {reads:?}"
    );
    if warm_reads.1 == 0 {
        assert!(warm.completion_imports.summary_refinements() > 0);
    }

    warm.open(
        paths[1].clone(),
        "package remote\nconst NeedleTango = 1\n".into(),
        1,
    )
    .unwrap();
    let (_, position) = open(
        &mut warm,
        &caller,
        "package sample\nvar _ = remote.NeedleTan¦\n",
        3,
    );
    assert_labels(
        &profiled_items(&mut warm, &caller, position).0,
        &["NeedleTango"],
        &["NeedleTarget"],
    );
    warm.close(&paths[1]);
    assert_labels(
        &profiled_items(&mut warm, &caller, position).0,
        &[],
        &["NeedleTango"],
    );

    let tagged = project.write(
        "remote/tagged.go",
        "//go:build added\n\npackage remote\nconst NeedleTangent = 1\n",
    );
    warm.file_changed(&tagged, lsp_types::FileChangeType::CREATED);
    let mut selected = names.clone();
    selected.push("tagged.go".into());
    install(&mut warm, workspace(&selected), false);
    assert_labels(
        &profiled_items(&mut warm, &caller, position).0,
        &["NeedleTangent"],
        &["NeedleTango"],
    );
    install(&mut warm, workspace(&names), false);
    assert_labels(
        &profiled_items(&mut warm, &caller, position).0,
        &[],
        &["NeedleTangent"],
    );
}

#[test]
fn closed_workspace_and_vendor_name_indexes_follow_overlay_disk_and_graph_changes() {
    let (project, mut engine, caller) = engine();
    let local = project.write("lib/lib.go", "package lib\nvar (Unrelated = 1)\n");
    let vendor = project.write(
        "vendor/example.test/v/v.go",
        "package v\ntype (Unrelated int)\n",
    );
    let packages = [
        pkg(
            &project.root,
            "example.test/sample",
            "sample",
            &["sample.go"],
        ),
        pkg(
            local.parent().unwrap(),
            "example.test/sample/lib",
            "lib",
            &["lib.go"],
        ),
        pkg(vendor.parent().unwrap(), "example.test/v", "v", &["v.go"]),
    ];
    install(&mut engine, listing(&project, &packages, false), false);
    let (_, position) = open(&mut engine, &caller, "package sample\nvar _ = Éta¦\n", 1);
    let caps = CompletionClientCapabilities::default();
    let local_key = path_key(&local);
    let vendor_key = path_key(&vendor);
    assert_labels(
        &items(&mut engine, &caller, position, &caps),
        &[],
        &["Étage"],
    );
    for key in [&local_key, &vendor_key] {
        assert!(engine.state.completion_names.contains_key(key.as_path()));
        assert!(!engine.state.disk_index.contains_key(key));
    }

    engine
        .open(
            vendor.clone(),
            "package v\nvar (lower, ÉtageOverlay = 1, 2)\n".into(),
            1,
        )
        .unwrap();
    assert_labels(
        &items(&mut engine, &caller, position, &caps),
        &["ÉtageOverlay"],
        &["ÉtageDisk"],
    );
    assert!(!engine.state.disk_index.contains_key(&vendor_key));
    std::fs::write(&vendor, "package v\ntype (ÉtageDisk int)\n").unwrap();
    engine.close(&vendor);
    assert!(
        !engine
            .state
            .completion_names
            .contains_key(vendor_key.as_path())
    );
    assert_labels(
        &items(&mut engine, &caller, position, &caps),
        &["ÉtageDisk"],
        &["ÉtageOverlay"],
    );

    std::fs::write(&local, "package lib\nvar (lower, ÉtageSaved = 1, 2)\n").unwrap();
    engine.file_changed(&local, lsp_types::FileChangeType::CHANGED);
    assert!(
        !engine
            .state
            .completion_names
            .contains_key(local_key.as_path())
    );
    install(&mut engine, listing(&project, &packages, false), false);
    assert_labels(
        &items(&mut engine, &caller, position, &caps),
        &["ÉtageSaved", "ÉtageDisk"],
        &[],
    );

    engine.file_changed(&vendor, lsp_types::FileChangeType::DELETED);
    install(&mut engine, listing(&project, &packages[..2], false), false);
    assert!(
        !engine
            .state
            .completion_names
            .contains_key(vendor_key.as_path())
    );
    assert_labels(
        &items(&mut engine, &caller, position, &caps),
        &["ÉtageSaved"],
        &["ÉtageDisk"],
    );
}

#[test]
fn a_nonmatching_closed_sibling_still_shadows_an_auto_import_qualifier() {
    let (project, mut engine, caller) = engine();
    project.write("sibling.go", "package sample\nvar helper int\n");
    let helper = project.write("helper/lib.go", "package helper\nfunc Magic() {}\n");
    install(
        &mut engine,
        listing(
            &project,
            &[
                pkg(
                    &project.root,
                    "example.test/sample",
                    "sample",
                    &["sample.go", "sibling.go"],
                ),
                pkg(
                    helper.parent().unwrap(),
                    "example.test/helper",
                    "helper",
                    &["lib.go"],
                ),
            ],
            false,
        ),
        false,
    );
    let completion = complete(&mut engine, &caller, "package sample\nvar _ = Magi¦\n");
    let magic = item(&completion, "Magic");
    assert_eq!(edit(magic).new_text, "helper2.Magic()");
    assert!(
        magic
            .additional_text_edits
            .as_ref()
            .unwrap()
            .iter()
            .any(|edit| edit
                .new_text
                .contains("import helper2 \"example.test/helper\""))
    );
}

#[test]
fn parallel_scan_hands_off_text_and_keeps_the_graphs_first_declaration() {
    let (project, mut engine, caller) = engine();
    let first = project.write(
        "dep/Z.go",
        "package dep\nfunc MarkFirst() string { return \"\" }\n",
    );
    let second = project.write(
        "dep/a.go",
        "package dep\nfunc MarkFirst() int { return 0 }\n",
    );
    install(
        &mut engine,
        listing(
            &project,
            &[
                pkg(
                    &project.root,
                    "example.test/sample",
                    "sample",
                    &["sample.go"],
                ),
                pkg(
                    first.parent().unwrap(),
                    "example.test/dep",
                    "dep",
                    &["a.go", "Z.go"],
                ),
            ],
            false,
        ),
        false,
    );
    let (_, position) = open(&mut engine, &caller, "package sample\nvar _ = MarkF¦\n", 1);
    let caps = CompletionClientCapabilities {
        resolve_documentation: true,
        ..Default::default()
    };
    let QueryProgress::Searching(mut task) =
        engine.complete(&caller, position, None, &caps).unwrap()
    else {
        panic!("expected a batched import search");
    };
    assert!(!task.advance(&mut engine).unwrap());
    while !task.ready(&engine) {
        engine
            .completion_wake()
            .recv_timeout(std::time::Duration::from_secs(3))
            .unwrap();
    }
    // Both texts belong to the completed batch. Parsing can proceed from
    // those bytes without opening the paths a second time.
    std::fs::remove_file(&first).unwrap();
    std::fs::remove_file(&second).unwrap();
    while !task.advance(&mut engine).unwrap() {}
    let CompletionResponse::Array(items) = task.finish() else {
        panic!("expected completion items");
    };
    assert_eq!(
        item(&items, "MarkFirst").detail.as_deref(),
        Some("func MarkFirst() string")
    );
    assert_eq!(
        items
            .iter()
            .filter(|item| item.label == "MarkFirst")
            .count(),
        1
    );
}

#[test]
fn declaration_parse_preserves_signatures_initializers_and_source_ranges() {
    use super::sdk_names::{scan_function_bodies, scan_function_bodies_cancellable, scan_names};
    use std::sync::atomic::AtomicBool;

    let (_, mut engine, path) = engine();
    let text = concat!(
        "package sample\n",
        "// Doc for Étage.\n",
        "func Étage[T any](x T) struct{ Field T } {\n",
        "    _ = `foo { } // quote`\n",
        "    return struct{ Field T }{x}\n",
        "}\n",
        "var Initial = func() int { return 7 }\n",
        "func (Receiver) F(x int) { _ = x }\n",
        "func Empty() {}\n",
        "type Receiver int\n",
    );
    let bodies = scan_function_bodies(text).unwrap();
    assert_eq!(
        bodies
            .iter()
            .map(|body| &text[body.clone()])
            .collect::<Vec<_>>(),
        [
            "\n    _ = `foo { } // quote`\n    return struct{ Field T }{x}\n",
            " _ = x "
        ]
    );
    let active = AtomicBool::new(false);
    assert_eq!(
        scan_function_bodies_cancellable(text, Some(&active)).unwrap(),
        Some(bodies.clone())
    );
    let cancelled = AtomicBool::new(true);
    assert!(scan_function_bodies_cancellable(text, Some(&cancelled)).is_err());
    let parser = &mut engine.state.parser;
    let (indexed, elided) =
        Source::parse_declarations(parser, path.clone(), text.into(), &bodies).unwrap();
    let full = Source::parse(parser, path, text.into(), None).unwrap();
    assert!(elided);
    let make = |source: &Source| {
        let symbols = crate::symbols::collect(
            &source.tree,
            &source.text,
            |name| source.range(name),
            |_, _, _| {},
        );
        let mut rows = symbols
            .declarations()
            .chain(symbols.members())
            .map(|(name, sym)| {
                let desc = super::render::describe(source, sym.range, name, Kind::VARIABLE, true);
                (name.to_owned(), sym.range, desc.detail)
            })
            .collect::<Vec<_>>();
        rows.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        rows
    };
    assert_eq!(make(&indexed), make(&full));
    for bad in [
        "package sample\nvar (Foo int\n",
        "package sample\nfunc (Bad int] LooksLikeMethod() {}\n",
        "package sample\nfunc Open() {\n",
        "package sample\nvar Text = `unclosed\n",
        "package sample\nvar A = \"unclosed\n",
    ] {
        assert!(scan_names(bad).is_none());
        assert!(scan_function_bodies(bad).is_none());
    }
}

#[test]
fn completion_memo_reuses_one_display_for_twenty_or_two_hundred_thirty_three_members() {
    for count in [20, 233] {
        let (project, mut engine, _) = engine();
        let mut text = String::from("package sample\ntype Object struct {\n");
        for member in 0..count {
            text.push_str(&format!("\tField{member:03} int\n"));
        }
        text.push_str("}\n");
        let path = project.write("members.go", &text);
        let cache = engine.state.shared_disk.clone();
        let mut request = CompletionRead::new(None);
        let (scanned, _) = cache.read_scan(&path, None, None).unwrap();
        request
            .prefetched
            .insert(path_key(&path), scanned.capture());
        let mut snapshot = engine.snapshot();
        let workspace = snapshot.workspace().unwrap();
        let mut resolver = snapshot.resolver_with_completion(workspace, Some(&mut request));
        let before = cache.presentation_builds(&path);
        for member in 0..count {
            // The request keeps its exact product even when the shared cache
            // declines it or an unrelated lookup evicts it between candidates.
            cache.clear_presentation_cache();
            let display = resolver
                .indexes
                .presentation_source(&path)
                .unwrap()
                .unwrap();
            let line = member + 2;
            let range = lsp_types::Range::new(Position::new(line, 1), Position::new(line, 9));
            assert!(
                display.presentation.contains_key(&range),
                "missing member {member}"
            );
        }
        assert_eq!(cache.presentation_builds(&path), before + 1);

        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        project.write("members.go", &text.replace("Field000", "Other000"));
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        cache.invalidate_disk_change(&path_key(&path), true);
        let error = resolver.indexes.presentation_source(&path).err().unwrap();
        assert!(stale_presentation(&error));
        assert_eq!(cache.presentation_builds(&path), before + 1);
    }
}

#[test]
fn a_completion_task_releases_request_sources_on_finish_cancel_or_stale() {
    let (project, mut engine, caller) = engine();
    let lib = project.write("dep/dep.go", "package dep\nfunc Export() {}\n");
    install(
        &mut engine,
        listing(
            &project,
            &[
                pkg(
                    &project.root,
                    "example.test/sample",
                    "sample",
                    &["sample.go"],
                ),
                pkg(
                    lib.parent().unwrap(),
                    "example.test/dep",
                    "dep",
                    &["dep.go"],
                ),
            ],
            false,
        ),
        false,
    );
    let (_, position) = open(&mut engine, &caller, "package sample\nvar _ = Expor¦\n", 1);
    for outcome in ["finish", "cancel", "stale"] {
        engine.state.disk_index.remove(&path_key(&lib));
        let QueryProgress::Searching(mut task) = engine
            .complete(
                &caller,
                position,
                None,
                &CompletionClientCapabilities {
                    resolve_documentation: true,
                    ..Default::default()
                },
            )
            .unwrap()
        else {
            panic!("expected an import search");
        };
        let sources = loop {
            assert!(!task.advance(&mut engine).unwrap());
            let sources = task.request.retained_declarations();
            if !sources.is_empty() {
                break sources;
            }
        };
        assert!(sources.iter().all(|source| source.upgrade().is_some()));
        match outcome {
            "finish" => {
                while !task.advance(&mut engine).unwrap() {}
                let CompletionResponse::Array(items) = task.finish() else {
                    panic!("expected completion");
                };
                assert_labels(&items, &["Export"], &[]);
            }
            "cancel" => {
                task.discard(lsp_server::ErrorCode::RequestCanceled);
                drop(task);
            }
            "stale" => {
                engine
                    .open(lib.clone(), "package dep\nfunc Updated() {}\n".into(), 2)
                    .unwrap();
                assert!(
                    task.advance(&mut engine)
                        .unwrap_err()
                        .is::<StaleCompletion>()
                );
                drop(task);
            }
            _ => unreachable!(),
        }
        assert!(sources.iter().all(|source| source.upgrade().is_none()));
    }
}

#[test]
fn a_closed_query_keeps_its_disk_snapshot_and_rejects_an_external_change() {
    let (project, mut engine, caller) = engine();
    let (text, position) = marked(concat!(
        "package sample\n",
        "// Export sends the value.\n",
        "func Export() {}\n",
        "var _ = Exp¦\n",
    ));
    project.write("sample.go", &text);
    let caps = CompletionClientCapabilities {
        resolve_documentation: true,
        resolve_detail: true,
        resolve_additional_text_edits: true,
        ..Default::default()
    };
    let values = items(&mut engine, &caller, position, &caps);
    let proposal = item(&values, "Export");
    assert_eq!(proposal.detail.as_deref(), Some("func Export()"));
    assert!(matches!(proposal.documentation.as_ref(),
        Some(Documentation::MarkupContent(docs)) if docs.value == "Export sends the value."));
    let data = serde_json::from_value::<ItemData>(proposal.data.clone().unwrap()).unwrap();
    assert!(matches!(data.document_revision, Some(SourceRev::Disk(_))));
    assert!(matches!(
        data.target.unwrap().revision,
        Some(SourceRev::Disk(_))
    ));
    let QueryProgress::Searching(mut task) =
        engine.complete(&caller, position, None, &caps).unwrap()
    else {
        panic!("expected an import search");
    };
    let retained = std::rc::Rc::downgrade(&task.request.document.as_ref().unwrap().0);
    project.write("sample.go", "package sample\n");
    assert!(
        task.advance(&mut engine)
            .unwrap_err()
            .is::<StaleCompletion>()
    );
    drop(task);
    assert!(retained.upgrade().is_none());
}

#[test]
fn completion_prefilter_observes_disk_edits_with_and_without_save() {
    let project = TestProject::new();
    let (text, position) = marked("package sample\nvar _ = NewlySaved¦\n");
    let path = project.write("sample.go", &text);
    let lib = project.write("dep/dep.go", "package dep\nfunc Other() {}\n");
    let graph = || {
        listing(
            &project,
            &[
                pkg(
                    &project.root,
                    "example.test/sample",
                    "sample",
                    &["sample.go"],
                ),
                pkg(
                    lib.parent().unwrap(),
                    "example.test/dep",
                    "dep",
                    &["dep.go"],
                ),
            ],
            false,
        )
    };
    let mut lsp = LspSession::new(&path, json!({}));
    lsp.open(&text);
    install(&mut lsp.running().engine, graph(), false);
    lsp.complete(1, position);
    assert_labels(&lsp.complete_results(1), &[], &["NewlySaved"]);
    std::fs::write(&lib, "package dep\nfunc NewlySavedOnDisk() {}\n").unwrap();
    lsp.complete(2, position);
    assert_labels(
        &lsp.complete_results(2),
        &["NewlySavedOnDisk"],
        &["NewlySaved"],
    );
    std::fs::write(&lib, "package dep\nfunc NewlySaved() {}\n").unwrap();
    lsp.notify(
        "textDocument/didSave",
        json!({
            "textDocument": {"uri": crate::protocol::path_uri(&lib).unwrap()},
        }),
    );
    install(&mut lsp.running().engine, graph(), false);
    lsp.complete(3, position);
    assert_labels(
        &lsp.complete_results(3),
        &["NewlySaved"],
        &["NewlySavedOnDisk"],
    );
}

#[test]
fn weights_workspace_usage_then_module_dependency_and_sdk_tiers() {
    let (project, mut engine, path) = engine();
    let external = TestProject::new();
    let make = |root: &TestProject, name: &str, module: Value, imports: Value, goroot: bool| {
        let file = root.write(
            &format!("{name}/lib.go"),
            &format!("package {name}\nfunc Shared() {{}}"),
        );
        let mut package = pkg(
            file.parent().unwrap(),
            &format!("example.test/{name}"),
            name,
            &["lib.go"],
        );
        package["Module"] = module;
        package["Imports"] = imports;
        package["Goroot"] = json!(goroot);
        package
    };
    let mut caller = pkg(
        &project.root,
        "example.test/sample",
        "sample",
        &["sample.go"],
    );
    caller["Module"] = json!({"Path": "example.test", "Main": true});
    let workspace = listing(
        &project,
        &[
            caller,
            make(
                &project,
                "current",
                json!({"Path": "example.test", "Main": true}),
                json!([]),
                false,
            ),
            make(
                &external,
                "direct",
                json!({"Path": "example.test/direct", "Version": "v1.0.0"}),
                json!([]),
                false,
            ),
            make(&external, "sdk", Value::Null, json!([]), true),
            make(
                &external,
                "indirect",
                json!({"Path": "example.test/indirect", "Version": "v1.0.0", "Indirect": true}),
                json!([]),
                false,
            ),
            make(&external, "popular", Value::Null, json!([]), false),
            make(
                &project,
                "another",
                json!({"Path": "example.test", "Main": true}),
                json!(["example.test/popular"]),
                false,
            ),
        ],
        false,
    );
    install(&mut engine, workspace, false);
    let values = complete(&mut engine, &path, "package sample\nvar _ = Sha¦");
    let edits: Vec<_> = values
        .iter()
        .filter(|value| value.label == "Shared")
        .map(|value| edit(value).new_text)
        .collect();
    assert_eq!(
        edits,
        [
            "popular.Shared()",
            "another.Shared()",
            "current.Shared()",
            "direct.Shared()",
            "sdk.Shared()",
            "indirect.Shared()",
        ]
    );

    let dependency = external.root.join("direct/lib.go");
    engine
        .open(
            dependency.clone(),
            "package direct\nfunc SharedOverlay() {}".into(),
            1,
        )
        .unwrap();
    let values = complete(&mut engine, &path, "package sample\nvar _ = SharedO¦");
    assert_eq!(
        edit(item(&values, "SharedOverlay")).new_text,
        "direct.SharedOverlay()"
    );
    engine.close(&dependency);
    let values = complete(&mut engine, &path, "package sample\nvar _ = SharedO¦");
    assert_labels(&values, &[], &["SharedOverlay"]);
}

#[test]
fn insertion_respects_existing_parentheses_braces_colon_and_qualifier_dot() {
    let (project, mut engine, path) = engine();
    let dep = project.write("dep/lib.go", "package dep\nfunc Function(){}\n");
    install(
        &mut engine,
        listing(
            &project,
            &[
                pkg(
                    &project.root,
                    "example.test/sample",
                    "sample",
                    &["sample.go"],
                ),
                pkg(
                    dep.parent().unwrap(),
                    "example.test/dep",
                    "dep",
                    &["lib.go"],
                ),
            ],
            false,
        ),
        false,
    );
    let caps = CompletionClientCapabilities {
        snippet_support: true,
        ..Default::default()
    };
    let header = concat!(
        "package sample\nimport \"example.test/dep\"\n",
        "func WithArg(x int){}\nfunc NoArg(){}\ntype Structure struct{ Field int }\n",
    );
    for (suffix, label, expected, snippet) in [
        ("func f() { Wi¦ }", "WithArg", "WithArg($1)$0", true),
        ("func f() { Wi¦(2) }", "WithArg", "WithArg", false),
        ("func f() { No¦ }", "NoArg", "NoArg()$0", true),
        ("var _ = Stru¦", "Structure", "Structure{$0}", true),
        ("var _ = Stru¦{}", "Structure", "Structure", false),
        ("var _ = Structure{Fi¦: 1}", "Field", "Field", false),
        ("var _ = Structure{Fi¦}", "Field", "Field: $0", true),
        ("func f() { de¦.Function() }", "dep", "dep", false),
    ] {
        let (source, position) = open(&mut engine, &path, &format!("{header}{suffix}"), 1);
        let values = items(&mut engine, &path, position, &caps);
        let value = item(&values, label);
        assert_eq!(edit(value).new_text, expected, "{suffix}");
        assert_eq!(
            value.insert_text_format,
            Some(if snippet {
                lsp_types::InsertTextFormat::SNIPPET
            } else {
                lsp_types::InsertTextFormat::PLAIN_TEXT
            })
        );
        if !snippet {
            assert_go_syntax(&mut engine, apply(&source, value));
        }
    }
    let values = complete(&mut engine, &path, &format!("{header}func f() {{ Wi¦ }}"));
    assert_eq!(edit(item(&values, "WithArg")).new_text, "WithArg()");
}

struct LspSession {
    session: TestSession,
    state: crate::State,
    uri: lsp_types::Uri,
}

impl LspSession {
    fn new(path: &Path, capabilities: Value) -> Self {
        let session = TestSession::new();
        let mut state = crate::State::starting();
        let uri = crate::protocol::path_uri(path).unwrap();
        let root = crate::protocol::path_uri(path.parent().unwrap()).unwrap();
        session.request(
            0,
            "initialize",
            json!({
                "rootUri": root, "capabilities": capabilities, "processId": null,
            }),
            |connection, request| crate::handle_request(connection, &mut state, request),
        );
        let result = session.response(0).result.unwrap();
        assert_eq!(
            result["capabilities"]["completionProvider"]["resolveProvider"],
            true
        );
        assert_eq!(
            result["capabilities"]["completionProvider"]["triggerCharacters"],
            json!(["."])
        );
        Self {
            session,
            state,
            uri,
        }
    }

    fn running(&mut self) -> &mut crate::Running {
        let crate::State::Running(running) = &mut self.state else {
            panic!("not initialized")
        };
        running
    }

    fn open(&mut self, text: &str) {
        let running = match &mut self.state {
            crate::State::Running(running) => running,
            _ => panic!("not initialized"),
        };
        self.session
            .open_go_document(&self.uri, text, |connection, notification| {
                crate::handle_notification(
                    connection,
                    running,
                    &notification.method,
                    notification.params,
                )
            });
    }

    fn notify(&mut self, method: &str, params: Value) {
        let running = match &mut self.state {
            crate::State::Running(running) => running,
            _ => panic!("not initialized"),
        };
        self.session
            .notify(method, params, |connection, notification| {
                crate::handle_notification(
                    connection,
                    running,
                    &notification.method,
                    notification.params,
                )
            });
    }

    fn flush_watches(&mut self) {
        let crate::State::Running(running) = &mut self.state else {
            panic!("not initialized");
        };
        let deadline = running.scheduler.workspace_deadline().unwrap();
        running
            .advance_watched_files(self.session.server(), deadline)
            .unwrap();
    }

    fn replace(&mut self, text: &str, version: i32) {
        let running = match &mut self.state {
            crate::State::Running(running) => running,
            _ => panic!("not initialized"),
        };
        self.session
            .replace_document(&self.uri, version, text, |connection, notification| {
                crate::handle_notification(
                    connection,
                    running,
                    &notification.method,
                    notification.params,
                )
            });
    }

    fn request(&mut self, id: i32, method: &str, params: Value) {
        self.session
            .request(id, method, params, |connection, request| {
                crate::handle_request(connection, &mut self.state, request)
            });
    }

    fn complete(&mut self, id: i32, position: Position) {
        self.complete_with_trigger(id, position, 1);
    }

    fn complete_with_trigger(&mut self, id: i32, position: Position, trigger_kind: u8) {
        self.request(
            id,
            "textDocument/completion",
            json!({
                "textDocument": {"uri": self.uri}, "position": position,
                "context": {"triggerKind": trigger_kind},
            }),
        );
    }

    fn advance(&mut self) {
        let crate::State::Running(running) = &mut self.state else {
            panic!("not initialized")
        };
        running.advance_search(self.session.server()).unwrap();
    }

    fn start_completion_step(&mut self) {
        let crate::State::Running(running) = &mut self.state else {
            panic!("not initialized")
        };
        running
            .scheduler
            .advance_completion(&running.engine, self.session.server())
            .unwrap();
    }

    fn step_completion(&mut self) {
        self.start_completion_step();
        let crate::State::Running(running) = &mut self.state else {
            panic!("not initialized")
        };
        let completed = running
            .scheduler
            .completion_results()
            .unwrap()
            .recv_timeout(Duration::from_secs(10))
            .expect("completion worker did not finish");
        running
            .scheduler
            .complete_completion(&mut running.engine, self.session.server(), completed)
            .unwrap();
    }

    fn complete_results(&mut self, id: i32) -> Vec<CompletionItem> {
        let CompletionResponse::Array(items) = self.completion_response(id) else {
            panic!("expected a complete response");
        };
        items
    }

    fn completion_response(&mut self, id: i32) -> CompletionResponse {
        while self.running().scheduler.has_completion() {
            assert!(!self.running().scheduler.completion_waiting_for_workspace());
            self.step_completion();
        }
        serde_json::from_value(self.session.response(id).result.unwrap()).unwrap()
    }

    fn resolve(&mut self, id: i32, item: &CompletionItem) -> lsp_server::Response {
        self.request(
            id,
            "completionItem/resolve",
            serde_json::to_value(item).unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while !self.running().searches.is_empty() {
            let running = self.running();
            if running.scheduler.ready_search(&running.engine).is_none() {
                let _ = running
                    .engine
                    .shared_disk_wake()
                    .recv_timeout(Duration::from_millis(10));
            }
            assert!(
                Instant::now() < deadline,
                "completion resolve did not finish"
            );
            self.advance();
        }
        self.session.response(id)
    }

    fn error(&self, id: i32, code: i32) {
        assert_eq!(self.session.response(id).error.unwrap().code, code);
        self.session.assert_no_messages();
    }
}

#[test]
fn incomplete_lsp_completion_finds_previously_omitted_item_after_retrigger() {
    let project = TestProject::new();
    let (source, position) = marked("package sample\nvar _ = budget.Result¦\n");
    let path = project.write("sample.go", &source);
    let library = project.write("budget/a.go", &budget_exports("budget", "Result", 1000));
    project.write("budget/z.go", "package budget\nvar ResultZZLast int\n");
    let workspace = listing(
        &project,
        &[
            pkg(
                &project.root,
                "example.test/sample",
                "sample",
                &["sample.go"],
            ),
            pkg(
                library.parent().unwrap(),
                "example.test/budget",
                "budget",
                &["a.go", "z.go"],
            ),
        ],
        false,
    );
    let mut lsp = LspSession::new(&path, json!({}));
    lsp.open(&source);
    install(&mut lsp.running().engine, workspace, false);

    for (id, checkpoint) in [(1, "materialize_auto_import"), (2, "encode")] {
        let (entered, started) = crossbeam_channel::bounded(1);
        let (release, blocked) = crossbeam_channel::bounded(1);
        lsp.running()
            .engine
            .set_completion_hook(Some(Arc::new(move |_, phase, cancelled| {
                if phase == checkpoint {
                    entered.send(()).unwrap();
                    blocked.recv_timeout(Duration::from_secs(10)).unwrap();
                    assert!(cancelled.load(Ordering::Relaxed));
                }
            })));
        lsp.complete(id, position);
        lsp.start_completion_step();
        started.recv_timeout(Duration::from_secs(10)).unwrap();
        lsp.notify("$/cancelRequest", json!({"id": id}));
        lsp.error(id, -32800);
        release.send(()).unwrap();
        lsp.step_completion();
        lsp.session.assert_no_messages();
    }
    lsp.running().engine.set_completion_hook(None);

    lsp.complete(3, position);
    let CompletionResponse::List(list) = lsp.completion_response(3) else {
        panic!("expected an incomplete response on the wire");
    };
    assert!(list.is_incomplete);
    assert_eq!(list.items.len(), 1000);
    assert_labels(&list.items, &["Result0000"], &["ResultZZLast"]);

    let (source, position) = marked("package sample\nvar _ = budget.ResultZZ¦\n");
    lsp.replace(&source, 2);
    lsp.complete_with_trigger(4, position, 3);
    let items = lsp.complete_results(4);
    assert_eq!(labels(&items), ["ResultZZLast"]);
    let edited = apply(&source, &items[0]);
    assert!(edited.contains("import \"example.test/budget\""));
    assert!(edited.contains("var _ = budget.ResultZZLast"));
}

fn feature_caps(properties: &[&str], markdown: bool) -> Value {
    json!({"textDocument": {"completion": {"completionItem": {
        "snippetSupport": true, "labelDetailsSupport": true, "deprecatedSupport": true,
        "insertReplaceSupport": true,
        "documentationFormat": [if markdown { "markdown" } else { "plaintext" }],
        "resolveSupport": {"properties": properties},
    }}}})
}

#[test]
fn lsp_completion_negotiates_capabilities_and_resolves_docs_detail_and_import_edits() {
    use lsp_types::{Documentation, MarkupKind};

    let project = TestProject::new();
    let path = project.write("sample.go", "package sample\n");
    let dep = project.write(
        "dep/lib.go",
        concat!(
            "package dep\n\n// Marshal writes the value.\n//\n// Deprecated: use Write.\n",
            "func Marshal(x int) int { return x }\n",
        ),
    );
    let workspace = || {
        listing(
            &project,
            &[
                pkg(
                    &project.root,
                    "example.test/sample",
                    "sample",
                    &["sample.go"],
                ),
                pkg(
                    dep.parent().unwrap(),
                    "example.test/dep",
                    "dep",
                    &["lib.go"],
                ),
            ],
            false,
        )
    };
    let (text, position) = marked("package sample\nvar _ = Mar¦");
    let mut rich = LspSession::new(
        &path,
        feature_caps(&["documentation", "detail", "additionalTextEdits"], true),
    );
    rich.open(&text);
    install(&mut rich.running().engine, workspace(), false);
    rich.complete(1, position);
    let proposals = rich.complete_results(1);
    let proposal = item(&proposals, "Marshal");
    assert_eq!(edit(proposal).new_text, "dep.Marshal($1)$0");
    assert!(proposal.detail.is_none());
    assert!(proposal.documentation.is_none());
    assert!(proposal.additional_text_edits.is_none());
    assert_eq!(
        proposal.tags.as_deref(),
        Some(&[lsp_types::CompletionItemTag::DEPRECATED][..])
    );
    let details = proposal.label_details.as_ref().unwrap();
    assert_eq!(details.description.as_deref(), Some("example.test/dep"));
    assert_eq!(details.detail.as_deref(), Some("(x int)"));
    let data = serde_json::from_value::<ItemData>(proposal.data.clone().unwrap()).unwrap();
    let target = data.target.unwrap();
    assert_eq!(target.file, dep);
    assert!(matches!(target.revision, Some(SourceRev::Disk(_))));
    let engine = &mut rich.running().engine;
    let dependency_text = std::fs::read_to_string(&dep).unwrap();
    let baseline = Source::parse(
        engine.snapshot().parser(),
        dep.clone(),
        dependency_text.clone(),
        None,
    )
    .unwrap();
    let baseline_docs = markup(
        &baseline,
        target.range,
        &CompletionClientCapabilities {
            markdown_docs: true,
            ..Default::default()
        },
    );
    let cache = engine.state.shared_disk.clone();
    assert_eq!(cache.presentation_builds(&dep), 0);
    cache.clear_full_cache();
    cache.clear_declaration_cache();
    cache.clear_presentation_cache();
    let core = cache.projection_counts(&dep);
    let display = cache.presentation_builds(&dep);
    let resolved: CompletionItem =
        serde_json::from_value(rich.resolve(2, proposal).result.unwrap()).unwrap();
    assert_eq!(cache.projection_counts(&dep), core);
    assert_eq!(cache.presentation_builds(&dep), display);
    assert_eq!(cache.doc_counts(&dep), (1, 1));
    assert_eq!(resolved.documentation, baseline_docs);
    assert_eq!(resolved.text_edit, proposal.text_edit);
    assert_eq!(resolved.filter_text, proposal.filter_text);
    assert_eq!(resolved.sort_text, proposal.sort_text);
    assert_eq!(resolved.detail.as_deref(), Some("func Marshal(x int) int"));
    let Some(Documentation::MarkupContent(docs)) = resolved.documentation.as_ref() else {
        panic!("missing GoDoc")
    };
    assert_eq!(docs.kind, MarkupKind::Markdown);
    assert_eq!(
        docs.value,
        "Marshal writes the value.\n\nDeprecated: use Write."
    );
    let applied = apply(&text, &resolved).replace("$1", "1").replace("$0", "");
    assert!(applied.contains("import \"example.test/dep\""));
    assert!(applied.ends_with("var _ = dep.Marshal(1)"));
    assert_go_syntax(&mut rich.running().engine, applied);

    let mut legacy_proposal = proposal.clone();
    let legacy_data = legacy_proposal.data.as_mut().unwrap();
    legacy_data
        .as_object_mut()
        .unwrap()
        .remove("document_revision");
    legacy_data["target"]
        .as_object_mut()
        .unwrap()
        .remove("revision");
    let legacy: CompletionItem =
        serde_json::from_value(rich.resolve(4, &legacy_proposal).result.unwrap()).unwrap();
    assert!(legacy.documentation.is_none());
    assert_eq!(legacy.detail, resolved.detail);
    assert_eq!(legacy.additional_text_edits, resolved.additional_text_edits);

    std::fs::write(
        &dep,
        dependency_text.replace("writes", "encodes and writes"),
    )
    .unwrap();
    assert_eq!(rich.resolve(5, proposal).error.unwrap().code, -32801);
    std::fs::write(&dep, &dependency_text).unwrap();

    rich.replace(&text, 2);
    let stale = rich.resolve(3, proposal);
    assert_eq!(stale.error.unwrap().code, -32801);
    assert!(stale.result.is_none());

    let mut plain = LspSession::new(&path, json!({}));
    plain.open(&text);
    install(&mut plain.running().engine, workspace(), false);
    plain.complete(1, position);
    let proposals = plain.complete_results(1);
    let proposal = item(&proposals, "Marshal");
    assert_eq!(
        plain
            .running()
            .engine
            .state
            .shared_disk
            .presentation_builds(&dep),
        0
    );
    assert_eq!(edit(proposal).new_text, "dep.Marshal()");
    assert_eq!(proposal.detail.as_deref(), Some("func Marshal(x int) int"));
    assert!(proposal.label_details.is_none());
    assert!(proposal.tags.is_none());
    assert!(proposal.deprecated.is_none());
    assert!(proposal.additional_text_edits.is_some());
    let Some(Documentation::MarkupContent(docs)) = proposal.documentation.as_ref() else {
        panic!("missing GoDoc")
    };
    assert_eq!(docs.kind, MarkupKind::PlainText);

    let mut partial = LspSession::new(&path, feature_caps(&["documentation"], false));
    partial.open(&text);
    install(&mut partial.running().engine, workspace(), false);
    partial.complete(1, position);
    let proposals = partial.complete_results(1);
    let proposal = item(&proposals, "Marshal");
    assert!(proposal.detail.is_some());
    assert!(proposal.documentation.is_none());
    assert!(proposal.additional_text_edits.is_some());
    let resolved: CompletionItem =
        serde_json::from_value(partial.resolve(2, proposal).result.unwrap()).unwrap();
    assert_eq!(
        proposal.additional_text_edits,
        resolved.additional_text_edits
    );
    assert!(matches!(resolved.documentation,
        Some(Documentation::MarkupContent(docs)) if docs.kind == MarkupKind::PlainText));
}

#[test]
fn lsp_resolve_uses_inline_member_docs_and_rejects_a_changed_overlay() {
    let project = TestProject::new();
    let path = project.write("sample.go", "package sample\n");
    let dependency = concat!(
        "package dep\n",
        "var Record struct {\n",
        "  /* 😀 */ Field int // Field is stored data.\n",
        "}\n",
    );
    let dep = project.write("dep/lib.go", dependency);
    let (text, position) = marked(concat!(
        "package sample\n",
        "import \"example.test/dep\"\n",
        "var _ = dep.Record.Fi¦\n",
    ));
    let mut lsp = LspSession::new(&path, feature_caps(&["documentation"], true));
    lsp.open(&text);
    install(
        &mut lsp.running().engine,
        listing(
            &project,
            &[
                pkg(
                    &project.root,
                    "example.test/sample",
                    "sample",
                    &["sample.go"],
                ),
                pkg(
                    dep.parent().unwrap(),
                    "example.test/dep",
                    "dep",
                    &["lib.go"],
                ),
            ],
            false,
        ),
        false,
    );
    lsp.complete(1, position);
    let proposals = lsp.complete_results(1);
    let proposal = item(&proposals, "Field");
    let data = serde_json::from_value::<ItemData>(proposal.data.clone().unwrap()).unwrap();
    let target = data.target.unwrap();
    assert_eq!(target.range.start, Position::new(2, 11));
    assert!(matches!(target.revision, Some(SourceRev::Disk(_))));
    let engine = &mut lsp.running().engine;
    let baseline = Source::parse(
        engine.snapshot().parser(),
        dep.clone(),
        dependency.into(),
        None,
    )
    .unwrap();
    let expected = markup(
        &baseline,
        target.range,
        &CompletionClientCapabilities {
            markdown_docs: true,
            ..Default::default()
        },
    );
    assert!(expected.is_some());
    let cache = engine.state.shared_disk.clone();
    cache.clear_full_cache();
    cache.clear_declaration_cache();
    cache.clear_presentation_cache();
    let core = cache.projection_counts(&dep);
    let display = cache.presentation_builds(&dep);
    let resolved: CompletionItem =
        serde_json::from_value(lsp.resolve(2, proposal).result.unwrap()).unwrap();
    assert_eq!(resolved.documentation, expected);
    assert_eq!(cache.projection_counts(&dep), core);
    assert_eq!(cache.presentation_builds(&dep), display);
    assert_eq!(cache.doc_counts(&dep), (1, 1));

    lsp.running()
        .engine
        .open(dep.clone(), dependency.into(), 1)
        .unwrap();
    assert_eq!(lsp.resolve(3, proposal).error.unwrap().code, -32801);
    lsp.complete(4, position);
    let proposals = lsp.complete_results(4);
    let proposal = item(&proposals, "Field");
    let data = serde_json::from_value::<ItemData>(proposal.data.clone().unwrap()).unwrap();
    assert!(matches!(
        data.target.unwrap().revision,
        Some(SourceRev::Overlay { .. })
    ));
    lsp.running().engine.close(&dep);
    assert_eq!(lsp.resolve(5, proposal).error.unwrap().code, -32801);
}

#[test]
fn lsp_resolve_rejects_stale_document_graph_and_closed_buffers() {
    let (project, _engine, path) = engine();
    let (text, position) = marked("package sample\n// Do something.\nfunc Do() {}\nvar _ = D¦");
    let mut lsp = LspSession::new(&path, feature_caps(&["documentation"], false));
    lsp.open(&text);
    install(
        &mut lsp.running().engine,
        project.workspace(&["sample.go"], false),
        false,
    );
    lsp.complete(1, position);
    let completion = lsp.complete_results(1);
    let proposal = item(&completion, "Do");
    let _ = lsp.resolve(2, proposal).result.unwrap();
    lsp.notify(
        "textDocument/didClose",
        json!({"textDocument": {"uri": lsp.uri}}),
    );
    lsp.open(&text.replace("something", "something else"));
    assert_eq!(lsp.resolve(8, proposal).error.unwrap().code, -32801);
    lsp.replace(&text, 2);
    assert_eq!(lsp.resolve(3, proposal).error.unwrap().code, -32801);

    lsp.complete(4, position);
    let completion = lsp.complete_results(4);
    let proposal = item(&completion, "Do");
    let go_mod = crate::protocol::path_uri(&project.root.join("go.mod")).unwrap();
    lsp.notify(
        "workspace/didChangeWatchedFiles",
        json!({"changes": [{"uri": go_mod, "type": 2}]}),
    );
    lsp.flush_watches();
    assert_eq!(lsp.resolve(5, proposal).error.unwrap().code, -32801);

    install(
        &mut lsp.running().engine,
        project.workspace(&["sample.go"], false),
        false,
    );
    lsp.complete(6, position);
    let completion = lsp.complete_results(6);
    let proposal = item(&completion, "Do");
    lsp.notify(
        "textDocument/didClose",
        json!({"textDocument": {"uri": lsp.uri}}),
    );
    assert_eq!(lsp.resolve(7, proposal).error.unwrap().code, -32801);
}

#[test]
fn lsp_cancels_pending_and_batched_requests_and_rejects_outdated_batches() {
    let project = TestProject::new();
    let path = project.write("sample.go", "package sample\n");
    let mut files = vec![pkg(
        &project.root,
        "example.test/sample",
        "sample",
        &["sample.go"],
    )];
    for index in 0..24 {
        let folder = format!("dep{index}");
        let file = project.write(&format!("{folder}/lib.go"), "package dep\nfunc Export() {}");
        files.push(pkg(
            file.parent().unwrap(),
            &format!("example.test/{folder}"),
            "dep",
            &["lib.go"],
        ));
    }
    let workspace = || listing(&project, &files, false);
    let (text, position) = marked("package sample\nvar _ = Ex¦");
    let mut lsp = LspSession::new(&path, json!({}));
    lsp.open(&text);
    lsp.complete(1, position);
    lsp.step_completion();
    assert!(lsp.running().scheduler.completion_waiting_for_workspace());
    lsp.session.assert_no_messages();
    lsp.notify("$/cancelRequest", json!({"id": 1}));
    lsp.error(1, -32800);
    assert!(!lsp.running().scheduler.has_completion());

    lsp.complete(2, position);
    lsp.step_completion();
    let crate::State::Running(running) = &mut lsp.state else {
        panic!()
    };
    let load = running.engine.workspace_load();
    running
        .workspace_loaded(
            lsp.session.server(),
            crate::scheduler::WorkspaceResult::for_test(&running.engine, load, Ok(workspace())),
        )
        .unwrap();
    running.engine.completion_imports.use_empty_sdk(
        running.engine.state.completion_graph_generation,
        running.engine.state.workspace.as_ref().unwrap(),
    );
    lsp.start_completion_step();
    assert!(lsp.running().scheduler.has_completion());
    lsp.notify("$/cancelRequest", json!({"id": 2}));
    lsp.error(2, -32800);
    assert!(!lsp.running().scheduler.has_completion());
    lsp.notify("$/cancelRequest", json!({"id": 2}));
    lsp.session.assert_no_messages();
    lsp.step_completion();

    lsp.complete(3, position);
    lsp.replace(&text, 2);
    lsp.error(3, -32801);
    lsp.step_completion();

    lsp.complete(4, position);
    // A test-aware graph can replace the installed graph at the same load
    // generation. Its own completion revision still invalidates the task.
    install(&mut lsp.running().engine, workspace(), false);
    lsp.step_completion();
    lsp.error(4, -32801);

    lsp.complete(5, position);
    let items = lsp.complete_results(5);
    assert_eq!(
        items.iter().filter(|item| item.label == "Export").count(),
        24
    );
    lsp.session.assert_no_messages();
}

#[test]
fn lsp_completion_uses_unsaved_edits_close_restores_disk_and_graph_refresh_adds_packages() {
    let project = TestProject::new();
    let (text, position) = marked("package sample\nvar Disk int\nfunc f() { _ = ¦ }");
    let path = project.write("sample.go", &text);
    let mut lsp = LspSession::new(&path, json!({}));
    lsp.open(&text);
    install(
        &mut lsp.running().engine,
        project.workspace(&["sample.go"], false),
        false,
    );
    lsp.complete(1, position);
    assert_labels(&lsp.complete_results(1), &["Disk"], &["Live"]);
    lsp.replace(&text.replace("Disk", "Live"), 2);
    lsp.complete(2, position);
    assert_labels(&lsp.complete_results(2), &["Live"], &["Disk"]);
    lsp.notify(
        "textDocument/didClose",
        json!({"textDocument": {"uri": lsp.uri}}),
    );
    lsp.complete(3, position);
    assert_labels(&lsp.complete_results(3), &["Disk"], &["Live"]);

    let (text, position) = marked("package sample\nvar _ = Fres¦");
    lsp.open(&text);
    lsp.complete(4, position);
    assert_labels(&lsp.complete_results(4), &[], &["Fresh"]);
    let lib = project.write("fresh/lib.go", "package fresh\nfunc Fresh() {}");
    let uri = crate::protocol::path_uri(&lib).unwrap();
    lsp.notify(
        "workspace/didChangeWatchedFiles",
        json!({"changes": [{"uri": uri, "type": 1}]}),
    );
    lsp.flush_watches();
    lsp.complete(5, position);
    lsp.step_completion();
    assert!(lsp.running().scheduler.completion_waiting_for_workspace());
    let crate::State::Running(running) = &mut lsp.state else {
        panic!()
    };
    running
        .workspace_loaded(
            lsp.session.server(),
            crate::scheduler::WorkspaceResult::for_test(
                &running.engine,
                running.engine.workspace_load(),
                Ok(listing(
                    &project,
                    &[
                        pkg(
                            &project.root,
                            "example.test/sample",
                            "sample",
                            &["sample.go"],
                        ),
                        pkg(
                            lib.parent().unwrap(),
                            "example.test/fresh",
                            "fresh",
                            &["lib.go"],
                        ),
                    ],
                    false,
                )),
            ),
        )
        .unwrap();
    running.engine.completion_imports.use_empty_sdk(
        running.engine.state.completion_graph_generation,
        running.engine.state.workspace.as_ref().unwrap(),
    );
    assert_labels(&lsp.complete_results(5), &["Fresh"], &["Disk"]);
}

#[test]
fn dot_trigger_uses_incremental_utf16_buffer_edits() {
    let project = TestProject::new();
    let (text, position) = marked(concat!(
        "package sample\ntype Record struct{ Name string }\n",
        "func f(r Record) { _ = \"😀\"; _ = r¦\nnext()\n}",
    ));
    let path = project.write("sample.go", &text);
    let mut lsp = LspSession::new(&path, json!({}));
    lsp.open(&text);
    install(
        &mut lsp.running().engine,
        project.workspace(&["sample.go"], false),
        false,
    );
    lsp.notify(
        "textDocument/didChange",
        json!({
            "textDocument": {"uri": lsp.uri, "version": 2},
            "contentChanges": [{"range": lsp_types::Range::new(position, position), "text": "."}],
        }),
    );
    let position = Position::new(position.line, position.character + 1);
    lsp.request(
        1,
        "textDocument/completion",
        json!({
            "textDocument": {"uri": lsp.uri}, "position": position,
            "context": {"triggerKind": 2, "triggerCharacter": "."},
        }),
    );
    let results = lsp.complete_results(1);
    let field = item(&results, "Name");
    assert_eq!(edit(field).range, lsp_types::Range::new(position, position));
    assert_eq!(edit(field).new_text, "Name");
}

#[test]
fn applied_auto_import_alias_and_primary_edit_type_check_in_go() {
    let project = TestProject::new();
    project.write("go.mod", "module example.test/completion\n\ngo 1.20\n");
    project.write(
        "go-json/codec.go",
        "package codec\nfunc Marshal(x int) int { return x }\n",
    );
    let (text, position) = marked("package sample\nvar codec int\nvar Result = json.Mar¦(7)\n");
    let path = project.write("sample.go", &text);
    let workspace = Workspace::load(&project.root, false).unwrap();
    let mut engine = Engine::new(project.root.clone());
    engine.open(path.clone(), text.clone(), 1).unwrap();
    install(&mut engine, workspace, false);
    let values = items(
        &mut engine,
        &path,
        position,
        &CompletionClientCapabilities::default(),
    );
    let marshal = item(&values, "Marshal");
    assert_eq!(edit(marshal).new_text, "codec2.Marshal");
    let applied = apply(&text, marshal);
    assert!(applied.contains("import codec2 \"example.test/completion/go-json\""));
    project.write("sample.go", &applied);
    let output = std::process::Command::new("go")
        .args(["test", "./..."])
        .current_dir(&project.root)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
