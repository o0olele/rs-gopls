use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::{Duration, Instant};

use lsp_types::{FileChangeType, Position, Range, TextDocumentContentChangeEvent};
use serde_json::json;

use super::{LARGE_FILE_BYTES, PREFILTER_CHUNK_BYTES, ReferenceSearch};
use crate::protocol::path_uri;
use crate::semantic::diagnostics::{DiagnosticCode, DiagnosticStage};
use crate::semantic::navigation_trace::{NavigationProbe, record};
use crate::semantic::shared_disk::CacheEvent;
use crate::semantic::source::{LARGE_OPEN_BYTES, LineIndex};
use crate::semantic::{DefinitionKind, Engine, QueryProgress, SemanticTask};
use crate::test_support::TestProject;
use crate::workspace::{Workspace, path_key};

fn engine(project: &TestProject, files: &[&str]) -> Engine {
    let mut engine = Engine::new(project.root.clone());
    assert!(engine.install_workspace(engine.workspace_load(), project.workspace(files, true)));
    engine
}

fn references(
    engine: &mut Engine,
    path: &Path,
    position: Position,
    include_declaration: bool,
) -> Vec<(PathBuf, Range)> {
    match engine
        .references(path, position, include_declaration)
        .unwrap()
    {
        QueryProgress::Ready(matches) => matches,
        QueryProgress::Pending(_) => panic!("expected the installed workspace"),
        QueryProgress::Searching(search) => finish(search, engine, None),
    }
}

fn finish(
    mut search: ReferenceSearch,
    engine: &mut Engine,
    probe: Option<&NavigationProbe>,
) -> Vec<(PathBuf, Range)> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(Instant::now() < deadline, "reference search did not finish");
        if !search.ready(engine) {
            std::thread::sleep(Duration::from_millis(1));
            continue;
        }
        let done = match probe {
            Some(probe) => search.step(engine, Some(probe)),
            None => search.advance(engine),
        };
        if done.unwrap() {
            return search.finish();
        }
    }
}

fn span(line: u32, start: u32, end: u32) -> Range {
    Range::new(Position::new(line, start), Position::new(line, end))
}

#[test]
fn concrete_method_references_retry_unreadable_contract_candidates_on_the_next_query() {
    let project = TestProject::new();
    let api = "package api\ntype I interface { Run() }\nfunc Use(i I) { i.Run() }\n";
    let implementation =
        "package impls\ntype T struct{}\nfunc (T) Run() {}\nfunc Direct(t T) { t.Run() }\n";
    let restored =
        "package other\ntype Recovered interface { Run() }\nfunc Later(i Recovered) { i.Run() }\n";
    let contract = project.write("api/contract.go", api);
    let receiver = project.write("impls/receiver.go", implementation);
    let unreadable = project.write("impls/a_unreadable.go", "package impls\n");
    std::fs::write(&unreadable, b"package impls\n\xff").unwrap();
    let unrelated = project.write("other/unreadable.go", "package other\n");
    std::fs::write(&unrelated, b"package other\n\xff").unwrap();
    let listing = [
        json!({"Dir": contract.parent().unwrap(), "ImportPath": "example.test/sample/api", "Name": "api", "GoFiles": ["contract.go"]}),
        json!({"Dir": receiver.parent().unwrap(), "ImportPath": "example.test/sample/impls", "Name": "impls", "GoFiles": ["a_unreadable.go", "receiver.go"]}),
        json!({"Dir": unrelated.parent().unwrap(), "ImportPath": "example.test/sample/other", "Name": "other", "GoFiles": ["unreadable.go"]}),
    ].map(|package| package.to_string()).join("\n");
    let workspace =
        Workspace::from_test_listing(std::slice::from_ref(&project.root), &listing, true);
    let mut engine = Engine::new(project.root.clone());
    assert!(engine.install_workspace(engine.workspace_load(), workspace));
    let declaration = occurrence(&receiver, implementation, "(T) Run", "Run");
    assert_locations(
        references(&mut engine, &receiver, declaration.1.start, true),
        vec![
            declaration.clone(),
            occurrence(&receiver, implementation, "t.Run()", "Run"),
            occurrence(&contract, api, "i.Run()", "Run"),
        ],
    );
    project.write("other/unreadable.go", restored);
    assert_locations(
        references(&mut engine, &receiver, declaration.1.start, true),
        vec![
            declaration,
            occurrence(&receiver, implementation, "t.Run()", "Run"),
            occurrence(&contract, api, "i.Run()", "Run"),
            occurrence(&unrelated, restored, "i.Run()", "Run"),
        ],
    );
}

const CONTRACT_MODULE: &str = "example.test/sample";

fn contract_engine(project: &TestProject, packages: &[(&str, &Path, &[&str])]) -> Engine {
    let listing = packages
        .iter()
        .map(|(name, path, imports)| {
            let imports: Vec<_> = imports
                .iter()
                .map(|package| format!("{CONTRACT_MODULE}/{package}"))
                .collect();
            json!({
                "Dir": path.parent().unwrap(),
                "ImportPath": format!("{CONTRACT_MODULE}/{name}"),
                "Name": name,
                "GoFiles": [path.file_name().unwrap().to_str().unwrap()],
                "Imports": imports,
            })
            .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n");
    let workspace =
        Workspace::from_test_listing(std::slice::from_ref(&project.root), &listing, true);
    let mut engine = Engine::new(project.root.clone());
    assert!(engine.install_workspace(engine.workspace_load(), workspace));
    engine
}

fn occurrence(path: &Path, text: &str, around: &str, spelling: &str) -> (PathBuf, Range) {
    let offset = text.find(around).unwrap() + around.find(spelling).unwrap();
    let prefix = &text[..offset];
    let line = prefix.bytes().filter(|byte| *byte == b'\n').count() as u32;
    let column = prefix.rsplit('\n').next().unwrap().encode_utf16().count() as u32;
    (
        path.to_owned(),
        span(
            line,
            column,
            column + spelling.encode_utf16().count() as u32,
        ),
    )
}

fn assert_locations(actual: Vec<(PathBuf, Range)>, mut expected: Vec<(PathBuf, Range)>) {
    let mut actual = actual;
    let key = |(path, range): &(PathBuf, Range)| (path_key(path), range.start, range.end);
    actual.sort_by_cached_key(key);
    expected.sort_by_cached_key(key);
    assert_eq!(actual, expected);
}

const SCALAR_PEER: &str = concat!(
    "package sample\n",
    "func Peer(m *MyMsg) int { return m.GetField() + m.Field + int(rawDesc[0]) }\n",
);
const SCALAR_CONSUMER: &str = concat!(
    "package consumer\n",
    "import \"example.test/sample\"\n",
    "func Use(m *sample.MyMsg) int { _ = \"😀\"; return m.GetField() + m.Field }\n",
);

fn scalar_fixture() -> String {
    format!(
        concat!(
            "package sample\r\n",
            "type byte = uint8\n",
            "type MyMsg struct {{ Field int }}\r\n",
            "func (m *MyMsg) GetField() int {{ return m.Field }}\n",
            "const K = 27\n",
            "const Sequence = iota\n",
            "var _ = \"😀\"; var rawDesc = []byte{{0x01, 0x02, {}}}\r\n",
            "var file_xxx_goTypes = []any{{(*MyMsg)(nil), {}}}\n",
            "var flags = []bool{{true, {}}}\n",
            "var countTable = []int{{K, Sequence}}\n",
            "/* {} */\n",
        ),
        "0x03, ".repeat(24),
        "nil, ".repeat(24),
        "false, ".repeat(24),
        " ".repeat(LARGE_FILE_BYTES),
    )
}

fn scalar_engines(project: &TestProject, consumer: &Path) -> [Engine; 2] {
    let listing = [
        json!({"Dir": project.root, "ImportPath": "example.test/sample", "Name": "sample", "GoFiles": ["descriptor.pb.go", "peer.go"]}),
        json!({"Dir": consumer.parent().unwrap(), "ImportPath": "example.test/sample/consumer", "Name": "consumer", "GoFiles": ["use.go"], "Imports": ["example.test/sample"]}),
    ]
    .map(|package| package.to_string())
    .join("\n");
    [false, true].map(|enabled| {
        let mut engine =
            Engine::with_large_file_memory_for_test(project.root.clone(), enabled, 512, 64);
        let workspace =
            Workspace::from_test_listing(std::slice::from_ref(&project.root), &listing, true);
        assert!(engine.install_workspace(engine.workspace_load(), workspace));
        engine
    })
}

fn reference_records(
    engine: &mut Engine,
    anchor: &(PathBuf, Range),
    include_declaration: bool,
    texts: &[(&Path, &str)],
) -> Vec<(lsp_types::Uri, Range, String)> {
    let mut seen = HashSet::new();
    references(engine, &anchor.0, anchor.1.start, include_declaration)
        .into_iter()
        .map(|(path, range)| {
            let uri = path_uri(&path).unwrap();
            assert!(
                seen.insert((uri.clone(), range)),
                "duplicate {path:?} {range:?}"
            );
            let (_, text) = texts
                .iter()
                .find(|(file, _)| path_key(file) == path_key(&path))
                .unwrap();
            let lines = LineIndex::new(text);
            let start = lines.offset(text, range.start).unwrap();
            let end = lines.offset(text, range.end).unwrap();
            (uri, range, text[start..end].to_owned())
        })
        .collect()
}

fn assert_scalar_references(
    engines: &mut [Engine; 2],
    anchor: &(PathBuf, Range),
    declaration: &(PathBuf, Range),
    expected_uses: &[(PathBuf, Range)],
    texts: &[(&Path, &str)],
    spelling: &str,
) {
    for include_declaration in [false, true] {
        let [off, on] = &mut *engines;
        let baseline = reference_records(off, anchor, include_declaration, texts);
        assert_eq!(
            reference_records(on, anchor, include_declaration, texts),
            baseline,
            "references for {spelling} at {anchor:?} (include declaration = {include_declaration})"
        );
        assert!(baseline.iter().all(|(_, _, text)| text == spelling));
        let (file, range) = declaration;
        let uri = path_uri(file).unwrap();
        assert_eq!(
            baseline
                .iter()
                .any(|entry| entry.0 == uri && entry.1 == *range),
            include_declaration,
            "declaration for {spelling} at {anchor:?} in {baseline:?}"
        );
        for (file, range) in expected_uses {
            let uri = path_uri(file).unwrap();
            assert!(
                baseline
                    .iter()
                    .any(|entry| entry.0 == uri && entry.1 == *range),
                "missing {spelling} use at {file:?} {range:?} in {baseline:?}"
            );
        }
    }
}

fn assert_scalar_bindings(engines: &mut [Engine; 2], texts: [(&Path, &str); 3]) {
    let [
        (generated, source),
        (peer, peer_text),
        (consumer, consumer_text),
    ] = texts;
    for (spelling, declaration_text, generated_text, peer_text_at, consumer_text_at) in [
        (
            "MyMsg",
            "type MyMsg struct",
            "(*MyMsg)(nil)",
            "m *MyMsg",
            "sample.MyMsg",
        ),
        (
            "GetField",
            ") GetField() int",
            ") GetField() int",
            "m.GetField()",
            "m.GetField()",
        ),
        (
            "Field",
            "{ Field int",
            "return m.Field",
            "m.Field",
            "m.Field",
        ),
    ] {
        let declaration = occurrence(generated, source, declaration_text, spelling);
        let generated_use = occurrence(generated, source, generated_text, spelling);
        let peer_use = occurrence(peer, peer_text, peer_text_at, spelling);
        let cross_use = occurrence(consumer, consumer_text, consumer_text_at, spelling);
        let mut usages = vec![peer_use, cross_use.clone()];
        if generated_use != declaration {
            usages.push(generated_use.clone());
        }
        for anchor in [&generated_use, &cross_use] {
            assert_scalar_references(engines, anchor, &declaration, &usages, &texts, spelling);
        }
    }
    for (spelling, declaration_text, usage_path, usage_text, usage_at) in [
        ("byte", "type byte =", generated, source, "[]byte{"),
        ("rawDesc", "var rawDesc =", peer, peer_text, "rawDesc[0]"),
        ("K", "const K =", generated, source, "[]int{K,"),
    ] {
        let declaration = occurrence(generated, source, declaration_text, spelling);
        let usage = occurrence(usage_path, usage_text, usage_at, spelling);
        assert_scalar_references(
            engines,
            &usage,
            &declaration,
            &[usage.clone()],
            &texts,
            spelling,
        );
    }
    for (around, spelling) in [
        ("(nil)", "nil"),
        ("{true, false", "true"),
        ("true, false", "false"),
        ("= iota", "iota"),
    ] {
        let anchor = occurrence(generated, source, around, spelling);
        for include_declaration in [false, true] {
            let [off, on] = &mut *engines;
            assert_eq!(
                reference_records(off, &anchor, include_declaration, &texts),
                reference_records(on, &anchor, include_declaration, &texts),
            );
        }
    }
}

fn ready<T>(progress: QueryProgress<T>) -> T {
    match progress {
        QueryProgress::Ready(value) => value,
        QueryProgress::Pending(_) => panic!("expected an installed workspace"),
        QueryProgress::Searching(task) => match task {},
    }
}

fn assert_scalar_editor_queries(engines: &mut [Engine; 2], anchor: &(PathBuf, Range), bound: bool) {
    let (path, range) = anchor;
    let [off, on] = engines;
    let hover = ready(off.hover(path, range.start).unwrap());
    assert_eq!(ready(on.hover(path, range.start).unwrap()), hover);
    for kind in [DefinitionKind::Declaration, DefinitionKind::Type] {
        let target = ready(off.definition(path, range.start, kind).unwrap());
        assert_eq!(
            ready(on.definition(path, range.start, kind).unwrap()),
            target
        );
        if bound && kind == DefinitionKind::Declaration {
            assert!(target.is_some());
            assert!(hover.is_some());
        }
    }
}

fn assert_scalar_diagnostics(
    engines: &mut [Engine; 2],
    path: &Path,
    version: i32,
    syntax_error: bool,
) {
    for stage in [DiagnosticStage::Stage1, DiagnosticStage::Stage2] {
        let [off, on] = &mut *engines;
        let reports = [off, on].map(|engine| {
            let key = engine.diagnostic_key(path).unwrap();
            let report = engine
                .capture_diagnostics(path, key)
                .analyze_at_stage(stage, &AtomicBool::new(false))
                .unwrap()
                .unwrap();
            assert_eq!(report.snapshot.version, Some(version));
            assert_eq!(report.diagnostic_stage, stage);
            assert_eq!(
                report
                    .items
                    .iter()
                    .any(|item| item.code == DiagnosticCode::SyntaxError),
                syntax_error
            );
            if stage == DiagnosticStage::Stage2 {
                let direct = engine.diagnostics_report(path).unwrap().0;
                assert_eq!(direct.items, report.items);
            }
            report
        });
        let [off, on] = reports;
        assert_eq!(on.items, off.items);
        assert_eq!(on.context_completeness, off.context_completeness);
    }
}

fn scalar_edit(range: Option<Range>, text: &str) -> TextDocumentContentChangeEvent {
    TextDocumentContentChangeEvent {
        range,
        range_length: None,
        text: text.to_owned(),
    }
}

#[test]
fn scalar_literal_references_navigation_and_diagnostics_match_after_overlay_edits() {
    let project = TestProject::new();
    let clean = scalar_fixture();
    assert!(clean.len() >= LARGE_FILE_BYTES && clean.len() < LARGE_OPEN_BYTES);
    let generated = project.write("descriptor.pb.go", &clean);
    let peer = project.write("peer.go", SCALAR_PEER);
    let consumer = project.write("consumer/use.go", SCALAR_CONSUMER);
    let mut engines = scalar_engines(&project, &consumer);
    let texts = |source| {
        [
            (&*generated, source),
            (&*peer, SCALAR_PEER),
            (&*consumer, SCALAR_CONSUMER),
        ]
    };
    let count = |engine: &Engine| {
        engine.state.documents[&path_key(&generated)]
            .scalar_holes()
            .len()
    };

    assert_scalar_bindings(&mut engines, texts(&clean));
    for engine in &mut engines {
        engine.open(generated.clone(), clean.clone(), 1).unwrap();
        assert!(!engine.document_parse_pending(&generated));
    }
    assert_eq!(count(&engines[0]), 0);
    assert_eq!(count(&engines[1]), 1);
    assert_scalar_bindings(&mut engines, texts(&clean));
    let number = occurrence(&generated, &clean, "0x02,", "0x02");
    assert_scalar_editor_queries(&mut engines, &number, false);
    assert_scalar_diagnostics(&mut engines, &generated, 1, false);

    let with_k = clean.replacen("0x02,", "K, 0x02,", 1);
    for engine in &mut engines {
        engine
            .edit(
                &generated,
                &[scalar_edit(
                    Some(Range::new(number.1.start, number.1.start)),
                    "K, ",
                )],
                2,
            )
            .unwrap();
        assert_eq!(count(engine), 0);
    }
    let inside_k = occurrence(&generated, &with_k, "K, 0x02", "K");
    let declaration = occurrence(&generated, &with_k, "const K =", "K");
    let other_k = occurrence(&generated, &with_k, "[]int{K,", "K");
    assert_scalar_references(
        &mut engines,
        &inside_k,
        &declaration,
        &[inside_k.clone(), other_k],
        &texts(&with_k),
        "K",
    );
    assert_scalar_editor_queries(&mut engines, &inside_k, true);
    assert_scalar_diagnostics(&mut engines, &generated, 2, false);

    let broken = with_k.replacen("K, 0x02", "K 0x02", 1);
    let comma = occurrence(&generated, &with_k, "K, 0x02", ",");
    for engine in &mut engines {
        engine
            .edit(&generated, &[scalar_edit(Some(comma.1), "")], 3)
            .unwrap();
        assert_eq!(count(engine), 0);
    }
    let broken_k = occurrence(&generated, &broken, "K 0x02", "K");
    for include_declaration in [false, true] {
        let [off, on] = &mut engines;
        assert_eq!(
            reference_records(on, &broken_k, include_declaration, &texts(&broken)),
            reference_records(off, &broken_k, include_declaration, &texts(&broken))
        );
    }
    assert_scalar_editor_queries(&mut engines, &broken_k, false);
    assert_scalar_diagnostics(&mut engines, &generated, 3, true);

    let remove_k = occurrence(&generated, &with_k, "K, 0x02", "K, ");
    for engine in &mut engines {
        engine
            .edit(
                &generated,
                &[
                    scalar_edit(Some(Range::new(comma.1.start, comma.1.start)), ","),
                    scalar_edit(Some(remove_k.1), ""),
                ],
                4,
            )
            .unwrap();
    }
    assert_eq!(count(&engines[0]), 0);
    assert_eq!(count(&engines[1]), 1);
    assert_scalar_bindings(&mut engines, texts(&clean));
    assert_scalar_editor_queries(&mut engines, &number, false);
    assert_scalar_diagnostics(&mut engines, &generated, 4, false);

    let number_comma = occurrence(&generated, &clean, "0x01, 0x02", ",");
    for engine in &mut engines {
        engine
            .edit(&generated, &[scalar_edit(Some(number_comma.1), "")], 5)
            .unwrap();
        assert_eq!(count(engine), 0);
    }
    assert_scalar_diagnostics(&mut engines, &generated, 5, true);

    for engine in &mut engines {
        engine
            .edit(
                &generated,
                &[scalar_edit(
                    None,
                    "package sample\nvar rawDesc = []byte{0}\n",
                )],
                6,
            )
            .unwrap();
        assert_eq!(count(engine), 0);
        engine.close(&generated);
    }
    assert_scalar_bindings(&mut engines, texts(&clean));
    for engine in &mut engines {
        engine.open(generated.clone(), clean.clone(), 7).unwrap();
    }
    assert_eq!(count(&engines[0]), 0);
    assert_eq!(count(&engines[1]), 1);
}

#[test]
fn scalar_literal_pending_open_discards_stale_parse_and_recrops_a_repaired_revision() {
    let project = TestProject::new();
    let text = format!(
        "package sample\r\nconst K = 1\nvar rawDesc = []byte{{0x01, 0x02, {}}}\r\n/* {} */\n",
        " ".repeat(262_144),
        " ".repeat(262_144),
    );
    let path = project.root.join("pending.pb.go");
    let number = occurrence(&path, &text, "0x02,", "0x02");
    let with_k = text.replacen("0x02,", "K, 0x02,", 1);
    let remove_k = occurrence(&path, &with_k, "K, 0x02", "K, ");
    for enabled in [false, true] {
        let mut engine = Engine::with_large_file_memory_for_test(
            project.root.clone(),
            enabled,
            524_288,
            262_144,
        );
        engine.open(path.clone(), text.clone(), 1).unwrap();
        assert!(engine.document_parse_pending(&path));
        let queued = engine
            .open_parse_wake()
            .recv_timeout(Duration::from_secs(10))
            .unwrap();
        let (open_generation, _) = engine.open_document_identity(&path).unwrap();
        engine
            .edit(
                &path,
                &[scalar_edit(
                    Some(Range::new(number.1.start, number.1.start)),
                    "K, ",
                )],
                2,
            )
            .unwrap();
        assert_eq!(engine.complete_open_parse(queued).unwrap(), None);
        let current = engine
            .open_parse_wake()
            .recv_timeout(Duration::from_secs(10))
            .unwrap();
        assert_eq!(
            engine.complete_open_parse(current).unwrap(),
            Some(path.clone())
        );
        let opened = &engine.state.documents[&path_key(&path)];
        assert_eq!(opened.document_version, Some(2));
        assert_eq!(opened.text.as_str(), with_k);
        assert!(opened.scalar_holes().is_empty());
        engine
            .edit(&path, &[scalar_edit(Some(remove_k.1), "")], 3)
            .unwrap();
        let repaired = &engine.state.documents[&path_key(&path)];
        assert_eq!(
            engine.open_document_identity(&path),
            Some((open_generation, 3))
        );
        assert_eq!(repaired.text.as_str(), text);
        assert_eq!(repaired.scalar_holes().len(), usize::from(enabled));

        engine.close(&path);
        engine.open(path.clone(), text.clone(), 4).unwrap();
        let reopened = engine
            .open_parse_wake()
            .recv_timeout(Duration::from_secs(10))
            .unwrap();
        assert_eq!(
            engine.complete_open_parse(reopened).unwrap(),
            Some(path.clone())
        );
        let reopened = &engine.state.documents[&path_key(&path)];
        assert_eq!(reopened.document_version, Some(4));
        assert_eq!(reopened.text.as_str(), text);
        assert_eq!(reopened.scalar_holes().len(), usize::from(enabled));
    }
}

#[test]
fn concrete_methods_expand_cross_package_interface_contract_usages() {
    let project = TestProject::new();
    let api = concat!(
        "package api\n",
        "type I interface { Run(int); Seal() }\n",
        "type Wrong interface { Run(string) }\n",
        "type Partial interface { Run(int); Missing() }\n",
        "type Private interface { Run(int); hidden() }\n",
        "func Here(i I) { _ = \"🙂\"; i.Run(1); _ = i.Run; _ = I.Run }\n",
        "func Generic[T I](t T) { t.Run(2); T.Run(t, 3) }\n",
        "func WrongUses(w Wrong, p Partial, s Private) { w.Run(\"\"); p.Run(4); s.Run(5); s.hidden() }\n",
    );
    let concrete = concat!(
        "package concrete\n",
        "type Pointer struct{}\n",
        "func (*Pointer) Run(int) {}\n",
        "func (*Pointer) Seal() {}\n",
        "func (*Pointer) hidden() {}\n",
        "type Value struct{}\n",
        "func (Value) Run(int) {}\n",
        "func (Value) Seal() {}\n",
        "type LocalPrivate interface { hidden() }\n",
        "func Direct(p *Pointer, v Value) { p.Run(11); v.Run(12); p.hidden() }\n",
        "func LocalUse(i LocalPrivate) { i.hidden() }\n",
    );
    let consumer = concat!(
        "package consumer\n",
        "import \"example.test/sample/api\"\n",
        "func Here(i api.I) { _ = \"🙂\"; i.Run(16) }\n",
    );
    let sub = concat!(
        "package sub\n",
        "import \"example.test/sample/api\"\n",
        "type Child interface { api.I }\n",
        "type Left interface { api.I }\n",
        "type Right interface { api.I }\n",
        "type Diamond interface { Left; Right }\n",
        "type Redeclared interface { Child; Run(int) }\n",
        "func Here(i Child, d Diamond, r Redeclared) { i.Run(21); d.Run(22); r.Run(23) }\n",
    );
    let downstream = concat!(
        "package downstream\n",
        "import \"example.test/sample/sub\"\n",
        "func Here(i sub.Child, r sub.Redeclared) { i.Run(31); r.Run(32) }\n",
    );
    let a = project.write("a/api.go", api);
    let b = project.write("b/concrete.go", concrete);
    let c = project.write("c/consumer.go", consumer);
    let d = project.write("d/sub.go", sub);
    let e = project.write("e/downstream.go", downstream);
    let mut engine = contract_engine(
        &project,
        &[
            ("api", &a, &[]),
            ("concrete", &b, &[]),
            ("consumer", &c, &["api"]),
            ("sub", &d, &["api"]),
            ("downstream", &e, &["sub"]),
        ],
    );

    let direct_interface_uses = vec![
        occurrence(&a, api, "i.Run(1)", "Run"),
        occurrence(&a, api, "i.Run;", "Run"),
        occurrence(&a, api, "I.Run }", "Run"),
        occurrence(&a, api, "t.Run(2)", "Run"),
        occurrence(&a, api, "T.Run(t, 3)", "Run"),
        occurrence(&c, consumer, "i.Run(16)", "Run"),
        occurrence(&d, sub, "i.Run(21)", "Run"),
        occurrence(&d, sub, "d.Run(22)", "Run"),
        occurrence(&e, downstream, "i.Run(31)", "Run"),
    ];
    let redeclared_uses = [
        occurrence(&d, sub, "r.Run(23)", "Run"),
        occurrence(&e, downstream, "r.Run(32)", "Run"),
    ];
    for (receiver, usage) in [
        ("(*Pointer) Run", "p.Run(11)"),
        ("(Value) Run", "v.Run(12)"),
    ] {
        let primary = occurrence(&b, concrete, receiver, "Run");
        let direct = occurrence(&b, concrete, usage, "Run");
        let mut expected = direct_interface_uses.clone();
        expected.extend(redeclared_uses.clone());
        expected.push(direct.clone());
        assert_locations(
            references(&mut engine, &b, primary.1.start, false),
            expected.clone(),
        );
        expected.push(primary);
        assert_locations(references(&mut engine, &b, direct.1.start, true), expected);
    }

    let interface = occurrence(&a, api, "type I interface { Run(int)", "Run");
    assert_locations(
        references(&mut engine, &a, interface.1.start, false),
        direct_interface_uses.clone(),
    );
    let mut with_declaration = direct_interface_uses;
    with_declaration.push(interface.clone());
    assert_locations(
        references(&mut engine, &a, interface.1.start, true),
        with_declaration,
    );
    assert_locations(
        references(
            &mut engine,
            &b,
            occurrence(&b, concrete, "(*Pointer) hidden", "hidden")
                .1
                .start,
            false,
        ),
        vec![
            occurrence(&b, concrete, "p.hidden()", "hidden"),
            occurrence(&b, concrete, "i.hidden()", "hidden"),
        ],
    );
}

#[test]
fn concrete_interface_contracts_stay_in_the_originating_build_group() {
    let project = TestProject::new();
    let roots = ["first", "second"].map(|folder| project.root.join(folder));
    let api = "package api\ntype I interface { Run() }\nfunc Here(i I) { i.Run() }\n";
    let caller =
        "package caller\nimport \"example.test/same/api\"\nfunc Here(i api.I) { i.Run() }\n";
    let [(first_api, first_caller), (second_api, _)] = ["first", "second"].map(|folder| {
        project.write(
            &format!("{folder}/go.mod"),
            "module example.test/same\n\ngo 1.22\n",
        );
        (
            project.write(&format!("{folder}/api/api.go"), api),
            project.write(&format!("{folder}/caller/caller.go"), caller),
        )
    });
    let concrete = "package concrete\ntype T struct{}\nfunc (T) Run() {}\n";
    let target = project.write("first/concrete/concrete.go", concrete);
    let workspace = Workspace::load_roots(&roots, true).unwrap();
    assert_ne!(
        workspace.group_for_path(&first_api),
        workspace.group_for_path(&second_api)
    );
    let mut engine = Engine::with_roots(roots.to_vec());
    assert!(engine.install_workspace(engine.workspace_load(), workspace));
    let primary = occurrence(&target, concrete, "(T) Run()", "Run");
    assert_locations(
        references(&mut engine, &target, primary.1.start, false),
        vec![
            occurrence(&first_api, api, "i.Run()", "Run"),
            occurrence(&first_caller, caller, "i.Run()", "Run"),
        ],
    );
}

#[test]
fn interface_contract_references_drop_stale_work_and_follow_overlay_revisions() {
    let project = TestProject::new();
    let api = "package api\ntype I interface { Run(); Seal() }\nfunc Here(i I) { i.Run() }\n";
    let concrete =
        "package concrete\ntype T struct{}\nfunc (T) Run() {}\nfunc Here(t T) { t.Run() }\n";
    let consumer =
        "package consumer\nimport \"example.test/sample/api\"\nfunc Use(i api.I) { i.Run() }\n";
    let a = project.write("a/api.go", api);
    let b = project.write("b/concrete.go", concrete);
    let c = project.write("c/consumer.go", consumer);
    let mut engine = contract_engine(
        &project,
        &[
            ("api", &a, &[]),
            ("concrete", &b, &[]),
            ("consumer", &c, &["api"]),
        ],
    );
    let primary = occurrence(&b, concrete, "(T) Run()", "Run");
    let QueryProgress::Searching(mut stale) =
        engine.references(&b, primary.1.start, false).unwrap()
    else {
        panic!("expected an interface contract search");
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while stale.contracts.is_none() {
        assert!(
            Instant::now() < deadline,
            "contract discovery was never queued"
        );
        if stale.ready(&engine) {
            assert!(!stale.advance(&mut engine).unwrap());
        } else {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    assert!(!stale.advance(&mut engine).unwrap());

    let b_overlay = format!("// move concrete method and usage\n{concrete}func (*T) Seal() {{}}\n");
    engine.open(b.clone(), b_overlay.clone(), 1).unwrap();
    assert!(stale.ready(&engine));
    assert!(stale.advance(&mut engine).is_err());
    drop(stale);

    let shifted = occurrence(&b, &b_overlay, "(T) Run()", "Run");
    let direct = occurrence(&b, &b_overlay, "t.Run()", "Run");
    let a_call = occurrence(&a, api, "i.Run()", "Run");
    let c_call = occurrence(&c, consumer, "i.Run()", "Run");
    assert_locations(
        references(&mut engine, &b, shifted.1.start, true),
        vec![
            shifted.clone(),
            direct.clone(),
            a_call.clone(),
            c_call.clone(),
        ],
    );

    engine.open(a.clone(), api.into(), 1).unwrap();
    let a_overlay = format!(
        "// move the interface declaration and use\n{}",
        api.replace("Seal()", "Seal(); Finish()")
    );
    replace(&mut engine, &a, &a_overlay, 2);
    assert_eq!(
        references(&mut engine, &b, shifted.1.start, false),
        [direct.clone()]
    );
    let b_edited = format!("{b_overlay}func (*T) Finish() {{}}\n");
    replace(&mut engine, &b, &b_edited, 2);
    assert_locations(
        references(&mut engine, &b, shifted.1.start, false),
        vec![
            direct.clone(),
            occurrence(&a, &a_overlay, "i.Run()", "Run"),
            c_call.clone(),
        ],
    );

    replace(&mut engine, &b, &b_overlay, 3);
    assert_eq!(
        references(&mut engine, &b, shifted.1.start, false),
        [direct.clone()]
    );
    engine.close(&a);
    assert_locations(
        references(&mut engine, &b, shifted.1.start, false),
        vec![direct, a_call, c_call],
    );
    engine.close(&b);
    assert_eq!(
        references(&mut engine, &b, primary.1.start, false),
        [occurrence(&b, concrete, "t.Run()", "Run")],
    );
}

#[test]
fn cancelling_blocked_contract_discovery_releases_the_search_and_allows_retry() {
    let project = TestProject::new();
    let api = "package api\ntype I interface { Run() }\nfunc Here(i I) { i.Run() }\n";
    let concrete =
        "package concrete\ntype T struct{}\nfunc (T) Run() {}\nfunc Here(t T) { t.Run() }\n";
    let a = project.write("a/api.go", api);
    let b = project.write("b/concrete.go", concrete);
    let mut engine = contract_engine(&project, &[("api", &a, &[]), ("concrete", &b, &[])]);
    let origin = occurrence(&b, concrete, "(T) Run()", "Run").1.start;
    let cache = engine.state.shared_disk.clone();
    let api_key = path_key(&a);
    let (started, blocked) = crossbeam_channel::bounded(1);
    let (release, released) = crossbeam_channel::bounded(1);
    let first = AtomicBool::new(true);
    cache.set_hook(Some(Arc::new(move |path, event| {
        if path == api_key && event == CacheEvent::DeclarationBuild && first.swap(false, Relaxed) {
            let _ = started.send(());
            let _ = released.recv_timeout(Duration::from_secs(10));
        }
    })));
    let QueryProgress::Searching(mut search) = engine.references(&b, origin, false).unwrap() else {
        panic!("expected a workspace reference search");
    };
    let deadline = Instant::now() + Duration::from_secs(8);
    while blocked.try_recv().is_err() {
        assert!(
            Instant::now() < deadline,
            "contract discovery never reached the interface"
        );
        if search.ready(&engine) {
            assert!(!search.advance(&mut engine).unwrap());
        } else {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    assert!(search.contracts.is_some());
    search.discard(lsp_server::ErrorCode::RequestCanceled);
    assert!(search.contracts.is_none());
    assert!(search.work.is_none());
    drop(search);
    cache.set_hook(None);
    release.send(()).unwrap();

    assert_locations(
        references(&mut engine, &b, origin, false),
        vec![
            occurrence(&a, api, "i.Run()", "Run"),
            occurrence(&b, concrete, "t.Run()", "Run"),
        ],
    );
}

#[test]
fn interface_method_references_exclude_same_named_lexical_bindings() {
    let project = TestProject::new();
    let text = concat!(
        "package sample\n",
        "type Generic[M any] interface { M() }\n",
        "type ( M struct{}; Grouped interface { M() } )\n",
        "func local(M int) {\n",
        "    var _ interface { M() }\n",
        "    n := M\n",
        "    M, z := n, 2\n",
        "    _, _ = M, z\n",
        "}\n",
        "func generic(x Generic[int]) { x.M() }\n",
        "func grouped(x Grouped) { x.M() }\n",
        "var _ M\n",
    );
    let file = project.write("sample.go", text);
    let mut engine = engine(&project, &["sample.go"]);
    let at = |line, suffix| {
        let line_text = text.lines().nth(line as usize).unwrap();
        let start = line_text.find(suffix).unwrap() as u32;
        (file.clone(), span(line, start, start + 1))
    };
    for (declaration, use_site) in [
        (at(1, "M()"), Some(at(9, "M()"))),
        (at(2, "M()"), Some(at(10, "M()"))),
        (at(4, "M()"), None),
    ] {
        let position = declaration.1.start;
        assert_eq!(
            references(&mut engine, &file, position, true),
            std::iter::once(declaration)
                .chain(use_site.clone())
                .collect::<Vec<_>>(),
        );
        assert_eq!(
            references(&mut engine, &file, position, false),
            use_site.into_iter().collect::<Vec<_>>(),
        );
    }
    let parameter = at(1, "M any");
    assert_eq!(
        references(&mut engine, &file, parameter.1.start, true),
        [parameter]
    );
    let group_type = at(2, "M struct");
    assert_eq!(
        references(&mut engine, &file, group_type.1.start, true),
        [group_type, at(11, "M")]
    );
    let local = at(3, "M int");
    assert_eq!(
        references(&mut engine, &file, local.1.start, true),
        [local, at(5, "M"), at(6, "M,"), at(7, "M,")],
    );
}

#[test]
fn reference_workers_share_ordered_positive_and_negative_package_lookups() {
    let project = TestProject::new();
    let files: Vec<_> = (0..20).map(|index| format!("use{index:02}.go")).collect();
    let mut direct_uses = Vec::new();
    let mut all_uses = Vec::new();
    for (index, name) in files.iter().enumerate() {
        let body = format!("func Use{index:02}() {{ Widget{{}}.Needle(); Missing{{}}.Needle() }}");
        let path = project.write(name, &format!("package sample\n{body}\n"));
        for (reference, (column, spelling)) in body.match_indices("Needle").enumerate() {
            let range = span(1, column as u32, (column + spelling.len()) as u32);
            if reference == 0 {
                direct_uses.push((path.clone(), range));
            }
            all_uses.push((path.clone(), range));
        }
    }
    let aliases = project.write("zz_alias.go", "package sample\n");
    let target = project.write(
        "zz_target.go",
        "package sample\ntype Widget struct{}\nfunc (Widget) Needle() {}\n",
    );
    let names: Vec<_> = files
        .iter()
        .map(String::as_str)
        .chain(["zz_alias.go", "zz_target.go"])
        .collect();
    let mut engine = engine(&project, &names);
    let position = Position::new(2, 15);
    let QueryProgress::Searching(search) = engine.references(&target, position, false).unwrap()
    else {
        panic!("expected a non-local method reference search");
    };
    let probe = NavigationProbe::default();
    assert_eq!(finish(search, &mut engine, Some(&probe)), direct_uses);
    let counts = probe.into_counts();
    assert!(counts.reference_package_lookup_hits >= files.len() - 1);
    assert!(
        counts.reference_package_file_visits <= names.len() * 5,
        "{} package file visits for {} files",
        counts.reference_package_file_visits,
        names.len()
    );

    engine
        .open(aliases, "package sample\ntype Missing = Widget\n".into(), 1)
        .unwrap();
    assert_eq!(references(&mut engine, &target, position, false), all_uses);
}

#[test]
fn diagnostic_and_reference_workers_share_reads_and_declarations() {
    for large in [false, true] {
        let project = TestProject::new();
        let original = "package sample\nconst Needle = 7\n";
        let target = project.write("target.go", original);
        let mut dependent = "package sample\nfunc Use() { _ = Needle }\n".to_owned();
        if large {
            dependent.push_str(&"// padding for large-file verification\n".repeat(4_000));
        }
        let usage = project.write("usage.go", &dependent);
        let mut engine = engine(&project, &["target.go", "usage.go"]);
        engine.open(target.clone(), original.into(), 1).unwrap();
        let key = engine.diagnostic_key(&target).unwrap();
        let input = engine.capture_diagnostics(&target, key.clone());
        let cache = engine.state.shared_disk.clone();
        let cancelled = Arc::new(AtomicBool::new(false));
        let (reading, reader) = crossbeam_channel::bounded(1);
        let (waiting, waiter) = crossbeam_channel::bounded(1);
        let usage_key = path_key(&usage);
        let cancellation = cancelled.clone();
        cache.set_hook(Some(Arc::new(move |path, event| {
            if path != usage_key {
                return;
            }
            match event {
                CacheEvent::Read => {
                    reading.send(()).unwrap();
                    waiter.recv_timeout(Duration::from_secs(5)).unwrap();
                }
                CacheEvent::WaitRead => {
                    cancellation.store(large, Relaxed);
                    waiting.send(()).unwrap();
                }
                _ => {}
            }
        })));
        let computation = std::thread::spawn(move || input.analyze(&cancelled).unwrap());
        reader.recv_timeout(Duration::from_secs(5)).unwrap();
        let expected = [(usage.clone(), span(1, 17, 23))];
        assert_eq!(
            references(&mut engine, &target, Position::new(1, 6), false),
            expected
        );
        let report = computation.join().unwrap();
        assert_eq!(report.is_none(), large);
        assert_eq!(cache.counts(&usage).0, 1);
        assert_eq!(cache.projection_counts(&usage), (1, 1));

        cache.set_hook(None);
        let report = engine
            .capture_diagnostics(&target, key)
            .analyze(&AtomicBool::new(false))
            .unwrap()
            .unwrap();
        assert!(report.items.is_empty(), "{:?}", report.items);
        assert_eq!(
            references(&mut engine, &target, Position::new(1, 6), false),
            expected
        );
        assert_eq!(cache.counts(&usage).0, 1);
        assert_eq!(cache.projection_counts(&usage), (1, 1));
    }
}

fn scoped_references(
    engine: &mut Engine,
    path: &Path,
    position: Position,
    include_declaration: bool,
    scope_cache_hit: bool,
) -> Vec<(PathBuf, Range)> {
    let QueryProgress::Searching(search) = engine
        .references(path, position, include_declaration)
        .unwrap()
    else {
        panic!("expected a workspace reference search");
    };
    let probe = NavigationProbe::default();
    let results = finish(search, engine, Some(&probe));
    record(Some(&probe), |counts| {
        assert_eq!(counts.reference_scope_cache_hit, scope_cache_hit);
    });
    results
}

fn replace(engine: &mut Engine, path: &Path, text: &str, version: i32) {
    engine
        .edit(
            path,
            &[TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: text.to_owned(),
            }],
            version,
        )
        .unwrap();
}

#[test]
fn function_body_edits_keep_candidate_scope_and_refresh_anchor_and_scan_positions() {
    let project = TestProject::new();
    let declaration = "package sample\nfunc Padding() {\n}\nfunc Needle() int { return 7 }\n";
    let disk_uses = "package sample\nfunc Use() {\n    _ = Needle()\n}\n";
    let target = project.write("a_target.go", declaration);
    let uses = project.write("b_use.go", disk_uses);
    let mut engine = engine(&project, &["a_target.go", "b_use.go"]);
    engine.open(target.clone(), declaration.into(), 1).unwrap();
    engine.open(uses.clone(), disk_uses.into(), 1).unwrap();

    let before = [
        (target.clone(), span(3, 5, 11)),
        (uses.clone(), span(2, 8, 14)),
    ];
    assert_eq!(
        scoped_references(&mut engine, &uses, Position::new(2, 8), true, false),
        before
    );
    let QueryProgress::Searching(mut stale) =
        engine.references(&uses, Position::new(2, 8), true).unwrap()
    else {
        panic!("expected a workspace reference search");
    };
    assert!(!stale.advance(&mut engine).unwrap());
    replace(
        &mut engine,
        &target,
        "package sample\nfunc Padding() {\n    _ = 0\n}\nfunc Needle() int { return 7 }\n",
        2,
    );
    let overlay_uses =
        "package sample\nfunc Use() {\n    _ = \"🙂\"; _ = Needle(); _ = Needle()\n}\n";
    replace(&mut engine, &uses, overlay_uses, 2);
    assert!(stale.ready(&engine));
    assert!(stale.advance(&mut engine).is_err());
    drop(stale);

    let after = [
        (target.clone(), span(4, 5, 11)),
        (uses.clone(), span(2, 18, 24)),
        (uses.clone(), span(2, 32, 38)),
    ];
    assert_eq!(
        scoped_references(&mut engine, &uses, Position::new(2, 32), true, true),
        after
    );
    assert_eq!(
        scoped_references(&mut engine, &target, Position::new(4, 5), false, true),
        after[1..]
    );

    replace(&mut engine, &target, declaration, 3);
    replace(&mut engine, &uses, disk_uses, 3);
    assert_eq!(
        scoped_references(&mut engine, &uses, Position::new(2, 8), true, true),
        before
    );

    engine.close(&uses);
    engine.close(&target);
    assert_eq!(
        scoped_references(&mut engine, &target, Position::new(3, 5), true, true),
        before
    );
    engine.open(uses.clone(), overlay_uses.into(), 1).unwrap();
    assert_eq!(
        scoped_references(&mut engine, &target, Position::new(3, 5), false, true),
        after[1..]
    );
}

#[test]
fn overlay_imports_invalidate_only_scopes_that_consult_the_changed_edges() {
    let project = TestProject::new();
    let target = project.write("lib/lib.go", "package lib\nfunc Needle() {}\n");
    let independent = project.write("other/other.go", "package other\nfunc Other() {}\n");
    let disk = "package consumer\nfunc Use() {}\n";
    let uses = project.write("consumer/use.go", disk);
    let listing = [
        json!({
            "Dir": target.parent(), "ImportPath": "example.test/sample/lib",
            "Name": "lib", "GoFiles": ["lib.go"],
        }),
        json!({
            "Dir": independent.parent(), "ImportPath": "example.test/sample/other",
            "Name": "other", "GoFiles": ["other.go"],
        }),
        json!({
            "Dir": uses.parent(), "ImportPath": "example.test/sample/consumer",
            "Name": "consumer", "GoFiles": ["use.go"],
        }),
    ]
    .map(|package| package.to_string())
    .join("\n");
    let workspace =
        Workspace::from_test_listing(std::slice::from_ref(&project.root), &listing, true);
    let mut engine = Engine::new(project.root.clone());
    assert!(engine.install_workspace(engine.workspace_load(), workspace));
    engine.open(uses.clone(), disk.into(), 1).unwrap();

    let position = Position::new(1, 5);
    assert!(scoped_references(&mut engine, &target, position, false, false).is_empty());
    let other = [(independent.clone(), span(1, 5, 10))];
    assert_eq!(
        scoped_references(&mut engine, &independent, position, true, false),
        other
    );

    let overlay = concat!(
        "package consumer\n",
        "import lib \"example.test/sample/lib\"\n",
        "func Use() { lib.Needle() }\n",
    );
    replace(&mut engine, &uses, overlay, 2);
    let expected = [(uses.clone(), span(2, 17, 23))];
    assert_eq!(
        scoped_references(&mut engine, &target, position, false, false),
        expected
    );
    assert_eq!(
        scoped_references(&mut engine, &independent, position, true, true),
        other
    );

    let aliased = overlay
        .replace("lib \"", "another \"")
        .replace("lib.Needle", "another.Needle");
    replace(&mut engine, &uses, &aliased, 3);
    assert_eq!(
        scoped_references(&mut engine, &target, position, false, true),
        [(uses.clone(), span(2, 21, 27))]
    );
    replace(&mut engine, &uses, disk, 4);
    assert!(scoped_references(&mut engine, &target, position, false, false).is_empty());
    assert_eq!(
        scoped_references(&mut engine, &independent, position, true, true),
        other
    );

    replace(&mut engine, &uses, overlay, 5);
    assert_eq!(
        scoped_references(&mut engine, &target, position, false, false),
        expected
    );
    engine.close(&uses);
    assert!(scoped_references(&mut engine, &target, position, false, false).is_empty());
    engine.open(uses, overlay.into(), 1).unwrap();
    assert_eq!(
        scoped_references(&mut engine, &target, position, false, false),
        expected
    );
}

#[test]
fn reference_scope_follows_draft_build_constraints_and_test_graph_membership() {
    let project = TestProject::new();
    let target = project.write(
        "a_target.go",
        "package sample\nfunc Needle() int { return 7 }\n",
    );
    let inside_text = "package sample\nfunc TestInside() {\n    _ = Needle()\n}\n";
    let inside = project.write("b_inside_test.go", inside_text);
    let outside = project.write(
        "c_outside_test.go",
        concat!(
            "package sample_test\n",
            "import sample \"example.test/sample\"\n",
            "func TestOutside() {\n    _ = sample.Needle()\n}\n",
        ),
    );
    let draft = project.root.join("d_draft.go");
    let workspace = |with_inside: bool| {
        let ordinary = json!({
            "Dir": project.root, "ImportPath": "example.test/sample",
            "Name": "sample", "GoFiles": ["a_target.go"]
        });
        let internal = json!({
            "Dir": project.root, "ImportPath": "example.test/sample [example.test/sample.test]",
            "ForTest": "example.test/sample", "Name": "sample",
            "GoFiles": ["a_target.go", "b_inside_test.go"]
        });
        let external = json!({
            "Dir": project.root, "ImportPath": "example.test/sample_test [example.test/sample.test]",
            "ForTest": "example.test/sample", "Name": "sample_test",
            "GoFiles": ["c_outside_test.go"], "Imports": ["example.test/sample"]
        });
        let listing = [
            Some(ordinary),
            with_inside.then_some(internal),
            Some(external),
        ]
        .into_iter()
        .flatten()
        .map(|package| package.to_string())
        .collect::<Vec<_>>()
        .join("\n");
        Workspace::from_test_listing(std::slice::from_ref(&project.root), &listing, true)
    };
    let mut engine = Engine::new(project.root.clone());
    assert!(engine.install_workspace(engine.workspace_load(), workspace(true)));
    engine.open(inside.clone(), inside_text.into(), 1).unwrap();
    let draft_text = "package sample\nfunc Draft() { _ = Needle() }\n";
    let constrained = format!("//go:build ignore\n\n{draft_text}");
    engine.open(draft.clone(), constrained.clone(), 1).unwrap();
    let position = Position::new(1, 5);
    let before = [
        (inside.clone(), span(2, 8, 14)),
        (outside.clone(), span(3, 15, 21)),
    ];
    assert_eq!(
        scoped_references(&mut engine, &target, position, false, false),
        before
    );
    let moved_inside = "package sample\nfunc TestInside() {\n    _ = 0\n    _ = Needle()\n}\n";
    replace(&mut engine, &inside, moved_inside, 2);
    let moved = [
        (inside.clone(), span(3, 8, 14)),
        (outside.clone(), span(3, 15, 21)),
    ];
    assert_eq!(
        scoped_references(&mut engine, &target, position, false, true),
        moved
    );

    replace(&mut engine, &draft, draft_text, 2);
    assert_eq!(
        scoped_references(&mut engine, &target, position, false, false),
        [
            moved[0].clone(),
            moved[1].clone(),
            (draft.clone(), span(1, 19, 25))
        ]
    );
    replace(&mut engine, &draft, &constrained, 3);
    assert_eq!(
        scoped_references(&mut engine, &target, position, false, false),
        moved
    );
    engine.close(&draft);
    engine.close(&inside);
    assert_eq!(
        scoped_references(&mut engine, &target, position, false, true),
        before
    );

    std::fs::remove_file(&inside).unwrap();
    engine.file_changed(&inside, FileChangeType::DELETED);
    assert!(engine.install_workspace(engine.workspace_load(), workspace(false)));
    assert_eq!(
        scoped_references(&mut engine, &target, position, false, false),
        before[1..]
    );

    project.write("b_inside_test.go", moved_inside);
    engine.file_changed(&inside, FileChangeType::CREATED);
    assert!(engine.install_workspace(engine.workspace_load(), workspace(true)));
    assert_eq!(
        scoped_references(&mut engine, &target, position, false, false),
        moved
    );
}

#[test]
fn references_preserve_binding_order_and_utf16_in_cold_and_warm_searches() {
    let project = TestProject::new();
    let target = project.write(
        "a_target.go",
        "package sample\nconst Needle = 7\nconst 针目 = 8\n",
    );
    let uses = project.write(
        "b_use.go",
        concat!(
            "package sample\n",
            "func Use() { _ = \"🙂\"; _ = Needle; _ = Needle }\n",
            "var _ = 针目\n",
        ),
    );
    let recovery = project.write(
        "c_recovery.go",
        "package sample\nfunc Broken() { _ = Needle; missing( }\n",
    );
    let numeric = project.write("d_numeric.go", "package sample\nvar _ = 1Needle\n");
    project.write(
        "e_noise.go",
        concat!(
            "package sample\n",
            "// Needle 针目\n",
            "var _, _ = `Needle 针目`, \"Needle 针目\"\n",
            "var 甲Needle, Needle2, _Needle, 针目后 int\n",
            "func Shadow() { Needle, 针目 := 0, 1; _, _ = Needle, 针目 }\n",
        ),
    );
    project.write("f_negative.go", "package sample\nconst Unrelated = 0\n");
    let mut engine = engine(
        &project,
        &[
            "a_target.go",
            "b_use.go",
            "c_recovery.go",
            "d_numeric.go",
            "e_noise.go",
            "f_negative.go",
        ],
    );

    let target_position = Position::new(1, 6);
    let expected = [
        (target.clone(), span(1, 6, 12)),
        (uses.clone(), span(1, 27, 33)),
        (uses.clone(), span(1, 39, 45)),
        (recovery, span(1, 20, 26)),
        (numeric, span(1, 9, 15)),
    ];
    assert_eq!(
        references(&mut engine, &target, target_position, true),
        expected
    );
    assert_eq!(
        references(&mut engine, &target, target_position, false),
        expected[1..]
    );
    assert_eq!(
        references(&mut engine, &target, target_position, true),
        expected
    );

    let unicode_position = Position::new(2, 6);
    assert_eq!(
        references(&mut engine, &target, unicode_position, true),
        [
            (target.clone(), span(2, 6, 8)),
            (uses.clone(), span(2, 8, 10))
        ],
    );
    assert_eq!(
        references(&mut engine, &target, unicode_position, false),
        [(uses, span(2, 8, 10))],
    );
}

#[test]
fn references_use_current_overlay_before_cached_disk_text() {
    let project = TestProject::new();
    let target = project.write("a_target.go", "package sample\nconst Needle = 7\n");
    let disk = "package sample\nvar _ = Needle\n";
    let uses = project.write("b_use.go", disk);
    let mut engine = engine(&project, &["a_target.go", "b_use.go"]);
    let target_position = Position::new(1, 6);
    let initial = [(uses.clone(), span(1, 8, 14))];
    assert_eq!(
        references(&mut engine, &target, target_position, false),
        initial
    );

    engine
        .open(uses.clone(), "package sample\nvar _ = 0\n".to_owned(), 1)
        .unwrap();
    assert!(references(&mut engine, &target, target_position, false).is_empty());

    engine
        .edit(
            &uses,
            &[TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: "package sample\n// inserted\nvar _ = Needle\n".to_owned(),
            }],
            2,
        )
        .unwrap();
    assert_eq!(
        references(&mut engine, &target, target_position, false),
        [(uses.clone(), span(2, 8, 14))],
    );

    engine.close(&uses);
    assert_eq!(
        references(&mut engine, &target, target_position, false),
        initial
    );
}

#[test]
fn cancelled_reference_read_cannot_publish_an_outdated_revision() {
    let project = TestProject::new();
    let declaration = "package sample\nconst Needle = 7\n";
    let target = project.write("a_target.go", declaration);
    let uses = project.write("b_use.go", "package sample\nvar _ = Needle\n");
    let mut engine = engine(&project, &["a_target.go", "b_use.go"]);
    engine
        .open(target.clone(), declaration.to_owned(), 1)
        .unwrap();
    let position = Position::new(1, 6);
    let QueryProgress::Searching(mut search) = engine.references(&target, position, false).unwrap()
    else {
        panic!("expected a cold workspace search");
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while search.target.is_none() || search.work.is_none() {
        assert!(
            Instant::now() < deadline,
            "reference worker was never queued"
        );
        assert!(!search.advance(&mut engine).unwrap());
    }

    engine
        .open(
            uses.clone(),
            "package sample\n// overlay\nvar _ = Needle\n".to_owned(),
            1,
        )
        .unwrap();
    assert!(search.ready(&engine));
    assert!(search.advance(&mut engine).is_err());
    drop(search);

    assert_eq!(
        references(&mut engine, &target, position, false),
        [(uses.clone(), span(2, 8, 14))],
    );
    assert!(!engine.state.navigation_texts.contains_key(&path_key(&uses)));
    assert!(!engine.state.disk_index.contains_key(&path_key(&uses)));
}

#[test]
fn cold_references_skip_negative_files_and_verify_offsets_across_chunks() {
    let project = TestProject::new();
    let declaration = "package sample\nconst 针目 = 7\n";
    let target = project.write("a_target.go", declaration);
    let negative = project.write("b_negative.go", "package sample\nconst Unrelated = 0\n");
    let prefix = "package sample\n//";
    let declaration_prefix = "\nvar _ = ";
    let boundary = LARGE_FILE_BYTES.next_multiple_of(PREFILTER_CHUNK_BYTES);
    let padding = "x".repeat(boundary - 1 - prefix.len() - declaration_prefix.len());
    let text = format!("{prefix}{padding}{declaration_prefix}针目 + 针目\n");
    assert_eq!(text.find("针目"), Some(boundary - 1));
    let positive = project.write("c_positive.go", &text);
    let mut engine = engine(&project, &["a_target.go", "b_negative.go", "c_positive.go"]);
    engine
        .open(target.clone(), declaration.to_owned(), 1)
        .unwrap();

    let position = Position::new(1, 6);
    let expected = [
        (positive.clone(), span(2, 8, 10)),
        (positive.clone(), span(2, 13, 15)),
    ];
    let QueryProgress::Searching(search) = engine.references(&target, position, false).unwrap()
    else {
        panic!("expected a cold workspace search");
    };
    let cold = NavigationProbe::default();
    assert_eq!(finish(search, &mut engine, Some(&cold)), expected);
    record(Some(&cold), |counts| {
        assert_eq!(counts.prefilter_skipped, 1);
        assert_eq!(counts.prefilter_reads, 2);
        assert_eq!(counts.disk_reads, 2);
        assert_eq!(counts.ast_parses, 1);
        assert_eq!(counts.reference_candidate_parses, 1);
        assert_eq!(counts.reference_dependency_parses, 0);
        assert_eq!(counts.offset_tables, 0);
    });
    assert!(!engine.state.disk_index.contains_key(&path_key(&negative)));
    assert!(engine.state.disk_index.contains_key(&path_key(&positive)));
    {
        let mut snapshot = engine.snapshot();
        let workspace = snapshot.workspace().unwrap();
        let resolver = snapshot.resolver(workspace);
        let source = resolver
            .indexes
            .cached_reference_source(&path_key(&positive))
            .expect("the positive file should have a cached AST");
        assert_eq!(source.as_ref().ready_name_offsets("针目"), None);
        assert_eq!(
            source.as_ref().name_offsets("针目"),
            [boundary - 1, boundary + 8]
        );
    }
    let QueryProgress::Searching(search) = engine.references(&target, position, false).unwrap()
    else {
        panic!("expected a warm workspace search");
    };
    let hot = NavigationProbe::default();
    assert_eq!(finish(search, &mut engine, Some(&hot)), expected);
    record(Some(&hot), |counts| {
        assert_eq!(counts.cached_offset_files, 1);
        assert_eq!(counts.disk_reads, 0);
        assert_eq!(counts.ast_parses, 0);
        assert_eq!(counts.offset_tables, 0);
    });
}

#[test]
fn reference_prefilter_discards_a_read_ticket_when_the_file_changes_before_handoff() {
    let project = TestProject::new();
    let declaration = "package sample\nconst Needle = 7\n";
    let target = project.write("a_target.go", declaration);
    let candidate = project.write("b_candidate.go", "package sample\nvar _ = 0\n");
    let mut engine = engine(&project, &["a_target.go", "b_candidate.go"]);
    engine.open(target.clone(), declaration.into(), 1).unwrap();
    let position = Position::new(1, 6);
    let QueryProgress::Searching(mut search) = engine.references(&target, position, false).unwrap()
    else {
        panic!("expected a cold workspace search");
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while search.next_file != search.files.len()
        || search.target.is_none()
        || search.work.is_none()
        || !search.ready(&engine)
    {
        assert!(Instant::now() < deadline, "reference text was never read");
        if search.ready(&engine) {
            assert!(!search.advance(&mut engine).unwrap());
        } else {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    project.write("b_candidate.go", "package sample\nvar _ = Needle\n");
    assert_eq!(
        finish(search, &mut engine, None),
        [(candidate.clone(), span(1, 8, 14))]
    );
    project.write("b_candidate.go", "package sample\nvar _ = 1\n");
    assert!(references(&mut engine, &target, position, false).is_empty());
}

#[test]
fn references_retry_a_verified_file_changed_without_a_watcher() {
    let project = TestProject::new();
    let declaration = "package sample\nconst Needle = 7\n";
    let target = project.write("a_target.go", declaration);
    let usage = project.write("b_usage.go", "package sample\nvar _ = Needle\n");
    let mut files = vec!["a_target.go".to_owned(), "b_usage.go".to_owned()];
    for index in 0..super::BATCH_SIZE {
        let file = format!("c_{index:02}.go");
        project.write(&file, "package sample\nvar _ = 0\n");
        files.push(file);
    }
    let files: Vec<_> = files.iter().map(String::as_str).collect();
    let mut engine = engine(&project, &files);
    engine.open(target.clone(), declaration.into(), 1).unwrap();
    let QueryProgress::Searching(mut search) = engine
        .references(&target, Position::new(1, 6), false)
        .unwrap()
    else {
        panic!("expected a workspace search");
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    let key = path_key(&usage);
    while !search.verified.contains_key(&key) {
        assert!(Instant::now() < deadline, "candidate was never verified");
        if search.ready(&engine) {
            assert!(!search.advance(&mut engine).unwrap());
        } else {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    project.write("b_usage.go", "package sample\nvar _ = 100\n");
    assert!(finish(search, &mut engine, None).is_empty());
}

#[test]
fn references_preserve_implicit_import_binding_when_path_omits_package_name() {
    let project = TestProject::new();
    let library = project.write("lib/lib.go", "package dep\nconst Value = 7\n");
    let uses = project.write(
        "a_use.go",
        concat!(
            "package sample\n",
            "import \"example.test/sample/lib\"\n",
            "var _ = dep.Value + dep.Value\n",
        ),
    );
    project.write(
        "b_use.go",
        "package sample\nimport \"example.test/sample/lib\"\nvar _ = dep.Value\n",
    );
    let listing = [
        json!({
            "Dir": project.root,
            "ImportPath": "example.test/sample",
            "Name": "sample",
            "GoFiles": ["a_use.go", "b_use.go"],
            "Imports": ["example.test/sample/lib"],
        }),
        json!({
            "Dir": library.parent(),
            "ImportPath": "example.test/sample/lib",
            "Name": "dep",
            "GoFiles": ["lib.go"],
        }),
    ]
    .map(|package| package.to_string())
    .join("\n");
    let mut engine = Engine::new(project.root.clone());
    let workspace =
        Workspace::from_test_listing(std::slice::from_ref(&project.root), &listing, true);
    assert!(engine.install_workspace(engine.workspace_load(), workspace));

    let expected = [
        (uses.clone(), span(2, 8, 11)),
        (uses.clone(), span(2, 20, 23)),
    ];
    for include_declaration in [true, false] {
        assert_eq!(
            references(&mut engine, &uses, Position::new(2, 8), include_declaration),
            expected,
        );
    }
}

#[test]
fn exported_top_level_references_intersect_identifier_postings_with_direct_imports() {
    let project = TestProject::new();
    let target = project.write("api/api.go", "package api\nfunc Get() {}\n");
    let found = project.write(
        "user/found.go",
        "package user\nimport x \"example.test/sample/api\"\nfunc Use() { _ = \"🙂\"; x.Get() }\n",
    );
    let unrelated = project.write(
        "user/no_import.go",
        "package user\nfunc Unrelated() { Get() }\n",
    );
    let mut noise = String::from("package user\nimport x \"example.test/sample/api\"\n");
    noise.push_str(&"// Get\n".repeat(24_000));
    noise.push_str("var _, _ = \"Get\", x.GetUser\n");
    let name_only = project.write("user/name_only.go", &noise);
    let listing = [
        json!({
            "Dir": target.parent(), "ImportPath": "example.test/sample/api",
            "Name": "api", "GoFiles": ["api.go"],
        }),
        json!({
            "Dir": found.parent(), "ImportPath": "example.test/sample/user",
            "Name": "user", "GoFiles": ["found.go", "no_import.go", "name_only.go"],
            "Imports": ["example.test/sample/api"],
        }),
    ]
    .map(|package| package.to_string())
    .join("\n");
    let workspace =
        Workspace::from_test_listing(std::slice::from_ref(&project.root), &listing, true);
    let mut engine = Engine::new(project.root.clone());
    assert!(engine.install_workspace(engine.workspace_load(), workspace));
    let cache = engine.state.shared_disk.clone();
    let expected = [(target.clone(), span(1, 5, 8)), (found, span(2, 25, 28))];
    let position = Position::new(1, 5);
    assert_eq!(references(&mut engine, &target, position, true), expected);
    assert_eq!(
        references(&mut engine, &target, position, false),
        expected[1..]
    );
    assert_eq!(cache.counts(&unrelated), (1, 0));
    assert_eq!(cache.counts(&name_only), (1, 0));
}

#[test]
fn member_reference_batches_overlap_dependency_parses_and_reuse_them_when_warm() {
    let project = TestProject::new();
    let target = project.write(
        "api/api.go",
        "package api\ntype Value struct{}\nfunc (Value) Run() {}\n",
    );
    let first = project.write("factory/a.go", "package factory\nvar _ = Make\n");
    let second = project.write(
        "factory/b.go",
        "package factory\nvar _ = Make\n// distinct\n",
    );
    let factory = project.write(
        "factory/factory.go",
        "package factory\nimport \"example.test/sample/api\"\nfunc Make() api.Value { return api.Value{} }\n",
    );
    let found = project.write(
        "user/user.go",
        "package user\nimport f \"example.test/sample/factory\"\nfunc Use() { f.Make().Run() }\n",
    );
    let listing = [
        json!({
            "Dir": target.parent(), "ImportPath": "example.test/sample/api",
            "Name": "api", "GoFiles": ["api.go"],
        }),
        json!({
            "Dir": factory.parent(), "ImportPath": "example.test/sample/factory",
            "Name": "factory", "GoFiles": ["a.go", "b.go", "factory.go"],
            "Imports": ["example.test/sample/api"],
        }),
        json!({
            "Dir": found.parent(), "ImportPath": "example.test/sample/user",
            "Name": "user", "GoFiles": ["user.go"],
            "Imports": ["example.test/sample/factory"],
        }),
    ]
    .map(|package| package.to_string())
    .join("\n");
    let workspace =
        Workspace::from_test_listing(std::slice::from_ref(&project.root), &listing, true);
    let mut engine = Engine::new(project.root.clone());
    assert!(engine.install_workspace(engine.workspace_load(), workspace));
    let cache = engine.state.shared_disk.clone();
    let first_key = path_key(&first);
    let second_key = path_key(&second);
    let (second_started, second_parsing) = crossbeam_channel::bounded(1);
    cache.set_hook(Some(Arc::new(move |path, event| {
        if !matches!(event, CacheEvent::Parse) {
            return;
        }
        if path == first_key {
            second_parsing.recv_timeout(Duration::from_secs(5)).unwrap();
        } else if path == second_key {
            second_started.send(()).unwrap();
        }
    })));
    let expected = [(target.clone(), span(2, 13, 16)), (found, span(2, 22, 25))];
    let position = Position::new(2, 13);
    assert_eq!(references(&mut engine, &target, position, true), expected);
    let files = [&first, &second, &factory];
    let cold_counts = files.map(|file| cache.counts(file));
    cache.set_hook(None);
    assert_eq!(
        references(&mut engine, &target, position, false),
        expected[1..]
    );
    for (file, (reads, parses)) in files.into_iter().zip(cold_counts) {
        // The cold postings scan releases its text before exact dependency analysis.
        assert!((1..=2).contains(&reads), "{}", file.display());
        assert_eq!(parses, 1, "{}", file.display());
        assert_eq!(cache.counts(file), (reads, parses), "{}", file.display());
    }
}

#[test]
fn reference_batches_verify_container_hits_before_earlier_cross_package_candidates() {
    let project = TestProject::new();
    let target = project.write(
        "api/api.go",
        "package api\ntype Value struct{}\nfunc (Value) Run() {}\n",
    );
    let shared = project.write(
        "user/usage.go",
        "package user\nimport \"example.test/sample/api\"\nvar value api.Value\n",
    );
    let priority = project.write(
        "user/z_priority.go",
        "package user\nimport \"example.test/sample/api\"\nfunc Direct(x api.Value) { x.Run() }\n",
    );
    let mut files = vec!["usage.go".to_owned(), "z_priority.go".to_owned()];
    for index in 0..super::BATCH_SIZE + 1 {
        let file = format!("a_{index:02}.go");
        project.write(
            &format!("user/{file}"),
            &format!("package user\nfunc Indirect{index}() {{ value.Run() }}\n"),
        );
        files.push(file);
    }
    files.sort_unstable();
    let first = shared.with_file_name(&files[0]);
    let listing = [
        json!({
            "Dir": target.parent(), "ImportPath": "example.test/sample/api",
            "Name": "api", "GoFiles": ["api.go"],
        }),
        json!({
            "Dir": shared.parent(), "ImportPath": "example.test/sample/user",
            "Name": "user", "GoFiles": files, "Imports": ["example.test/sample/api"],
        }),
    ]
    .map(|package| package.to_string())
    .join("\n");
    let workspace =
        Workspace::from_test_listing(std::slice::from_ref(&project.root), &listing, true);
    let mut engine = Engine::new(project.root.clone());
    assert!(engine.install_workspace(engine.workspace_load(), workspace));

    let first_key = path_key(&first);
    let priority_key = path_key(&priority);
    let (parsed, parses) = crossbeam_channel::unbounded();
    let cache = engine.state.shared_disk.clone();
    cache.set_hook(Some(Arc::new(move |path, event| {
        if matches!(event, CacheEvent::Parse) && (path == first_key || path == priority_key) {
            parsed.send(path.to_owned()).unwrap();
        }
    })));
    let results = references(&mut engine, &target, Position::new(2, 13), true);
    cache.set_hook(None);
    assert_eq!(results.len(), super::BATCH_SIZE + 3);
    assert_eq!(results[1].0, first);
    assert_eq!(results.last().unwrap().0, priority);
    assert_eq!(
        parses.try_iter().collect::<Vec<_>>(),
        [path_key(&priority), path_key(&first)]
    );
}
