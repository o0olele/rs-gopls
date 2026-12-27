use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;

use lsp_server::{Connection, Message, Notification, Request};

use super::*;
use crate::protocol::path_uri;
use crate::test_support::TestProject;

const MODE: &str = "RS_GOPLS_TELEMETRY_TEST_MODE";
const ROOT: &str = "RS_GOPLS_TELEMETRY_TEST_ROOT";
const SOURCE_CANARY: &str = "telemetry_source_canary_35ca5d9d";
const SOURCE: &str =
    "package sample\nimport \"example.test/telemetry/dep\"\nfunc use() { dep.Target() }\n";

#[test]
fn configured_sessions_emit_private_jsonl() {
    let project = TestProject::new();
    project.write("go.mod", "module example.test/telemetry\n\ngo 1.22\n");
    project.write("caller.go", SOURCE);
    project.write(
        "dep/target.go",
        "package dep\nfunc Target() { println(1) }\n",
    );
    project.write(
        "diagnostic/diagnostic-target.go",
        "package diagnostic\nfunc Used() int { return 7 }\n",
    );
    for (mode, source, detailed) in [
        ("disabled", None, false),
        ("process", Some("process_env"), false),
        ("verbose", Some("process_env"), true),
        ("options", Some("initialization_options"), false),
    ] {
        let log = project.root.join(mode).join("diagnostics.jsonl");
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "telemetry::tests::session_worker", "--nocapture"])
            .env(MODE, mode)
            .env(ROOT, &project.root)
            .env("GO111MODULE", "on")
            .env("GOWORK", "off")
            .env("GOENV", "off")
            .env_remove(FILE_ENV)
            .env_remove(REDACT_ENV)
            .env_remove(VERBOSE_ENV)
            .env_remove(COMPLETION_PROFILE_ENV);
        if source == Some("process_env") {
            command.env(FILE_ENV, &log);
        }
        if detailed {
            command.env(VERBOSE_ENV, "1");
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{mode} worker failed\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let Some(source) = source else {
            assert!(!log.exists());
            continue;
        };
        let raw = fs::read_to_string(&log).unwrap();
        assert!(raw.ends_with('\n'));
        assert!(!raw.contains(SOURCE_CANARY));
        assert!(!raw.contains("Undefined Name"));
        assert!(!raw.contains(project.root.file_name().unwrap().to_str().unwrap()));
        let rows: Vec<Value> = raw
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows[0]["event"], "session_start");
        assert_eq!(rows[0]["source"], source);
        assert_eq!(rows[0]["redact"], true);
        assert_eq!(rows[0]["profile"], env!("RS_GOPLS_BUILD_PROFILE"));
        assert_eq!(
            rows[0]["git_sha"],
            json!(option_env!("RS_GOPLS_BUILD_GIT_SHA").filter(|sha| !sha.is_empty()))
        );
        assert_eq!(
            rows[0]["mode"],
            if detailed { "verbose" } else { "default" }
        );
        assert!(
            rows.windows(2).all(
                |pair| pair[0]["ts_ms"].as_f64().unwrap() <= pair[1]["ts_ms"].as_f64().unwrap()
            )
        );
        for event in [
            "session_config",
            "workspace_load_start",
            "workspace_load_cmd",
            "workspace_load_done",
            "workspace_install_start",
            "workspace_install",
            "workspace_dirty",
            "definition_trace",
            "references_trace",
            "rpc_recv",
            "rpc_done",
        ] {
            assert!(
                rows.iter().any(|row| row["event"] == event),
                "{mode} missing {event}"
            );
        }
        let definition = rows
            .iter()
            .find(|row| row["event"] == "definition_trace")
            .unwrap();
        assert_eq!(definition["found_count"], 1);
        assert_eq!(definition["hit_path"], "cross_package");
        let document = definition["document"].as_str().unwrap();
        assert!(document.starts_with("h:"));
        assert_eq!(document.len(), 18);
        assert!(!raw.contains("caller.go"));
        assert!(!raw.contains("target.go"));
        assert!(!raw.contains("diagnostic-target.go"));
        assert!(!raw.contains("go.mod"));
        let diagnostic = |id| {
            rows.iter()
                .find(|row| row["event"] == "rpc_done" && row["req_id"] == id)
                .unwrap()
        };
        let hover = diagnostic(12);
        for phase in ["anchor", "symbol", "markup"] {
            assert!(hover["phases_ms"][phase].is_number(), "missing {phase}");
        }
        assert!(hover["shared_source_wait_ms"].as_f64().unwrap() > 0.0);
        assert!(hover["shared_source_replay_count"].as_u64().unwrap() > 0);
        let completed = |id| {
            rows.iter()
                .position(|row| row["event"] == "rpc_done" && row["req_id"] == id)
                .unwrap()
        };
        let body_saves = &rows[completed(4)..completed(7)];
        assert_eq!(
            body_saves
                .iter()
                .filter(
                    |row| row["event"] == "notification" && row["method"] == "textDocument/didSave"
                )
                .count(),
            2
        );
        assert!(
            !body_saves
                .iter()
                .any(|row| row["event"] == "workspace_dirty")
        );
        assert!(
            !body_saves
                .iter()
                .any(|row| row["event"] == "workspace_load_cmd"
                    && row["phase"] == "cmd_start"
                    && row["command"] == "go list")
        );
        let full = diagnostic(10);
        let unchanged = diagnostic(11);
        assert_eq!(full["doc_version"], 2);
        assert_eq!(full["stage"], "stage2");
        assert_eq!(full["context_completeness"], "full");
        assert_eq!(full["delivery"], "delivered");
        assert_eq!(full["report_kind"], "full");
        assert_eq!(full["diagnostic_codes"], json!({"name.unresolved": 1}));
        assert_eq!(unchanged["delivery"], "cache_hit");
        assert_eq!(unchanged["report_kind"], "unchanged");
        assert_eq!(full["document"], document);
        for field in ["job", "run", "document", "doc_version", "result_id", "lane"] {
            assert!(!full[field].is_null(), "missing {field}");
            assert_eq!(full[field], unchanged[field], "changed {field}");
        }
        assert!(
            rows.iter()
                .any(|row| row["event"] == "diagnostic_worker_done"
                    && row["job"] == full["job"]
                    && row["doc_version"] == full["doc_version"])
        );
        assert!(
            rows.iter()
                .any(|row| row["event"] == "diagnostic_worker_result"
                    && row["job"] == full["job"]
                    && row["result_queue_ms"].as_f64().is_some_and(|ms| ms >= 0.0))
        );
        if !detailed {
            for event in [
                "shared_disk_flight",
                "shared_disk_lookup",
                "shared_disk_wait",
                "shared_disk_lru",
                "presentation_admission",
                "stub_cache",
                "stub_cache_package_verify",
                "stub_cache_package_ready",
                "stub_cache_package_consumed",
                "log_dropped",
            ] {
                assert!(
                    rows.iter().all(|row| row["event"] != event),
                    "{mode}: {event}"
                );
            }
            let shutdown = rows.last().unwrap();
            assert_eq!(shutdown["event"], "cache_summary");
            assert_eq!(shutdown["phase"], "shutdown");
            assert!(rows.iter().any(|row| {
                row["event"] == "cache_summary"
                    && row["counts"]["lookup"]["declarations"]["producer_requested"]
                        .as_u64()
                        .is_some_and(|count| count > 0)
            }));
            continue;
        }
        assert!(rows.iter().all(|row| row["event"] != "cache_summary"));
        for relevant in [
            |row: &Value| row["req_id"] == 12,
            |row: &Value| row["job"].is_number() && row["stage"] == "stage2",
        ] {
            let producer = rows
                .iter()
                .find(|row| {
                    row["event"] == "shared_disk_lookup"
                        && row["outcome"] == "producer_requested"
                        && row["artifact"] == "declarations"
                        && relevant(row)
                })
                .unwrap_or_else(|| panic!("missing correlated declaration producer in {mode}"));
            let flight = &producer["flight_id"];
            assert!(!flight.is_null());
            let parsed = rows
                .iter()
                .find(|row| {
                    row["event"] == "shared_disk_flight"
                        && row["flight_id"] == *flight
                        && row["phase"] == "parse"
                        && relevant(row)
                })
                .unwrap();
            assert_eq!(parsed["artifact"], "declarations");
            assert!(producer["object"].as_str().unwrap().starts_with("h:"));
            assert_eq!(producer["object"], parsed["object"]);
            assert_eq!(parsed["parse_mode"], "body_elided");
            if producer["job"].is_number() {
                for key in ["job", "run", "stage", "lane"] {
                    assert!(!producer[key].is_null());
                    assert_eq!(producer[key], parsed[key]);
                }
                assert!(rows.iter().any(|row| {
                    row["event"] == "diagnostic_worker_done"
                        && ["job", "run", "stage", "lane"]
                            .iter()
                            .all(|key| row[*key] == producer[*key])
                }));
            }
        }
    }
}

#[test]
fn session_worker() {
    let Some(mode) = std::env::var_os(MODE) else {
        return;
    };
    let root = PathBuf::from(std::env::var_os(ROOT).unwrap());
    let log = root.join(&mode).join("diagnostics.jsonl");
    let _session = Session::start();
    assert_eq!(enabled(), mode == "process" || mode == "verbose");
    assert_eq!(verbose(), mode == "verbose");
    let (server, client) = Connection::memory();
    let worker = thread::spawn(move || crate::serve(&server));
    let options = if mode == "options" {
        json!({"env": {FILE_ENV: log, REDACT_ENV: "1"}})
    } else {
        Value::Null
    };
    let initialize = json!({
        "capabilities": {"textDocument": {"diagnostic": {}}},
        "rootUri": path_uri(&root).unwrap(),
        "initializationOptions": options,
    });
    assert!(request(&client, 1, "initialize", initialize).is_object());
    let uri = path_uri(&root.join("caller.go")).unwrap();
    let source = format!("{SOURCE}// {SOURCE_CANARY}\n");
    notify(
        &client,
        "textDocument/didOpen",
        json!({"textDocument": {"uri": uri, "languageId": "go", "version": 1, "text": source}}),
    );
    let column = SOURCE.lines().nth(2).unwrap().find("Target").unwrap();
    let params = json!({
        "textDocument": {"uri": uri},
        "position": {"line": 2, "character": column},
        "context": {"includeDeclaration": true},
    });
    let hover = request(&client, 12, "textDocument/hover", params.clone());
    assert!(hover.is_object(), "{hover}");
    let definition = request(&client, 2, "textDocument/definition", params.clone());
    assert!(
        definition["uri"]
            .as_str()
            .unwrap()
            .ends_with("/dep/target.go")
    );
    for id in [3, 4] {
        let references = request(&client, id, "textDocument/references", params.clone());
        assert_eq!(references.as_array().unwrap().len(), 2);
    }
    for (value, id) in [(1, 8), (12, 9)] {
        fs::write(
            root.join("caller.go"),
            SOURCE.replace("dep.Target()", &format!("dep.Target(); _ = {value}")),
        )
        .unwrap();
        notify(
            &client,
            "textDocument/didSave",
            json!({"textDocument": {"uri": uri}}),
        );
        let references = request(&client, id, "textDocument/references", params.clone());
        assert_eq!(references.as_array().unwrap().len(), 2);
    }
    notify(
        &client,
        "workspace/didChangeWatchedFiles",
        json!({"changes": [{"uri": uri, "type": 2}]}),
    );
    let references = request(&client, 7, "textDocument/references", params.clone());
    assert_eq!(references.as_array().unwrap().len(), 2);
    let manifest_uri = path_uri(&root.join("go.mod")).unwrap();
    notify(
        &client,
        "textDocument/didSave",
        json!({"textDocument": {"uri": manifest_uri}}),
    );
    assert!(request(&client, 5, "textDocument/definition", params).is_object());
    notify(
        &client,
        "textDocument/didChange",
        json!({"textDocument": {"uri": uri, "version": 2}, "contentChanges": [{
            "text": format!("package sample\nimport \"example.test/telemetry/diagnostic\"\nfunc use() {{ _ = diagnostic.Used(); {SOURCE_CANARY}() }}\n")
        }]}),
    );
    let full = request(
        &client,
        10,
        "textDocument/diagnostic",
        json!({"textDocument": {"uri": uri}}),
    );
    assert_eq!(full["kind"], "full");
    assert_eq!(full["items"][0]["code"], "name.unresolved");
    let unchanged = request(
        &client,
        11,
        "textDocument/diagnostic",
        json!({
            "textDocument": {"uri": uri}, "previousResultId": full["resultId"]
        }),
    );
    assert_eq!(unchanged["kind"], "unchanged");
    if mode == "disabled" {
        notify(
            &client,
            "workspace/didChangeConfiguration",
            json!({"settings": {"env": {FILE_ENV: log}}}),
        );
    }
    assert!(request(&client, 6, "shutdown", Value::Null).is_null());
    notify(&client, "exit", Value::Null);
    worker.join().unwrap().unwrap();
}

fn request(client: &Connection, id: i32, method: &str, params: Value) -> Value {
    let request: Message = Request::new(id.into(), method.into(), params).into();
    crate::rpc_telemetry::received(&request);
    client.sender.send(request).unwrap();
    let response = client
        .receiver
        .recv_timeout(Duration::from_secs(20))
        .unwrap();
    crate::rpc_telemetry::write_message(&response, &mut io::sink()).unwrap();
    let Message::Response(response) = response else {
        panic!("expected response");
    };
    assert_eq!(response.id, id.into());
    assert!(response.error.is_none(), "{method}: {:?}", response.error);
    response.result.unwrap()
}

fn notify(client: &Connection, method: &str, params: Value) {
    client
        .sender
        .send(Notification::new(method.into(), params).into())
        .unwrap();
}

#[test]
fn full_queue_reports_drops_on_shutdown() {
    let project = TestProject::new();
    let log = project.root.join("diagnostics.jsonl");
    let (events, receiver) = bounded(1);
    let (stop, stopped) = bounded(1);
    let logger = Logger {
        events,
        snapshots: bounded(1).0,
        stop,
        finished: never(),
        dropped: Arc::new(AtomicU64::new(0)),
        summary: None,
        origin: Instant::now(),
        source: "test",
    };
    logger.send("kept", json!({}));
    logger.send("dropped", json!({}));
    assert_eq!(logger.dropped.load(Relaxed), 1);
    logger.stop.try_send(()).unwrap();
    write_log(
        &log,
        receiver,
        never(),
        stopped,
        &logger.dropped,
        logger.origin,
        None,
        cache::WINDOW,
    )
    .unwrap();
    let raw = fs::read_to_string(log).unwrap();
    let rows: Vec<Value> = raw
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["event"], "kept");
    assert_eq!(rows[1]["event"], "log_dropped");
    assert_eq!(rows[1]["dropped"], 1);
}

#[test]
fn request_presentation_memo_counts_merge_without_altering_disk_lookups() {
    let stats = |outcome: PresentationMemo, count| {
        let mut stats = SharedDiskStats::default();
        stats.presentation_memo[outcome as usize] = count;
        stats
    };
    let mut request = stats(PresentationMemo::Hit, 2);
    let (_, docs) = capture_shared_disk_stats(|| {
        completion_doc(CompletionDocPath::TargetSyntax);
        completion_doc(CompletionDocPath::DiskPresentation);
    });
    request.merge(docs);
    request.merge(stats(PresentationMemo::Hit, 1));
    request.merge(stats(PresentationMemo::Miss, 1));
    let mut fields = json!({});
    request.add_fields(&mut fields);
    assert_eq!(
        fields["shared_disk"]["completion_docs"],
        json!({"target_syntax":1, "disk_presentation":1})
    );
    assert_eq!(
        fields["shared_disk"]["presentation_memo"],
        json!({"hit": 3, "miss": 1})
    );
    assert_eq!(fields["shared_disk"]["cache_hits"], 0);
    assert!(fields["shared_disk"].get("artifacts").is_none());
}

#[test]
fn completion_locator_snapshots_are_not_accumulated_across_windows() {
    let summary = CacheSummary::default();
    let mut windows = CacheWindows::default();
    let snapshot = LocatorStats {
        entry_limit: 32,
        byte_limit: 16 << 20,
        item_limit: 8 << 20,
        entries: 2,
        bytes: 150,
        peak_bytes: 180,
        oversized_rejects: 1,
        evictions: 2,
        retired_bytes: 90,
        producers: 5,
        joins: 3,
        hits: 2,
        abandoned: 1,
        failures: 1,
    };
    summary.locators(snapshot);
    summary.lookup(DiskArtifact::CompletionLocator, DiskLookup::Produce);
    summary.lookup(DiskArtifact::CompletionLocator, DiskLookup::Join);
    summary.removal(CacheKind::CompletionLocators, Removal::OversizedReject, 1);
    let first = windows
        .entry(&summary, Duration::from_secs(1), CachePhase::Window)
        .fields;
    assert_eq!(first["completion_locators"], json!(snapshot));
    assert_eq!(
        first["counts"]["lookup"]["completion_locator"],
        json!({"producer_requested":1,"join":1})
    );
    assert_eq!(
        first["counts"]["lru"]["completion_locators"]["oversized_reject"],
        1
    );
    let next = windows
        .entry(&summary, Duration::from_secs(2), CachePhase::Shutdown)
        .fields;
    assert_eq!(next["completion_locators"], first["completion_locators"]);
    assert!(next["counts"]["lookup"]["completion_locator"].is_null());
}

#[test]
fn cache_writer_flushes_windows_and_merges_bounded_session_samples() {
    let project = TestProject::new();
    let log = project.root.join("cache.jsonl");
    let summary = CacheSummary::default();
    let object = object_key(&project.root.join(SOURCE_CANARY));
    let source_rejection = |object, weight| Rejection {
        cache: CacheKind::LargeDeclarations,
        object,
        weight,
        limit: 50,
        size: RejectionSize::Declarations {
            source_capacity: weight - 20,
            parts: DeclarationWeights {
                index: 20,
                symbols: 13,
                completion_metadata: 5,
                export_names: 1,
                other_index: 1,
                remaining: 0,
            },
        },
        largest: ("source_capacity", weight - 20),
        flight_id: Some(3),
    };
    thread::scope(|scope| {
        scope.spawn(|| summary.lookup(DiskArtifact::Text, DiskLookup::Hit));
        summary.lookup(DiskArtifact::Text, DiskLookup::Produce);
    });
    summary.wait(DiskArtifact::Text, WaitOutcome::Ready);
    summary.phase(DiskArtifact::Declarations, FlightPhase::Parse, 2.125);
    summary.large_core_hit();
    summary.stub(StubKind::File, StubOutcome::PersistentHit);
    summary.package(PackageOutcome::VerifyMiss);
    summary.package(PackageOutcome::Ready);
    summary.presentation_admission(PresentationAdmission::Admitted);
    summary.presentation_admission(PresentationAdmission::MissingProof);
    summary.presentation_memo(PresentationMemo::Hit);
    summary.presentation_memo(PresentationMemo::Miss);
    for (id, micros) in [(1, 19_999), (2, 20_000), (3, 100_000)] {
        let artifact = if id == 3 {
            DiskArtifact::Presentation
        } else {
            DiskArtifact::Declarations
        };
        summary.completed(
            id,
            artifact,
            "source",
            Duration::from_micros(micros),
            object,
            Some(Context::request(&114.into()).with_job_seq(4)),
        );
    }
    summary.reject(source_rejection(object, 65));
    summary.reject(source_rejection(object, 60));

    let first: Value = thread::scope(|scope| {
        let (_send, events) = bounded(1);
        let (stop, stopped) = bounded(1);
        let writer = scope.spawn(|| {
            write_log(
                &log,
                events,
                never(),
                stopped,
                &AtomicU64::new(0),
                Instant::now(),
                Some(&summary),
                Duration::from_millis(15),
            )
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        let first = loop {
            if let Ok(raw) = fs::read_to_string(&log)
                && let Some((line, _)) = raw.split_once('\n')
            {
                break serde_json::from_str(line).unwrap();
            }
            assert!(Instant::now() < deadline, "no window flushed while idle");
            thread::sleep(Duration::from_millis(2));
        };
        for id in 10..=27 {
            summary.completed(
                id,
                DiskArtifact::FullAst,
                "source",
                Duration::from_millis(id + 10),
                object,
                None,
            );
        }
        summary.reject(source_rejection(object, 70));
        for key in 101..=117 {
            summary.reject(source_rejection(key, key as usize - 49));
        }
        summary.reject(Rejection {
            cache: CacheKind::PackageIndexes,
            object,
            weight: 76,
            limit: 50,
            size: RejectionSize::FileCount(672),
            largest: ("index_bytes", 56),
            flight_id: None,
        });
        stop.send(()).unwrap();
        writer.join().unwrap().unwrap();
        first
    });

    assert_eq!(first["event"], "cache_summary");
    assert_eq!(first["flight_us"]["declarations"]["parse"], 2125);
    assert_eq!(first["phase"], "window");
    assert_eq!(first["window_start_ms"], 0.0);
    assert!(first["window_end_ms"].as_f64().unwrap() > 0.0);
    assert_eq!(
        first["counts"],
        json!({
            "lookup": {"text": {"cache_hit": 1, "producer_requested": 1}},
            "wait": {"text": {"ready": 1}},
            "flight": {"declarations": {"parse": 1}},
            "lru": {"large_declarations": {"core_hit": 1, "oversized_reject": 2}},
            "stub": {"file": {"persistent_hit": 1}},
            "package_verify": {"hit": 0, "miss": 1},
            "package_ready": 1,
            "package_consumed": 0,
            "presentation": {
                "admission": {"admitted": 1, "missing_proof": 1},
                "memo": {"hit": 1, "miss": 1},
            },
        })
    );
    let ids = |flights: &Value| {
        flights
            .as_array()
            .unwrap()
            .iter()
            .map(|sample| sample["flight_id"].as_u64().unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&first["slow_flights"]), [3, 2]);
    assert_eq!(first["slow_flights"][0]["artifact"], "presentation");
    assert_eq!(
        first["slow_flights"][0]["object"],
        first["rejections"][0]["object"]
    );
    assert_eq!(
        first["slow_flights"][1]["object"],
        first["rejections"][0]["object"]
    );
    assert_eq!(first["slow_flights"][1]["req_id"], 114);
    assert_eq!(first["slow_flights"][1]["job_seq"], 4);
    assert_eq!(first["slow_flights"][1]["duration_ms"], 20.0);
    assert!(first.get("session_slow_flights").is_none());
    assert_eq!(first["rejections"][0]["count"], 2);
    assert_eq!(first["rejections"][0]["weight_bytes"], 65);

    let raw = fs::read_to_string(log).unwrap();
    assert!(!raw.contains(SOURCE_CANARY));
    let rows: Vec<Value> = raw
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(rows.iter().all(|row| row["event"] == "cache_summary"));
    for row in &rows {
        assert!(row["slow_flights"].as_array().unwrap().len() <= 16);
        assert!(row["rejections"].as_array().unwrap().len() <= 16);
    }
    let shutdown = rows.last().unwrap();
    assert_eq!(shutdown["phase"], "shutdown");
    let expected: Vec<_> = std::iter::once(3).chain((13..=27).rev()).collect();
    assert_eq!(ids(&shutdown["session_slow_flights"]), expected);
    assert_eq!(
        shutdown["session_slow_flights"][0]["object"],
        first["slow_flights"][0]["object"]
    );
    assert_eq!(
        shutdown["counts"]["presentation"],
        json!({"admission": {}, "memo": {}})
    );
    let rejections = shutdown["session_rejections"].as_array().unwrap();
    assert_eq!(rejections.len(), 16);
    assert_eq!(rejections[0]["cache"], "package_indexes");
    assert_eq!(rejections[0]["file_count"], 672);
    assert_eq!(rejections[0]["largest_component"], "index_bytes");
    assert_eq!(rejections[0]["largest_component_bytes"], 56);
    assert_eq!(
        rejections[1],
        json!({
            "cache": "large_declarations",
            "object": format!("h:{object:016x}"),
            "weight_bytes": 70,
            "limit_bytes": 50,
            "source_capacity": 50,
            "weight_parts": {
                "file_index": 20, "symbols": 13, "completion_metadata": 5, "export_names": 1,
                "other_index": 1, "other_declarations": 0,
            },
            "largest_component": "source_capacity",
            "largest_component_bytes": 50,
            "flight_id": 3,
            "count": 3,
        })
    );
}

#[test]
fn shutdown_snapshot_drains_busy_queue_and_partitions_windows() {
    let project = TestProject::new();
    let log = project.root.join("barrier.jsonl");
    let (events, receiver) = bounded(1);
    let (stop, stopped) = bounded(1);
    let (snapshots, barriers) = bounded(1);
    let summary = Arc::new(CacheSummary::default());
    let logger = Logger {
        events,
        stop,
        snapshots,
        finished: never(),
        dropped: Arc::new(AtomicU64::new(0)),
        summary: Some(summary.clone()),
        origin: Instant::now(),
        source: "test",
    };
    let mut earlier = CacheWindows::default();
    summary.lookup(DiskArtifact::Declarations, DiskLookup::Produce);
    let window = earlier.entry(&summary, Duration::ZERO, CachePhase::Window);
    assert_eq!(
        window.fields["counts"]["lookup"]["declarations"]["producer_requested"],
        1
    );
    summary.lookup(DiskArtifact::CompletionLocator, DiskLookup::Hit);
    logger.send("queued", json!({}));
    logger.send("overflow", json!({}));
    // Fill the control queue before starting the writer as well.
    let (ack, flushed) = bounded(1);
    logger.snapshots.try_send(ack).unwrap();
    assert!(!logger.snapshot(Duration::ZERO));
    thread::scope(|scope| {
        let writer = scope.spawn(|| {
            write_log(
                &log,
                receiver,
                barriers,
                stopped,
                &logger.dropped,
                logger.origin,
                Some(&summary),
                cache::WINDOW,
            )
        });
        flushed.recv_timeout(Duration::from_secs(5)).unwrap();
        let partial = fs::read_to_string(&log).unwrap();
        assert!(partial.contains("queued") && partial.contains("log_dropped"));
        let snapshot: Value = serde_json::from_str(
            partial
                .lines()
                .find(|s| s.contains("shutdown_request"))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            snapshot["counts"]["lookup"]["completion_locator"]["cache_hit"],
            1
        );
        assert!(snapshot["counts"]["lookup"]["declarations"].is_null());
        summary.lookup(DiskArtifact::Declarations, DiskLookup::Join);
        logger.stop.try_send(()).unwrap();
        writer.join().unwrap().unwrap();
    });
    let final_log = fs::read_to_string(log).unwrap();
    let end: Value = serde_json::from_str(final_log.lines().last().unwrap()).unwrap();
    assert_eq!(end["phase"], "shutdown");
    assert_eq!(end["counts"]["lookup"]["declarations"], json!({"join":1}));
    assert!(end["counts"]["lookup"]["completion_locator"].is_null());
}

#[test]
fn review_exit_does_not_wait_forever_for_a_stalled_writer() {
    let (stop, stopped) = bounded(1);
    let (done, finished) = bounded(1);
    let (release, gate) = bounded(1);
    let writer = thread::spawn(move || {
        stopped.recv().unwrap();
        gate.recv_timeout(Duration::from_secs(4)).unwrap();
        done.send(()).unwrap();
    });
    let logger = Logger {
        events: bounded(1).0,
        snapshots: bounded(1).0,
        stop,
        finished,
        dropped: Arc::default(),
        summary: None,
        origin: Instant::now(),
        source: "test",
    };
    let started = Instant::now();
    logger.stop_writer(Duration::from_millis(15));
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(logger.finished.is_empty());
    release.send(()).unwrap();
    writer.join().unwrap();
    logger.finished.try_recv().unwrap();
}

#[test]
fn shutdown_snapshot_handles_disabled_failed_and_stalled_writers() {
    let project = TestProject::new();
    // Opening a directory as a file fails on both Windows and Unix.
    let logger = Logger::spawn(project.root.clone(), Instant::now(), "test", 1, false).unwrap();
    logger
        .finished
        .recv_timeout(Duration::from_secs(5))
        .unwrap();
    assert!(!logger.snapshot(Duration::from_millis(10)));
    let (snapshots, _pending) = bounded(1);
    let mut logger = Logger {
        snapshots,
        ..logger
    };
    assert!(!logger.snapshot(Duration::from_millis(5)));
    logger.summary = None;
    assert!(!logger.snapshot(Duration::ZERO));
}
