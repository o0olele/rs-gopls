use std::fmt::Write;

use sha2::{Digest, Sha256};

use crate::telemetry::{capture_completion_stats, capture_shared_disk_stats};
use crate::workspace::CancelToken;

use super::*;

pub(super) const WARMUPS: usize = 5;
pub(super) const SAMPLES: usize = 30;
const KIB: usize = 1024;

struct Fixture {
    project: TestProject,
    engine: Engine,
    path: PathBuf,
    position: Position,
}

impl Fixture {
    fn new(file_count: usize, receiver_count: usize, comment_bytes: usize) -> Self {
        let project = TestProject::new();
        let padding = "x".repeat(comment_bytes);
        let mut files = Vec::with_capacity(file_count);
        for i in 0..file_count {
            let filename = format!("part_{i:03}.go");
            let mut source = String::from("package dep\n");
            if i < receiver_count {
                writeln!(source, "type T{i:03} struct {{ Field{i:03} int }}").unwrap();
                writeln!(source, "func (*T{i:03}) Method{i:03}() {{}}").unwrap();
            } else {
                writeln!(source, "const Constant{i:03} = {i}").unwrap();
            }
            if i + 1 == file_count {
                source.push_str("type Root struct {\n");
                for receiver in 0..receiver_count {
                    writeln!(source, "\tT{receiver:03}").unwrap();
                }
                source.push_str("}\n");
            }
            if !padding.is_empty() {
                writeln!(source, "\n/*{padding}*/").unwrap();
            }
            project.write(&format!("dep/{filename}"), &source);
            files.push(filename);
        }
        let (source, position) = marked(concat!(
            "package sample\nimport \"example.test/dep\"\n",
            "func call(root dep.Root) { _ = root.¦ }\n",
        ));
        let path = project.write("sample.go", &source);
        let mut engine = Engine::new(project.root.clone());
        let dependency_files = files.iter().map(String::as_str).collect::<Vec<_>>();
        install(
            &mut engine,
            listing(
                &project,
                &[
                    pkg(
                        &project.root,
                        "example.test/sample",
                        "sample",
                        &["sample.go"],
                    ),
                    pkg(
                        project.root.join("dep"),
                        "example.test/dep",
                        "dep",
                        &dependency_files,
                    ),
                ],
                false,
            ),
            false,
        );
        engine.open(path.clone(), source, 1).unwrap();
        Self {
            project,
            engine,
            path,
            position,
        }
    }

    fn capture(&self, trace: Option<Trace>) -> CompletionInput {
        self.engine.capture_completion(
            &self.path,
            self.position,
            CompletionClientCapabilities {
                snippet_support: true,
                label_details_support: true,
                insert_replace_support: true,
                resolve_documentation: true,
                ..Default::default()
            },
            trace,
            CancelToken::default(),
            false,
        )
    }
}

pub(super) fn ready(outcome: CompletionOutcome) -> Value {
    match outcome {
        CompletionOutcome::Ready(value, _) => value,
        CompletionOutcome::Failed(error) => panic!("completion failed: {error:#}"),
        _ => panic!("expected ready completion"),
    }
}

pub(super) fn response_digest(mut response: Value, project: &Path) -> String {
    fn relative_path(value: &mut Value, root: &Path) {
        let path = path_key(Path::new(value.as_str().unwrap()));
        let relative = path.strip_prefix(root).unwrap();
        *value = json!(
            relative
                .components()
                .map(|component| component.as_os_str().to_str().unwrap())
                .collect::<Vec<_>>()
                .join("/")
        );
    }

    let items = match &mut response {
        Value::Array(items) => items,
        Value::Object(list) => list.get_mut("items").unwrap().as_array_mut().unwrap(),
        _ => panic!("expected completion response"),
    };
    let uri = crate::protocol::path_uri(&project.join("sample.go")).unwrap();
    let root_key = path_key(project);
    for item in items {
        let Some(data) = item.get_mut("data") else {
            continue;
        };
        assert_eq!(data["uri"], json!(uri));
        data["uri"] = json!("file:///sample.go");
        if let Some(target) = data.get_mut("target").and_then(Value::as_object_mut) {
            relative_path(target.get_mut("file").unwrap(), &root_key);
            if let Some(disk) = target
                .get_mut("revision")
                .and_then(|revision| revision.get_mut("disk"))
            {
                relative_path(disk.get_mut("key").unwrap(), &root_key);
                let fields = disk.as_object_mut().unwrap();
                // Keep the stable revision fields and discard fixture-dependent filesystem metadata.
                for field in ["created", "modified", "identity"] {
                    fields.remove(field);
                }
            }
        }
    }
    format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&response).unwrap())
    )
}

pub(super) fn percentiles(mut samples: Vec<f64>) -> [f64; 2] {
    samples.sort_unstable_by(f64::total_cmp);
    [0.5, 0.95].map(|quantile| samples[(samples.len() as f64 * quantile).ceil() as usize - 1])
}

#[test]
#[ignore = "release benchmark with real disk files and 30 measured requests per fixture"]
fn local_candidates_hot_declarations() {
    for (name, files, receivers, comment_bytes) in [
        ("entries", 320, 88, 0),
        ("bytes", 128, 88, 192 * KIB),
        ("light", 8, 4, 0),
    ] {
        let fixture = Fixture::new(files, receivers, comment_bytes);
        let mut worker = CompletionWorker::default();
        let expected = ready(worker.run(fixture.capture(None)));
        let parsed: CompletionResponse = serde_json::from_value(expected.clone()).unwrap();
        let CompletionResponse::Array(items) = parsed else {
            panic!("expected a complete response, got {parsed:?}")
        };
        assert_eq!(items.len(), receivers * 3, "{name}");
        assert_labels(&items, &["Field000", "Method000", "T000"], &["Root"]);
        for _ in 1..WARMUPS {
            assert_eq!(ready(worker.run(fixture.capture(None))), expected);
        }

        let mut timings = Vec::with_capacity(SAMPLES);
        let mut hits = Vec::with_capacity(SAMPLES);
        let mut locks = Vec::with_capacity(SAMPLES);
        let mut metadata = Vec::with_capacity(SAMPLES);
        let mut counters = Value::Null;
        for _ in 0..SAMPLES {
            let trace = Trace::for_test(&fixture.path, fixture.position);
            let input = fixture.capture(Some(trace.clone()));
            let ((outcome, completion), disk) =
                capture_shared_disk_stats(|| capture_completion_stats(|| worker.run(input)));
            assert_eq!(ready(outcome), expected);
            timings.push(trace.phases()["local_candidates"]);
            assert_eq!(
                trace.body_reads(),
                (0, 0),
                "{name}: measured a cold request"
            );
            let mut disk_fields = json!({});
            disk.add_fields(&mut disk_fields);
            let disk = &disk_fields["shared_disk"];
            let count = |value: &Value| value.as_u64().unwrap_or_default() as f64;
            hits.push(count(&disk["artifacts"]["declarations"]["cache_hits"]));
            locks.push(count(&disk["mutex_acquired"]));
            counters = serde_json::to_value(completion).unwrap();
            let probes = &counters["metadata_recheck"];
            metadata.push(count(&probes["path_stats"]) + count(&probes["handle_probes"]));
        }
        println!(
            "{}",
            json!({
                "case": name,
                "files": files,
                "receivers": receivers,
                "source_padding_bytes": files * comment_bytes,
                "warmups": WARMUPS,
                "samples": SAMPLES,
                "percentiles": [50, 95],
                "declaration_hits": percentiles(hits),
                "shared_disk_locks": percentiles(locks),
                "metadata_probes": percentiles(metadata),
                "local_candidates_ms": percentiles(timings),
                "response_sha256": response_digest(expected, &fixture.project.root),
                "last_request_counters": counters,
            })
        );
    }
}
