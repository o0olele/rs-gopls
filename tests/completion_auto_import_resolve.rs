#[path = "support/auto_import_fixture.rs"]
mod fixture;
#[allow(dead_code)]
mod support;

use fixture::*;
use serde_json::{Value, json};
use support::{Client, Mode, Project};

fn exercise(records: usize, constants: usize, bytes: usize, lazy: bool) {
    let project = Project::new(false);
    for dir in ["app", "model", "probe"] {
        std::fs::create_dir(project.0.join(dir)).unwrap();
    }
    project.write("go.mod", MODULE);
    project.write("app/main.go", "package main\nfunc main() {}\n");
    project.write("model/generated.go", &generated(records, constants, bytes));
    project.write("model/small.go", SMALL);
    project.write(
        "probe/ready_test.go",
        "package probe\nvar graphReady = 1\nvar _ = graphReady\n",
    );
    let mut caps = json!({"documentationFormat":["markdown"], "labelDetailsSupport":true});
    if lazy {
        caps["resolveSupport"] =
            json!({"properties":["documentation","detail","additionalTextEdits"]});
    }
    let log = project.0.join("trace.jsonl");
    let mut client = Client::start_with_options(
        &project,
        Mode::Pull,
        json!({"textDocument":{"completion":{"completionItem":caps}}}),
        json!({"env":{"RS_GOPLS_LOG_FILE":log}}),
    );
    let uri = project.uri("app/main.go");
    client.open(&uri, CALLER);
    // As in cli_stub_cache, wait for the test graph on an unrelated package.
    // A graph install between completion and resolve invalidates the item.
    let ready = client.request(
        "textDocument/references",
        json!({
            "textDocument":{"uri":project.uri("probe/ready_test.go")},
            "position":{"line":1,"character":4}, "context":{"includeDeclaration":true}
        }),
    );
    assert_eq!(ready.as_array().unwrap().len(), 2);
    let result = client.request(
        "textDocument/completion",
        json!({
            "textDocument":{"uri":uri}, "position":{"line":CURSOR.0, "character":CURSOR.1},
            "context":{"triggerKind":1}
        }),
    );
    assert_ne!(result["isIncomplete"], true);
    let items = result
        .as_array()
        .or_else(|| result["items"].as_array())
        .unwrap();
    let item = |name: &str| -> &Value {
        items
            .iter()
            .find(|v| v["label"] == name)
            .unwrap_or_else(|| panic!("missing {name}"))
    };
    assert_eq!(item("val")["textEdit"]["newText"], "val: ");
    assert_eq!(item("value")["textEdit"]["newText"], "value");
    assert_eq!(
        item("ValueSmall")["textEdit"]["newText"],
        "model.ValueSmall"
    );
    assert_eq!(
        item("VerifyAccount")["textEdit"]["newText"],
        "model.VerifyAccount"
    );
    assert!(
        !items
            .iter()
            .any(|v| v["label"] == "valuePrivate" || v["label"] == "OtherValue")
    );
    for name in targets() {
        let original = item(&name);
        let resolved = if lazy {
            assert!(original["documentation"].is_null());
            assert!(original["additionalTextEdits"].is_null());
            client.request("completionItem/resolve", original.clone())
        } else {
            original.clone()
        };
        for field in ["label", "sortText", "filterText", "textEdit"] {
            assert_eq!(original[field], resolved[field]);
        }
        let docs = resolved["documentation"]["value"].as_str().unwrap();
        assert!(docs.contains(&name));
        if let Some(number) = name.strip_prefix("ValueProbe").filter(|n| !n.is_empty()) {
            assert!(docs.contains(&format!("tail {number}")));
        }
        assert!(
            resolved["additionalTextEdits"][0]["newText"]
                .as_str()
                .unwrap()
                .contains(IMPORT)
        );
    }
    if lazy && bytes == 16 * 1024 {
        // Keep the edit/cancellation sequence separate from the large-file
        // timings. The in-process test also pauses the producer before cancel.
        let edit_started = std::time::Instant::now();
        client.change(&uri, 2, &CALLER.replace("\t\tva\n", "\t\tv\n"));
        let request = |col| {
            json!({
                "textDocument":{"uri":uri}, "position":{"line":CURSOR.0,"character":col},
                "context":{"triggerKind":1}
            })
        };
        client.send(lsp_server::Request::new(
            500.into(),
            "textDocument/completion".into(),
            request(CURSOR.1 - 1),
        ));
        client.notify("$/cancelRequest", json!({"id":500}));
        let lsp_server::Message::Response(reply) = client.next() else {
            panic!("expected a completion response");
        };
        assert_eq!(reply.id, 500.into());
        // The reply may be on the wire already when the cancel arrives.
        if let Some(error) = reply.error {
            assert_eq!(error.code, -32800);
            println!("stdio prefix cancellation: -32800");
        } else {
            assert!(reply.result.is_some());
            println!("stdio prefix cancellation: completed before cancel");
        }
        client.change(&uri, 3, CALLER);
        let retry = client.request("textDocument/completion", request(CURSOR.1));
        let edit_ms = edit_started.elapsed().as_secs_f64() * 1000.0;
        let retry = retry
            .as_array()
            .or_else(|| retry["items"].as_array())
            .unwrap();
        let labels = |list: &[Value]| list.iter().map(|v| v["label"].clone()).collect::<Vec<_>>();
        assert_eq!(labels(retry), labels(items));
        println!("stdio prefix edit to correct list ms={edit_ms:.4}");
    }
    client.finish();
    let raw = std::fs::read_to_string(log).unwrap();
    assert!(!raw.contains(project.0.file_name().unwrap().to_str().unwrap()));
    assert!(!raw.contains("ValueProbe") && !raw.contains("first documented probe"));
    let rows: Vec<Value> = raw
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    let profile = rows
        .iter()
        .find(|r| r["event"] == "completion_profile" && r["outcome"] == "completed")
        .unwrap();
    let local = &profile["local_candidates"];
    assert!(local["package_index_fallback_unique_files"].is_number());
    assert!(local["package_index_fallback_loads"].is_number());
    assert!(local["export_name_hits"].is_number());
    assert!(local["declaration_loads"]["auto_import_candidate"]["requests"].is_number());
    if bytes >= 512 * 1024 && rows[0]["mode"] == "default" {
        let summary = rows
            .iter()
            .find(|r| r["event"] == "cache_summary" && r["phase"] == "shutdown")
            .unwrap();
        let flights = summary["session_slow_flights"].as_array().unwrap();
        let locators = &summary["completion_locators"];
        assert_eq!(locators["entry_limit"], 32);
        assert_eq!(locators["byte_limit"], 16 * MIB);
        assert_eq!(locators["item_limit"], 8 * MIB);
        assert!(locators["producers"].as_u64().unwrap() >= 1);
        assert!(locators["entries"].as_u64().unwrap() >= 1);
        assert!(locators["bytes"].as_u64().unwrap() <= locators["peak_bytes"].as_u64().unwrap());
        assert!(locators["peak_bytes"].as_u64().unwrap() <= 16 * MIB as u64);
        assert!(
            local["export_routes"]["group_batch"]
                .as_u64()
                .unwrap_or_default()
                >= 1
        );
        for flight in flights {
            assert!(flight["object"].as_str().unwrap().starts_with("h:"));
        }
        let rejections = &summary["session_rejections"];
        assert!(
            local["export_routes"]["graph_slice"]
                .as_u64()
                .unwrap_or_default()
                >= 21,
            "{local}"
        );
        assert!(
            !rejections
                .as_array()
                .into_iter()
                .flatten()
                .any(|r| r["cache"] == "large_declarations")
        );
        assert!(!flights.iter().any(|f| f["artifact"] == "presentation"));
        let resolves = rows
            .iter()
            .filter(|row| row["event"] == "rpc_done" && row["method"] == "completionItem/resolve")
            .collect::<Vec<_>>();
        assert_eq!(resolves.len(), 20);
        let rpc = |method: &str| {
            rows.iter()
                .find(|row| row["event"] == "rpc_done" && row["method"] == method)
                .unwrap()
        };
        let start =
            |row: &Value| row["ts_ms"].as_f64().unwrap() - row["total_ms"].as_f64().unwrap();
        let end = resolves.last().unwrap()["ts_ms"].as_f64().unwrap();
        let completion = rpc("textDocument/completion");
        println!(
            "stdio timing {}",
            json!({
                "completion_ms": completion["total_ms"],
                "resolve_ms": resolves.iter().map(|row| &row["total_ms"]).collect::<Vec<_>>(),
                "twenty_ms": end - start(resolves[0]),
                "sequence_ms": end - start(completion),
            })
        );
        for row in resolves {
            assert_eq!(
                row["shared_disk"]["completion_docs"]["target_build"], 1,
                "{row}"
            );
            for artifact in ["declarations", "presentation"] {
                assert!(row["shared_disk"]["artifacts"][artifact]["producer_requested"].is_null());
            }
        }
        println!(
            "stdio attribution {}",
            json!({"locators":locators,"routes":local["export_routes"],"req_id":profile["req_id"],"sources":local["declaration_loads"],"waits":local["slow_declaration_waits"],
                "fallback_visits":local["package_index_fallback_files"],"unique":local["package_index_fallback_unique_files"],
                "loads":local["package_index_fallback_loads"],"producers":local["package_index_fallback_producers"],
                "rejections":rejections,"flights":flights})
        );
    }
}

#[test]
fn auto_import_and_resolve_over_stdio() {
    for lazy in [true, false] {
        exercise(1, 8, 16 * 1024, lazy);
    }
}

#[test]
fn shared_locator_summary_over_stdio() {
    exercise(1, 8, 512 * 1024, true);
}

#[test]
#[ignore = "release stdio smoke test with the calibrated generated dependency"]
fn oversized_auto_import_and_resolve_over_stdio() {
    exercise(RECORDS, CONSTANTS, 9 * MIB, true);
}

#[test]
fn short_session_flushes_before_exit_even_when_logging_is_unavailable() {
    for mode in ["default", "disabled", "failed"] {
        let project = Project::new(false);
        let log = project.0.join("short-session.jsonl");
        let options = match mode {
            "default" => json!({"env":{"RS_GOPLS_LOG_FILE":log}}),
            "failed" => json!({"env":{"RS_GOPLS_LOG_FILE":project.0}}),
            _ => Value::Null,
        };
        let mut client = Client::start_with_options(&project, Mode::Pull, json!({}), options);
        assert_eq!(client.request("shutdown", Value::Null), Value::Null);
        if mode == "default" {
            let rows = log_rows(&log);
            let snapshot = rows
                .iter()
                .find(|r| r["phase"] == "shutdown_request")
                .unwrap();
            assert_eq!(snapshot["event"], "cache_summary");
            assert!(snapshot["window_end_ms"].as_f64().unwrap() < 30_000.);
            assert!(snapshot["session_slow_flights"].is_array());
            assert!(snapshot["session_rejections"].is_array());
            assert!(!rows.iter().any(|r| r["phase"] == "shutdown"));
        }
        client.exit_after_shutdown();
        if mode == "default" {
            let rows = log_rows(&log);
            assert_eq!(rows.last().unwrap()["phase"], "shutdown");
            assert_eq!(
                rows.iter()
                    .filter(|r| r["phase"] == "shutdown_request")
                    .count(),
                1
            );
        } else {
            assert!(!log.exists());
        }
    }
}

fn log_rows(log: &std::path::Path) -> Vec<Value> {
    std::fs::read_to_string(log)
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect()
}

fn diverse_trace(records: usize, bytes: usize, cross_file: bool) {
    let project = Project::new(false);
    for dir in ["app", "values", "probe"] {
        std::fs::create_dir(project.0.join(dir)).unwrap();
    }
    project.write("go.mod", MODULE);
    project.write("app/main.go", "package main\nfunc main() {}\n");
    project.write(
        "probe/ready_test.go",
        "package probe\nvar graphReady = 1\nvar _ = graphReady\n",
    );
    let mut dependency = if bytes == FIELD_BYTES {
        many_intervals()
    } else {
        diverse(records, bytes, true, true)
    };
    if cross_file {
        dependency = dependency.replace("ValueObj ValueConfig", "ValueObj RemoteCount");
        project.write(
            "values/remote.go",
            "package values\ntype RemoteCount = uint32\n",
        );
    }
    assert_eq!(dependency.len(), bytes);
    project.write("values/generated.go", &dependency);
    let log = project.0.join("trace.jsonl");
    let mut client = Client::start_with_options(
        &project,
        Mode::Pull,
        json!({"textDocument":{"completion":{"completionItem":{
            "documentationFormat":["markdown"], "labelDetailsSupport":true,
            "resolveSupport":{"properties":["documentation","detail","additionalTextEdits"]}
        }}}}),
        json!({"env":{"RS_GOPLS_LOG_FILE":log}}),
    );
    let uri = project.uri("app/main.go");
    client.open(&uri, DIVERSE_CALLER);
    let ready = client.request(
        "textDocument/references",
        json!({
            "textDocument":{"uri":project.uri("probe/ready_test.go")},
            "position":{"line":1,"character":4}, "context":{"includeDeclaration":true}
        }),
    );
    assert_eq!(ready.as_array().unwrap().len(), 2);
    let params = json!({"textDocument":{"uri":uri},
        "position":{"line":DIVERSE_CURSOR.0,"character":DIVERSE_CURSOR.1},"context":{"triggerKind":1}});
    let result = client.request("textDocument/completion", params.clone());
    let items = result
        .as_array()
        .or_else(|| result["items"].as_array())
        .unwrap();
    for name in COMPLEX_NAMES {
        assert!(items.iter().any(|v| v["label"] == name), "missing {name}");
    }
    let mut first_doc = None;
    for name in doc_targets() {
        let item = items.iter().find(|v| v["label"] == name).unwrap();
        let doc = client.request("completionItem/resolve", item.clone());
        assert!(
            doc["documentation"]["value"]
                .as_str()
                .unwrap()
                .contains(&name)
        );
        assert!(
            doc["additionalTextEdits"][0]["newText"]
                .as_str()
                .unwrap()
                .contains(VALUES_IMPORT)
        );
        if first_doc.is_none() {
            first_doc = Some((item, doc));
        }
    }
    let repeated = client.request("textDocument/completion", params);
    assert_eq!(result, repeated);
    let (item, doc) = first_doc.unwrap();
    assert_eq!(doc, client.request("completionItem/resolve", item.clone()));
    client.request("shutdown", Value::Null);
    let rows = log_rows(&log);
    client.exit_after_shutdown();
    let cold = rows
        .iter()
        .find(|r| r["event"] == "completion_profile")
        .unwrap();
    let locator = rows
        .iter()
        .find(|r| {
            r["event"] == "completion_locator"
                && r["phase"] == "production"
                && r["source_bytes"] == bytes
        })
        .expect("missing target locator production");
    let subscriber = rows
        .iter()
        .find(|r| {
            r["event"] == "completion_locator"
                && r["phase"] == "subscriber"
                && r["flight_id"] == locator["flight_id"]
        })
        .unwrap();
    assert_eq!(subscriber["object"], locator["object"]);
    assert_eq!(subscriber["revision"], locator["revision"]);
    assert_eq!(subscriber["req_id"], cold["req_id"]);
    assert_eq!(subscriber["admission"], "admitted");
    assert_eq!(subscriber["limit_bytes"], 8 * MIB);
    for field in [
        "scan_ms",
        "verify_ms",
        "queue_ms",
        "production_ms",
        "total_ms",
        "proof_bytes",
        "proof_batches",
        "proof_omitted_count",
    ] {
        assert!(locator[field].is_number(), "{field}");
    }
    let fallback = rows
        .iter()
        .find(|r| r["event"] == "completion_export_fallback" && r["object"] == locator["object"]);
    if cross_file {
        let f = fallback.expect("unproven sibling alias must take the full path");
        assert_eq!(f["revision"], locator["revision"]);
        assert_eq!(f["req_id"], cold["req_id"]);
        assert_eq!(f["route"], "complex_type");
        assert_eq!(f["reason"], "nonlocal_type_identity");
        assert_eq!(f["candidate_kind"], "value");
        assert_eq!(f["declaration_lookup"], "producer_requested");
        assert!(f["flight_id"].is_number());
    } else {
        assert!(fallback.is_none(), "unexpected full path: {fallback:?}");
        if bytes == FIELD_BYTES {
            assert!(locator["proof_batches"].as_u64().unwrap() >= 2);
            assert!(locator["proof_omitted_count"].as_u64().unwrap() > 2500);
            assert!(locator["proof_bytes"].as_u64().unwrap() * 20 < bytes as u64);
            assert_eq!(
                cold["local_candidates"]["export_routes"]["graph_slice"],
                29 + INIT_DECLS
                    .lines()
                    .filter(|s| s.starts_with("var Value") || s.starts_with("const Value"))
                    .count()
            );
            // These counters span the whole workspace, including SDK candidates.
            // Match the dependency by object here and by path in Case::sample.
            for index in cold["slow_indexes"].as_array().unwrap() {
                assert_ne!(index["file"], locator["object"], "{index}");
                assert_ne!(index["bytes"], FIELD_BYTES, "{index}");
            }
        } else {
            assert_eq!(cold["local_candidates"]["export_routes"]["graph_slice"], 29);
        }
    }
    let snapshot = rows
        .iter()
        .find(|r| r["phase"] == "shutdown_request")
        .unwrap();
    let related = |field: &str| {
        snapshot[field]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["object"] == locator["object"])
            .collect::<Vec<_>>()
    };
    let rpc_rows = |method: &str| {
        rows.iter()
            .filter(|r| r["event"] == "rpc_done" && r["method"] == method)
            .collect::<Vec<_>>()
    };
    if bytes == FIELD_BYTES {
        assert!(related("session_rejections").is_empty());
        assert!(
            related("session_slow_flights")
                .iter()
                .all(|r| r["artifact"] == "completion_locator")
        );
    }
    let completions = rpc_rows("textDocument/completion");
    let resolves = rpc_rows("completionItem/resolve");
    assert_eq!((completions.len(), resolves.len()), (2, 21));
    let rpc = completions[0];
    let sequence = resolves[19]["ts_ms"].as_f64().unwrap()
        - (rpc["ts_ms"].as_f64().unwrap() - rpc["total_ms"].as_f64().unwrap());
    let raw = std::fs::read_to_string(log).unwrap();
    for private in [
        "ValueConfig",
        "RemoteCount",
        "ValueDoc00",
        "generated.go",
        "example.test/bench",
        "func padding",
        "r000_000",
    ] {
        assert!(!raw.contains(private), "private data in telemetry");
    }
    assert!(locator["object"].as_str().unwrap().starts_with("h:"));
    assert!(locator["revision"].as_str().unwrap().starts_with("h:"));
    println!(
        "S3 stdio {}",
        json!({"locator":locator,"subscriber":subscriber,"fallback":fallback,
        "flights":related("session_slow_flights"), "rejects":related("session_rejections"),
        "locator_cache":snapshot["completion_locators"], "phases":cold["phases_ms"],
        "request_parses":[cold["full_parses"],cold["declaration_parses"]], "slow_indexes":cold["slow_indexes"],
        "hot_rpc_ms":completions[1]["total_ms"], "sequence_ms":sequence,
        "first_resolve_ms":resolves[0]["total_ms"], "hot_resolve_ms":resolves[20]["total_ms"],
        "routes":cold["local_candidates"]["export_routes"], "rpc_ms":rpc["total_ms"]})
    );
}

#[test]
fn diverse_telemetry_correlates_locator_without_full_fallback() {
    diverse_trace(4, 384 * 1024, false);
}

#[test]
fn diverse_cross_file_alias_records_the_full_flight() {
    diverse_trace(4, 384 * 1024, true);
}

#[test]
#[ignore = "release stdio: three independent diverse 9 MiB cold sessions"]
fn diverse_three_cold_sessions() {
    for _ in 0..3 {
        diverse_trace(480, 9 * MIB, false);
    }
}

#[test]
#[ignore = "release stdio: PID 7232 sized file and thousands of independent omissions"]
fn many_intervals_over_stdio() {
    diverse_trace(0, FIELD_BYTES, false);
}
