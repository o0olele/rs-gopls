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
fn semantic_tokens_wait_for_a_shared_declaration_read_and_other_requests_still_finish() {
    let project = TestProject::new();
    let text = "package sample\nvar Use = Target\n";
    let origin = project.write("a.go", text);
    let dependency = project.write("dep.go", "package sample\nfunc Target() {}\n");
    let mut session = Session::start(&project);
    session.open(&origin, text);
    install(&mut session, &project, &["a.go", "dep.go"]);
    let (started, release, _) = block_load(&mut session, &dependency, CacheEvent::Read);
    submit_counted_definition(&mut session, 1, &origin);
    wait_for_load(&mut session, &started);
    let doc = json!({ "textDocument": { "uri": path_uri(&origin).unwrap() } });
    session.request(2, SemanticTokensFullRequest::METHOD, doc.clone());
    assert!(
        session.client.receiver.is_empty(),
        "the shared read must finish before replying"
    );
    session.request(3, FoldingRangeRequest::METHOD, doc);
    assert!(session.reply(3).result.is_some());
    release.send(()).unwrap();
    session.finish_searches();
    session.finish_semantic_tokens();
    assert!(session.reply(1).result.is_some());
    let tokens = &session.reply(2).result.as_ref().unwrap()["data"];
    assert!(
        tokens
            .as_array()
            .unwrap()
            .chunks_exact(5)
            .any(|token| token[2] == 6 && token[3] == 8)
    );
}

fn query_during_idle_test_view_install(
    method: &str,
    params: impl FnOnce(&Path) -> Value,
) -> (Value, PathBuf) {
    let project = TestProject::new();
    let text = "package sample\nvar Use = Target\n";
    let origin = project.write("a.go", text);
    let dep = project.write("dep.go", "package sample\nfunc Target() {}\n");
    let files = ["a.go", "dep.go"];
    let mut session = Session::with_prewarm(&project, "1");
    session.open(&origin, text);
    let production = session.running().engine.workspace_load();
    session.deliver(production, Ok(project.workspace(&files, false)));
    let (load, at) = session.scheduler().prewarm.unwrap();
    {
        let running = session.running();
        assert_eq!(
            running.scheduler.take_workspace_load(&running.engine, at),
            Some((load, TEST_VIEW_PREWARM))
        );
        running.scheduler.loading = Some(load);
        running.scheduler.workspace_job = Some(WorkspaceJob {
            cancel: CancelToken::default(),
            test_prewarm: Some(TestPrewarm::Background),
        });
    }
    let (started, release, _) = block_load(&mut session, &dep, CacheEvent::Read);
    session.request(1, method, params(&origin));
    wait_for_load(&mut session, &started);
    session.deliver(load, Ok(project.workspace(&files, true)));
    release.send(()).unwrap();
    session.finish_searches();
    session.finish_semantic_tokens();
    let reply = session.reply(1);
    assert!(
        reply.error.is_none(),
        "idle prewarming interrupted {method}: {reply:?}"
    );
    let result = reply.result.clone().unwrap();
    let running = session.running();
    let deferred = running
        .scheduler
        .take_deferred_test_view(&running.engine)
        .expect("install after the foreground reply");
    let State::Running(running) = &mut session.state else {
        unreachable!()
    };
    running.workspace_loaded(&session.server, deferred).unwrap();
    assert!(matches!(
        running.engine.snapshot().active_graph(true),
        QueryProgress::Ready(_)
    ));
    (result, dep)
}

#[test]
fn idle_test_view_install_does_not_invalidate_a_definition_read() {
    let (result, target) = query_during_idle_test_view_install(GotoDefinition::METHOD, |origin| {
        position(origin, 1, 10)
    });
    assert_eq!(
        result,
        json!({
            "uri": path_uri(&target).unwrap(),
            "range": {"start": {"line": 1, "character": 5}, "end": {"line": 1, "character": 11}}
        })
    );
}

#[test]
fn generic_method_expression_navigates_across_packages_in_utf16() {
    let project = TestProject::new();
    let text = concat!(
        "package sample\n",
        "import \"example.test/dep\"\n",
        "func use[P any]() { _ = \"😀\"; _ = (*dep.Pair[int, *P]).Get }\n",
    );
    let origin = project.write("use.go", text);
    let target = project.write(
        "dep/pair.go",
        concat!(
            "package dep\n",
            "type Pair[A, B any] struct{}\n",
            "func (*Pair[A, B]) /*😀*/ Get() B { panic(\"stub\") }\n",
        ),
    );
    let listing = format!(
        "{}\n{}",
        json!({"Dir": project.root, "ImportPath": "example.test/sample", "Name": "sample", "GoFiles": ["use.go"]}),
        json!({"Dir": target.parent(), "ImportPath": "example.test/dep", "Name": "dep", "GoFiles": ["pair.go"]}),
    );
    let mut session = Session::start(&project);
    session.open(&origin, text);
    let engine = &mut session.running().engine;
    let workspace =
        Workspace::from_test_listing(std::slice::from_ref(&project.root), &listing, false);
    assert!(engine.install_workspace(engine.workspace_load(), workspace));
    session.request(1, GotoDefinition::METHOD, position(&origin, 2, 55));
    session.finish_searches();
    assert_eq!(
        session.reply(1).result.as_ref().unwrap(),
        &json!({
            "uri": path_uri(&target).unwrap(),
            "range": {"start": {"line": 2, "character": 26}, "end": {"line": 2, "character": 29}}
        })
    );
}

#[test]
fn idle_test_view_install_does_not_invalidate_a_semantic_tokens_read() {
    let (result, _) = query_during_idle_test_view_install(
        SemanticTokensFullRequest::METHOD,
        |origin| json!({"textDocument": {"uri": path_uri(origin).unwrap()}}),
    );
    assert!(result["data"].is_array());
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
    let unreadable = project.root.join("b.go");
    std::fs::write(&unreadable, [0xff]).unwrap();
    project.write("c.go", "package sample\nvar Target int\n");
    let mut session = Session::start(&project);
    session.open(&origin, text);
    install(&mut session, &project, &["a.go", "b.go", "c.go"]);
    let (started, release, _) = block_load(&mut session, &unreadable, CacheEvent::Read);
    let runs = submit_counted_definition(&mut session, 1, &origin);
    wait_for_load(&mut session, &started);
    session.count(1);
    assert_eq!(runs.get(), 1);

    release.send(()).unwrap();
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
fn cold_receiver_index_does_not_block_cancellation_or_unrelated_definitions() {
    let project = TestProject::new();
    let mut text = String::from(concat!(
        "package sample\n",
        "type Box struct { Item int }\n",
        "func (b Box) Read() int { return b.Item }\n",
    ));
    let origin = project.write("large.go", &text);
    let other_text = "package sample\nvar Other int\n";
    let other = project.write("other.go", other_text);
    let mut session = Session::start(&project);
    session.open(&origin, &text);
    session.open(&other, other_text);

    // 打开大文件时解析线程会预建索引。通过一次编辑构造大文件的冷索引。
    for index in 0..10_000 {
        text.push_str(&format!(
            "var Value{index} int // generated declaration for this test\n"
        ));
    }
    session.edit(&origin, 2, &text);
    let (started, release, producer) =
        block_load(&mut session, &origin, CacheEvent::DeclarationBuild);
    let query = position(&origin, 2, 35);
    session.request(1, GotoDefinition::METHOD, query.clone());
    wait_for_load(&mut session, &started);
    assert_ne!(producer.try_recv().unwrap(), thread::current().id());
    session.request(2, GotoDefinition::METHOD, position(&other, 1, 5));
    assert_eq!(
        session.reply(2).result.as_ref().unwrap()["uri"],
        path_uri(&other).unwrap().as_str()
    );
    session.cancel(1);
    session.error(
        1,
        ErrorCode::RequestCanceled,
        "the client cancelled the search",
    );

    release.send(()).unwrap();
    session.request(3, GotoDefinition::METHOD, query);
    session.finish_searches();
    assert_eq!(
        session.reply(3).result,
        Some(json!({
            "uri": path_uri(&origin).unwrap(),
            "range": {"start": {"line": 1, "character": 18}, "end": {"line": 1, "character": 22}}
        }))
    );
    session.count(4);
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
    assert_eq!(session.scheduler().searches.len(), 3);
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
fn empty_interface_implementation_does_not_wait_for_workspace_postings() {
    let project = TestProject::new();
    let source = "package sample\ntype Empty interface{}\n";
    let api = project.write("api.go", source);
    let mut session = Session::start(&project);
    session.open(&api, source);
    install_test_view(&mut session, &project, &["api.go"]);
    assert!(session.running().engine.implementation_index_ready());

    session.request(1, GotoImplementation::METHOD, position(&api, 1, 5));
    session.finish_searches();

    assert_eq!(session.reply(1).result, Some(json!([])));
    assert!(session.running().engine.implementation_index_ready());
    session.count(2);
}

#[test]
fn hover_and_follower_survive_cancelling_a_running_implementation_leader() {
    let project = TestProject::new();
    let api_text = "package api\ntype Contract interface { Render() }\n";
    let api = project.write("api/api.go", api_text);
    let concrete = project.write(
        "concrete/concrete.go",
        "package concrete\ntype Concrete struct{}\nfunc (Concrete) Render() {}\n",
    );
    let listing = [
        json!({
            "Dir": api.parent().unwrap(), "ImportPath": "example.test/api",
            "Name": "api", "GoFiles": ["api.go"],
        }),
        json!({
            "Dir": concrete.parent().unwrap(), "ImportPath": "example.test/concrete",
            "Name": "concrete", "GoFiles": ["concrete.go"],
        }),
    ]
    .map(|entry| entry.to_string())
    .join("\n");
    let mut session = Session::start(&project);
    session.open(&api, api_text);
    let load = WorkspaceLoad {
        include_tests: true,
        ..session.running().engine.workspace_load()
    };
    session.deliver(
        load,
        Ok(Workspace::from_test_listing(
            std::slice::from_ref(&project.root),
            &listing,
            true,
        )),
    );
    let (started, release, producer) =
        block_load(&mut session, &concrete, CacheEvent::DeclarationBuild);
    let method = position(&api, 1, 26);
    session.request(1, GotoImplementation::METHOD, method.clone());
    wait_for_load(&mut session, &started);
    assert_ne!(producer.try_recv().unwrap(), thread::current().id());
    session.request(2, GotoImplementation::METHOD, method);
    assert_eq!(session.scheduler().searches.len(), 1);
    session.cancel(1);
    session.error(
        1,
        ErrorCode::RequestCanceled,
        "the client cancelled the search",
    );
    session.expect_next(2);
    session.request(3, HoverRequest::METHOD, position(&api, 1, 5));
    assert!(!session.reply(3).result.as_ref().unwrap().is_null());
    session.count(3);

    session.running().engine.set_shared_disk_hook(None);
    release.send(()).unwrap();
    session.finish_searches();
    assert_eq!(
        session.reply(2).result,
        Some(json!([{
            "uri": path_uri(&concrete).unwrap(),
            "range": {"start": {"line": 2, "character": 16},
                      "end": {"line": 2, "character": 22}},
        }])),
    );
    session.count(4);
}

#[test]
fn implementation_subscribers_both_exit_when_the_probe_worker_panics() {
    let project = TestProject::new();
    let text = "package sample\ntype Contract interface { Render() }\n";
    let api = project.write("api.go", text);
    let concrete = project.write(
        "concrete.go",
        "package sample\ntype Concrete struct{}\nfunc (Concrete) Render() {}\n",
    );
    let mut session = Session::start(&project);
    session.open(&api, text);
    install_test_view(&mut session, &project, &["api.go", "concrete.go"]);
    let worker = session.running().engine.panic_next_implementation_probe();
    let method = position(&api, 1, 26);
    session.request(1, GotoImplementation::METHOD, method.clone());
    session.request(2, GotoImplementation::METHOD, method.clone());
    assert_eq!(session.scheduler().searches.len(), 1);
    session.finish_searches();
    assert!(worker.join().is_err());
    for id in [1, 2] {
        session.error(
            id,
            ErrorCode::InternalError,
            "Go type spellings worker dropped its result",
        );
    }
    session.count(3);

    session.request(3, GotoImplementation::METHOD, method);
    session.finish_searches();
    assert_eq!(
        session.reply(3).result,
        Some(json!([{
            "uri": path_uri(&concrete).unwrap(),
            "range": {"start": {"line": 2, "character": 16},
                      "end": {"line": 2, "character": 22}},
        }]))
    );
    session.count(4);
}

#[test]
fn implementation_subscribers_share_work_and_survive_leader_cancellation() {
    let project = TestProject::new();
    let api_text = "package sample\ntype Contract interface { Render() }\n";
    let api = project.write("api.go", api_text);
    let concrete = project.write(
        "concrete.go",
        "package sample\ntype Concrete struct{}\nfunc (Concrete) Render() {}\n",
    );
    let mut session = Session::start(&project);
    session.open(&api, api_text);
    let contract = position(&api, 1, 5);
    session.request(1, GotoImplementation::METHOD, contract.clone());
    session.request(2, GotoImplementation::METHOD, contract.clone());
    assert_eq!(session.scheduler().pending.len(), 1);
    session.cancel(1);
    session.error(
        1,
        ErrorCode::RequestCanceled,
        "the client cancelled the request",
    );
    assert_eq!(session.scheduler().pending[0].id, RequestId::from(2));

    let load = session.begin_load();
    session.deliver(
        load,
        Ok(project.workspace(&["api.go", "concrete.go"], true)),
    );
    session.request(3, GotoImplementation::METHOD, contract.clone());
    session.request(4, GotoImplementation::METHOD, contract);
    assert_eq!(session.scheduler().searches.len(), 1);
    session.cancel(2);
    session.error(
        2,
        ErrorCode::RequestCanceled,
        "the client cancelled the search",
    );
    session.expect_next(3);
    session.request(5, GotoImplementation::METHOD, position(&api, 1, 26));
    assert_eq!(session.scheduler().searches.len(), 2);
    session.finish_searches();

    let types = session.reply(3).result.clone().unwrap();
    assert_eq!(types[0]["uri"], path_uri(&concrete).unwrap().as_str());
    assert_eq!(
        types[0]["range"]["start"],
        json!({ "line": 1, "character": 5 })
    );
    assert_eq!(session.reply(4).result.as_ref(), Some(&types));
    let methods = session.reply(5).result.as_ref().unwrap();
    assert_eq!(
        methods[0]["range"]["start"],
        json!({ "line": 2, "character": 16 })
    );
    session.count(6);
}

#[test]
fn implementation_subscribers_are_invalidated_together_by_an_edit() {
    let project = TestProject::new();
    let api = project.write(
        "api.go",
        "package sample\ntype Contract interface { Render() }\n",
    );
    let concrete_text = "package sample\ntype Concrete struct{}\nfunc (Concrete) Render() {}\n";
    let concrete = project.write("concrete.go", concrete_text);
    let mut session = Session::start(&project);
    session.open(&concrete, concrete_text);
    install_test_view(&mut session, &project, &["api.go", "concrete.go"]);
    let contract = position(&api, 1, 26);
    session.request(1, GotoImplementation::METHOD, contract.clone());
    session.request(2, GotoImplementation::METHOD, contract.clone());
    assert_eq!(session.scheduler().searches.len(), 1);
    session.edit(&concrete, 2, &format!("\n{concrete_text}"));
    for id in [1, 2] {
        session.error(
            id,
            ErrorCode::ContentModified,
            "the document changed during search",
        );
    }
    assert!(session.scheduler().searches.is_empty());
    session.request(3, GotoImplementation::METHOD, contract);
    session.finish_searches();
    let methods = session.reply(3).result.as_ref().unwrap();
    assert_eq!(
        methods[0]["range"]["start"],
        json!({ "line": 3, "character": 16 })
    );
    session.count(4);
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
    session.request(6, GotoImplementation::METHOD, position.clone());
    session.step();
    assert_eq!(session.scheduler().searches.len(), 2);

    assert_eq!(
        install_test_view(&mut session, &project, &["api.go", "new.go"]),
        load
    );
    session.finish_searches();
    for id in [2, 3, 6] {
        session.error(id, ErrorCode::ContentModified, WORKSPACE_CHANGED);
        session.cancel(id);
    }
    session.count(5);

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
    session.count(7);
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
