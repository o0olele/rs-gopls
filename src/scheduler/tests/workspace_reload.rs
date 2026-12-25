use super::*;
use lsp_types::notification::DidSaveTextDocument;

fn test_graph(project: &TestProject) -> Workspace {
    let production = json!({
        "Dir": project.root,
        "ImportPath": "example.test/sample",
        "Name": "sample",
        "GoFiles": ["api.go"],
    });
    let tests = json!({
        "Dir": project.root,
        "ImportPath": "example.test/sample [example.test/sample.test]",
        "ForTest": "example.test/sample",
        "Name": "sample",
        "GoFiles": ["api.go", "api_test.go"],
    });
    Workspace::from_test_listing(
        std::slice::from_ref(&project.root),
        &format!("{production}\n{tests}"),
        true,
    )
}

fn start_prewarm(session: &mut Session, project: &TestProject) -> (WorkspaceLoad, CancelToken) {
    let production = session.running().engine.workspace_load();
    session.deliver(production, Ok(project.workspace(&["api.go"], false)));
    let running = session.running();
    let (load, at) = running
        .scheduler
        .prewarm
        .expect("production schedules warmup");
    assert_eq!(load.generation, production.generation);
    assert!(load.include_tests);
    assert!(running.scheduler.requested.is_none());
    assert_eq!(running.scheduler.workspace_deadline(), Some(at));
    assert_eq!(
        running
            .scheduler
            .take_workspace_load(&running.engine, at - Duration::from_millis(1)),
        None,
    );
    assert_eq!(
        running.scheduler.take_workspace_load(&running.engine, at),
        Some((load, TEST_VIEW_PREWARM)),
    );
    let cancel = CancelToken::default();
    running.scheduler.loading = Some(load);
    running.scheduler.workspace_job = Some(WorkspaceJob {
        cancel: cancel.clone(),
        test_prewarm: Some(TestPrewarm::Background),
    });
    (load, cancel)
}

#[test]
fn workspace_references_join_one_test_view_prewarm_or_use_its_installed_view() {
    let project = TestProject::new();
    let api = project.write("api.go", "package sample\nfunc Find() {}\n");
    let test = project.write("api_test.go", "package sample\nfunc test() { Find() }\n");
    for in_flight in [true, false] {
        let mut session = Session::with_prewarm(&project, "1");
        let (load, cancel) = start_prewarm(&mut session, &project);
        if !in_flight {
            session.deliver(load, Ok(test_graph(&project)));
        }
        session.request(1, References::METHOD, reference(&api, 1, 5));
        assert_eq!(session.scheduler().pending.len(), usize::from(in_flight));
        assert!(session.scheduler().requested.is_none());
        if in_flight {
            let scheduler = session.scheduler();
            assert_eq!(scheduler.loading, Some(load));
            assert!(
                scheduler.workspace_job.as_ref().unwrap().test_prewarm
                    == Some(TestPrewarm::Promoted)
            );
            session.configure_prewarm("0");
            assert!(!cancel.is_cancelled());
            session.deliver(load, Ok(test_graph(&project)));
        }
        session.finish_searches();
        let result = session
            .reply(1)
            .result
            .as_ref()
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(result.len(), 2);
        assert!(
            result
                .iter()
                .any(|location| location["uri"] == json!(path_uri(&test).unwrap()))
        );
        assert!(session.scheduler().requested.is_none());
        session.count(2);
    }
}

#[test]
fn disabling_test_prewarm_still_loads_test_references_on_demand() {
    let project = TestProject::new();
    let api = project.write("api.go", "package sample\nfunc Find() {}\n");
    let test = project.write("api_test.go", "package sample\nfunc test() { Find() }\n");
    let mut session = Session::with_prewarm(&project, "0");
    let production = session.running().engine.workspace_load();
    assert!(!production.include_tests);
    session.deliver(production, Ok(project.workspace(&["api.go"], false)));
    assert!(session.scheduler().prewarm.is_none());
    assert!(session.scheduler().requested.is_none());
    session.request(1, References::METHOD, reference(&api, 1, 5));
    let load = session.begin_load();
    assert!(load.include_tests);
    session.deliver(load, Ok(test_graph(&project)));
    session.finish_searches();
    let rows = session
        .reply(1)
        .result
        .as_ref()
        .unwrap()
        .as_array()
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter()
            .any(|row| row["uri"] == json!(path_uri(&test).unwrap()))
    );
}

#[test]
fn toggling_test_prewarm_preserves_the_production_graph() {
    let project = TestProject::new();
    project.write("api.go", "package sample\n");
    let mut session = Session::with_prewarm(&project, "1");
    let (load, cancel) = start_prewarm(&mut session, &project);
    let production = session.running().engine.workspace_load();
    session.configure_prewarm("0");
    assert!(cancel.is_cancelled());
    session.deliver(load, Ok(test_graph(&project)));
    session.configure_prewarm("0");
    assert!(session.scheduler().requested.is_none());
    assert!(session.scheduler().prewarm.is_none());
    assert_eq!(session.running().engine.workspace_load(), production);
    session.configure_prewarm("1");
    let scheduled = session.scheduler().prewarm.unwrap();
    assert_eq!(scheduled.0, load);
    session.configure_prewarm("1");
    assert_eq!(session.scheduler().prewarm, Some(scheduled));
    session.configure_prewarm("0");
    assert!(session.scheduler().prewarm.is_none());
    assert!(session.scheduler().requested.is_none());
    assert_eq!(session.running().engine.workspace_load(), production);
}

#[test]
fn reenabled_prewarm_replaces_a_cancelled_deferred_result() {
    let project = TestProject::new();
    let text = "package sample\nvar Exported int\nvar _ = Ex\n";
    let path = project.write("api.go", text);
    project.write("api_test.go", "package sample\n");
    let mut session = Session::with_prewarm(&project, "1");
    session.open(&path, text);
    let (load, cancel) = start_prewarm(&mut session, &project);
    session.running().engine.use_empty_completion_sdk();
    session.request(1, Completion::METHOD, position(&path, 2, 10));
    session.deliver(load, Ok(test_graph(&project)));
    assert!(session.scheduler().deferred_test_view.is_some());
    session.configure_prewarm("0");
    session.configure_prewarm("1");
    assert!(cancel.is_cancelled());
    let State::Running(running) = &mut session.state else {
        unreachable!()
    };
    let stale = running
        .scheduler
        .take_deferred_test_view(&running.engine)
        .unwrap();
    running.workspace_loaded(&session.server, stale).unwrap();
    assert_eq!(running.scheduler.prewarm.unwrap().0, load);
    assert!(matches!(
        running.engine.snapshot().active_graph(true),
        QueryProgress::Pending(_)
    ));
    session.step_completion();
    assert!(session.reply(1).error.is_none());
}

#[test]
fn a_test_file_request_does_not_join_a_cancelled_prewarm() {
    let project = TestProject::new();
    let api = project.write("api.go", "package sample\nfunc Find() {}\n");
    let text = "package sample\nfunc test() { Find() }\n";
    let test = project.write("api_test.go", text);
    let mut session = Session::with_prewarm(&project, "1");
    let (old, cancel) = start_prewarm(&mut session, &project);
    session.configure_prewarm("0");
    assert!(cancel.is_cancelled());
    session.open(&test, text);
    session.request(1, GotoDefinition::METHOD, position(&test, 1, 15));
    session.deliver(old, Ok(test_graph(&project)));
    let demand = session.begin_load();
    assert!(demand.include_tests);
    session.deliver(demand, Ok(test_graph(&project)));
    session.finish_searches();
    assert_eq!(
        session.reply(1).result.as_ref().unwrap()["uri"],
        json!(path_uri(&api).unwrap())
    );
}

#[test]
fn workspace_configuration_change_cancels_the_old_test_view_prewarm() {
    let project = TestProject::new();
    project.write("api.go", "package sample\n");
    let mut session = Session::with_prewarm(&project, "1");
    let (old, cancel) = start_prewarm(&mut session, &project);
    session.notify(
        DidChangeConfiguration::METHOD,
        json!({ "settings": { "env": { "GOFLAGS": "-tags=new" } } }),
    );
    assert!(cancel.is_cancelled());
    let current = session.running().engine.workspace_load();
    assert_ne!(old.generation, current.generation);
    assert!(!current.include_tests);
    assert_eq!(session.scheduler().requested, Some(current));
    session.deliver(old, Ok(test_graph(&project)));
    assert_eq!(session.running().engine.workspace_load(), current);
    assert!(session.running().engine.test_view_prewarm().is_none());
    assert_eq!(session.begin_load(), current);
    session.deliver(current, Ok(project.workspace(&["api.go"], false)));
    assert_eq!(
        session.scheduler().prewarm.unwrap().0.generation,
        current.generation
    );
}

#[test]
fn workspace_new_generation_cancels_a_running_foreground_go_list() {
    use std::io::Read;
    use std::net::TcpListener;

    let project = TestProject::new();
    project.write(
        "go.mod",
        "module example.test/sample\n\ngo 1.22\n\nrequire example.test/slow v0.1.0\n",
    );
    let api = project.write("api.go", "package old\nimport _ \"example.test/slow\"\n");
    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    proxy.set_nonblocking(true).unwrap();
    let mut env = json!({
        "GO111MODULE": "on",
        "GOENV": "off",
        "GOFLAGS": "-mod=mod",
        "GOPROXY": format!("http://{}", proxy.local_addr().unwrap()),
        "GONOPROXY": "none",
        "GOMODCACHE": project.root.join("modules"),
        "GOSUMDB": "off",
        "GOTOOLCHAIN": "local",
        "GOWORK": "off",
    });
    let mut session = Session::initialize(&project, json!({}), json!({ "env": env }));
    let old = session.running().engine.workspace_load();
    let (sender, receiver) = crossbeam_channel::bounded(1);
    {
        let running = session.running();
        running.scheduler.request_workspace_from(old, "test");
        running
            .scheduler
            .start_workspace_load(&mut running.engine, &sender)
            .unwrap();
    }

    let deadline = Instant::now() + Duration::from_secs(15);
    let mut stream = loop {
        match proxy.accept() {
            Ok((stream, _)) => break stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(
                    receiver.is_empty(),
                    "go list exited before reaching the proxy"
                );
                assert!(
                    Instant::now() < deadline,
                    "go list did not contact the proxy"
                );
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("accepting the Go module proxy request: {error}"),
        }
    };
    let cancel = session
        .scheduler()
        .workspace_job
        .as_ref()
        .unwrap()
        .cancel
        .clone();
    assert!(!cancel.is_cancelled());
    project.write("api.go", "package sample\n");
    env["GOPROXY"] = json!("off");
    session.notify(
        DidChangeConfiguration::METHOD,
        json!({ "settings": { "env": env } }),
    );
    let current = session.running().engine.workspace_load();
    assert_ne!(old.generation, current.generation);
    assert!(cancel.is_cancelled());
    let cancelled = receiver.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(cancelled.load, old);
    assert!(
        matches!(&cancelled.result, Err(error) if format!("{error:#}").contains("cancelled Go workspace load"))
    );
    // The request was left unanswered, so EOF or a reset verifies that the
    // obsolete Go process closed the connection and released the loader.
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let disconnect = stream.read_to_end(&mut Vec::new());
    assert!(
        disconnect.is_ok()
            || matches!(&disconnect, Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset),
        "obsolete go list still has an open connection: {disconnect:?}"
    );

    let State::Running(running) = &mut session.state else {
        unreachable!()
    };
    assert!(
        !running
            .scheduler
            .workspace_loaded(&mut running.engine, &session.server, cancelled)
            .unwrap()
    );
    assert!(matches!(
        running.engine.snapshot().active_graph(false),
        QueryProgress::Pending(_)
    ));
    running
        .scheduler
        .start_workspace_load(&mut running.engine, &sender)
        .unwrap();
    let update = receiver.recv_timeout(Duration::from_secs(15)).unwrap();
    assert_eq!(update.load, current);
    assert!(
        running
            .scheduler
            .workspace_loaded(&mut running.engine, &session.server, update)
            .unwrap()
    );
    let QueryProgress::Ready(graph) = running.engine.snapshot().active_graph(false) else {
        panic!("the superseding graph should be installed");
    };
    assert_eq!(graph.package_of_file(&api).unwrap().name(), "sample");
}

#[test]
fn workspace_watches_fold_fifteen_bursts_with_edits_and_queue_one_load_each() {
    let project = TestProject::new();
    let text = "package sample\nvar _ = 0\n";
    let api = project.write("api.go", text);
    let extra = project.root.join("extra.go");
    let mut session = Session::start(&project);
    session.open(&api, text);
    let initial = WorkspaceLoad {
        generation: session.running().engine.workspace_load().generation,
        include_tests: true,
    };
    session.deliver(initial, Ok(project.workspace(&["api.go"], true)));

    for group in 0..15 {
        let before = session.running().engine.workspace_load();
        let present = group % 2 == 0;
        if present {
            project.write("extra.go", "package sample\nvar G int\n");
        } else {
            std::fs::remove_file(&extra).unwrap();
        }
        let now = Instant::now();
        for delta in [0, 20, 45, 60] {
            let at = now + Duration::from_millis(delta);
            let running = session.running();
            running.scheduler.watch_file(
                &mut running.engine,
                extra.clone(),
                FileChangeType::CHANGED,
                at,
            );
            running.scheduler.watch_file(
                &mut running.engine,
                extra.clone(),
                if present {
                    FileChangeType::CREATED
                } else {
                    FileChangeType::DELETED
                },
                at,
            );
        }
        assert_eq!(session.scheduler().watched_files.changes.len(), 1);
        assert!(
            session
                .scheduler()
                .take_watched_files(now + Duration::from_millis(74))
                .is_none()
        );
        assert_eq!(session.running().engine.workspace_load(), before);
        session.edit(
            &api,
            group + 2,
            &format!("package sample\nvar _ = {group}\n"),
        );
        session.flush_watches();

        let requested = session.begin_load();
        assert_eq!(requested.generation, before.generation + 1);
        assert!(requested.include_tests);
        session.deliver(before, Ok(project.workspace(&["api.go"], true)));
        assert_eq!(session.scheduler().loading, Some(requested));
        assert!(session.scheduler().requested.is_none());
        let files: &[&str] = if present {
            &["api.go", "extra.go"]
        } else {
            &["api.go"]
        };
        session.deliver(requested, Ok(project.workspace(files, true)));
        assert!(session.scheduler().requested.is_none());
        assert!(session.scheduler().loading.is_none());
        assert!(session.scheduler().prewarm.is_none());
        assert_eq!(
            session.running().engine.open_document_version(&api),
            Some(group + 2)
        );
    }
    session.count(1);
}

#[test]
fn workspace_load_reading_an_intermediate_watcher_state_is_retried() {
    let project = TestProject::new();
    let original = "package sample\nfunc Find() {}\n";
    let api = project.write("api.go", original);
    project.write("stable.go", "package sample\n");
    let mut session = Session::start(&project);
    let current = session.running().engine.workspace_load();
    let files = ["api.go", "stable.go"];
    session.deliver(current, Ok(project.workspace(&files, false)));
    assert!(
        session
            .running()
            .engine
            .snapshot()
            .document(&api)
            .unwrap()
            .is_some()
    );
    session.scheduler().request_workspace_from(current, "test");
    assert_eq!(session.begin_load(), current);
    let validation = session
        .running()
        .engine
        .begin_workspace_cache_validation(current);

    let now = Instant::now();
    project.write("api.go", "//go:build never_selected\n\npackage sample\n");
    let running = session.running();
    running.scheduler.watch_file(
        &mut running.engine,
        api.clone(),
        FileChangeType::CHANGED,
        now,
    );
    let intermediate = WorkspaceResult {
        load: current,
        result: Ok(validation.validate(project.workspace(&["stable.go"], false))),
    };
    project.write("api.go", original);
    let running = session.running();
    running.scheduler.watch_file(
        &mut running.engine,
        api.clone(),
        FileChangeType::CHANGED,
        now + Duration::from_millis(50),
    );
    session.flush_watches();
    assert_eq!(session.running().engine.workspace_load(), current);

    let State::Running(running) = &mut session.state else {
        unreachable!()
    };
    running
        .workspace_loaded(&session.server, intermediate)
        .unwrap();
    let QueryProgress::Ready(graph) = running.engine.snapshot().active_graph(false) else {
        panic!("the current graph should remain available");
    };
    assert!(graph.package_of_file(&api).is_some());
    assert_eq!(session.begin_load(), current);
    session.deliver(current, Ok(project.workspace(&files, false)));
    assert!(session.scheduler().loading.is_none());
    assert!(session.scheduler().requested.is_none());
}

#[test]
fn workspace_body_only_save_and_watch_keep_the_in_flight_graph() {
    let project = TestProject::new();
    let original = "package sample\nfunc Edit() { _ = 1 }\n";
    let api = project.write("api.go", original);
    let mut session = Session::start(&project);
    session.open(&api, original);
    let load = WorkspaceLoad {
        generation: session.running().engine.workspace_load().generation,
        include_tests: true,
    };
    session.deliver(load, Ok(project.workspace(&["api.go"], true)));
    session.scheduler().request_workspace_from(load, "test");
    assert_eq!(session.begin_load(), load);

    project.write("api.go", "package sample\nfunc Edit() { _ = 42 }\n");
    session.notify(
        DidSaveTextDocument::METHOD,
        json!({ "textDocument": { "uri": path_uri(&api).unwrap() } }),
    );
    project.write("api.go", "package sample\nfunc Edit() { _ = 123 }\n");
    session.watch(&api, FileChangeType::CHANGED);
    assert!(!session.scheduler().workspace_file_event);
    assert_eq!(session.running().engine.workspace_load(), load);

    session.deliver(load, Ok(project.workspace(&["api.go"], true)));
    assert!(session.scheduler().loading.is_none());
    assert!(session.scheduler().requested.is_none());
}

#[test]
fn save_does_not_replace_queued_create_or_delete() {
    let project = TestProject::new();
    let path = project.root.join("api.go");
    let mut session = Session::start(&project);
    for change in [FileChangeType::CREATED, FileChangeType::DELETED] {
        let now = Instant::now();
        let running = session.running();
        running
            .scheduler
            .watch_file(&mut running.engine, path.clone(), change, now);
        running.scheduler.watch_file(
            &mut running.engine,
            path.clone(),
            FileChangeType::CHANGED,
            now,
        );
        session.notify(
            DidSaveTextDocument::METHOD,
            json!({ "textDocument": { "uri": path_uri(&path).unwrap() } }),
        );
        assert_eq!(
            session.scheduler().take_watched_files(now + WATCH_WINDOW),
            Some(vec![(path.clone(), change)]),
        );
    }
}

#[test]
fn workspace_body_saves_never_start_a_reload_after_the_disk_baseline() {
    let project = TestProject::new();
    let path = project.write("api.go", "package sample\nfunc F() int { return 1 }\n");
    let mut session = Session::start(&project);
    session.open(
        &path,
        "package overlay\nimport \"fmt\"\nvar _ = fmt.Println\n",
    );
    let load = WorkspaceLoad {
        include_tests: true,
        ..session.running().engine.workspace_load()
    };
    session.deliver(load, Ok(project.workspace(&["api.go"], true)));
    let uri = path_uri(&path).unwrap();
    for (version, watched) in [(2, false), (3, true), (4, false), (5, true)] {
        let disk_text = format!("package sample\nfunc F() int {{ return {version}0 }}\n");
        project.write("api.go", &disk_text);
        session.edit(
            &path,
            version,
            &format!("package overlay\nvar Unsaved = {version}\n"),
        );
        if watched {
            session.notify(
                DidChangeWatchedFiles::METHOD,
                json!({ "changes": [{ "uri": uri, "type": FileChangeType::CHANGED }] }),
            );
        }
        session.notify(
            DidSaveTextDocument::METHOD,
            json!({ "textDocument": { "uri": uri } }),
        );
        session.flush_watches();

        let running = session.running();
        let (sender, receiver) = crossbeam_channel::bounded(1);
        running
            .scheduler
            .start_workspace_load(&mut running.engine, &sender)
            .unwrap();
        drop(sender);
        assert!(matches!(
            receiver.try_recv(),
            Err(crossbeam_channel::TryRecvError::Disconnected)
        ));
        assert_eq!(running.engine.workspace_load(), load);
        assert!(running.scheduler.loading.is_none());
    }
}

#[test]
fn partial_test_view_prewarm_keeps_both_production_groups() {
    let project = TestProject::new();
    let good = project.write("good/api.go", "package good\n");
    let flaky = project.write("flaky/api.go", "package flaky\n");
    project.write("good/go.mod", "module example.test/good\n\ngo 1.22\n");
    project.write("flaky/go.mod", "module example.test/flaky\n\ngo 1.22\n");
    let folders = vec![
        good.parent().unwrap().to_owned(),
        flaky.parent().unwrap().to_owned(),
    ];
    let mut session = Session::with_prewarm(&project, "1");
    session.running().engine.update_roots(folders.clone());
    let production = session.running().engine.workspace_load();
    session.deliver(production, Workspace::load_roots(&folders, false));
    let (load, _) = session.scheduler().prewarm.take().unwrap();
    session.scheduler().loading = Some(load);
    session.scheduler().workspace_job = Some(WorkspaceJob {
        cancel: CancelToken::default(),
        test_prewarm: Some(TestPrewarm::Background),
    });
    std::fs::remove_dir_all(&folders[1]).unwrap();
    let partial = Workspace::load_roots(&folders, true).unwrap();
    assert!(partial.total_load_failure().is_none());
    assert!(partial.package_of_file(&good).is_some());
    assert!(partial.package_of_file(&flaky).is_none());

    session.deliver(load, Ok(partial));
    let snapshot = session.running().engine.snapshot();
    let QueryProgress::Ready(graph) = snapshot.active_graph(false) else {
        panic!("both production groups should remain available");
    };
    assert!(graph.package_of_file(&good).is_some());
    assert!(graph.package_of_file(&flaky).is_some());
    assert!(matches!(
        snapshot.active_graph(true),
        QueryProgress::Pending(_)
    ));
    assert_eq!(session.running().engine.workspace_load(), production);
    assert!(session.scheduler().requested.is_none());
}

#[test]
fn completed_test_view_prewarm_waits_for_interactive_completion() {
    let project = TestProject::new();
    let text = "package sample\nvar Exported int\nvar _ = Ex\n";
    let path = project.write("api.go", text);
    project.write("api_test.go", "package sample\n");
    let mut session = Session::with_prewarm(&project, "1");
    session.open(&path, text);
    let (load, _) = start_prewarm(&mut session, &project);
    session.running().engine.use_empty_completion_sdk();
    session.request(1, Completion::METHOD, position(&path, 2, 10));

    session.deliver(load, Ok(test_graph(&project)));
    let running = session.running();
    assert!(running.scheduler.deferred_test_view.is_some());
    assert!(
        running
            .scheduler
            .take_deferred_test_view(&running.engine)
            .is_none()
    );
    assert!(matches!(
        running.engine.snapshot().active_graph(true),
        QueryProgress::Pending(_)
    ));

    session.step_completion();
    assert!(session.reply(1).error.is_none());
    let State::Running(running) = &mut session.state else {
        unreachable!()
    };
    let deferred = running
        .scheduler
        .take_deferred_test_view(&running.engine)
        .unwrap();
    running.workspace_loaded(&session.server, deferred).unwrap();
    assert!(matches!(
        running.engine.snapshot().active_graph(true),
        QueryProgress::Ready(_)
    ));
}
