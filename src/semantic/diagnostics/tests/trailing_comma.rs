use super::*;

const LITERAL: &str = "Missing ',' before newline in composite literal";
const CALL: &str = "Missing ',' before newline in argument list";
const PARAM: &str = "Missing ',' before newline in parameter list";
const TYPE_ARG: &str = "Missing ',' before newline in type argument list";
const COMMA: &str = "Unexpected newline before ','";
const COLON: &str = "Unexpected newline before ':'";
const BRACKET: &str = "Unexpected newline before ']'";
const HEADER: &str = "package sample\ntype S struct{ val uint32 }\nvar x = []int{1,2,3}\n";

fn preview(engine: &mut Engine, path: &Path) -> DiagnosticReport {
    first_stage(engine, path, None, &mut HashSet::new())
}

fn errors(report: &DiagnosticReport) -> Vec<&DiagnosticItem> {
    report
        .items
        .iter()
        .filter(|item| item.code == SyntaxError)
        .collect()
}

fn position(text: &str) -> Position {
    Position::new(
        text.bytes().filter(|b| *b == b'\n').count() as u32,
        text.rsplit('\n').next().unwrap().encode_utf16().count() as u32,
    )
}

// Mark the exact Go tokens, including multiline strings, independent of byte columns.
fn check(marked: &str, messages: &[&str]) {
    let mut text = HEADER.to_owned();
    let mut rest = marked;
    let mut ranges = Vec::new();
    while let Some((before, tail)) = rest.split_once('«') {
        text.push_str(before);
        let (token, after) = tail.split_once('»').unwrap();
        let start = position(&text);
        text.push_str(token);
        ranges.push(Range::new(start, position(&text)));
        rest = after;
    }
    text.push_str(rest);
    text.push('\n');
    assert_eq!(ranges.len(), messages.len(), "{marked}");
    let project = TestProject::new();
    let path = project.write("sample.go", &text);
    let mut engine = Engine::new(project.root.clone());
    engine.open(path.clone(), text.clone(), 1).unwrap();
    let cold = preview(&mut engine, &path);
    assert!(engine.install_workspace(
        engine.workspace_load(),
        project.workspace(&["sample.go"], false)
    ));
    let fast = preview(&mut engine, &path);
    let full = analyze_file(&mut engine, &path);
    let actual = errors(&full);
    assert_eq!(errors(&cold), actual, "{marked}");
    assert_eq!(errors(&fast), actual, "{marked}");
    assert_eq!(actual.len(), messages.len(), "{marked}: {actual:#?}");
    for ((item, range), message) in actual.iter().zip(ranges).zip(messages) {
        assert_eq!(item.source, "rs-gopls");
        assert_eq!(item.severity, DiagnosticSeverity::Error);
        assert_eq!(item.message, *message, "{marked}");
        assert_eq!(item.range, range, "{marked}");
    }
    if messages.is_empty() {
        assert!(full.items.is_empty(), "{marked}: {:#?}", full.items);
    }
}

#[test]
fn composite_literals_cover_keys_values_and_each_nested_boundary_once() {
    for expr in [
        "S{val: «1»\n}",
        "S{«1»\n}",
        "[]int{«1»\n}",
        "[1]int{«1»\n}",
        "map[string]int{\"a\": «1»\n}",
        "[][]int{{1«}»\n}",
        "[][]int{{«1»\n},}",
        "S{val: «123»\r\n}",
        "S{val: «1» // c\n}",
        "S{val: «1» /*a\nb*/}",
        "S{val: «1» /*a*/ // c\r\n\n /*b*/ }",
        "S{val: /*🙂*/ «123»\r\n}",
        "S{val: uint32(1«)»\n}",
        "[]int{x[0«]»\n}",
    ] {
        check(&format!("var _ = {expr}"), &[LITERAL]);
    }
    check(
        "func f() uint32 {return 1}\nvar _ = S{val: f(«)»\n}",
        &[LITERAL],
    );
    check("var _ = [][]int{{«1»\n«}»\n}", &[LITERAL, LITERAL]);
    check("var _ = []int{«1»\n,2}", &[COMMA]);
    check("var _ = S{val: «1» /*S{1\n}*/ ,}", &[COMMA]);
    check("var _ = S{«val»\n: 1}", &[COLON]);
    for src in ["var _ = S{«,»}", "var _ = S{/*a*/«,»\n}", "func f(«,»){}"] {
        check(src, &["Unexpected ','"]);
    }
}

#[test]
fn inserts_after_go_tokens_and_highlights_complete_strings() {
    for value in [
        "123",
        "0xabc",
        "1.25",
        "2i",
        "'界'",
        "\"a\"",
        "\"🙂\\n\"",
        "\"\"",
        "\"a\\\"b\"",
        "``",
        "`a\nb`",
        "`🙂\r\nb`",
        "true",
        "false",
        "nil",
        "x",
    ] {
        check(&format!("var _ = []any{{«{value}»\n}}"), &[LITERAL]);
    }
    check("var s S\nvar _ = []uint32{s.«val»\n}", &[LITERAL]);
    check("const n = len([1]int{«iota»\n})", &[LITERAL]);
    check("var _ = []string{`a\nb`, \"}\\n\", `/*\n*/`}", &[]);
    check("var _ = []string{``, \"\", \"a\\\"b\",\n}", &[]);
}

#[test]
fn calls_conversions_and_variadic_arguments() {
    for expr in ["make([]int, «1»\n)", "new(«int»\n)", "len(«x» /*a\nb*/)"] {
        check(&format!("var _ = {expr}"), &[CALL]);
    }
    check("func f(xs ...int){}\nfunc g(){ f(«1»\n) }", &[CALL]);
    check(
        "var _ = []byte(«\"x\"»\n)",
        &["Missing ',' before newline in type conversion"],
    );
    check("func f(xs ...int){}\nfunc g(){ f(«1»\n,2) }", &[COMMA]);
    check(
        "func f(xs ...int){}\nfunc g(){ f(«x»\n...) }",
        &["Unexpected newline before '...'"],
    );
    check(
        "func f(xs ...int){}\nfunc g(){ f(\n); f(1); f(1,\n); f(x...\n) }",
        &[],
    );
    check("var _ = []byte(\"x\",\n)", &[]);
}

#[test]
fn parameters_results_receivers_interfaces_and_function_types() {
    for src in [
        "func f(a «int»\n){}",
        "func f() («int»\n){return 1}",
        "func f() (a «int»\n){return}",
        "func f() (a int, b «string»\n){return}",
        "func (s «S»\n) F(){}",
        "type I interface{ F(a «int»\n) }",
        "type F func(a «int»\n)",
        "var _ = func(a «int»\n){}",
        "func f(a ...«int»\n){}",
    ] {
        check(src, &[PARAM]);
    }
    check("func f(a «int»\n,b int){}", &[COMMA]);
    check("func f(«a»\n,b int){}", &[COMMA]);
    check("func f(a int,\n) (b int,\n){return}", &[]);
    for src in ["func f(«a»\n...int){}", "func f(«a» /*a\nb*/ ...int){}"] {
        check(src, &["Unexpected newline before '...'"]);
    }
    check("func f(a ...\nint){}", &[]);
}

#[test]
fn type_arguments_and_index_ambiguity() {
    check(
        "type T[A «any»\n] struct{}",
        &["Missing ',' before newline in type parameter list"],
    );
    check("type T[A «any»\n,B any] struct{}", &[COMMA]);
    check("type T[«A»\n,B any] struct{}", &[COMMA]);
    check("type T[A any] struct{}\nvar _ = T[«int»\n]{}", &[TYPE_ARG]);
    let generic = "func f[A, B any](){}\n";
    for (suffix, message) in [
        ("func g(){ f[int, «string»\n]() }", TYPE_ARG),
        ("var _ = f[int, «string»\n]", TYPE_ARG),
        ("func g(){ f[«int»\n,string]() }", COMMA),
    ] {
        check(&format!("{generic}{suffix}"), &[message]);
    }
    check("func f[A any](){}\nfunc g(){ f[«int»\n]() }", &[BRACKET]);
    check(
        "type T[A any,\n] struct{}\nfunc f[A any](){}\nfunc g(){ f[int,\n]() }",
        &[],
    );
}

#[test]
fn indexes_slice_bounds_and_parentheses_distinguish_colons_from_closers() {
    for expr in [
        "x[«0»\n]",
        "x[«0» /*a\nb*/]",
        "x[:«1»\n]",
        "x[0:«1»\n]",
        "x[0:1:«2»\n]",
        "x[:«1» // c\n]",
    ] {
        check(&format!("var _ = {expr}"), &[BRACKET]);
    }
    for expr in ["x[«0»\n:1]", "x[0:«1»\n:2]", "x[«0» /*a\nb*/:1]"] {
        check(&format!("var _ = {expr}"), &[COLON]);
    }
    check("var _ = («1»\n)", &["Unexpected newline before ')'"]);
    for expr in [
        "x[0:\n]",
        "x[:\n]",
        "x[\n0:1]",
        "x[0:\n1]",
        "x[0:1:\n2]",
        "x[0:\n1:\n2]",
        "(\n1)",
    ] {
        check(&format!("var _ = {expr}"), &[]);
    }
}

#[test]
fn legal_multiline_literals_and_statement_terminators_stay_clean() {
    for expr in [
        "S{val: 1}",
        "S{val: 1,}",
        "S{val: 1,\n}",
        "S{\n}",
        "S{\nval: 1}",
        "S{val:\n1}",
        "S{val: 1+\n2}",
        "S{val: 1 /*c*/}",
        "S{val: 1, // c\n}",
        "S{/*a\nb*/}",
        "S{val: 1\r}",
        "S{val: 1, /*a\nb*/}",
        "S{val: 1 /*a*/,\n}",
        "[]int{1,\n2,\n}",
        "S{val: 1, /*S{1\n}*/ }",
        "S{val: 1, // S{1\n}",
    ] {
        check(&format!("var _ = {expr}"), &[]);
    }
    check(
        "type T struct{ X int\n}\nvar (a int\n)\nfunc f()(int,int){ return 1,2\n}",
        &[],
    );
}

#[test]
fn native_tree_shapes_keep_strings_whole_and_distinguish_instantiations() {
    let src = concat!(
        "package sample\nvar _=f[int\n]()\nvar _=f[int,string\n]()\n",
        "var _=g[string,int\n]\nvar _=new(int\n)\n",
        "var _=[]byte(\"a\"\n)\nvar _=[]string{`a\nb`\n}\n",
    );
    let project = TestProject::new();
    let path = project.write("sample.go", src);
    let mut engine = Engine::new(project.root.clone());
    let mut snapshot = engine.snapshot();
    let doc = snapshot.document(&path).unwrap().unwrap();
    let root = doc.root_node();
    assert!(!root.has_error(), "{}", root.to_sexp());
    for (fragment, kind) in [
        ("f[int\n]", "index_expression"),
        ("[int,string\n]", "type_arguments"),
        ("g[string,int\n]", "type_instantiation_expression"),
        ("(int\n)", "argument_list"),
        ("[]byte(\"a\"\n)", "type_conversion_expression"),
        ("\"a\"", "interpreted_string_literal"),
        ("`a\nb`", "raw_string_literal"),
    ] {
        let start = src.find(fragment).unwrap();
        let end = start + fragment.len();
        let node = root.named_descendant_for_byte_range(start, end).unwrap();
        assert_eq!(node.kind(), kind, "{}", root.to_sexp());
        if kind.ends_with("string_literal") {
            assert!(node.child_count() >= 3);
            assert_eq!(
                node.child(0).unwrap().kind(),
                node.child(node.child_count() - 1).unwrap().kind()
            );
        }
    }
    let syntax = syntax::collect_syntax_diagnostics(&doc, None).unwrap();
    assert!(syntax.parser.is_empty());
    assert_eq!(syntax.into_items().len(), 6);
    assert!(!doc.root_node().has_error());
}

#[test]
fn damage_before_an_intact_last_token_preserves_independent_list_errors() {
    let index = r#"Unexpected Go syntax near "[]""#;
    check("var _ = map[int]int{x«[]»: «123»\n}", &[index, LITERAL]);
    check("var _ = map[int]int{x«[]»: 123,\n}", &[index]);
    check("var _ = map[int]int{x[0]: «123»\n}", &[LITERAL]);
    check("var _ = map[int]int{x[0]: 123,\n}", &[]);
    check("var _ = S{val: x«[]» + «123»\n}", &[index, LITERAL]);
    check(
        "func f(a int){}\nfunc g(){ f(x«[]» + «123»\n) }",
        &[index, CALL],
    );
}

#[test]
fn recovery_keeps_native_errors_and_other_intact_boundaries() {
    for fragment in [
        "S{val:\n}",
        "S{val: 1",
        "[]int{1\n2}",
        "S{val: 1;\n}",
        "S{val: x[]\n}",
        "S{, 1}",
        "S{1, , 2}",
        "f(,)",
        "len(,)",
        "len(x",
        "S{val: f(1\n}",
        "func(){ f(1\n, 2 }",
    ] {
        let text = format!("{HEADER}var _ = {fragment}\n");
        let project = TestProject::new();
        let path = project.write("sample.go", &text);
        let mut engine = Engine::new(project.root.clone());
        let mut snapshot = engine.snapshot();
        let doc = snapshot.document(&path).unwrap().unwrap();
        let syntax = syntax::collect_syntax_diagnostics(&doc, None).unwrap();
        assert_eq!(syntax.parser.len(), 1, "{fragment}: {:?}", syntax.parser);
        let parser = syntax.parser.clone();
        assert_eq!(syntax.into_items(), parser, "{fragment}");
    }
    let text = format!(
        "{HEADER}func f(){{ _ = S{{val:\n}}; _ = S{{val: 1\n}} }}\nfunc g(){{ _ = missing }}\n"
    );
    let report = single_file(&text);
    assert_eq!(errors(&report).len(), 2, "{:#?}", report.items);
    assert_eq!(
        item_at(&report, &text, SyntaxError, "val: 1", "1").message,
        LITERAL
    );
    item_at(&report, &text, NameUnresolved, "missing", "missing");
}

#[test]
fn structural_newline_never_confirms_a_stale_disk_parse_failure() {
    let project = TestProject::new();
    let prefix = "package main\n\ntype S struct {\n\tval uint32\n}\n\nfunc main() {\n";
    let disk = format!("{prefix}\n\t\t_ =  )\n}}\n");
    let path = project.write("main.go", &disk);
    let listing = json!({
        "Dir":project.root, "ImportPath":"example.test/main", "Name":"main", "GoFiles":["main.go"],
        "Error":{"Err":"expected operand, found ')'","Pos":"main.go:9:8"},
        "DepsErrors":[{"Err":"dependency metadata unavailable"}]
    });
    let graph = Workspace::from_test_listing(
        std::slice::from_ref(&project.root),
        &listing.to_string(),
        false,
    );
    let mut engine = Engine::new(project.root.clone());
    assert!(engine.install_workspace(engine.workspace_load(), graph));
    let loads = |r: &DiagnosticReport| r.items.iter().filter(|d| d.code == PackageLoad).count();
    assert_eq!(loads(&analyze_file(&mut engine, &path)), 2);
    engine.open(path.clone(), disk.clone(), 1).unwrap();
    let sample = format!("{prefix}\t_ = S{{\n\t\tval: 1\n\t}}\n}}\n");
    for (i, (source, count, syntax_count)) in [
        (disk.clone(), 2, 1),
        (sample.clone(), 1, 1),
        (format!("{sample}func broken(){{ _ = ) }}\n"), 1, 2),
        (disk.replace(" )", " 1@"), 1, 1),
        (sample.replace("val: 1", "val: 1,"), 1, 0),
        (disk, 2, 1),
    ]
    .into_iter()
    .enumerate()
    {
        if i > 0 {
            replace(&mut engine, &path, &source, i as i32 + 1);
        }
        for report in [
            preview(&mut engine, &path),
            analyze_file(&mut engine, &path),
        ] {
            assert_eq!(loads(&report), count, "{source}: {:#?}", report.items);
            assert!(
                report.items.iter().any(
                    |d| d.code == PackageLoad && d.message == "dependency metadata unavailable"
                )
            );
            let items = errors(&report);
            assert_eq!(items.len(), syntax_count, "{source}: {items:#?}");
            if syntax_count > 0 {
                assert_eq!(
                    items[0].range.start,
                    Position::new(8, if i == 3 { 8 } else { 7 })
                );
                if i == 1 || i == 2 {
                    assert_eq!(items[0].message, LITERAL);
                }
            }
        }
    }
}

#[test]
fn edits_elsewhere_keep_unchanged_findings_and_repair_undo_reopen_recompute() {
    let project = TestProject::new();
    let path = project.write("sample.go", HEADER);
    let mut engine = Engine::new(project.root.clone());
    assert!(engine.install_workspace(
        engine.workspace_load(),
        project.workspace(&["sample.go"], false)
    ));
    let initial = format!("{HEADER}func a(){{ _ = S{{val: 1\n}} }}\nfunc b(){{ _ = 1 }}\n");
    engine.open(path.clone(), initial.clone(), 1).unwrap();
    let edited = initial.replace("_ = 1", "_ = 2");
    for (i, (text, count)) in [
        (initial, 1),
        (edited.clone(), 1),
        (edited.replace("val: 1", "val: 1,"), 0),
        (edited, 1),
    ]
    .into_iter()
    .enumerate()
    {
        if i > 0 {
            replace(&mut engine, &path, &text, i as i32 + 1);
        }
        let key = engine.diagnostic_key(&path).unwrap();
        let fast = engine
            .capture_diagnostics(&path, key)
            .analyze_at_stage(DiagnosticStage::Stage1, &AtomicBool::new(false))
            .unwrap()
            .unwrap();
        let full = analyze_file(&mut engine, &path);
        assert_eq!(fast.items, full.items);
        assert_eq!(errors(&full).len(), count);
        engine.install_diagnostic_report(full.clone());
        engine.mark_diagnostic_report_delivered(&full.snapshot);
    }
    engine.close(&path);
    engine.open(path.clone(), HEADER.into(), 1).unwrap();
    assert!(engine.diagnostics_report(&path).unwrap().0.items.is_empty());
}

#[test]
fn cropped_bodies_preserve_outer_braces_and_do_not_hide_invalid_neighbors() {
    let project = TestProject::new();
    let path = project.write("sample.go", HEADER);
    let mut engine = Engine::with_large_file_memory_for_test(project.root.clone(), true, 1, 16);
    assert!(engine.install_workspace(
        engine.workspace_load(),
        project.workspace(&["sample.go"], false)
    ));
    let values = "1,\n".repeat(128);
    let text = format!(
        "{HEADER}var _ = len([]int{{// items\n{values}}}\n)\nvar _ = []int{{{values}2\n}}\n"
    );
    engine.open(path.clone(), text.clone(), 1).unwrap();
    let mut snapshot = engine.snapshot();
    let doc = snapshot.document(&path).unwrap().unwrap();
    assert_eq!(doc.indexed().scalar_holes().len(), 1);
    let fast = preview(&mut engine, &path);
    let full = analyze_file(&mut engine, &path);
    assert_eq!(errors(&fast), errors(&full));
    assert_eq!(errors(&fast).len(), 2);
    assert_eq!(
        item_at(&fast, &text, SyntaxError, "}\n)", "}").message,
        CALL
    );
    assert_eq!(
        item_at(&fast, &text, SyntaxError, "2\n}", "2").message,
        LITERAL
    );
}

fn cancel_during_list_scan(
    expr: String,
    damaged: bool,
    target: syntax::lists::Progress,
    at: usize,
) {
    let project = TestProject::new();
    let path = project.write("sample.go", &format!("package sample\nvar _ = {expr}\n"));
    let mut engine = Engine::new(project.root.clone());
    let mut snapshot = engine.snapshot();
    let doc = snapshot.document(&path).unwrap().unwrap();
    assert_eq!(doc.root_node().has_error(), damaged);
    let cancelled = AtomicBool::new(false);
    let mut items = Vec::new();
    let mut visited = 0;
    let result = syntax::lists::collect(&doc, &mut items, Some(&cancelled), |step| {
        if step == target {
            visited += 1;
            if visited == at {
                cancelled.store(true, Relaxed);
            }
        }
    });
    assert_eq!(visited, at);
    assert_eq!(result.unwrap_err().to_string(), "diagnostics cancelled");
    assert!(items.is_empty());

    // The same scan must reach the final boundary when allowed to finish.
    let syntax = syntax::collect_syntax_diagnostics(&doc, None).unwrap();
    assert_eq!(syntax.parser.len(), usize::from(damaged));
    let items = syntax.into_items();
    assert_eq!(items.len(), 1 + usize::from(damaged));
    assert!(items.iter().any(|item| item.message == LITERAL));
}

#[test]
fn cancels_inside_a_long_list() {
    let expr = format!("[]int{{{}2\n}}", "1,".repeat(4096));
    cancel_during_list_scan(expr, false, syntax::lists::Progress::Children, 16);
}

#[test]
fn cancels_inside_a_long_comment_gap() {
    let expr = format!("[]int{{1 /*{}\n*/}}", "a".repeat(32768));
    cancel_during_list_scan(expr, false, syntax::lists::Progress::Gap, 4);
}

#[test]
fn cancels_during_deep_last_token_descent() {
    let expr = format!("[]int{{{}1\n}}", "- ".repeat(128));
    cancel_during_list_scan(expr, false, syntax::lists::Progress::Token, 64);
}

#[test]
fn cancels_during_recovery_inside_a_damaged_element() {
    let expr = format!("map[int]int{{x[]: {}123\n}}", "- ".repeat(128));
    cancel_during_list_scan(expr, true, syntax::lists::Progress::Token, 64);
}
