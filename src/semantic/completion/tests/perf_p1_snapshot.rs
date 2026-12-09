use super::*;

const MATCHING_METHOD: &str = "package sample\nfunc (Embedded[T]) Match(T) {}\n";
const WRONG_METHOD: &str = "package sample\nfunc (Embedded[T]) Match(string) {}\n";
const MATCHING_ALIAS: &str = "package sample\ntype Choice = Wrapper[int]\n";
const WRONG_ALIAS: &str = "package sample\ntype Choice = Wrapper[string]\n";

struct Fixture {
    project: TestProject,
    lsp: LspSession,
    position: Position,
}

impl Fixture {
    fn new() -> Self {
        let project = TestProject::new();
        let (source, position) = marked(concat!(
            "package sample\n",
            "type Matcher interface { Match(int) }\n",
            "type Embedded[T any] struct{}\n",
            "type Wrapper[T any] struct{ Embedded[T] }\n",
            "type Bad struct{}\n",
            "var CandidateA Bad\n",
            "var CandidateZ Choice\n",
            "var _ Matcher = Candidate¦\n",
        ));
        let path = project.write("sample.go", &source);
        project.write("methods.go", MATCHING_METHOD);
        project.write("choice.go", MATCHING_ALIAS);
        let mut lsp = LspSession::new(&path, feature_caps(&["documentation"], false));
        lsp.open(&source);
        install(
            &mut lsp.running().engine,
            project.workspace(&["sample.go", "choice.go", "methods.go"], false),
            false,
        );
        Self {
            project,
            lsp,
            position,
        }
    }

    fn complete(&mut self, id: i32, implements: bool) -> Vec<CompletionItem> {
        self.lsp.complete(id, self.position);
        let items = self.lsp.complete_results(id);
        let expected = if implements {
            ["CandidateZ", "CandidateA"]
        } else {
            ["CandidateA", "CandidateZ"]
        };
        assert_eq!(labels(&items), expected);
        assert!(items[0].sort_text < items[1].sort_text);
        items
    }

    fn replace_disk(&mut self, name: &str, source: &str) {
        let path = self.project.write(name, source);
        self.lsp
            .running()
            .engine
            .watched_files_changed(&[(path, lsp_types::FileChangeType::CHANGED)]);
    }
}

#[test]
fn completion_expected_methods_cancel_during_embedding_and_use_latest_snapshot() {
    let mut fixture = Fixture::new();
    fixture.complete(1, true);

    let (entered, started) = crossbeam_channel::bounded(1);
    let (release, blocked) = crossbeam_channel::bounded(1);
    fixture
        .lsp
        .running()
        .engine
        .set_completion_hook(Some(Arc::new(move |_, phase, cancelled| {
            if phase == "expected_weight_methods" {
                entered.send(()).unwrap();
                blocked.recv_timeout(Duration::from_secs(10)).unwrap();
                assert!(cancelled.load(Ordering::Relaxed));
            }
        })));
    fixture.lsp.complete(2, fixture.position);
    fixture.lsp.start_completion_step();
    started.recv_timeout(Duration::from_secs(10)).unwrap();
    fixture.lsp.notify("$/cancelRequest", json!({"id": 2}));
    fixture.lsp.error(2, -32800);

    let other = fixture.project.root.join("methods.go");
    fixture
        .lsp
        .running()
        .engine
        .open(other, WRONG_METHOD.into(), 1)
        .unwrap();
    release.send(()).unwrap();
    fixture.lsp.step_completion();
    fixture.lsp.session.assert_no_messages();
    fixture.lsp.running().engine.set_completion_hook(None);

    let newest = fixture.complete(3, false);
    assert_eq!(fixture.complete(4, false), newest);
}

#[test]
fn completion_expected_methods_and_aliases_refresh_after_cross_file_edits() {
    let mut fixture = Fixture::new();
    // Record file selection before making declaration-only disk edits.
    for (name, source) in [
        ("methods.go", MATCHING_METHOD),
        ("choice.go", MATCHING_ALIAS),
    ] {
        let path = fixture.project.root.join(name);
        let engine = &mut fixture.lsp.running().engine;
        engine.open(path.clone(), source.into(), 1).unwrap();
        engine.close(&path);
    }
    let baseline = fixture.complete(1, true);
    assert_eq!(fixture.complete(2, true), baseline);

    fixture.replace_disk("methods.go", WRONG_METHOD);
    let wrong_method = fixture.complete(3, false);
    fixture.replace_disk("methods.go", MATCHING_METHOD);
    assert_eq!(fixture.complete(4, true), baseline);

    fixture.replace_disk("choice.go", WRONG_ALIAS);
    assert_eq!(fixture.complete(5, false), wrong_method);
    fixture.replace_disk("choice.go", MATCHING_ALIAS);
    assert_eq!(fixture.complete(6, true), baseline);
}
