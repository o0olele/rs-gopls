use super::*;

#[test]
fn eight_dependency_revisions_requeue_original_v22_pulls() {
    let mut fixture = Fixture::new(Mode::Pull { refresh: false });
    let target = fixture.open("a.go", "package sample\nvar _ = Exported\n", 22);
    let other = fixture.open("b.go", "package sample\nvar Exported int\n", 1);
    fixture.install_graph(&["a.go", "b.go"]);
    fixture.submit(&target, pull(1, Some("earlier-result".into())));
    let mut lane = Lane::Background;
    let mut running = fixture.work(lane);
    let original_key = running.key.clone();
    for revision in 2..=9 {
        if revision > 2 {
            fixture.submit(&target, pull(revision - 1, None));
        }
        fixture.edit(
            &other,
            &format!("package sample\nvar Replacement{revision} int\n"),
            revision,
        );
        assert!(running.cancelled.load(Ordering::Relaxed));
        let next_lane = if lane == Lane::Background {
            Lane::Background2
        } else {
            Lane::Background
        };
        let latest = fixture.work(next_lane);
        let obsolete_key = running.key.clone();
        assert_ne!(obsolete_key, latest.key);
        assert!(latest.key.same_document(&original_key));
        fixture.finish(lane, running, vec![unresolved("Obsolete")]);
        assert!(
            fixture
                .engine
                .diagnostic_report_for_key(&obsolete_key)
                .is_none()
        );
        assert!(fixture.client.receiver.is_empty());
        (lane, running) = (next_lane, latest);
    }
    let current = fixture.engine.diagnostic_key(&target).unwrap();
    assert_eq!(current, running.key);
    let subscribers = &fixture.diagnostics.jobs[&current].subscribers;
    assert_eq!(subscribers.len(), 8);
    assert_eq!(subscribers[0].dependency_requeues, 8);
    assert!(matches!(
        &subscribers[0].consumer,
        Consumer::Pull { previous: Some(id), .. } if id == "earlier-result"
    ));
    fixture.run(lane, running);
    for id in 1..=8 {
        let response = fixture.response(id);
        assert!(response.error.is_none());
        let body = response.result.unwrap();
        assert_eq!(body["kind"], "full");
        assert_eq!(body["items"][0]["code"], "name.unresolved");
        assert_eq!(
            body["items"][0]["range"]["start"],
            json!({"line": 1, "character": 8})
        );
        assert_eq!(
            body["items"][0]["range"]["end"],
            json!({"line": 1, "character": 16})
        );
    }
    assert_eq!(
        fixture
            .engine
            .diagnostic_report_for_key(&current)
            .unwrap()
            .diagnostic_stage,
        DiagnosticStage::Stage2
    );
    assert!(fixture.client.receiver.is_empty());
}

#[test]
fn completion_waits_for_dependency_parse_and_coalesces_pulls() {
    let mut fixture = Fixture::new(Mode::Pull { refresh: false });
    let target = fixture.open("a.go", "package sample\nvar _ = Replacement\n", 22);
    let other = fixture.open("b.go", "package sample\nvar Previous int\n", 1);
    fixture.install_graph(&["a.go", "b.go"]);
    fixture.submit(&target, pull(1, None));
    let old = fixture.work(Lane::Background);
    let obsolete_key = old.key.clone();
    fixture
        .engine
        .open(
            other,
            format!(
                "package sample\nvar Replacement int\n/*{}*/\n",
                " ".repeat(LARGE_DOCUMENT_BYTES)
            ),
            2,
        )
        .unwrap();
    assert!(fixture.engine.pending_document_affects(&target));

    // The worker can exit before the scheduler processes the revalidation.
    fixture.finish(Lane::Background, old, vec![unresolved("Replacement")]);
    assert!(
        fixture
            .engine
            .diagnostic_report_for_key(&obsolete_key)
            .is_none()
    );
    assert!(fixture.diagnostics.jobs[&obsolete_key].waiting_for_dependencies);
    fixture.submit(&target, pull(2, None));
    assert!(fixture.no_work(Lane::Background));
    assert!(fixture.no_work(Lane::Background2));
    assert!(fixture.client.receiver.is_empty());

    let parsed = fixture
        .engine
        .open_parse_wake()
        .recv_timeout(Duration::from_secs(10))
        .unwrap();
    assert!(
        fixture
            .engine
            .complete_open_parse(parsed)
            .unwrap()
            .is_some()
    );
    fixture
        .diagnostics
        .revalidate_at(&mut fixture.engine, &fixture.server, fixture.now)
        .unwrap();
    let complete = fixture.work(Lane::Background);
    assert!(complete.key.same_document(&obsolete_key));
    assert_ne!(complete.key, obsolete_key);
    assert_eq!(complete.stage, DiagnosticStage::Stage2);
    assert!(fixture.no_work(Lane::Background2));
    fixture.run(Lane::Background, complete);
    for id in [1, 2] {
        assert_eq!(fixture.response(id).result.unwrap()["items"], json!([]));
    }
    assert!(fixture.client.receiver.is_empty());
}

#[test]
fn ready_preview_is_replaced_when_dependencies_change_before_its_timer() {
    let mut fixture = Fixture::new(Mode::Pull { refresh: true });
    let target = fixture.open("a.go", "package sample\nvar _ = Name\n", 22);
    let other = fixture.open("b.go", "package sample\nvar Name int\n", 1);
    fixture.install_graph(&["a.go", "b.go"]);
    fixture.submit(&target, pull(1, None));
    let preview = fixture.work(Lane::Fast);
    fixture.finish(Lane::Fast, preview, vec![]);
    let obsolete = fixture.work(Lane::Background);
    let change = TextDocumentContentChangeEvent {
        range: None,
        range_length: None,
        text: "package sample\nvar Renamed int\n".into(),
    };
    fixture.engine.edit(&other, &[change], 2).unwrap();
    fixture.advance(STAGE2_BUDGET);
    assert!(fixture.client.receiver.is_empty());
    assert!(obsolete.cancelled.load(Ordering::Relaxed));
    let complete = fixture.work(Lane::Background2);
    assert_eq!(complete.stage, DiagnosticStage::Stage2);
    fixture.finish(Lane::Background, obsolete, vec![]);
    assert!(fixture.client.receiver.is_empty());
    fixture.run(Lane::Background2, complete);
    assert_eq!(
        fixture.response(1).result.unwrap()["items"][0]["message"],
        "Undefined Name"
    );
    assert!(fixture.diagnostics.drain_refresh().is_empty());
}

#[test]
fn dependency_requeue_waits_for_current_workspace_context() {
    let mut fixture = Fixture::new(Mode::Pull { refresh: false });
    let path = fixture.open("a.go", "package sample\nvar _ = Unknown\n", 22);
    fixture.install_graph(&["a.go"]);
    fixture.submit(&path, pull(1, None));
    let obsolete = fixture.work(Lane::Background);
    assert!(fixture.engine.update_roots(vec![
        fixture.project.root.clone(),
        fixture.project.root.join("another-module"),
    ]));
    assert_eq!(
        fixture
            .diagnostics
            .revalidate_at(&mut fixture.engine, &fixture.server, fixture.now)
            .unwrap(),
        Some(fixture.engine.workspace_load())
    );
    assert!(obsolete.cancelled.load(Ordering::Relaxed));
    fixture.finish(Lane::Background, obsolete, vec![]);
    assert!(fixture.no_work(Lane::Background));
    assert!(fixture.no_work(Lane::Background2));
    assert!(fixture.client.receiver.is_empty());

    fixture.install_graph(&["a.go"]);
    fixture
        .diagnostics
        .revalidate_at(&mut fixture.engine, &fixture.server, fixture.now)
        .unwrap();
    let complete = fixture.work(Lane::Background);
    assert!(!complete.key.partial);
    assert_eq!(complete.stage, DiagnosticStage::Stage2);
    fixture.run(Lane::Background, complete);
    assert_eq!(
        fixture.response(1).result.unwrap()["items"][0]["message"],
        "Undefined Unknown"
    );
    assert!(fixture.client.receiver.is_empty());
}

#[test]
fn dependency_followup_refresh_uses_the_delivered_preview_and_current_terminal() {
    let mut fixture = Fixture::new(Mode::Pull { refresh: true });
    let target = fixture.open("a.go", "package sample\nvar _ = Exported\n", 22);
    let other = fixture.open("b.go", "package sample\nvar Exported int\n", 1);
    fixture.install_graph(&["a.go", "b.go"]);
    fixture.submit(&target, pull(1, None));
    let preview = fixture.work(Lane::Fast);
    let obsolete_key = preview.key.clone();
    fixture.finish(Lane::Fast, preview, vec![]);
    let obsolete = fixture.work(Lane::Background);
    fixture.advance(STAGE2_BUDGET);
    let preview_result = fixture.response(1).result.unwrap();
    let preview_id = preview_result["resultId"].as_str().unwrap();
    fixture.edit(&other, "package sample\nvar Renamed int\n", 2);
    let complete = fixture.work(Lane::Background2);
    let current = complete.key.clone();
    let continuation = fixture.diagnostics.jobs[&current]
        .continue_pull
        .as_ref()
        .unwrap();
    assert_eq!(continuation.preview_key, obsolete_key);
    assert_eq!(continuation.preview_id, preview_id);
    fixture.finish(Lane::Background, obsolete, vec![unresolved("Obsolete")]);
    assert!(fixture.diagnostics.drain_refresh().is_empty());
    fixture.run(Lane::Background2, complete);
    let [mark]: [RefreshMark; 1] = fixture.diagnostics.drain_refresh().try_into().ok().unwrap();
    assert_eq!(mark.key, current);
    assert_ne!(mark.result_id, preview_id);
    assert!(
        fixture
            .diagnostics
            .refresh_is_current(&mut fixture.engine, &mark)
    );
    fixture.submit(&target, pull(2, Some(preview_id.into())));
    let full = fixture.response(2).result.unwrap();
    assert_eq!(full["resultId"], mark.result_id);
    assert_eq!(full["items"][0]["message"], "Undefined Exported");
    assert!(
        !fixture
            .diagnostics
            .refresh_is_current(&mut fixture.engine, &mark)
    );
    assert!(fixture.client.receiver.is_empty());
}

#[test]
fn retries_end_on_churn_limit_and_target_revision_changes() {
    let mut fixture = Fixture::new(Mode::Pull { refresh: false });
    let text = "package sample\nvar _ = Exported\n";
    let target = fixture.open("a.go", text, 22);
    let other = fixture.open("b.go", "package sample\nvar Exported int\n", 1);
    fixture.install_graph(&["a.go", "b.go"]);
    fixture.submit(&target, pull(1, None));
    let mut lane = Lane::Background;
    let mut running = fixture.work(lane);
    for requeue in 0..=MAX_DEPENDENCY_REQUEUES {
        fixture.edit(
            &other,
            &format!("package sample\nvar Replacement{requeue} int\n"),
            i32::from(requeue) + 2,
        );
        assert!(running.cancelled.load(Ordering::Relaxed));
        fixture.finish(lane, running, vec![]);
        if requeue == MAX_DEPENDENCY_REQUEUES {
            break;
        }
        assert!(fixture.client.receiver.is_empty());
        lane = if lane == Lane::Background {
            Lane::Background2
        } else {
            Lane::Background
        };
        running = fixture.work(lane);
    }
    assert_eq!(
        fixture.response(1).error.unwrap().code,
        ErrorCode::RequestFailed as i32
    );
    assert!(fixture.diagnostics.jobs.is_empty());

    fixture.submit(&target, pull(2, None));
    let running = fixture.work(Lane::Background);
    fixture
        .engine
        .open(target.clone(), text.into(), 22)
        .unwrap();
    fixture
        .diagnostics
        .revalidate_at(&mut fixture.engine, &fixture.server, fixture.now)
        .unwrap();
    assert_eq!(fixture.response(2).error.unwrap().code, -32801);
    fixture.finish(Lane::Background, running, vec![]);

    fixture.submit(&target, pull(3, None));
    let running = fixture.work(Lane::Background);
    fixture.edit(&target, "package sample\nvar _ = Renamed\n", 22);
    assert_eq!(fixture.response(3).error.unwrap().code, -32801);
    fixture.finish(Lane::Background, running, vec![]);
    assert!(fixture.client.receiver.is_empty());
}
