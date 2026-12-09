use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::*;
use crate::{GoEnvironment, initialize, serve_state};

const ORIGIN: &str = "package sample\nvar Anchor int\nvar _ = Ex\n";

fn hold_checkpoint(cancel: &AtomicBool, observed: &Sender<()>, blocked: &Receiver<()>) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = observed.try_send(());
        }
        if !matches!(
            blocked.recv_timeout(Duration::from_millis(1)),
            Err(crossbeam_channel::RecvTimeoutError::Timeout)
        ) || Instant::now() >= deadline
        {
            return;
        }
    }
}

#[test]
fn completion_worker_does_not_block_live_navigation_edits_or_ready_diagnostics() {
    for stage in ["local_candidates", "expand_file", "import_edit", "render"] {
        let project = TestProject::new();
        let origin = project.write("api.go", ORIGIN);
        let other_text = "package sample\nvar Other int\nfunc report() { unused := 1 }\n";
        let other = project.write("other.go", other_text);
        let dependency = project.write("dep/lib.go", "package dep\nvar Exported int\n");
        let root = project.root.clone();
        let origin_key = path_key(&origin);
        let (server, client) = Connection::memory();
        let (entered, started) = crossbeam_channel::bounded(1);
        let (observed, cancelled) = crossbeam_channel::bounded(1);
        let (release, blocked) = crossbeam_channel::bounded(1);
        let server_thread = thread::spawn(move || -> Result<()> {
            let (mut running, _) = initialize(
                json!({
                    "rootUri": path_uri(&root).unwrap(),
                    "capabilities": {"textDocument": {"diagnostic": {}}},
                }),
                GoEnvironment::capture(),
                None,
            )?;
            let production = json!({
                "Dir": root, "ImportPath": "example.test/sample", "Name": "sample",
                "GoFiles": ["api.go", "other.go"],
            });
            let imports = json!({
                "Dir": dependency.parent().unwrap(), "ImportPath": "example.test/dep",
                "Name": "dep", "GoFiles": ["lib.go"],
            });
            let workspace =
                Workspace::from_test_listing(&[root], &format!("{production}\n{imports}"), false);
            assert!(
                running
                    .engine
                    .install_workspace(running.engine.workspace_load(), workspace)
            );
            running.engine.use_empty_completion_sdk();
            let loop_thread = thread::current().id();
            let first = AtomicBool::new(true);
            running
                .engine
                .set_completion_hook(Some(Arc::new(move |path, current, cancel| {
                    if current != stage
                        || path_key(path) != origin_key
                        || !first.swap(false, Ordering::Relaxed)
                    {
                        return;
                    }
                    assert_ne!(loop_thread, thread::current().id());
                    entered.send(()).unwrap();
                    hold_checkpoint(cancel, &observed, &blocked);
                })));
            serve_state(&server, State::Running(Box::new(running)))
        });

        for (path, text) in [(&origin, ORIGIN), (&other, other_text)] {
            client.sender.send(Notification::new(DidOpenTextDocument::METHOD.into(), json!({
                "textDocument": {"uri": path_uri(path).unwrap(), "languageId": "go", "version": 1, "text": text},
            })).into()).unwrap();
        }
        let request = |id, method: &str, params| {
            client
                .sender
                .send(Request::new(id, method.into(), params).into())
                .unwrap();
        };
        let next = || {
            let message = client
                .receiver
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
            let Message::Response(response) = message else {
                panic!("{stage}: expected a response, got {message:?}");
            };
            response
        };
        request(1.into(), Completion::METHOD, position(&origin, 2, 10));
        started.recv_timeout(Duration::from_secs(10)).expect(stage);
        request(2.into(), GotoDefinition::METHOD, position(&other, 1, 5));
        request(
            3.into(),
            DocumentDiagnosticRequest::METHOD,
            json!({
                "textDocument": {"uri": path_uri(&other).unwrap()},
            }),
        );
        let mut foreground = HashMap::new();
        for _ in 0..2 {
            let response = next();
            foreground.insert(response.id, response.result.unwrap());
        }
        assert_eq!(
            foreground[&RequestId::from(2)]["range"]["end"]["character"],
            9
        );
        assert_eq!(foreground[&RequestId::from(3)]["kind"], "full");
        assert!(cancelled.is_empty());

        client
            .sender
            .send(
                Notification::new(
                    DidChangeTextDocument::METHOD.into(),
                    json!({
                        "textDocument": {"uri": path_uri(&origin).unwrap(), "version": 2},
                        "contentChanges": [{"text": ORIGIN.replace("Anchor", "Current")}],
                    }),
                )
                .into(),
            )
            .unwrap();
        request(4.into(), GotoDefinition::METHOD, position(&origin, 1, 5));
        let stale = next();
        assert_eq!(stale.id, 1.into());
        assert_eq!(stale.error.unwrap().code, ErrorCode::ContentModified as i32);
        let change = next();
        assert_eq!(change.id, 4.into());
        assert_eq!(change.result.unwrap()["range"]["end"]["character"], 11);
        cancelled.recv_timeout(Duration::from_secs(1)).expect(stage);
        release.send(()).unwrap();

        request(5.into(), Completion::METHOD, position(&origin, 2, 10));
        let latest = next();
        assert_eq!(latest.id, 5.into(), "{stage}: duplicate terminal response");
        assert!(
            latest
                .result
                .unwrap()
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["label"] == "Exported")
        );
        request(6.into(), Shutdown::METHOD, Value::Null);
        let shutdown = next();
        assert_eq!(shutdown.id, 6.into());
        client
            .sender
            .send(Notification::new(Exit::METHOD.into(), Value::Null).into())
            .unwrap();
        server_thread.join().unwrap().unwrap();
        assert!(client.receiver.is_empty());
    }
}

#[test]
fn completion_survives_unrelated_edits_but_rejects_a_previous_negative_lookup() {
    let project = TestProject::new();
    let text = "package sample\nimport \"example.test/dep\"\nvar _ = dep.Ne\n";
    let path = project.write("api.go", text);
    let positive_text = "package dep\nvar Nest int\n";
    let positive = project.write("dep/api.go", positive_text);
    let negative_text = "package dep\nvar Other int\n";
    let negative = project.write("dep/negative.go", negative_text);
    let unrelated_text = "package other\nvar Outside int\n";
    let unrelated = project.write("other/outside.go", unrelated_text);
    let listing = [
        json!({"Dir": project.root, "ImportPath": "example.test/sample", "Name": "sample",
            "GoFiles": ["api.go"], "Imports": ["example.test/dep"]}),
        json!({"Dir": positive.parent().unwrap(), "ImportPath": "example.test/dep", "Name": "dep",
            "GoFiles": ["api.go", "negative.go"]}),
        json!({"Dir": unrelated.parent().unwrap(), "ImportPath": "example.test/other", "Name": "other",
            "GoFiles": ["outside.go"]}),
    ]
    .map(|package| package.to_string())
    .join("\n");
    let mut session = Session::start(&project);
    session.open(&path, text);
    session.open(&positive, positive_text);
    session.open(&negative, negative_text);
    session.open(&unrelated, unrelated_text);
    let load = session.running().engine.workspace_load();
    session.deliver(
        load,
        Ok(Workspace::from_test_listing(
            &[project.root.clone()],
            &listing,
            false,
        )),
    );
    session.running().engine.use_empty_completion_sdk();

    let (entered, started) = crossbeam_channel::bounded(1);
    let (release, blocked) = crossbeam_channel::bounded(1);
    let first = AtomicBool::new(true);
    session
        .running()
        .engine
        .set_completion_hook(Some(Arc::new(move |_, stage, cancel| {
            if stage == "encode" && first.swap(false, Ordering::Relaxed) {
                entered.send(()).unwrap();
                blocked.recv_timeout(Duration::from_secs(10)).unwrap();
                assert!(!cancel.load(Ordering::Relaxed));
            }
        })));
    session.request(1, Completion::METHOD, position(&path, 2, 14));
    started.recv_timeout(Duration::from_secs(10)).unwrap();
    session.edit(&unrelated, 2, "package other\nvar Changed int\n");
    session.count(1);
    release.send(()).unwrap();
    session.step_completion();
    let items = session
        .reply(1)
        .result
        .as_ref()
        .unwrap()
        .as_array()
        .unwrap();
    assert!(items.iter().any(|item| item["label"] == "Nest"));

    session.request(2, Completion::METHOD, position(&path, 2, 14));
    let completed = session
        .scheduler()
        .completion_results()
        .unwrap()
        .recv_timeout(Duration::from_secs(10))
        .unwrap();
    // This source was considered but could not match the prefix at capture.
    // Change it after the worker finished and before the scheduler publishes.
    session.edit(&negative, 2, "package dep\nvar Newly int\n");
    session.count(2);
    let State::Running(running) = &mut session.state else {
        panic!("expected a running session");
    };
    running
        .scheduler
        .complete_completion(&mut running.engine, &session.server, completed)
        .unwrap();
    assert_eq!(
        session.reply(2).error.as_ref().unwrap().code,
        ErrorCode::ContentModified as i32
    );

    session.request(3, Completion::METHOD, position(&path, 2, 14));
    session.step_completion();
    let items = session
        .reply(3)
        .result
        .as_ref()
        .unwrap()
        .as_array()
        .unwrap();
    assert!(items.iter().any(|item| item["label"] == "Newly"));
    session.count(4);

    session.request(4, Completion::METHOD, position(&path, 2, 14));
    let completed = session
        .scheduler()
        .completion_results()
        .unwrap()
        .recv_timeout(Duration::from_secs(10))
        .unwrap();
    session.edit(&positive, 2, "package dep\nvar Nearest int\n");
    let State::Running(running) = &mut session.state else {
        panic!("expected a running session");
    };
    running
        .scheduler
        .complete_completion(&mut running.engine, &session.server, completed)
        .unwrap();
    assert_eq!(
        session.reply(4).error.as_ref().unwrap().code,
        ErrorCode::ContentModified as i32
    );
    session.count(5);
}

#[test]
fn completion_worker_rejects_direct_disk_rewrites_of_positive_and_negative_dependencies() {
    for rewrite_positive in [true, false] {
        let project = TestProject::new();
        let text = "package sample\nimport \"example.test/dep\"\nvar _ = dep.Ne\n";
        let origin = project.write("api.go", text);
        let positive = project.write("dep/api.go", "package dep\nvar Nest int\n");
        let negative = project.write("dep/negative.go", "package dep\nvar Other int\n");
        let listing = [
            json!({
                "Dir": project.root, "ImportPath": "example.test/sample", "Name": "sample",
                "GoFiles": ["api.go"], "Imports": ["example.test/dep"]
            }),
            json!({
                "Dir": positive.parent().unwrap(), "ImportPath": "example.test/dep", "Name": "dep",
                "GoFiles": ["api.go", "negative.go"]
            }),
        ]
        .map(|package| package.to_string())
        .join("\n");
        let mut session = Session::start(&project);
        session.open(&origin, text);
        let load = session.running().engine.workspace_load();
        session.deliver(
            load,
            Ok(Workspace::from_test_listing(
                std::slice::from_ref(&project.root),
                &listing,
                false,
            )),
        );
        session.running().engine.use_empty_completion_sdk();

        let complete = |session: &mut Session, id| {
            session.request(id, Completion::METHOD, position(&origin, 2, 14));
            session.step_completion();
        };
        complete(&mut session, 1);
        let contains = |response: &Response, name| {
            response
                .result
                .as_ref()
                .unwrap()
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["label"] == name)
        };
        assert!(contains(session.reply(1), "Nest"));
        assert!(!contains(session.reply(1), "NewlyAdded"));
        let path = if rewrite_positive { positive } else { negative };
        let touched = Arc::new(AtomicBool::new(false));
        let wrote = touched.clone();
        session
            .running()
            .engine
            .set_completion_hook(Some(Arc::new(move |_, phase, _| {
                if phase == "validate_disk" {
                    std::fs::write(&path, "package dep\nvar NewlyAdded string\n").unwrap();
                    wrote.store(true, Ordering::Relaxed);
                }
            })));
        complete(&mut session, 2);
        assert!(touched.load(Ordering::Relaxed));
        assert_eq!(
            session.reply(2).error.as_ref().unwrap().code,
            ErrorCode::ContentModified as i32,
            "rewrite_positive={rewrite_positive}"
        );
        session.running().engine.set_completion_hook(None);
        complete(&mut session, 3);
        assert!(contains(session.reply(3), "NewlyAdded"));
        assert_eq!(contains(session.reply(3), "Nest"), !rewrite_positive);
        session.count(4);
    }
}

#[test]
fn latest_completion_replaces_the_only_pending_request_and_worker_cancels_once() {
    let project = TestProject::new();
    let text = "package sample\nvar Exported int\nvar _ = Ex\n";
    let path = project.write("api.go", text);
    let mut session = Session::start(&project);
    session.open(&path, text);
    let load = session.running().engine.workspace_load();
    session.deliver(load, Ok(project.workspace(&["api.go"], false)));
    session.running().engine.use_empty_completion_sdk();
    let (entered, started) = crossbeam_channel::bounded(1);
    let (observed, cancelled) = crossbeam_channel::bounded(1);
    let (release, blocked) = crossbeam_channel::bounded(1);
    let first = AtomicBool::new(true);
    session
        .running()
        .engine
        .set_completion_hook(Some(Arc::new(move |_, stage, cancel| {
            if stage != "local_candidates" || !first.swap(false, Ordering::Relaxed) {
                return;
            }
            entered.send(()).unwrap();
            hold_checkpoint(cancel, &observed, &blocked);
        })));
    session.request(1, Completion::METHOD, position(&path, 2, 10));
    started.recv_timeout(Duration::from_secs(10)).unwrap();
    session.request(2, Completion::METHOD, position(&path, 2, 10));
    session.request(3, Completion::METHOD, position(&path, 2, 10));
    session.error(
        1,
        ErrorCode::RequestCanceled,
        "a newer completion superseded the request",
    );
    session.error(
        2,
        ErrorCode::RequestCanceled,
        "a newer completion superseded the request",
    );
    cancelled.recv_timeout(Duration::from_secs(1)).unwrap();
    session.cancel(3);
    session.cancel(3);
    session.error(
        3,
        ErrorCode::RequestCanceled,
        "the client cancelled the request",
    );
    session.count(4);

    session.request(4, Completion::METHOD, position(&path, 2, 10));
    release.send(()).unwrap();
    session.step_completion();
    session.count(4);
    session.step_completion();
    let items = session
        .reply(4)
        .result
        .as_ref()
        .unwrap()
        .as_array()
        .unwrap();
    assert!(items.iter().any(|item| item["label"] == "Exported"));
    session.count(5);
}

#[test]
fn completion_refreshes_aged_declaration_tickets_after_unrelated_document_closes() {
    let project = TestProject::new();
    let text = "package sample\nimport \"example.test/dep\"\nvar _ = dep.Ne\n";
    let origin = project.write("api.go", text);
    let dep = project.write("dep/api.go", "package dep\nvar Nest int\n");
    let unrelated_text = "package other\nvar Outside int\n";
    let unrelated = project.write("other/outside.go", unrelated_text);
    let listing = [
        json!({"Dir": project.root, "ImportPath": "example.test/sample", "Name": "sample",
            "GoFiles": ["api.go"], "Imports": ["example.test/dep"]}),
        json!({"Dir": dep.parent().unwrap(), "ImportPath": "example.test/dep", "Name": "dep",
            "GoFiles": ["api.go"]}),
        json!({"Dir": unrelated.parent().unwrap(), "ImportPath": "example.test/other", "Name": "other",
            "GoFiles": ["outside.go"]}),
    ]
    .map(|package| package.to_string())
    .join("\n");
    let mut session = Session::with_capabilities(
        &project,
        json!({"textDocument": {"completion": {"completionItem": {"resolveSupport": {"properties":
            ["documentation", "detail", "additionalTextEdits"]}}}}}),
    );
    session.open(&origin, text);
    let load = session.running().engine.workspace_load();
    session.deliver(
        load,
        Ok(Workspace::from_test_listing(
            &[project.root.clone()],
            &listing,
            false,
        )),
    );
    session.running().engine.use_empty_completion_sdk();

    let complete = |session: &mut Session, id: i32, line| {
        session.request(id, Completion::METHOD, position(&origin, line, 14));
        session.step_completion();
        let reply = session.reply(id);
        assert!(reply.error.is_none(), "request {id}: {:?}", reply.error);
        reply.result.clone().unwrap()
    };
    let first = complete(&mut session, 1, 2);
    assert!(
        first
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["label"] == "Nest")
    );
    let disk_generation = session.running().engine.query_generations().1;
    let mut closed = 0;
    // Keep each consecutive change interval within the history window. The
    // worker keeps the declaration cache while its original ticket ages out.
    for (id, closes) in [(2, 127), (3, 1), (4, 1), (5, 0)] {
        for _ in 0..closes {
            session.open(&unrelated, unrelated_text);
            session.notify(
                DidCloseTextDocument::METHOD,
                json!({"textDocument": {"uri": path_uri(&unrelated).unwrap()}}),
            );
        }
        closed += closes;
        assert_eq!(
            session.running().engine.query_generations().1,
            disk_generation + closed
        );
        assert_eq!(
            first,
            complete(&mut session, id, 2),
            "after {closed} closes"
        );
    }
    session.notify(
        DidCloseTextDocument::METHOD,
        json!({"textDocument": {"uri": path_uri(&origin).unwrap()}}),
    );
    session.open(&origin, text);
    let reopened = complete(&mut session, 6, 2);
    assert!(
        reopened
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["label"] == "Nest")
    );
    assert_eq!(reopened, complete(&mut session, 7, 2));
    session.notify(
        DidChangeTextDocument::METHOD,
        json!({
            "textDocument": {"uri": path_uri(&origin).unwrap(), "version": 2},
            "contentChanges": [{"range": {"start": {"line": 0, "character": 0},
                "end": {"line": 0, "character": 0}}, "text": "// benchmark edit\n"}],
        }),
    );
    let edited = complete(&mut session, 8, 3);
    assert!(edited.as_array().unwrap().iter().any(|item| {
        item["label"] == "Nest" && item["textEdit"]["range"]["start"]["line"] == 3
    }));
    session.count(9);
}

#[test]
fn completion_resumes_after_workspace_failure_without_losing_local_candidates() {
    let project = TestProject::new();
    let text = "package sample\nvar Exported int\nvar _ = Ex\n";
    let path = project.write("api.go", text);
    let mut session = Session::start(&project);
    session.open(&path, text);
    session.request(1, Completion::METHOD, position(&path, 2, 10));
    session.step_completion();
    assert!(session.scheduler().completion_waiting_for_workspace());
    session.count(1);
    let load = session.begin_load();
    session.deliver(load, Err(anyhow!("test workspace load failed")));
    session.step_completion();
    let items = session
        .reply(1)
        .result
        .as_ref()
        .unwrap()
        .as_array()
        .unwrap();
    assert!(items.iter().any(|item| item["label"] == "Exported"));
    session.count(2);
}
