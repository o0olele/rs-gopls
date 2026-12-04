use super::*;

const EMPTY: &str = "package sample\n";
const ACTIVE: &str = "package sample\nvar _, _ = MissingOne, MissingTwo\n";

struct Replay {
    fixture: Fixture,
    first: PathBuf,
    second: PathBuf,
    active: PathBuf,
    newer: PathBuf,
    edited_at: Instant,
}

impl Replay {
    fn new() -> Self {
        Self::with_large_documents(false)
    }

    fn with_large_documents(large: bool) -> Self {
        let mut fixture = Fixture::new(Mode::Pull { refresh: true });
        let padding = large.then(|| format!("//{}\n", " ".repeat(LARGE_DOCUMENT_BYTES)));
        let text = |source| format!("{source}{}", padding.as_deref().unwrap_or_default());
        let first = fixture.open("first/first.go", EMPTY, 1);
        let second = fixture.open("second/second.go", &text(EMPTY), 1);
        if large {
            let parsed = fixture
                .engine
                .open_parse_wake()
                .recv_timeout(Duration::from_secs(3))
                .unwrap();
            assert_eq!(
                fixture.engine.complete_open_parse(parsed).unwrap(),
                Some(second.clone())
            );
        }
        let active = fixture.open("active/active.go", EMPTY, 57);
        let newer = fixture.open("newer/newer.go", ACTIVE, 1);
        let listing = [&first, &second, &active, &newer]
            .into_iter()
            .map(|path| {
                let directory = path.parent().unwrap();
                json!({
                    "Dir": directory,
                    "ImportPath": format!("example.test/{}", directory.file_name().unwrap().to_str().unwrap()),
                    "Name": "sample",
                    "GoFiles": [path.file_name().unwrap().to_str().unwrap()],
                })
                .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n");
        let workspace = crate::workspace::Workspace::from_test_listing(
            std::slice::from_ref(&fixture.project.root),
            &listing,
            false,
        );
        let load = fixture.engine.workspace_load();
        assert!(fixture.engine.install_workspace(load, workspace));
        let edited_at = Instant::now();
        fixture.now = edited_at;
        fixture.edit(&active, &text(ACTIVE), 58);
        Self {
            fixture,
            first,
            second,
            active,
            newer,
            edited_at,
        }
    }

    fn start_background(&mut self) -> (Work, Work) {
        let first = self.start_continuation(self.first.clone(), 551, Lane::Background);
        let second_lane =
            if self.fixture.engine.diagnostic_document_len(&self.second) >= LARGE_DOCUMENT_BYTES {
                Lane::Large
            } else {
                Lane::Background2
            };
        let second = self.start_continuation(self.second.clone(), 552, second_lane);
        (first, second)
    }

    fn start_continuation(&mut self, path: PathBuf, id: i32, lane: Lane) -> Work {
        let fixture = &mut self.fixture;
        fixture.submit(&path, pull(id, None));
        let preview_lane = if lane == Lane::Large {
            Lane::LargePreview
        } else {
            Lane::Fast
        };
        let preview = fixture.work(preview_lane);
        fixture.finish(preview_lane, preview, vec![unresolved("Preview")]);
        let continuation = fixture.work(lane);
        fixture.advance(STAGE2_BUDGET);
        assert_eq!(
            fixture.response(id).result.unwrap()["items"][0]["message"],
            "Undefined Preview"
        );
        let job = &fixture.diagnostics.jobs[&continuation.key];
        assert!(job.continue_pull.is_some());
        assert!(job.subscribers.is_empty());
        continuation
    }

    fn queue_active(&mut self) -> Instant {
        let fixture = &mut self.fixture;
        let received_at = self.edited_at + Duration::from_millis(61);
        fixture.advance(received_at - fixture.now);
        fixture.submit(&self.active, pull(680, None));
        let preview_lane =
            if fixture.engine.diagnostic_document_len(&self.active) >= LARGE_DOCUMENT_BYTES {
                Lane::LargePreview
            } else {
                Lane::Fast
            };
        let preview = fixture.work(preview_lane);
        fixture.finish_work(preview_lane, preview, None);
        let runnable_at = self.edited_at + STAGE2_EDIT_DELAY;
        fixture.advance(runnable_at - fixture.now - Duration::from_nanos(1));
        assert!(fixture.client.receiver.is_empty());
        assert!(fixture.no_work(Lane::Background));
        assert!(fixture.no_work(Lane::Background2));
        assert!(fixture.no_work(Lane::Large));
        runnable_at
    }
}

fn cancelled(work: &Work) -> bool {
    work.cancelled.load(Ordering::Relaxed)
}

fn raced_completion(fixture: &Fixture, lane: Lane, work: &Work) -> Completed {
    Completed {
        key: work.key.clone(),
        ticket: work.ticket,
        lane,
        report: Ok(Some(DiagnosticReport::at_stage(
            work.key.clone(),
            vec![unresolved("Discarded")],
            DiagnosticStage::Stage2,
            ContextCompleteness::Complete,
        ))),
        preview_reason: None,
        ready_at: fixture.now,
        attempt: None,
        published_at: None,
        stage: DiagnosticStage::Stage2,
    }
}

#[test]
fn stage2_preemption_hands_off_before_the_other_preview_releases() {
    for occupied in [false, true] {
        let mut replay = Replay::new();
        let background = occupied.then(|| replay.start_background());
        let runnable_at = replay.queue_active();
        let fixture = &mut replay.fixture;
        assert_eq!(fixture.diagnostics.next_deadline(), Some(runnable_at));
        if let Some((first, second)) = &background {
            assert!(!cancelled(first));
            assert!(!cancelled(second));
        }
        // Compare the same edited source and gate under an empty slot and the
        // controlled #680 workload. Workers return only when the test lets them.
        std::thread::sleep(runnable_at.saturating_duration_since(Instant::now()));
        fixture.now = runnable_at.max(Instant::now());
        fixture.diagnostics.stage2_interactive_streak = STAGE2_INTERACTIVE_BURST;
        fixture.advance(Duration::ZERO);
        let mut handoff_delays = None;
        if let Some((first, second)) = &background {
            let cancelled_at = Instant::now();
            assert!(cancelled(first));
            assert!(!cancelled(second));
            assert!(fixture.no_work(Lane::Background));
            assert!(fixture.diagnostics.next_deadline().is_none());
            let mut wrong_ticket = raced_completion(fixture, Lane::Background, first);
            wrong_ticket.ticket = 0;
            fixture.complete(wrong_ticket);
            assert!(fixture.no_work(Lane::Background));
            assert_eq!(fixture.diagnostics.stage2_preempting, Some(first.ticket));

            let job = &fixture.diagnostics.jobs[&first.key];
            let original_order = job.order;
            let original_preview = fixture
                .engine
                .diagnostic_report_for_key(&first.key)
                .unwrap()
                .result_id
                .clone();
            let confirmation = raced_completion(fixture, Lane::Background, first);
            fixture
                .diagnostics
                .apply_completion(&mut fixture.engine, &fixture.server, confirmation)
                .unwrap();
            let confirmed_at = Instant::now();
            let job = &fixture.diagnostics.jobs[&first.key];
            assert!(job.runnable());
            assert!(job.preemption_protected);
            assert_eq!(job.order, original_order);
            let preview = fixture
                .engine
                .diagnostic_report_for_key(&first.key)
                .unwrap();
            assert_eq!(preview.diagnostic_stage, DiagnosticStage::Stage1);
            assert_eq!(preview.result_id, original_preview);
            fixture
                .diagnostics
                .start_ready(&mut fixture.engine, &fixture.server, fixture.now)
                .unwrap();
            handoff_delays = Some([
                cancelled_at - runnable_at,
                confirmed_at - cancelled_at,
                confirmed_at.elapsed(),
            ]);
        }
        let active = fixture.work(Lane::Background);
        assert_eq!(active.key.path_key, path_key(&replay.active));
        assert_eq!(active.key.version, Some(58));
        if let Some((first, _)) = &background {
            fixture.complete(raced_completion(fixture, Lane::Background, first));
            assert_eq!(
                fixture.diagnostics.slots[Lane::Background.index()]
                    .as_ref()
                    .unwrap()
                    .ticket,
                active.ticket
            );
        }
        fixture.run(Lane::Background, active);
        let report = fixture.response(680).result.unwrap();
        let edit_to_response = replay.edited_at.elapsed();
        let items = report["items"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        for (index, column) in [11, 23].into_iter().enumerate() {
            assert_eq!(items[index]["code"], "name.unresolved");
            assert_eq!(
                items[index]["range"]["start"],
                json!({"line": 1, "character": column})
            );
        }
        assert!(edit_to_response < Duration::from_millis(68_986));
        eprintln!(
            "#680 occupied={occupied} edit_to_response={edit_to_response:?} runnable_to_cancel/cancel_to_confirmation/confirmation_to_dispatch={handoff_delays:?}"
        );

        if let Some((first, second)) = background {
            assert!(!cancelled(&second));
            assert!(fixture.diagnostics.slots[Lane::Background2.index()].is_some());
            let resumed = fixture.work(Lane::Background);
            assert_eq!(resumed.key, first.key);
            assert_ne!(resumed.ticket, first.ticket);
            fixture.run(Lane::Background, resumed);
            fixture.run(Lane::Background2, second);
            let refresh = fixture.diagnostics.drain_refresh();
            assert_eq!(refresh.len(), 2);
            for mark in refresh {
                assert!(
                    fixture
                        .diagnostics
                        .refresh_is_current(&mut fixture.engine, &mark)
                );
            }
        }
        assert!(fixture.client.receiver.is_empty());
        assert!(fixture.diagnostics.slots.iter().all(Option::is_none));
    }
}

#[test]
fn stage2_preemption_protects_live_subscribers() {
    for subscriber in ["pull", "actions", "push"] {
        let mut replay = Replay::new();
        let (first, second) = replay.start_background();
        let fixture = &mut replay.fixture;
        let mode = fixture.diagnostics.mode;
        let consumer = match subscriber {
            "pull" => {
                fixture.diagnostics.set_mode(Mode::Pull { refresh: false });
                pull(553, None)
            }
            "actions" => actions(553, &replay.first),
            "push" => {
                fixture.diagnostics.set_mode(Mode::Push { versioned: true });
                Consumer::Push(path_uri(&replay.first).unwrap())
            }
            _ => unreachable!(),
        };
        fixture.submit(&replay.first, consumer);
        fixture.diagnostics.set_mode(mode);
        assert_eq!(fixture.diagnostics.jobs[&first.key].subscribers.len(), 1);
        replay.queue_active();
        let fixture = &mut replay.fixture;
        fixture.advance(Duration::from_nanos(1));
        assert!(!cancelled(&first), "{subscriber}");
        assert!(!cancelled(&second), "{subscriber}");
        assert!(fixture.diagnostics.next_deadline().is_none());
        fixture.run(Lane::Background, first);
        if subscriber == "push" {
            assert_eq!(
                fixture.push()["uri"],
                json!(path_uri(&replay.first).unwrap())
            );
        } else {
            assert!(fixture.response(553).error.is_none());
        }
        let work = fixture.work(Lane::Background);
        fixture.run(Lane::Background, work);
        assert!(fixture.response(680).error.is_none());
        fixture.run(Lane::Background2, second);
        assert!(fixture.client.receiver.is_empty());
    }
}

#[test]
fn stage2_preemption_survives_request_cancellation_and_document_revision_change() {
    for edit in [false, true] {
        let mut replay = Replay::new();
        let (first, second) = replay.start_background();
        replay.queue_active();
        let fixture = &mut replay.fixture;
        fixture.advance(Duration::from_nanos(1));
        assert!(cancelled(&first));
        if edit {
            fixture.edit(&replay.active, EMPTY, 59);
        } else {
            fixture
                .diagnostics
                .cancel(&fixture.server, &680.into())
                .unwrap();
        }
        assert_eq!(
            fixture.response(680).error.unwrap().code,
            if edit { -32801 } else { -32800 }
        );
        fixture.run(Lane::Background, first);
        assert!(!cancelled(&second));
        let resumed = fixture.work(Lane::Background);
        assert_eq!(resumed.key.path_key, path_key(&replay.first));
        fixture.submit(&replay.newer, pull(681, None));
        let preview = fixture.work(Lane::Fast);
        fixture.finish_work(Lane::Fast, preview, None);
        assert!(!cancelled(&resumed));
        assert!(cancelled(&second));
        assert_eq!(fixture.diagnostics.stage2_preempting, Some(second.ticket));
        fixture.run(Lane::Background2, second);
        let urgent = fixture.work(Lane::Background2);
        assert_eq!(urgent.key.path_key, path_key(&replay.newer));
        fixture.run(Lane::Background2, urgent);
        assert!(fixture.response(681).error.is_none());
        let resumed_second = fixture.work(Lane::Background2);
        fixture.run(Lane::Background2, resumed_second);
        fixture.run(Lane::Background, resumed);
        assert!(fixture.client.receiver.is_empty());
    }
}

#[test]
fn stage2_preemption_keeps_one_handoff_and_gives_requeued_work_a_turn() {
    let mut replay = Replay::new();
    let (first, second) = replay.start_background();
    replay.queue_active();
    let fixture = &mut replay.fixture;
    fixture.diagnostics.stage2_interactive_streak = STAGE2_INTERACTIVE_BURST;
    let cancellation_time = Arc::new(Mutex::new(None));
    fixture
        .diagnostics
        .jobs
        .get_mut(&first.key)
        .unwrap()
        .running
        .as_mut()
        .unwrap()
        .cancel_requested_at = Some(cancellation_time.clone());
    fixture.advance(Duration::from_nanos(1));
    let requested_at = cancellation_time.lock().unwrap().unwrap();
    fixture.submit(&replay.newer, pull(681, None));
    let preview = fixture.work(Lane::Fast);
    fixture.finish_work(Lane::Fast, preview, None);
    fixture.advance(Duration::from_millis(1));
    assert_eq!(*cancellation_time.lock().unwrap(), Some(requested_at));
    assert!(!cancelled(&second));
    fixture.run(Lane::Background, first);
    assert_eq!(*cancellation_time.lock().unwrap(), Some(requested_at));
    let handoff = fixture.work(Lane::Background);
    assert_eq!(handoff.key.path_key, path_key(&replay.active));
    fixture.run(Lane::Background, handoff);
    assert!(fixture.response(680).error.is_none());

    let recovered = fixture.work(Lane::Background);
    assert_eq!(recovered.key.path_key, path_key(&replay.first));
    assert!(!cancelled(&recovered));
    assert!(cancelled(&second));
    fixture.run(Lane::Background2, second);
    let newer = fixture.work(Lane::Background2);
    assert_eq!(newer.key.path_key, path_key(&replay.newer));
    fixture.run(Lane::Background2, newer);
    assert!(fixture.response(681).error.is_none());
    let recovered_second = fixture.work(Lane::Background2);
    assert_eq!(recovered_second.key.path_key, path_key(&replay.second));
    fixture.run(Lane::Background2, recovered_second);
    fixture.run(Lane::Background, recovered);
    assert!(fixture.client.receiver.is_empty());
}

#[test]
fn stage2_preemption_releases_the_compatible_large_lane() {
    let mut replay = Replay::with_large_documents(true);
    let (first, second) = replay.start_background();
    replay.queue_active();
    let fixture = &mut replay.fixture;
    fixture.advance(Duration::from_nanos(1));
    assert!(!cancelled(&first));
    assert!(cancelled(&second));
    fixture.run(Lane::Large, second);
    let handoff = fixture.work(Lane::Large);
    assert_eq!(handoff.key.path_key, path_key(&replay.active));
    fixture.run(Lane::Large, handoff);
    assert!(fixture.response(680).error.is_none());
    assert!(!cancelled(&first));
    let recovered = fixture.work(Lane::Large);
    assert_eq!(recovered.key.path_key, path_key(&replay.second));
    fixture.run(Lane::Large, recovered);
    fixture.run(Lane::Background, first);
    assert!(fixture.client.receiver.is_empty());
}
