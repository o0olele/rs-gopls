use serde_json::json;

use super::*;
use crate::test_support::TestProject;
use crate::workspace::Workspace;

const BUILTIN: &str = "package builtin\ntype error interface {\n\tError() string\n}\nfunc Error() string { return \"\" }\n";

fn location(file: &Path, text: &str, line: usize, name: &str) -> Location {
    let line_text = text.lines().nth(line).unwrap();
    let start = line_text[..line_text.find(name).unwrap()]
        .encode_utf16()
        .count() as u32;
    let end = start + name.encode_utf16().count() as u32;
    (
        path_key(file),
        Range::new(
            Position::new(line as u32, start),
            Position::new(line as u32, end),
        ),
    )
}

fn finish(
    engine: &mut Engine,
    progress: QueryProgress<Vec<Location>, ImplementationSearch>,
) -> Vec<Location> {
    let mut matches = match progress {
        QueryProgress::Ready(matches) => matches,
        QueryProgress::Searching(mut search) => {
            while !search.advance(engine).unwrap() {}
            search.finish()
        }
        QueryProgress::Pending(_) => panic!("expected installed workspace"),
    };
    for (file, _) in &mut matches {
        *file = path_key(file);
    }
    matches
}

fn query(engine: &mut Engine, origin: &Location) -> Vec<Location> {
    let progress = engine.implementations(&origin.0, origin.1.start).unwrap();
    finish(engine, progress)
}

#[test]
fn incomplete_implementation_is_not_cached_after_a_candidate_becomes_readable() {
    use std::time::{Duration, Instant};

    let project = TestProject::new();
    let api = "package api\ntype I interface { Run() }\n";
    let direct = "package impls\ntype T struct{}\nfunc (T) Run() {}\n";
    let restored = "package late\ntype R struct{}\nfunc (R) Run() {}\n";
    let contract = project.write("api/contract.go", api);
    let existing = project.write("impls/direct.go", direct);
    let unavailable = project.write("late/recover.go", "package late\n");
    std::fs::write(&unavailable, b"package late\n\xff").unwrap();
    let listing = [
        json!({"Dir": contract.parent().unwrap(), "ImportPath": "api", "Name": "api", "GoFiles": ["contract.go"]}),
        json!({"Dir": existing.parent().unwrap(), "ImportPath": "impls", "Name": "impls", "GoFiles": ["direct.go"]}),
        json!({"Dir": unavailable.parent().unwrap(), "ImportPath": "late", "Name": "late", "GoFiles": ["recover.go"]}),
    ].map(|package| package.to_string()).join("\n");
    let workspace =
        Workspace::from_test_listing(std::slice::from_ref(&project.root), &listing, true);
    let mut engine = Engine::new(project.root.clone());
    assert!(engine.install_workspace(engine.workspace_load(), workspace));
    let position = location(&contract, api, 1, "Run").1.start;
    let find = |engine: &mut Engine| {
        let QueryProgress::Searching(mut request) =
            engine.implementation_request(&contract, position).unwrap()
        else {
            panic!("expected an uncached implementation query");
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            assert!(Instant::now() < deadline, "implementation did not finish");
            if request.ready(engine) {
                if request.advance(engine).unwrap() {
                    return request
                        .finish()
                        .into_iter()
                        .map(|(file, range)| (path_key(&file), range))
                        .collect::<Vec<_>>();
                }
            } else {
                engine
                    .implementation_wake()
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap();
            }
        }
    };
    let existing = location(&existing, direct, 2, "Run");
    assert_eq!(find(&mut engine), vec![existing.clone()]);
    assert!(engine.implementation_cache.results.is_empty());
    project.write("late/recover.go", restored);
    let matches = find(&mut engine);
    assert_eq!(
        matches,
        vec![existing, location(&unavailable, restored, 2, "Run")]
    );
    assert!(!engine.implementation_cache.results.is_empty());
}

#[test]
fn builtin_error_method_uses_postings_in_each_loaded_build_group() {
    let project = TestProject::new();
    let sdk = TestProject::new();
    let builtin = sdk.write("src/builtin/builtin.go", BUILTIN);
    let decoy = project.write("unloaded/builtin.go", BUILTIN);
    project.write("one/go.mod", "module example.test/one\n\ngo 1.22\n");
    project.write("two/go.mod", "module example.test/two\n\ngo 1.22\n");
    let first = concat!(
        "package one\n",
        "type Direct struct{}\n",
        "func (Direct) Error() string { return \"\" }\n",
        "type Duplicate = Direct\n",
        "type Alias = error\n",
        "type Wrapped interface { error }\n",
        "type Promoted struct { error }\n",
        "type DifferentResult string\n",
        "type Wrong struct{}\n",
        "func (Wrong) Error() DifferentResult { return \"\" }\n",
    );
    let second = concat!(
        "package two\n",
        "type Pointer struct{}\n",
        "func (*Pointer) Error() string { return \"\" }\n",
        "type Redeclared interface { Error() string }\n",
    );
    let one = project.write("one/one.go", first);
    let two = project.write("two/two.go", second);
    let roots = [project.root.join("one"), project.root.join("two")];
    let workspace = Workspace::load_roots(&roots, true).unwrap();
    workspace.remember_builtin_source(builtin.clone());
    assert!(workspace.package_of_file(&builtin).is_none());
    assert_ne!(
        workspace.group_for_path(&one),
        workspace.group_for_path(&two)
    );
    let mut engine = Engine::with_roots(roots.to_vec());
    assert!(engine.install_workspace(engine.workspace_load(), workspace));

    let method = location(&builtin, BUILTIN, 2, "Error");
    let QueryProgress::Searching(mut search) =
        engine.implementations(&builtin, method.1.start).unwrap()
    else {
        panic!("expected an indexed search for the SDK method");
    };
    assert!(matches!(
        search.package_filter.as_ref().map(|filter| &filter.key),
        Some(PackageProbeKey::Implementations(shapes))
            if shapes.len() == 1 && shapes[0].name == "Error"
    ));
    while !search.advance(&mut engine).unwrap() {}
    let stats = search.read.stats();
    assert!(stats.indexed_package_lookups > 0);
    assert_eq!(stats.package_linear_fallbacks, 0);
    assert_eq!(
        search
            .finish()
            .into_iter()
            .map(|(path, range)| (path_key(&path), range))
            .collect::<Vec<_>>(),
        [
            location(&one, first, 2, "Error"),
            location(&two, second, 2, "Error"),
            location(&two, second, 3, "Error"),
        ]
    );
    assert!(query(&mut engine, &location(&builtin, BUILTIN, 4, "Error")).is_empty());
    assert!(query(&mut engine, &location(&decoy, BUILTIN, 2, "Error")).is_empty());
}

#[test]
fn interface_embedding_error_requires_the_whole_contract() {
    let project = TestProject::new();
    let sdk = TestProject::new();
    let builtin = sdk.write("src/builtin/builtin.go", BUILTIN);
    let text = concat!(
        "package sample\n",
        "type Contract interface { error; Reset() }\n",
        "type Direct struct{}\n",
        "func (Direct) Error() string { return \"\" }\n",
        "func (Direct) Reset() {}\n",
        "type Promoted struct { error }\n",
        "func (Promoted) Reset() {}\n",
        "type ResetOnly struct{}\n",
        "func (ResetOnly) Reset() {}\n",
        "type Wrong struct{}\n",
        "func (Wrong) Error() int { return 0 }\n",
        "func (Wrong) Reset() {}\n",
        "type ErrorOnly struct { error }\n",
    );
    let file = project.write("sample.go", text);
    let workspace = project.workspace(&["sample.go"], true);
    workspace.remember_builtin_source(builtin);
    let mut engine = Engine::new(project.root.clone());
    assert!(engine.install_workspace(engine.workspace_load(), workspace));

    assert_eq!(
        query(&mut engine, &location(&file, text, 1, "Contract")),
        [
            location(&file, text, 2, "Direct"),
            location(&file, text, 5, "Promoted")
        ]
    );
}

#[test]
fn promoted_error_from_structs_keeps_the_sdk_location_and_respects_shadowing() {
    let project = TestProject::new();
    let sdk = TestProject::new();
    let builtin = sdk.write("src/builtin/builtin.go", BUILTIN);
    let text = concat!(
        "package sample\n",
        "type Contract interface { Error() string }\n",
        "type Promoted struct { error }\n",
        "type Nested struct { Promoted }\n",
        "type Blocked struct { error; Error string }\n",
        "type PointerAlias = *error\n",
        "type ValueAlias = error\n",
    );
    let file = project.write("sample.go", text);
    let shadow = project.write(
        "shadow/shadow.go",
        "package shadow\ntype error interface { Other() }\ntype Shadowed struct { error }\n",
    );
    let listing = [
        json!({"Dir": project.root, "ImportPath": "sample", "Name": "sample", "GoFiles": ["sample.go"]}),
        json!({"Dir": shadow.parent().unwrap(), "ImportPath": "shadow", "Name": "shadow", "GoFiles": ["shadow.go"]}),
    ].map(|package| package.to_string()).join("\n");
    let workspace =
        Workspace::from_test_listing(std::slice::from_ref(&project.root), &listing, true);
    workspace.remember_builtin_source(builtin.clone());
    let mut engine = Engine::new(project.root.clone());
    assert!(engine.install_workspace(engine.workspace_load(), workspace));

    assert_eq!(
        query(&mut engine, &location(&file, text, 1, "Contract")),
        [
            location(&file, text, 2, "Promoted"),
            location(&file, text, 3, "Nested"),
            location(&file, text, 6, "ValueAlias"),
        ]
    );
    assert_eq!(
        query(&mut engine, &location(&file, text, 1, "Error")),
        [location(&builtin, BUILTIN, 2, "Error")]
    );
}
