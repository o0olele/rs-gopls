use super::*;

#[test]
fn cold_semantic_tokens_schedule_a_workspace_load_without_diagnostics() {
    let project = TestProject::new();
    let text = "package sample\nfunc F() { G() }\n";
    let path = project.write("f_test.go", text);
    let mut session = Session::start(&project);
    session.open(&path, text);
    session.request(
        1,
        SemanticTokensFullRequest::METHOD,
        json!({
            "textDocument": { "uri": path_uri(&path).unwrap() }
        }),
    );
    session.finish_semantic_tokens();
    assert!(
        session.reply(1).result.as_ref().unwrap()["data"]
            .as_array()
            .is_some()
    );
    let load = session.begin_load();
    assert!(load.include_tests);
    session.deliver(load, Ok(project.workspace(&["f_test.go"], true)));
    assert!(session.client.receiver.is_empty());
}

#[test]
fn semantic_tokens_refresh_after_cold_load_and_cross_document_edits() {
    let project = TestProject::new();
    let text = "package sample\nfunc F() { G() }\n";
    let path = project.write("f.go", text);
    let dep_text = "package sample\nfunc G() {}\n";
    let dep = project.write("g.go", dep_text);
    let mut session = Session::with_capabilities(
        &project,
        json!({
            "workspace": { "semanticTokens": { "refreshSupport": true } }
        }),
    );
    session.open(&path, text);
    session.open(&dep, dep_text);
    pull(&mut session, 1, &path);
    pull(&mut session, 2, &dep);
    let load = session.begin_load();
    session.deliver(load, Ok(project.workspace(&["f.go", "g.go"], false)));
    tick(&mut session, Instant::now());
    let first = refresh(&session);
    pull(&mut session, 3, &path);
    pull(&mut session, 4, &dep);
    session.edit(&dep, 2, "package sample\nvar G func()\n");
    tick(&mut session, Instant::now());
    assert!(session.client.receiver.is_empty());
    respond(&mut session, Response::new_ok(first.clone(), ()));
    tick(&mut session, Instant::now());
    let second = refresh(&session);
    assert_ne!(first, second);
    respond(
        &mut session,
        Response::new_err(
            second,
            ErrorCode::RequestCanceled as i32,
            "cancelled".into(),
        ),
    );
    tick(&mut session, Instant::now());
    let retry = refresh(&session);
    pull(&mut session, 5, &path);
    respond(
        &mut session,
        Response::new_err(
            retry,
            ErrorCode::RequestCanceled as i32,
            "cancelled again".into(),
        ),
    );
    tick(&mut session, Instant::now());
    assert!(session.client.receiver.is_empty());
}

#[test]
fn semantic_tokens_refresh_retries_timeouts_once_and_honors_method_not_found() {
    let project = TestProject::new();
    let text = "package sample\nvar X int\n";
    let path = project.write("f.go", text);
    for unsupported in [false, true] {
        let mut session = Session::with_capabilities(
            &project,
            json!({
                "workspace": { "semanticTokens": { "refreshSupport": true } }
            }),
        );
        session.open(&path, text);
        pull(&mut session, 1, &path);
        let load = session.begin_load();
        session.deliver(load, Err(anyhow::anyhow!("go list failed")));
        let start = Instant::now();
        tick(&mut session, start);
        assert!(session.client.receiver.is_empty());
        pull(&mut session, 2, &path);
        let load = session.begin_load();
        session.deliver(load, Ok(project.workspace(&["f.go"], false)));
        tick(&mut session, start);
        let first = refresh(&session);
        if unsupported {
            respond(
                &mut session,
                Response::new_err(
                    first,
                    ErrorCode::MethodNotFound as i32,
                    "unsupported".into(),
                ),
            );
        }
        tick(&mut session, start + Duration::from_secs(3));
        if !unsupported {
            refresh(&session);
        }
        tick(&mut session, start + Duration::from_secs(6));
        assert!(session.client.receiver.is_empty());
    }
}

fn pull(session: &mut Session, id: i32, path: &Path) {
    session.request(
        id,
        SemanticTokensFullRequest::METHOD,
        json!({ "textDocument": { "uri": path_uri(path).unwrap() } }),
    );
    session.finish_semantic_tokens();
    assert!(session.reply(id).result.as_ref().unwrap()["data"].is_array());
}

fn refresh(session: &Session) -> RequestId {
    let Ok(Message::Request(request)) = session.client.receiver.try_recv() else {
        panic!("client must be asked to refresh cached semantic tokens");
    };
    assert_eq!(request.method, "workspace/semanticTokens/refresh");
    assert!(session.client.receiver.is_empty());
    request.id
}

fn respond(session: &mut Session, response: Response) {
    session
        .scheduler()
        .semantic_refresh
        .as_mut()
        .unwrap()
        .response(&response);
}

fn tick(session: &mut Session, now: Instant) {
    let State::Running(running) = &mut session.state else {
        unreachable!()
    };
    running
        .scheduler
        .semantic_refresh
        .as_mut()
        .unwrap()
        .advance(&mut running.engine, &session.server, now)
        .unwrap();
}
