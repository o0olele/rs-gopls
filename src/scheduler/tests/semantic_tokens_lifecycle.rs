use super::*;

fn submit(session: &mut Session, id: i32, path: &Path) {
    session.request(
        id,
        SemanticTokensFullRequest::METHOD,
        json!({ "textDocument": { "uri": path_uri(path).unwrap() } }),
    );
}

fn complete_next_attempt(session: &mut Session) {
    let completed = session
        .scheduler()
        .semantic_tokens_results()
        .unwrap()
        .recv_timeout(Duration::from_secs(5))
        .unwrap();
    let State::Running(running) = &mut session.state else {
        unreachable!();
    };
    running
        .scheduler
        .complete_semantic_tokens(&running.engine, &session.server, completed)
        .unwrap();
}

fn wait_for_result(session: &mut Session) {
    let mut select = crossbeam_channel::Select::new();
    select.recv(session.scheduler().semantic_tokens_results().unwrap());
    select.ready_timeout(Duration::from_secs(5)).unwrap();
}

#[test]
fn semantic_tokens_wait_for_open_parse_without_occupying_a_slot() {
    let project = TestProject::new();
    let large = project.root.join("large.go");
    let small = project.root.join("other/small.go");
    let text = format!(
        "package sample\nvar X int\n/* {} */\n",
        " ".repeat(512 * 1024)
    );
    let mut session = Session::start(&project);
    session.open(&large, &text);
    session.open(&small, "package sample\nvar Y int\n");
    assert!(session.running().engine.document_parse_pending(&large));

    submit(&mut session, 1, &large);
    submit(&mut session, 2, &large);
    complete_next_attempt(&mut session);
    assert!(session.client.receiver.is_empty());

    submit(&mut session, 3, &small);
    complete_next_attempt(&mut session);
    assert!(session.reply(3).error.is_none());

    let State::Running(running) = &mut session.state else {
        unreachable!();
    };
    let parse = running
        .engine
        .open_parse_wake()
        .recv_timeout(Duration::from_secs(5))
        .unwrap();
    running
        .large_document_parsed(&session.server, parse)
        .unwrap();
    session.finish_semantic_tokens();
    assert!(session.reply(1).error.is_none());
    let tokens = session.reply(1).result.clone();
    assert_eq!(session.reply(2).result, tokens);
    session.count(4);
}

#[test]
fn semantic_tokens_reject_a_completed_result_after_a_dependency_overlay_edit() {
    let project = TestProject::new();
    let text = "package sample\nvar Use = Target\n";
    let path = project.write("a.go", text);
    let dep_text = "package sample\nfunc Target() {}\n";
    let dependency = project.write("b.go", dep_text);
    let mut session = Session::start(&project);
    session.open(&path, text);
    session.open(&dependency, dep_text);
    let load = session.running().engine.workspace_load();
    session.deliver(load, Ok(project.workspace(&["a.go", "b.go"], false)));
    submit(&mut session, 1, &path);
    wait_for_result(&mut session);
    session.edit(&dependency, 2, "package sample\nvar Target int\n");
    complete_next_attempt(&mut session);
    assert_eq!(
        session.reply(1).error.as_ref().unwrap().code,
        ErrorCode::ContentModified as i32
    );
    submit(&mut session, 2, &path);
    session.finish_semantic_tokens();
    assert!(session.reply(2).error.is_none());
    session.count(3);
}

#[test]
fn semantic_tokens_watch_window_holds_and_invalidates_an_already_ready_result() {
    let project = TestProject::new();
    let text = "package sample\nvar Use = Target\n";
    let path = project.write("a.go", text);
    let dependency = project.write("b.go", "package sample\nfunc Target() {}\n");
    let mut session = Session::start(&project);
    session.open(&path, text);
    let load = session.running().engine.workspace_load();
    session.deliver(load, Ok(project.workspace(&["a.go", "b.go"], false)));
    submit(&mut session, 1, &path);
    session.finish_semantic_tokens();
    assert!(session.reply(1).error.is_none());
    submit(&mut session, 2, &path);
    wait_for_result(&mut session);

    std::fs::write(&dependency, "package sample\nvar Target int\n").unwrap();
    session.notify(
        DidChangeWatchedFiles::METHOD,
        json!({ "changes": [{ "uri": path_uri(&dependency).unwrap(), "type": FileChangeType::CHANGED }] }),
    );
    assert!(session.scheduler().watching_files());
    assert!(session.scheduler().semantic_tokens_results().is_none());
    submit(&mut session, 3, &path);
    assert!(session.client.receiver.is_empty());

    session.flush_watches();
    complete_next_attempt(&mut session);
    assert_eq!(
        session.reply(2).error.as_ref().unwrap().code,
        ErrorCode::ContentModified as i32
    );
    let State::Running(running) = &mut session.state else {
        unreachable!();
    };
    running.replay_open_requests(&session.server, true).unwrap();
    session.finish_semantic_tokens();
    assert!(session.reply(3).error.is_none());
    session.count(4);
}

#[test]
fn semantic_tokens_submitted_during_a_watch_use_the_file_after_the_batch() {
    let project = TestProject::new();
    let path = project.write("a.go", "package sample\n");
    let mut session = Session::start(&project);
    session.notify(
        DidChangeWatchedFiles::METHOD,
        json!({ "changes": [{ "uri": path_uri(&path).unwrap(), "type": FileChangeType::CHANGED }] }),
    );
    submit(&mut session, 1, &path);
    assert!(session.scheduler().watching_files());
    assert!(session.client.receiver.is_empty());
    std::fs::write(&path, "package sample\nvar Current int\n").unwrap();
    session.flush_watches();
    session.finish_semantic_tokens();
    let mut baseline = Engine::new(project.root.clone());
    assert_eq!(
        session.reply(1).result,
        Some(serde_json::to_value(baseline.semantic_tokens_full(&path).unwrap()).unwrap())
    );
    session.count(2);
}
