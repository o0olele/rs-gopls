use std::sync::Arc;

use lsp_types::request::{GotoTypeDefinition, TypeHierarchyPrepare, TypeHierarchySubtypes};

use super::*;
use crate::semantic::{CacheEvent, DefinitionKind};

fn install(session: &mut Session, project: &TestProject, files: &[&str]) {
    let engine = &mut session.running().engine;
    let load = engine.workspace_load();
    assert!(engine.install_workspace(load, project.workspace(files, load.include_tests)));
}

fn install_test_view(
    session: &mut Session,
    project: &TestProject,
    files: &[&str],
) -> WorkspaceLoad {
    let load = WorkspaceLoad {
        include_tests: true,
        ..session.running().engine.workspace_load()
    };
    session.deliver(load, Ok(project.workspace(files, true)));
    load
}

fn block_load(
    session: &mut Session,
    path: &Path,
    wait_for: CacheEvent,
) -> (Receiver<()>, Sender<()>, Receiver<thread::ThreadId>) {
    let key = path_key(path);
    let (entered, started) = crossbeam_channel::bounded(1);
    let (release, blocked) = crossbeam_channel::bounded(1);
    let (worker, producer) = crossbeam_channel::bounded(1);
    session
        .running()
        .engine
        .set_shared_disk_hook(Some(Arc::new(move |path, event| {
            if path == key && event == wait_for {
                let _ = worker.try_send(thread::current().id());
                let _ = entered.try_send(());
                let _ = blocked.recv_timeout(Duration::from_secs(5));
            }
        })));
    (started, release, producer)
}

fn wait_for_load(session: &mut Session, started: &Receiver<()>) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while started.try_recv().is_err() {
        assert!(Instant::now() < deadline, "cold source load did not start");
        session.step();
        thread::yield_now();
    }
}

fn submit_counted_definition(session: &mut Session, id: i32, origin: &Path) -> Rc<Cell<usize>> {
    struct CountedDefinition {
        origin: PathBuf,
        runs: Rc<Cell<usize>>,
        memo: QueryReadMemo,
    }

    impl DeferredQuery for CountedDefinition {
        fn run(&self, engine: &mut Engine) -> Result<RequestProgress> {
            self.runs.set(self.runs.get() + 1);
            let QueryProgress::Ready(location) = engine.definition_foreground(
                &self.origin,
                Position::new(1, 10),
                DefinitionKind::Declaration,
                &self.memo,
            )?
            else {
                panic!("expected the definition result from the installed workspace");
            };
            Ok(QueryProgress::Ready(Ok(json!(location.map(
                |(path, range)| { json!({"uri": path_uri(&path).unwrap(), "range": range}) }
            )))))
        }

        fn document_path(&self) -> Option<&Path> {
            Some(&self.origin)
        }

        fn read_memo(&self) -> Option<&QueryReadMemo> {
            Some(&self.memo)
        }
    }

    let runs = Rc::new(Cell::new(0));
    let State::Running(running) = &mut session.state else {
        panic!("expected a running session");
    };
    running
        .scheduler
        .submit(
            &mut running.engine,
            &session.server,
            id.into(),
            CountedDefinition {
                origin: origin.to_owned(),
                runs: runs.clone(),
                memo: QueryReadMemo::default(),
            },
        )
        .unwrap();
    runs
}

#[test]
fn cold_package_replays_once_per_declaration_window() {
    let project = TestProject::new();
    let origin_text = "package sample\nvar Use = Target\n";
    let origin = project.write("a.go", origin_text);
    let mut files = vec!["a.go".to_owned()];
    for index in 0..41 {
        let name = format!("cold{index:02}.go");
        let text = if index == 40 {
            "package sample\nvar /* 😀 */ Target int\n".to_owned()
        } else {
            format!("package sample\nvar Value{index:02} int\n")
        };
        project.write(&name, &text);
        files.push(name);
    }
    let mut session = Session::start(&project);
    session.open(&origin, origin_text);
    install(
        &mut session,
        &project,
        &files.iter().map(String::as_str).collect::<Vec<_>>(),
    );

    let runs = submit_counted_definition(&mut session, 1, &origin);
    session.finish_searches();
    assert_eq!(
        runs.get(),
        4,
        "initial query plus three windows for 41 cold files"
    );
    assert_eq!(
        session.reply(1).result,
        Some(json!({
            "uri": path_uri(&project.root.join("cold40.go")).unwrap(),
            "range": {"start": {"line": 1, "character": 13}, "end": {"line": 1, "character": 19}}
        }))
    );
    session.count(2);
}

#[test]
fn cold_declaration_batch_keeps_ordinal_order_and_shared_subscribers() {
    let project = TestProject::new();
    let origin_text = "package sample\nvar Use = Target\n";
    let origin = project.write("a.go", origin_text);
    let early = project.write("b.go", "package sample\nvar Target int\n");
    let late = project.write("c.go", "package sample\n\nvar Target string\n");
    std::fs::write(project.root.join("d.go"), [0xff]).unwrap();

    let mut session = Session::start(&project);
    session.open(&origin, origin_text);
    install(&mut session, &project, &["a.go", "b.go", "c.go", "d.go"]);
    let (head_start, head_started) = crossbeam_channel::bounded(1);
    let (release, blocked) = crossbeam_channel::bounded(1);
    let (tail_done, tail_completed) = crossbeam_channel::bounded(1);
    let early_key = path_key(&early);
    let late_key = path_key(&late);
    let head_reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let reads = head_reads.clone();
    session
        .running()
        .engine
        .set_shared_disk_hook(Some(Arc::new(move |path, event| {
            if path == early_key && event == CacheEvent::Read {
                reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let _ = head_start.try_send(());
                blocked
                    .recv_timeout(Duration::from_secs(5))
                    .expect("release first declaration");
            }
            if path == late_key && event == CacheEvent::ReadPublished {
                let _ = tail_done.try_send(());
            }
        })));

    let cancelled = submit_counted_definition(&mut session, 1, &origin);
    wait_for_load(&mut session, &head_started);
    let retained = submit_counted_definition(&mut session, 2, &origin);
    wait_for_load(&mut session, &tail_completed);
    session.count(1);
    assert_eq!(
        retained.get(),
        1,
        "later declarations cannot replay a request while the head waits"
    );
    session.cancel(1);
    session.cancel(1);
    assert_eq!(cancelled.get(), 1);
    session.error(
        1,
        ErrorCode::RequestCanceled,
        "the client cancelled the search",
    );

    release.send(()).unwrap();
    session.finish_searches();
    assert_eq!(retained.get(), 2);
    assert_eq!(head_reads.load(std::sync::atomic::Ordering::Relaxed), 1);
    assert_eq!(
        session.reply(2).result.as_ref().unwrap()["uri"],
        path_uri(&early).unwrap().as_str()
    );
    session.count(3);
}

#[test]
fn cold_declaration_batch_reports_an_error_before_a_later_match() {
    let project = TestProject::new();
    let text = "package sample\nvar Use = Target\n";
    let origin = project.write("a.go", text);
    std::fs::write(project.root.join("b.go"), [0xff]).unwrap();
    project.write("c.go", "package sample\nvar Target int\n");
    let mut session = Session::start(&project);
    session.open(&origin, text);
    install(&mut session, &project, &["a.go", "b.go", "c.go"]);

    let runs = submit_counted_definition(&mut session, 1, &origin);
    session.finish_searches();
    assert_eq!(runs.get(), 2);
    let error = session.reply(1).error.as_ref().unwrap();
    assert_eq!(error.code, ErrorCode::RequestFailed as i32);
    assert!(error.message.contains("b.go"), "{}", error.message);
    session.count(2);
}

#[test]
fn declaration_windows_are_discarded_after_overlay_or_graph_changes() {
    for change in ["origin", "suffix", "graph"] {
        let project = TestProject::new();
        let text = "package sample\nvar Use = Target\n";
        let origin = project.write("a.go", text);
        let head = project.write("b.go", "package sample\nvar Head int\n");
        let suffix = project.write("c.go", "package sample\nvar Target int\n");
        let files = ["a.go", "b.go", "c.go"];
        let mut session = Session::start(&project);
        session.open(&origin, text);
        install(&mut session, &project, &files);
        let (started, release, _) = block_load(&mut session, &head, CacheEvent::Read);

        let runs = submit_counted_definition(&mut session, 1, &origin);
        wait_for_load(&mut session, &started);
        match change {
            "graph" => install(&mut session, &project, &files),
            "origin" => session.edit(&origin, 2, "package sample\nvar Use = Replacement\n"),
            "suffix" => session.open(&suffix, "package sample\nvar Replacement int\n"),
            _ => unreachable!(),
        }
        release.send(()).unwrap();
        session.finish_searches();

        assert_eq!(
            runs.get(),
            if change == "suffix" { 2 } else { 1 },
            "{change}"
        );
        assert_eq!(
            session.reply(1).error.as_ref().unwrap().code,
            ErrorCode::ContentModified as i32
        );
        session.count(2);
    }
}

#[test]
fn cold_navigation_requests_produce_in_background_and_preserve_utf16_results() {
    for (method, block_origin, block_event) in [
        (GotoDefinition::METHOD, false, CacheEvent::Read),
        (GotoTypeDefinition::METHOD, true, CacheEvent::Read),
        (HoverRequest::METHOD, false, CacheEvent::Read),
        (HoverRequest::METHOD, false, CacheEvent::PresentationBuild),
        (HoverRequest::METHOD, false, CacheEvent::Parse),
    ] {
        let project = TestProject::new();
        let (text, dependency) = if block_event == CacheEvent::Parse {
            (
                "package sample\nfunc f() { _ = \"😀\"; _ = V }\n",
                "package sample\n// V describes an emoji 😀.\nvar V = value()\nfunc value() int { return 0 }\n",
            )
        } else {
            (
                "package sample\nfunc f() { _ = \"😀\"; _ = T{} }\n",
                "package sample\n// T describes an emoji 😀.\ntype T struct{}\n",
            )
        };
        let origin = project.write("a.go", text);
        let definition = project.write("b.go", dependency);
        let unrelated = project.write("other.go", "package sample\nvar Other int\n");

        let options = if method == GotoTypeDefinition::METHOD {
            DefinitionKind::Type
        } else {
            DefinitionKind::Declaration
        };
        let mut baseline = Session::start(&project);
        install(&mut baseline, &project, &["a.go", "b.go", "other.go"]);
        let engine = &mut baseline.running().engine;
        let caret = Position::new(1, 25);
        let expected = if method == HoverRequest::METHOD {
            let QueryProgress::Ready(value) = engine.hover(&origin, caret).unwrap() else {
                panic!("expected the baseline hover");
            };
            serde_json::to_value(value).unwrap()
        } else {
            let QueryProgress::Ready(value) = engine.definition(&origin, caret, options).unwrap()
            else {
                panic!("expected the baseline location");
            };
            let (path, range) = value.unwrap();
            assert_eq!(path, definition);
            assert_eq!(range.start, Position::new(2, 5));
            assert_eq!(range.end, Position::new(2, 6));
            json!({"uri": path_uri(&path).unwrap(), "range": range})
        };

        let mut session = Session::start(&project);
        if !block_origin {
            session.open(&origin, text);
        }
        session.open(&unrelated, "package sample\nvar Other int\n");
        install(&mut session, &project, &["a.go", "b.go", "other.go"]);
        let blocked = if block_origin { &origin } else { &definition };
        let (started, release, producer) = block_load(&mut session, blocked, block_event);
        session.request(1, method, position(&origin, caret.line, caret.character));
        session.expect_next(1);
        wait_for_load(&mut session, &started);
        assert_ne!(
            producer.try_recv().unwrap(),
            thread::current().id(),
            "the main loop must not produce a cold source artifact",
        );
        session.count(1);

        session.edit(&unrelated, 2, "package sample\nvar Edited int\n");
        session.request(2, GotoDefinition::METHOD, position(&unrelated, 1, 5));
        assert_eq!(
            session.reply(2).result.as_ref().unwrap()["range"]["end"]["character"],
            10,
        );
        session.collect();
        assert_eq!(
            session.replies.len(),
            2,
            "{method}, {block_event:?}: {:?}",
            session.replies.get(&1.into())
        );

        release.send(()).unwrap();
        session.finish_searches();
        assert_eq!(
            session.reply(1).result.as_ref().unwrap(),
            &expected,
            "{method}"
        );
        session.count(3);
    }
}

#[test]
fn idle_implementation_waits_for_pending_navigation_and_shared_wakes() {
    let project = TestProject::new();
    let cold = project.write("cold.go", "package sample\nvar Cold int\n");
    let mut session = Session::start(&project);
    install_test_view(&mut session, &project, &["cold.go"]);
    let running = session.running();
    assert!(running.scheduler.idle_implementation_ready(&running.engine));

    let (started, release, _) = block_load(&mut session, &cold, CacheEvent::Read);
    session.request(1, GotoDefinition::METHOD, position(&cold, 1, 5));
    wait_for_load(&mut session, &started);
    let running = session.running();
    for () in running.engine.shared_disk_wake().try_iter() {}
    assert!(running.scheduler.ready_search(&running.engine).is_none());
    assert!(!running.scheduler.idle_implementation_ready(&running.engine));

    session.request(2, WorkspaceSymbolRequest::METHOD, json!({"query": "Cold"}));
    session.request(3, GotoDefinition::METHOD, position(&cold, 1, 5));
    session.cancel(1);
    let running = session.running();
    assert_eq!(running.scheduler.searches.len(), 2);
    assert_eq!(running.scheduler.ready_search(&running.engine), Some(0));
    assert!(!running.scheduler.idle_implementation_ready(&running.engine));
    for () in running.engine.shared_disk_wake().try_iter() {}

    release.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while running.engine.shared_disk_wake().is_empty() {
        assert!(Instant::now() < deadline, "shared source did not wake");
        thread::yield_now();
    }
    assert_eq!(running.scheduler.ready_search(&running.engine), Some(1));

    session.cancel(3);
    let running = session.running();
    assert_eq!(running.scheduler.searches.len(), 1);
    assert!(!running.scheduler.idle_implementation_ready(&running.engine));
    for () in running.engine.shared_disk_wake().try_iter() {}
    assert!(running.scheduler.idle_implementation_ready(&running.engine));

    session.request(4, GotoDefinition::METHOD, position(&cold, 1, 5));
    session.finish_searches();
    assert_eq!(
        session.reply(4).result.as_ref().unwrap()["uri"],
        path_uri(&cold).unwrap().as_str()
    );
    session.count(5);
}

#[test]
fn interleaves_active_implementation_and_type_hierarchy_with_utf16_ranges() {
    let project = TestProject::new();
    let api_text = "package sample\ntype Contract interface { Render() }\n";
    let api = project.write("api.go", api_text);
    let concrete = project.write(
        "concrete.go",
        "package sample\ntype /* 😀 */ Concrete struct{}\nfunc (Concrete) Render() {}\n",
    );
    let mut session = Session::start(&project);
    session.open(&api, api_text);
    install_test_view(&mut session, &project, &["api.go", "concrete.go"]);

    let contract = position(&api, 1, 5);
    session.request(1, GotoImplementation::METHOD, contract.clone());
    session.request(2, TypeHierarchyPrepare::METHOD, contract.clone());
    let item = session.reply(2).result.as_ref().unwrap()[0].clone();
    assert_eq!(item["name"], "Contract");
    session.request(3, TypeHierarchySubtypes::METHOD, json!({ "item": item }));
    session.request(4, GotoImplementation::METHOD, contract);
    session.request(5, TypeHierarchySubtypes::METHOD, json!({ "item": item }));
    assert_eq!(session.scheduler().searches.len(), 4);
    session.expect_next(1);
    session.step();
    session.expect_next(3);
    session.step();

    for id in [4, 5] {
        session.cancel(id);
        session.cancel(id);
        session.error(
            id,
            ErrorCode::RequestCanceled,
            "the client cancelled the search",
        );
    }
    session.finish_searches();

    let range =
        json!({ "start": {"line": 1, "character": 14}, "end": {"line": 1, "character": 22} });
    let uri = path_uri(&concrete).unwrap();
    assert_eq!(
        session.reply(1).result,
        Some(json!([{ "uri": uri, "range": range }]))
    );
    let subtypes = session
        .reply(3)
        .result
        .as_ref()
        .unwrap()
        .as_array()
        .unwrap();
    assert_eq!(subtypes.len(), 1);
    assert_eq!(subtypes[0]["name"], "Concrete");
    assert_eq!(subtypes[0]["uri"], uri.as_str());
    assert_eq!(subtypes[0]["selectionRange"], range);
    session.count(6);
}

#[test]
fn replacing_the_graph_cancels_active_implementation_and_hierarchy_once() {
    let project = TestProject::new();
    let api_text = "package sample\ntype Contract interface { Render() }\n";
    let api = project.write("api.go", api_text);
    project.write(
        "old.go",
        "package sample\ntype Previous struct{}\nfunc (Previous) Render() {}\n",
    );
    let new = project.write(
        "new.go",
        "package sample\ntype Current struct{}\nfunc (Current) Render() {}\n",
    );
    let mut session = Session::start(&project);
    session.open(&api, api_text);
    let load = install_test_view(&mut session, &project, &["api.go", "old.go"]);
    let position = position(&api, 1, 5);
    session.request(1, TypeHierarchyPrepare::METHOD, position.clone());
    let item = session.reply(1).result.as_ref().unwrap()[0].clone();
    session.request(2, GotoImplementation::METHOD, position.clone());
    session.request(3, TypeHierarchySubtypes::METHOD, json!({ "item": item }));
    session.step();
    assert_eq!(session.scheduler().searches.len(), 2);

    assert_eq!(
        install_test_view(&mut session, &project, &["api.go", "new.go"]),
        load
    );
    session.finish_searches();
    for id in [2, 3] {
        session.error(id, ErrorCode::ContentModified, WORKSPACE_CHANGED);
        session.cancel(id);
    }
    session.count(4);

    session.request(4, GotoImplementation::METHOD, position);
    session.request(5, TypeHierarchySubtypes::METHOD, json!({ "item": item }));
    session.finish_searches();
    let expected = path_uri(&new).unwrap();
    for id in [4, 5] {
        let result = session
            .reply(id)
            .result
            .as_ref()
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0]["uri"], expected.as_str());
    }
    session.count(6);
}

#[test]
fn foreground_navigation_delivers_one_terminal_response_after_invalidation() {
    for action in [
        "cancel",
        "edit",
        "graph",
        "delete",
        "unreadable",
        "during parse",
        "watch epoch",
    ] {
        let project = TestProject::new();
        let path = project.write("cold.go", "package sample\nvar Cold int\n");
        let mut session = Session::start(&project);
        install(&mut session, &project, &["cold.go"]);
        let event = if action == "during parse" {
            CacheEvent::Parse
        } else {
            CacheEvent::Read
        };
        let (started, release, _) = block_load(&mut session, &path, event);
        session.request(1, GotoDefinition::METHOD, position(&path, 1, 5));
        wait_for_load(&mut session, &started);
        session.count(1);

        let code = match action {
            "cancel" => {
                session.cancel(1);
                ErrorCode::RequestCanceled
            }
            "edit" => {
                session.open(&path, "package sample\nvar Changed int\n");
                ErrorCode::ContentModified
            }
            "graph" => {
                let original = session.running().engine.workspace_load();
                install(&mut session, &project, &["cold.go"]);
                assert_eq!(session.running().engine.workspace_load(), original);
                ErrorCode::ContentModified
            }
            "delete" => {
                std::fs::remove_file(&path).unwrap();
                ErrorCode::RequestFailed
            }
            "unreadable" => {
                std::fs::write(&path, [0xFF, 0xFF, 0xFF]).unwrap();
                ErrorCode::RequestFailed
            }
            "during parse" => {
                std::fs::write(&path, "package sample\n// new content\nvar Changed int\n").unwrap();
                ErrorCode::ContentModified
            }
            "watch epoch" => {
                let other = project.write("other.go", "package sample\nvar Other int\n");
                session
                    .running()
                    .engine
                    .file_changed(&other, FileChangeType::CREATED);
                ErrorCode::ContentModified
            }
            _ => unreachable!(),
        };
        release.send(()).unwrap();
        session.finish_searches();
        let response = session.reply(1);
        let error = response.error.as_ref().unwrap();
        // A file replacement can also exhaust the loader's revision checks.
        assert!(
            error.code == code as i32
                || (matches!(action, "delete" | "unreadable")
                    && error.code == ErrorCode::ContentModified as i32),
            "{action}: {response:?}",
        );
        session.step();
        session.count(2);
    }
}

#[test]
fn navigation_waits_for_the_watched_change_before_using_warm_disk_syntax() {
    let project = TestProject::new();
    let path = project.write("cold.go", "package sample\nvar Name int\n");
    let mut session = Session::start(&project);
    install(&mut session, &project, &["cold.go"]);
    session.request(1, GotoDefinition::METHOD, position(&path, 1, 5));
    session.finish_searches();
    assert_eq!(
        session.reply(1).result.as_ref().unwrap()["range"]["start"]["line"],
        1
    );

    std::fs::write(&path, "package sample\n// moved\nvar Name int\n").unwrap();
    session.notify(
        DidChangeWatchedFiles::METHOD,
        json!({"changes": [{"uri": path_uri(&path).unwrap(), "type": FileChangeType::CHANGED}]}),
    );
    session.request(2, GotoDefinition::METHOD, position(&path, 2, 5));
    assert_eq!(session.scheduler().open_requests.len(), 1);
    session.step();
    session.count(2);
    session.flush_watches();
    session.finish_searches();
    assert_eq!(
        session.reply(2).result.as_ref().unwrap()["range"]["start"]["line"],
        2
    );
    session.count(3);
}
