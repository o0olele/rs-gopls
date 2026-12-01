use lsp_types::{FileChangeType, TextDocumentContentChangeEvent};
use serde_json::{Value, json};

use super::*;
use crate::test_support::TestProject;
use crate::workspace::Workspace;

const CONTRACT: &str = "package api\ntype Reader interface { Read() string }\ntype ByteReader interface { Read([]byte) (int, error) }\n";

fn package(dir: &Path, id: &str, name: &str, files: &[&str], imports: &[&str]) -> Value {
    json!({"Dir": dir, "ImportPath": id, "Name": name, "GoFiles": files, "Imports": imports})
}

fn install(engine: &mut Engine, project: &TestProject, packages: &[Value]) {
    let listing = packages
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    let workspace =
        Workspace::from_test_listing(std::slice::from_ref(&project.root), &listing, true);
    assert!(engine.install_workspace(engine.workspace_load(), workspace));
}

fn query(engine: &mut Engine, file: &Path, line: u32) -> Vec<Location> {
    query_at(engine, file, Position::new(line, 6))
}

fn query_at(engine: &mut Engine, file: &Path, position: Position) -> Vec<Location> {
    let locations = match engine.implementations(file, position).unwrap() {
        QueryProgress::Ready(found) => found,
        QueryProgress::Searching(mut search) => {
            while !search.advance(engine).unwrap() {}
            search.finish()
        }
        QueryProgress::Pending(_) => panic!("expected the installed test graph"),
    };
    locations
        .into_iter()
        .map(|(file, range)| (path_key(&file), range))
        .collect()
}

fn decl(path: &Path, line: u32, name: &str) -> Location {
    (
        path_key(path),
        Range::new(
            Position::new(line, 5),
            Position::new(line, 5 + name.encode_utf16().count() as u32),
        ),
    )
}

fn sorted(mut locations: Vec<Location>) -> Vec<Location> {
    locations.sort_by_cached_key(|(path, range)| (path_key(path), range.start, range.end));
    locations
}

fn token(path: &Path, text: &str, line: u32, name: &str, suffix: &str) -> Location {
    let source = text.lines().nth(line as usize).unwrap();
    let offset = source.find(&format!("{name}{suffix}")).unwrap();
    let start = source[..offset].encode_utf16().count() as u32;
    (
        path_key(path),
        Range::new(
            Position::new(line, start),
            Position::new(line, start + name.encode_utf16().count() as u32),
        ),
    )
}

#[test]
fn local_named_interfaces_keep_their_declaration_identity() {
    let project = TestProject::new();
    let text = concat!(
        "package sample\n",
        "type I interface { M(string) }\n",
        "func f() { type I interface { M(int) }; var _ I }\n",
        "func g() { type J = interface { M(bool) }; var _ J }\n",
        "type Integer struct{}\n",
        "func (Integer) M(int) {}\n",
        "type Text struct{}\n",
        "func (Text) M(string) {}\n",
        "type Truth struct{}\n",
        "func (Truth) M(bool) {}\n",
    );
    let file = project.write("sample.go", text);
    let mut engine = Engine::new(project.root.clone());
    install(
        &mut engine,
        &project,
        &[package(
            &project.root,
            "sample",
            "sample",
            &["sample.go"],
            &[],
        )],
    );

    for (origin, implementation) in [(1, 7), (2, 5), (3, 9)] {
        assert_eq!(
            query_at(
                &mut engine,
                &file,
                token(&file, text, origin, "M", "(").1.start
            ),
            [token(&file, text, implementation, "M", "(")],
        );
    }
    assert_eq!(
        query_at(
            &mut engine,
            &file,
            token(&file, text, 2, "I", " interface").1.start
        ),
        [decl(&file, 4, "Integer")],
    );
}

#[test]
fn anonymous_interfaces_use_lexical_type_parameters_and_bounds() {
    let project = TestProject::new();
    let text = concat!(
        "package sample\n",
        "type T bool\n",
        "func open[T any](x interface { Pair(T, T) }) {}\n",
        "func bounded[T ~int](x interface { Pair(T, T) }) {}\n",
        "type Integer struct{}\n",
        "func (Integer) Pair(int, int) {}\n",
        "type String struct{}\n",
        "func (String) Pair(string, string) {}\n",
        "type Mixed struct{}\n",
        "func (Mixed) Pair(int, string) {}\n",
        "type Unrelated struct{}\n",
        "func (Unrelated) Pair(T, int) {}\n",
        "type Generic[X ~int] struct{}\n",
        "func (Generic[X]) Pair(X, X) {}\n",
    );
    let file = project.write("sample.go", text);
    let mut engine = Engine::new(project.root.clone());
    install(
        &mut engine,
        &project,
        &[package(
            &project.root,
            "sample",
            "sample",
            &["sample.go"],
            &[],
        )],
    );

    for (origin, lines) in [(2, &[5, 7, 13][..]), (3, &[5, 13][..])] {
        assert_eq!(
            sorted(query_at(
                &mut engine,
                &file,
                token(&file, text, origin, "Pair", "(").1.start
            )),
            lines
                .iter()
                .map(|line| token(&file, text, *line, "Pair", "("))
                .collect::<Vec<_>>(),
        );
    }
}

#[test]
fn expands_nested_anonymous_embeddings_for_method_sets_and_signatures() {
    let project = TestProject::new();
    let text = concat!(
        "package sample\n",
        "type Combined interface { interface { interface { M() } }; N() }\n",
        "type Both struct{}\n",
        "func (Both) M() {}\n",
        "func (Both) N() {}\n",
        "type OnlyN struct{}\n",
        "func (OnlyN) N() {}\n",
        "type WrongM struct{}\n",
        "func (WrongM) M(int) {}\n",
        "func (WrongM) N() {}\n",
        "type Visitor interface { Visit(interface { interface { M() } }) }\n",
        "type Exact struct{}\n",
        "func (Exact) Visit(interface { M() }) {}\n",
        "type Wrong struct{}\n",
        "func (Wrong) Visit(interface { N() }) {}\n",
        "type OnlyM struct{}\n",
        "func (OnlyM) M() {}\n",
    );
    let file = project.write("sample.go", text);
    let mut engine = Engine::new(project.root.clone());
    install(
        &mut engine,
        &project,
        &[package(
            &project.root,
            "sample",
            "sample",
            &["sample.go"],
            &[],
        )],
    );

    assert_eq!(query(&mut engine, &file, 1), [decl(&file, 2, "Both")]);
    for (line, name, implementation) in [(1, "M", 3), (1, "N", 4), (10, "Visit", 12)] {
        assert_eq!(
            query_at(
                &mut engine,
                &file,
                token(&file, text, line, name, "(").1.start
            ),
            [token(&file, text, implementation, name, "(")],
        );
    }
    // The interface in Visit's parameter is a type in the signature, not an
    // embedded interface of Visitor itself.
    let parameter = token(&file, text, 10, "M", "(").1.start;
    assert!(query_at(&mut engine, &file, parameter).contains(&token(&file, text, 16, "M", "(")));
}

#[test]
fn local_interface_embeddings_and_aliases_bind_at_the_declaration() {
    let project = TestProject::new();
    let text = concat!(
        "package sample\n",
        "type Extra interface { Wrong() }\n",
        "type Existing interface { PackageOnly() }\n",
        "func f() {\n",
        "    type Extra interface { Need() }\n",
        "    type Existing interface { interface { Extra }; Run() }\n",
        "    { type Extra interface { Wrong() }; type C = Existing; var _ C }\n",
        "}\n",
        "func g() { type D = Existing; var _ D }\n",
        "type Good struct{}\n",
        "func (Good) Need() {}\n",
        "func (Good) Run() {}\n",
        "type Wrong struct{}\n",
        "func (Wrong) Wrong() {}\n",
        "func (Wrong) Run() {}\n",
        "type Package struct{}\n",
        "func (Package) PackageOnly() {}\n",
    );
    let file = project.write("sample.go", text);
    let mut engine = Engine::new(project.root.clone());
    install(
        &mut engine,
        &project,
        &[package(
            &project.root,
            "sample",
            "sample",
            &["sample.go"],
            &[],
        )],
    );

    assert_eq!(
        query_at(
            &mut engine,
            &file,
            token(&file, text, 5, "Run", "(").1.start
        ),
        [token(&file, text, 11, "Run", "(")],
    );
    assert_eq!(
        query_at(&mut engine, &file, token(&file, text, 6, "C", " =").1.start),
        [decl(&file, 9, "Good")],
    );
    assert_eq!(
        query_at(&mut engine, &file, token(&file, text, 8, "D", " =").1.start),
        [decl(&file, 2, "Existing"), decl(&file, 15, "Package")],
    );
}

#[test]
fn local_interface_signatures_resolve_aliases_at_their_declarations() {
    let project = TestProject::new();
    let text = concat!(
        "package sample\n",
        "type Arg string\n",
        "func local() {\n",
        "    type Arg = int\n",
        "    type I interface { Run(Arg) }\n",
        "    type Compound = map[string]*Arg\n",
        "    { type Arg = string; type J interface { Convert(Compound) []Arg }; var _ J }\n",
        "    var _ I\n",
        "}\n",
        "func nominal() { type Arg int; type I interface { Run(Arg) }; var _ I }\n",
        "type Good struct{}\n",
        "func (Good) Run(int) {}\n",
        "func (Good) Convert(map[string]*int) []string { return nil }\n",
        "type Wrong struct{}\n",
        "func (Wrong) Run(Arg) {}\n",
        "func (Wrong) Convert(map[string]*string) []string { return nil }\n",
    );
    let file = project.write("sample.go", text);
    let mut engine = Engine::new(project.root.clone());
    install(
        &mut engine,
        &project,
        &[package(
            &project.root,
            "sample",
            "sample",
            &["sample.go"],
            &[],
        )],
    );

    for (origin, name, implementation) in [(4, "Run", 11), (6, "Convert", 12)] {
        assert_eq!(
            query_at(
                &mut engine,
                &file,
                token(&file, text, origin, name, "(").1.start
            ),
            [token(&file, text, implementation, name, "(")],
        );
    }
    assert!(
        query_at(
            &mut engine,
            &file,
            token(&file, text, 9, "Run", "(").1.start
        )
        .is_empty()
    );
}

#[test]
fn anonymous_interface_uses_renamed_receiver_parameters_and_their_bounds() {
    let project = TestProject::new();
    project.write("number/integer.go", "package number\ntype Int int\n");
    project.write(
        "box.go",
        "package sample\nimport bounds \"number\"\ntype Box[P bounds.Int] struct{}\n",
    );
    let text = concat!(
        "package sample\n",
        "import value \"number\"\n",
        "type T string\n",
        "func (*Box[T]) use(x interface { Run(T) }) {}\n",
        "type Good struct{}\n",
        "func (Good) Run(value.Int) {}\n",
        "type Wrong struct{}\n",
        "func (Wrong) Run(T) {}\n",
        "type Unrelated struct{}\n",
        "func (Unrelated) Run(int) {}\n",
    );
    let file = project.write("sample.go", text);
    let mut engine = Engine::new(project.root.clone());
    install(
        &mut engine,
        &project,
        &[
            package(
                &project.root,
                "sample",
                "sample",
                &["box.go", "sample.go"],
                &["number"],
            ),
            package(
                &project.root.join("number"),
                "number",
                "number",
                &["integer.go"],
                &[],
            ),
        ],
    );
    assert_eq!(
        query_at(
            &mut engine,
            &file,
            token(&file, text, 3, "Run", "(").1.start
        ),
        [token(&file, text, 5, "Run", "(")],
    );
}

#[test]
fn interface_method_right_edge_returns_the_same_deduplicated_implementations() {
    let project = TestProject::new();
    let api = project.write(
        "api/api.go",
        "package api\n/* 😀 */ type Closer interface { Close() }\n",
    );
    let receivers = project.write(
        "recv/recv.go",
        concat!(
            "package recv\n",
            "type Base struct{}\n",
            "func (Base) Close() {}\n",
            "type Alias = Base\n",
            "type Promoted struct { Base }\n",
            "type Pointer struct{}\n",
            "func (*Pointer) Close() {}\n",
            "type Wrong struct{}\n",
            "func (Wrong) Close(int) {}\n",
        ),
    );
    let mut engine = Engine::new(project.root.clone());
    install(
        &mut engine,
        &project,
        &[
            package(api.parent().unwrap(), "api", "api", &["api.go"], &[]),
            package(
                receivers.parent().unwrap(),
                "recv",
                "recv",
                &["recv.go"],
                &[],
            ),
        ],
    );
    let expected = [
        (
            path_key(&receivers),
            Range::new(Position::new(2, 12), Position::new(2, 17)),
        ),
        (
            path_key(&receivers),
            Range::new(Position::new(6, 16), Position::new(6, 21)),
        ),
    ];
    for character in [33, 37, 38] {
        assert_eq!(
            sorted(query_at(&mut engine, &api, Position::new(1, character))),
            expected
        );
    }
}

#[test]
fn interface_methods_find_implementations_despite_same_named_lexical_bindings() {
    for (declaration, method_column) in [
        ("type I[M any] interface { M() }", 26),
        ("type ( M struct{}; I interface { M() } )", 33),
        ("func f(M int) { var _ interface { M() } }", 34),
    ] {
        let project = TestProject::new();
        let file = project.write(
            "sample.go",
            &format!("package sample\n{declaration}\ntype Impl struct{{}}\nfunc (Impl) M() {{}}\n"),
        );
        let mut engine = Engine::new(project.root.clone());
        assert!(engine.install_workspace(
            engine.workspace_load(),
            project.workspace(&["sample.go"], true)
        ));
        assert_eq!(
            query_at(&mut engine, &file, Position::new(1, method_column)),
            [(
                path_key(&file),
                Range::new(Position::new(3, 12), Position::new(3, 13))
            )],
            "{declaration}"
        );
    }
}

#[test]
fn finds_cross_package_promotions_and_generic_aliases_without_parsing_unrelated_files() {
    let project = TestProject::new();
    let dependency = TestProject::new();
    let api = project.write("api/api.go", CONTRACT);
    let base = dependency.write(
        "src/base/base.go",
        "package base\ntype Base struct{}\nfunc (*Base) Read() string { return \"\" }\ntype Generic[T any] struct{}\nfunc (Generic[T]) Read() string { return \"\" }\n",
    );
    let adapter = project.write(
        "adapter/adapter.go",
        "package adapter\nimport alt \"base\"\ntype Alias = alt.Base\ntype Box[T any] = alt.Generic[T]\ntype Text = Box[string]\ntype DefinedBase alt.Base\ntype Embedded struct { *alt.Base }\ntype DefinedEmbed Embedded\n",
    );
    let transitive = project.write(
        "transitive/uses.go",
        "package transitive\nimport . \"adapter\"\ntype Final struct { DefinedEmbed }\ntype Specialized struct { Text }\n",
    );
    let mismatch = project.write(
        "mismatch/mismatch.go",
        "package mismatch\nimport _ \"base\"\ntype Noise struct{}\nfunc (Noise) Read([]byte) (int, error) { return 0, nil }\n",
    );
    let broken = project.write(
        "broken/broken.go",
        "package broken\ntype Recovered struct{}\nfunc (Recovered) Read() string { return \"\" }\nfunc unfinished(\n",
    );
    let loose = project.write(
        "loose/loose.go",
        "package loose\nimport \"base\"\ntype Recovered struct { *base.Base @ }\n",
    );

    let mut engine = Engine::new(project.root.clone());
    let mut external = package(base.parent().unwrap(), "base", "base", &["base.go"], &[]);
    external["Goroot"] = json!(true);
    let mut incomplete = package(
        broken.parent().unwrap(),
        "broken",
        "broken",
        &["broken.go"],
        &[],
    );
    incomplete["Incomplete"] = json!(true);
    incomplete["Error"] = json!({"Err": "expected ')', found EOF"});
    install(
        &mut engine,
        &project,
        &[
            package(api.parent().unwrap(), "api", "api", &["api.go"], &[]),
            external,
            package(
                adapter.parent().unwrap(),
                "adapter",
                "adapter",
                &["adapter.go"],
                &["base"],
            ),
            package(
                transitive.parent().unwrap(),
                "transitive",
                "transitive",
                &["uses.go"],
                &["adapter"],
            ),
            package(
                mismatch.parent().unwrap(),
                "mismatch",
                "mismatch",
                &["mismatch.go"],
                &["base"],
            ),
            incomplete,
            package(
                loose.parent().unwrap(),
                "loose",
                "loose",
                &["loose.go"],
                &["base"],
            ),
        ],
    );
    assert_eq!(
        query(&mut engine, &api, 1),
        sorted(vec![
            decl(&base, 1, "Base"),
            decl(&base, 3, "Generic"),
            decl(&adapter, 2, "Alias"),
            decl(&adapter, 3, "Box"),
            decl(&adapter, 4, "Text"),
            decl(&adapter, 6, "Embedded"),
            decl(&adapter, 7, "DefinedEmbed"),
            decl(&transitive, 2, "Final"),
            decl(&transitive, 3, "Specialized"),
            decl(&broken, 1, "Recovered"),
            decl(&loose, 2, "Recovered"),
        ])
    );
    assert!(!engine.state.disk_index.contains_key(&path_key(&mismatch)));
    assert_eq!(query(&mut engine, &api, 2), [decl(&mismatch, 2, "Noise")]);
}

#[test]
fn chooses_the_rarest_required_shape_and_checks_the_complete_signature() {
    let project = TestProject::new();
    let api = project.write(
        "api/api.go",
        "package api\ntype Contract interface { Read() string; Write(a, b int, rest ...string) (first, second bool) }\n",
    );
    let matching = project.write(
        "works/recv.go",
        "package works\ntype Receiver struct{}\nfunc (Receiver) Read() string { return \"\" }\nfunc (Receiver) Write(a, b int, rest ...string) (first, second bool) { return }\n",
    );
    let non_variadic = project.write(
        "slice/recv.go",
        "package slice\ntype Receiver struct{}\nfunc (Receiver) Read() string { return \"\" }\nfunc (Receiver) Write(a, b int, rest []string) (first, second bool) { return }\n",
    );
    let wrong_types = project.write(
        "wide/recv.go",
        "package wide\ntype Receiver struct{}\nfunc (Receiver) Read() string { return \"\" }\nfunc (Receiver) Write(a, b int64, rest ...string) (first, second bool) { return }\n",
    );
    let packages = [
        package(api.parent().unwrap(), "api", "api", &["api.go"], &[]),
        package(
            matching.parent().unwrap(),
            "works",
            "works",
            &["recv.go"],
            &[],
        ),
        package(
            non_variadic.parent().unwrap(),
            "slice",
            "slice",
            &["recv.go"],
            &[],
        ),
        package(
            wrong_types.parent().unwrap(),
            "wide",
            "wide",
            &["recv.go"],
            &[],
        ),
    ];
    let mut engine = Engine::new(project.root.clone());
    install(&mut engine, &project, &packages);
    assert_eq!(
        query(&mut engine, &api, 1),
        [decl(&matching, 1, "Receiver")]
    );
    assert!(
        !engine
            .state
            .disk_index
            .contains_key(&path_key(&non_variadic))
    );
}

#[test]
fn finds_overlay_receivers_and_new_embeddings_then_restores_disk_results_on_close() {
    let project = TestProject::new();
    let api = project.write("api/api.go", CONTRACT);
    let disk = "package recv\ntype Item struct{}\nfunc (Item) Read([]byte) (int, error) { return 0, nil }\n";
    let receiver = project.write("recv/item.go", disk);
    let draft_dir = project.write("draft/seed.go", "package draft\n");
    let draft = draft_dir.with_file_name("overlay.go");
    let mut engine = Engine::new(project.root.clone());
    install(
        &mut engine,
        &project,
        &[
            package(api.parent().unwrap(), "api", "api", &["api.go"], &[]),
            package(
                receiver.parent().unwrap(),
                "recv",
                "recv",
                &["item.go"],
                &[],
            ),
            package(draft.parent().unwrap(), "draft", "draft", &["seed.go"], &[]),
        ],
    );
    assert!(query(&mut engine, &api, 1).is_empty());
    engine.open(receiver.clone(), disk.into(), 1).unwrap();
    engine
        .edit(
            &receiver,
            &[TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text:
                    "package recv\ntype Item struct{}\nfunc (Item) Read() string { return \"\" }\n"
                        .into(),
            }],
            2,
        )
        .unwrap();
    assert_eq!(query(&mut engine, &api, 1), [decl(&receiver, 1, "Item")]);
    engine
        .open(
            draft.clone(),
            "package draft\nimport \"recv\"\ntype Promoted struct { recv.Item }\n".into(),
            1,
        )
        .unwrap();
    assert_eq!(
        query(&mut engine, &api, 1),
        [decl(&draft, 2, "Promoted"), decl(&receiver, 1, "Item")]
    );
    engine.close(&receiver);
    assert!(query(&mut engine, &api, 1).is_empty());
    assert_eq!(
        query(&mut engine, &api, 2),
        [decl(&draft, 2, "Promoted"), decl(&receiver, 1, "Item")]
    );
    engine.close(&draft);
    assert_eq!(query(&mut engine, &api, 2), [decl(&receiver, 1, "Item")]);
}

#[test]
fn cancelled_forward_search_recovers_after_reinstall_and_invalidates_shared_test_views() {
    let project = TestProject::new();
    let api = project.write("api/api.go", CONTRACT);
    let production = project.write(
        "recv/item.go",
        "package recv\ntype Item struct{}\nfunc (Item) Read() string { return \"\" }\n",
    );
    let test = project.write(
        "recv/item_test.go",
        "package recv\ntype TestReader struct{}\nfunc (TestReader) Read() string { return \"\" }\n",
    );
    let dir = production.parent().unwrap();
    let extra_files: Vec<_> = (0..34).map(|index| format!("extra{index}.go")).collect();
    for file in &extra_files {
        project.write(&format!("recv/{file}"), "package recv\n");
    }
    let mut normal_files: Vec<_> = extra_files.iter().map(String::as_str).collect();
    normal_files.push("item.go");
    let mut packages = vec![
        package(api.parent().unwrap(), "api", "api", &["api.go"], &[]),
        package(dir, "recv", "recv", &normal_files, &[]),
    ];
    let mut engine = Engine::new(project.root.clone());
    install(&mut engine, &project, &packages);
    let QueryProgress::Searching(mut search) =
        engine.implementations(&api, Position::new(1, 6)).unwrap()
    else {
        panic!("expected a cancellable cold search");
    };
    assert!(!search.advance(&mut engine).unwrap());
    drop(search);

    engine.file_changed(&test, FileChangeType::CREATED);
    assert!(matches!(
        engine.implementations(&api, Position::new(1, 6)).unwrap(),
        QueryProgress::Pending(_)
    ));
    normal_files.push("item_test.go");
    let mut variant = package(dir, "recv [recv.test]", "recv", &normal_files, &[]);
    variant["ForTest"] = json!("recv");
    packages.push(variant);
    install(&mut engine, &project, &packages);
    assert_eq!(
        query(&mut engine, &api, 1),
        [decl(&production, 1, "Item"), decl(&test, 1, "TestReader")]
    );

    project.write(
        "recv/item.go",
        "package recv\ntype Item struct{}\nfunc (Item) Read([]byte) (int, error) { return 0, nil }\n",
    );
    engine.file_changed(&production, FileChangeType::CHANGED);
    assert_eq!(query(&mut engine, &api, 1), [decl(&test, 1, "TestReader")]);
    assert_eq!(query(&mut engine, &api, 2), [decl(&production, 1, "Item")]);
}

#[test]
fn reverse_embedding_edges_resolve_equal_import_paths_in_their_own_build_groups() {
    let project = TestProject::new();
    let folders = ["first", "second"].map(|folder| project.root.join(folder));
    for folder in ["first", "second"] {
        project.write(
            &format!("{folder}/go.mod"),
            "module example.test/same\n\ngo 1.22\n",
        );
        project.write(
            &format!("{folder}/holder/holder.go"),
            "package holder\nimport \"example.test/same/dependency\"\ntype Holder struct { dep.Item }\n",
        );
    }
    let apis = [
        project.write("first/api/api.go", CONTRACT),
        project.write("second/api/api.go", CONTRACT),
    ];
    let first = project.write(
        "first/dependency/item.go",
        "package dep\ntype Item struct{}\nfunc (Item) Read() string { return \"\" }\n",
    );
    let second = project.write(
        "second/dependency/item.go",
        "package dep\ntype Item struct{}\nfunc (Item) Read([]byte) (int, error) { return 0, nil }\n",
    );
    let workspace = Workspace::load_roots(&folders, true).unwrap();
    assert_ne!(
        workspace.package_of_file(&first).unwrap().id(),
        workspace.package_of_file(&second).unwrap().id(),
    );
    let mut engine = Engine::with_roots(folders.to_vec());
    assert!(engine.install_workspace(engine.workspace_load(), workspace));
    for (index, dependency) in [&first, &second].into_iter().enumerate() {
        let holder = folders[index].join("holder/holder.go");
        assert_eq!(
            query(&mut engine, &apis[index], index as u32 + 1),
            sorted(vec![
                decl(dependency, 1, "Item"),
                decl(&holder, 2, "Holder")
            ]),
        );
        assert!(query(&mut engine, &apis[index], 2 - index as u32).is_empty());
    }
}

#[test]
fn exact_search_uses_the_source_version_already_read_by_the_probe() {
    let project = TestProject::new();
    let api = project.write("api/api.go", CONTRACT);
    let implemented = project.write(
        "impls/reader.go",
        "package impls\ntype Reader struct{}\nfunc (Reader) Read() string { return \"\" }\n",
    );
    let packages = [
        package(&project.root.join("api"), "api", "api", &["api.go"], &[]),
        package(
            &project.root.join("impls"),
            "impls",
            "impls",
            &["reader.go"],
            &[],
        ),
    ];
    let mut engine = Engine::new(project.root.clone());
    install(&mut engine, &project, &packages);
    let _captured = engine
        .state
        .shared_disk
        .read(&implemented, None, None)
        .unwrap()
        .capture();

    let QueryProgress::Searching(mut search) =
        engine.implementations(&api, Position::new(1, 6)).unwrap()
    else {
        panic!("expected a cold search");
    };
    while search.package_filter.is_some() {
        assert!(!search.advance(&mut engine).unwrap());
    }
    assert!(
        !engine
            .state
            .disk_index
            .contains_key(&path_key(&implemented))
    );

    // A change without a watcher notification must not mix two versions
    // between candidate discovery and exact matching.
    project.write(
        "impls/reader.go",
        "package impls\ntype Reader struct{}\nfunc (Reader) Read([]byte) (int, error) { return 0, nil }\n",
    );
    while !search.advance(&mut engine).unwrap() {}
    let matches = search.finish();
    assert_eq!(matches.len(), 1);
    assert_eq!(
        (path_key(&matches[0].0), matches[0].1),
        decl(&implemented, 1, "Reader")
    );

    engine.file_changed(&implemented, FileChangeType::CHANGED);
    install(&mut engine, &project, &packages);
    assert!(query(&mut engine, &api, 1).is_empty());
}

#[test]
fn reinstated_package_uses_current_disk_contents_without_a_watch_event() {
    let project = TestProject::new();
    let api = project.write("api/api.go", CONTRACT);
    let implementation = project.write(
        "impls/reader.go",
        "package impls\ntype Reader struct{}\nfunc (Reader) Read() string { return \"\" }\n",
    );
    let packages = [
        package(&project.root.join("api"), "api", "api", &["api.go"], &[]),
        package(
            &project.root.join("impls"),
            "impls",
            "impls",
            &["reader.go"],
            &[],
        ),
    ];
    let mut engine = Engine::new(project.root.clone());
    install(&mut engine, &project, &packages);
    assert_eq!(
        query(&mut engine, &api, 1),
        [decl(&implementation, 1, "Reader")]
    );

    install(&mut engine, &project, &packages[..1]);
    project.write(
        "impls/reader.go",
        "package impls\ntype Replacement struct{}\nfunc (Replacement) Read() string { return \"\" }\n",
    );
    install(&mut engine, &project, &packages);
    assert_eq!(
        query(&mut engine, &api, 1),
        [decl(&implementation, 1, "Replacement")]
    );
}

#[test]
fn shared_interface_declaration_searches_all_of_its_build_groups() {
    let project = TestProject::new();
    project.write("api/go.mod", "module example.test/api\n\ngo 1.22\n");
    let contract = project.write("api/api.go", CONTRACT);
    let mut implementations = Vec::new();
    for folder in ["first", "second"] {
        project.write(
            &format!("{folder}/go.mod"),
            &format!(
                "module example.test/{folder}\n\ngo 1.22\n\nrequire example.test/api v0.0.0\nreplace example.test/api => ../api\n",
            ),
        );
        let path = project.write(
            &format!("{folder}/reader.go"),
            &format!(
                "package {folder}\nimport _ \"example.test/api\"\ntype Reader struct{{}}\nfunc (Reader) Read() string {{ return \"\" }}\n",
            ),
        );
        implementations.push(decl(&path, 2, "Reader"));
    }
    let folders = ["api", "first", "second"].map(|name| project.root.join(name));
    let workspace = Workspace::load_roots(&folders, true).unwrap();
    let mut engine = Engine::with_roots(folders.to_vec());
    assert!(engine.install_workspace(engine.workspace_load(), workspace));

    assert_eq!(query(&mut engine, &contract, 1), sorted(implementations));
}

#[test]
fn implementations_expand_deep_generic_diamonds_once_per_instance() {
    use std::fmt::Write;

    let project = TestProject::new();
    let mut text = String::from(concat!(
        "package sample\n",
        "type Left0[T any] interface { Run(T) }\n",
        "type Right0[T any] interface { Left0[T] }\n",
        "type Subject interface { Left29[[]int]; Seal() }\n",
        "type Match struct{}\n",
        "func (Match) Run([]int) {}\n",
        "func (Match) Seal() {}\n",
        "type WrongSignature struct{}\n",
        "func (WrongSignature) Run([]string) {}\n",
        "func (WrongSignature) Seal() {}\n",
        "type Partial struct{}\n",
        "func (Partial) Run([]int) {}\n",
    ));
    for layer in 1..=29 {
        let base = layer - 1;
        for arm in ["Left", "Right"] {
            writeln!(
                text,
                "type {arm}{layer}[T any] interface {{ Left{base}[T]; Right{base}[T] }}"
            )
            .unwrap();
        }
    }
    let file = project.write("sample.go", &text);
    let mut engine = Engine::new(project.root.clone());
    install(
        &mut engine,
        &project,
        &[package(
            &project.root,
            "sample",
            "sample",
            &["sample.go"],
            &[],
        )],
    );
    assert_eq!(query(&mut engine, &file, 3), [decl(&file, 4, "Match")]);
    assert_eq!(
        query_at(
            &mut engine,
            &file,
            token(&file, &text, 3, "Seal", "(").1.start
        ),
        [token(&file, &text, 6, "Seal", "(")],
    );
}
