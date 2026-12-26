use super::perf_p0::{SAMPLES, WARMUPS, percentiles};
use super::*;
use sha2::{Digest, Sha256};

#[path = "../../../../tests/support/auto_import_fixture.rs"]
mod fixture;
use fixture::*;

mod slice_fallback;

struct Fixture {
    project: TestProject,
    caller: PathBuf,
    target: PathBuf,
    names: Vec<String>,
}

impl Fixture {
    fn new(records: usize, constants: usize, bytes: usize) -> Self {
        let project = TestProject::new();
        project.write("go.mod", MODULE);
        let caller = project.write("app/main.go", CALLER);
        let target = project.write("model/generated.go", &generated(records, constants, bytes));
        project.write("model/small.go", SMALL);
        Self {
            project,
            caller,
            target,
            names: targets(),
        }
    }

    fn session(&self) -> LspSession {
        self.with_caps(feature_caps(
            &["documentation", "detail", "additionalTextEdits"],
            true,
        ))
    }

    fn with_caps(&self, caps: Value) -> LspSession {
        // A new engine, worker and disk cache for each cold sample. Test
        // workspaces have no persistent store. Exclude graph and SDK discovery.
        let workspace = self.workspace();
        let mut lsp = LspSession::new(&self.caller, caps);
        lsp.open(CALLER);
        install(&mut lsp.running().engine, workspace, false);
        lsp
    }

    fn workspace(&self) -> Workspace {
        listing(
            &self.project,
            &[
                pkg(
                    self.caller.parent().unwrap(),
                    "example.test/bench/app",
                    "main",
                    &["main.go"],
                ),
                pkg(
                    self.target.parent().unwrap(),
                    IMPORT,
                    "model",
                    &["generated.go", "small.go"],
                ),
            ],
            false,
        )
    }

    fn measure_weights(&self, name: &str, records: usize, constants: usize) {
        // Deliberately separate from measured requests so this cannot prewarm them.
        let mut engine = Engine::new(self.project.root.clone());
        let disk = engine.state.shared_disk.clone();
        let source = std::fs::read(&self.target).unwrap();
        let prepared = disk
            .load_declarations(engine.snapshot().parser(), &self.target, None, None, None)
            .unwrap();
        assert!(prepared.declarations.reliable_package_scope);
        let weights = prepared.declarations.weights();
        let core = prepared.declarations.cache_weight();
        let rejected = disk.large_core_rejections(&self.target);
        println!(
            "fixture {}",
            json!({
                "name": name, "records": records, "constants": constants, "bytes": source.len(),
                "sha256": format!("{:x}", Sha256::digest(&source)), "core": core,
                "parts": weights, "rejects": rejected.0, "rejected_bytes": rejected.1,
            })
        );
        assert_eq!(core, weights.index + weights.remaining);
        assert_eq!(
            weights.index,
            weights.symbols
                + weights.completion_metadata
                + weights.export_names
                + weights.other_index
        );
        if name == "dense" {
            assert!((38 * MIB..=44 * MIB).contains(&core));
            assert!((32 * MIB..=38 * MIB).contains(&weights.index));
            assert_eq!(rejected.0, 1);
            assert!(rejected.1 > 24 * MIB);
        } else {
            assert_eq!(rejected.0, 0);
        }
    }

    fn sample(&self, evict_syntax: bool) -> Sample {
        let mut lsp = self.session();
        let disk = lsp.running().engine.state.shared_disk.clone();
        let counts = || {
            [
                disk.projection_counts(&self.target).1,
                disk.presentation_builds(&self.target),
                disk.large_core_rejections(&self.target).0,
            ]
        };
        let position = Position::new(CURSOR.0, CURSOR.1);
        assert_eq!(counts(), [0; 3]);
        let start = Instant::now();
        lsp.complete(1, position);
        let cold = lsp.complete_results(1);
        let completion = start.elapsed();
        let after_cold = counts();
        if evict_syntax {
            disk.clear_full_cache();
            disk.clear_declaration_cache();
            disk.clear_presentation_cache();
            disk.clear_completion_docs();
        }
        assert_labels(
            &cold,
            &["val", "value", "ValueSmall", "VerifyAccount"],
            &["valuePrivate", "OtherValue"],
        );
        let mut first = Duration::ZERO;
        let mut results = Vec::with_capacity(self.names.len());
        for (i, name) in self.names.iter().enumerate() {
            let candidate = item(&cold, name);
            assert!(candidate.documentation.is_none());
            let before = Instant::now();
            let response = lsp.resolve(2 + i as i32, candidate);
            if i == 0 {
                first = before.elapsed();
            }
            results.push(response);
        }
        let sequence = start.elapsed();
        let after_sequence = counts();
        assert_eq!(
            after_sequence, after_cold,
            "resolve built a full projection"
        );
        let (parses, docs) = disk.doc_counts(&self.target);
        assert_eq!(docs, self.names.len());
        assert!(parses <= 1, "{parses} parses for {docs} targets");
        let large = std::fs::metadata(&self.target).unwrap().len() >= 9 * MIB as u64;
        if large {
            assert_eq!(after_cold, [0; 3]);
            assert_eq!(parses, 0);
        } else if evict_syntax {
            assert_eq!(parses, 1);
        }

        let before = Instant::now();
        lsp.complete(22, position);
        let hot = lsp.complete_results(22);
        let hot_completion = before.elapsed();
        let after_hot = counts();
        if large {
            assert_eq!(after_hot, [0; 3]);
        }
        let target = item(&hot, &self.names[0]);
        let before = Instant::now();
        let again = lsp.resolve(23, target);
        let hot_resolve = before.elapsed();
        let end = counts();
        assert_eq!(end, after_hot);
        assert_eq!(disk.doc_counts(&self.target), (parses, docs));
        let undocumented = item(&hot, "VerifyAccount");
        for id in [24, 25] {
            let response = lsp.resolve(id, undocumented).result.unwrap();
            assert!(response["documentation"].is_null());
        }
        assert_eq!(disk.doc_counts(&self.target), (parses, docs + 1));
        assert_eq!(counts(), end);

        assert_eq!(cold, hot);
        assert_eq!(results[0].result, again.result);
        let mut resolved = Vec::with_capacity(results.len());
        for (name, response) in self.names.iter().zip(results) {
            let result = response.result.unwrap();
            assert!(
                result["documentation"]["value"]
                    .as_str()
                    .unwrap()
                    .contains(name)
            );
            assert!(
                result["additionalTextEdits"][0]["newText"]
                    .as_str()
                    .unwrap()
                    .contains(IMPORT)
            );
            assert_eq!(
                path_key(Path::new(
                    result["data"]["target"]["file"].as_str().unwrap()
                )),
                path_key(&self.target)
            );
            let mut visible: CompletionItem = serde_json::from_value(result).unwrap();
            visible.data = None;
            resolved.push(visible);
        }
        let delta = |end: [usize; 3], start: [usize; 3]| std::array::from_fn(|i| end[i] - start[i]);
        Sample {
            ordered_labels: cold.into_iter().map(|item| item.label).collect(),
            resolved,
            times: [
                completion,
                hot_completion,
                first,
                hot_resolve,
                sequence,
                sequence - completion,
            ]
            .map(|t| t.as_secs_f64() * 1000.0),
            parses,
            builds: [
                after_cold,
                delta(after_hot, after_sequence),
                delta(after_sequence, after_cold),
                delta(end, after_hot),
            ],
        }
    }
}

struct Sample {
    ordered_labels: Vec<String>,
    resolved: Vec<CompletionItem>,
    times: [f64; 6],
    parses: usize,
    // For each operation: DeclarationCore builds, presentation builds, oversized rejections.
    builds: [[usize; 3]; 4],
}

#[test]
fn small_lsp_sequence() {
    let fixture = Fixture::new(1, 8, 16 * 1024);
    fixture.measure_weights("light", 1, 8);
    let lazy = fixture.sample(true);
    fixture.eager_first(&lazy);
}

#[test]
fn one_locator_across_grades_and_small_file_even_when_shared_admission_fails() {
    let fixture = Fixture::new(1, 8, 512 * 1024);
    let large = generated(1, 8, 512 * 1024).replacen(
        "package model\n",
        "package model\nimport t \"time\"\nvar stamp t.Time\nvar Va uint32\nvar VAST uint32\n",
        1,
    );
    fixture.project.write("model/generated.go", &large);
    let (text, position) = marked(&CALLER.replace("\t\tva\n", "\t\tVa¦\n"));
    let mut lsp = fixture.session();
    lsp.replace(&text, 2);
    let disk = lsp.running().engine.state.shared_disk.clone();
    disk.set_locator_limits(32, 16 * MIB, 1);
    let run = |lsp: &mut LspSession| {
        let (result, stats) = crate::telemetry::capture_completion_stats(|| {
            budget_worker_response(
                &mut worker::CompletionWorker::default(),
                &lsp.running().engine,
                &fixture.caller,
                position,
            )
        });
        let CompletionResponse::Array(items) = result else {
            panic!("incomplete response")
        };
        assert_labels(
            &items,
            &[
                "Va",
                "ValueProbe",
                "ValueProbe18",
                "ValueSmall",
                "VAST",
                "VerifyAccount",
            ],
            &["OtherValue"],
        );
        let row = json!(stats);
        assert_eq!(row["export_routes"]["group_batch"], 1, "{row}");
        assert_eq!(row["export_routes"]["graph_slice"], 23, "{row}");
        assert!(
            row["export_routes"]["small_file"]
                .as_u64()
                .unwrap_or_default()
                >= 1
        );
        items
    };
    let first = run(&mut lsp);
    let stats = disk.locator_stats();
    assert_eq!(
        (
            stats.producers,
            stats.hits,
            stats.oversized_rejects,
            stats.entries
        ),
        (1, 0, 1, 0)
    );
    assert_eq!(disk.locator_imports(&fixture.target), 1);
    assert_eq!(disk.locator_refs(&fixture.target), 0);
    assert_eq!(run(&mut lsp), first);
    assert_eq!(disk.locator_builds(&fixture.target), 2);
    assert_eq!(disk.locator_imports(&fixture.target), 2);
    assert_eq!(disk.locator_refs(&fixture.target), 0);
    // An eager request uses the same rejected locator through doc delivery.
    let mut eager = fixture.with_caps(feature_caps(&[], true));
    let disk = eager.running().engine.state.shared_disk.clone();
    disk.set_locator_limits(32, 16 * MIB, 1);
    eager.replace(&text, 2);
    eager.complete(1, position);
    let results = eager.complete_results(1);
    assert!(item(&results, "ValueProbe18").documentation.is_some());
    assert_eq!(disk.doc_counts(&fixture.target), (0, 0));
    assert_eq!(disk.locator_builds(&fixture.target), 1);
    assert_eq!(disk.locator_imports(&fixture.target), 1);
    assert_eq!(disk.locator_refs(&fixture.target), 0);
    assert_eq!(disk.projection_counts(&fixture.target), (0, 0));
}

#[test]
fn locator_survives_a_graph_refresh_but_old_targets_do_not() {
    let fixture = Fixture::new(1, 8, 512 * 1024);
    let mut lsp = fixture.session();
    let disk = lsp.running().engine.state.shared_disk.clone();
    let position = Position::new(CURSOR.0, CURSOR.1);
    lsp.complete(1, position);
    let initial = lsp.complete_results(1);
    let target = item(&initial, "ValueProbe");
    let doc = lsp.resolve(2, target).result.unwrap()["documentation"].clone();
    let go_mod = crate::protocol::path_uri(&fixture.project.root.join("go.mod")).unwrap();
    lsp.notify(
        "workspace/didChangeWatchedFiles",
        json!({"changes":[{"uri":go_mod,"type":2}]}),
    );
    lsp.flush_watches();
    assert_eq!(lsp.resolve(3, target).error.unwrap().code, -32801);
    install(&mut lsp.running().engine, fixture.workspace(), false);
    lsp.complete(4, position);
    let next = lsp.complete_results(4);
    assert_eq!(
        lsp.resolve(5, item(&next, "ValueProbe")).result.unwrap()["documentation"],
        doc
    );
    assert_eq!(disk.locator_builds(&fixture.target), 1);
    assert_eq!(disk.locator_refs(&fixture.target), 1);
    disk.clear_locators();
    assert_eq!(disk.locator_refs(&fixture.target), 0);
    lsp.complete(6, position);
    assert_eq!(lsp.complete_results(6), next);
    assert_eq!(disk.locator_builds(&fixture.target), 2);
}

#[test]
fn dense_export_scoring_and_eager_docs_never_parse_the_whole_file() {
    let fixture = Fixture::new(RECORDS, CONSTANTS, 9 * MIB);
    for marker in ["va¦", "val: va¦"] {
        for eager in [false, true] {
            let mut lsp = if eager {
                fixture.with_caps(feature_caps(&["additionalTextEdits"], true))
            } else {
                fixture.session()
            };
            let disk = lsp.running().engine.state.shared_disk.clone();
            let (text, position) = marked(&CALLER.replace("\t\tva\n", &format!("\t\t{marker}\n")));
            lsp.replace(&text, 2);
            lsp.complete(1, position);
            let result = lsp.complete_results(1);
            assert_labels(
                &result,
                &["ValueProbe", "ValidateProbe", "VerifyAccount"],
                &["OtherValue"],
            );
            assert_eq!(item(&result, "ValueProbe").documentation.is_some(), eager);
            assert_eq!(
                disk.projection_counts(&fixture.target),
                (0, 0),
                "{marker} eager={eager}"
            );
            assert_eq!(disk.presentation_builds(&fixture.target), 0);
            assert_eq!(disk.doc_counts(&fixture.target).0, 0);
            assert_eq!(disk.locator_builds(&fixture.target), 1);
            let stats = disk.locator_stats();
            assert_eq!((stats.entries, stats.oversized_rejects), (1, 0));
            assert_eq!(stats.bytes, stats.peak_bytes);
            assert!((MIB..4 * MIB).contains(&stats.bytes), "{}", stats.bytes);
            if !eager {
                disk.clear_completion_docs();
                for (i, name) in fixture.names.iter().enumerate() {
                    let value = lsp
                        .resolve(2 + i as i32, item(&result, name))
                        .result
                        .unwrap();
                    assert!(
                        value["documentation"]["value"]
                            .as_str()
                            .unwrap()
                            .contains(name)
                    );
                }
                assert_eq!(disk.doc_counts(&fixture.target), (0, 20));
                assert_eq!(disk.locator_builds(&fixture.target), 2);
                assert_eq!(disk.projection_counts(&fixture.target), (0, 0));
                assert_eq!(disk.presentation_builds(&fixture.target), 0);
            }
        }
    }
}

#[test]
fn sliced_candidates_and_docs_match_the_full_index() {
    let fixture = Fixture::new(1, 8, 16 * 1024);
    let dependency = r#"package model
import ( elsewhere "example.test/elsewhere"; _ "unsafe" )
// Group documentation.
var (
    ValueA, ValueB uint32 // first pair
    // Deprecated: choose ValueA.
    ValueC = 42 // second
    ValueD elsewhere.Count
)
// Constants.
const (
    ValueE uint32 = 1
    // ValueF only.
    ValueF = 5 // tail
)
// Types.
type (
    ValueG[T any] struct{ Field T }
    ValueH interface { Read() }
)
// Validate probe.
//go:noinline
func Validate(
    a string,
) uint32 { return 5 }
var ValueNone string
var valuePrivate uint32
"#;
    fixture.project.write("model/generated.go", dependency);
    for (imports, expression) in [
        ("", "S{va¦}"),
        ("", "S{x: 1, va¦}"),
        ("", "S{val: va¦}"),
        ("", "S{\n va¦\n}"),
        ("", "va¦"),
        ("var model int", "va¦"),
        ("import alias \"example.test/bench/model\"", "alias.Va¦"),
        ("import . \"example.test/bench/model\"", "Va¦"),
        ("import _ \"example.test/bench/model\"", "va¦"),
    ] {
        let (text, position) = marked(&format!(
            "package main\n{imports}\ntype S struct{{val,x uint32}}\nvar _ = {expression}\n"
        ));
        for eager in [true, false] {
            let run = |sliced: bool| {
                let mut lsp = if eager {
                    fixture.with_caps(feature_caps(&[], true))
                } else {
                    fixture.session()
                };
                let disk = lsp.running().engine.state.shared_disk.clone();
                disk.force_export_slices(sliced);
                lsp.replace(&text, 2);
                lsp.complete(1, position);
                let items = lsp.complete_results(1);
                let docs = items
                    .iter()
                    .filter(|item| item.label.starts_with("Va"))
                    .enumerate()
                    .map(|(i, item)| lsp.resolve(2 + i as i32, item).result.unwrap())
                    .collect::<Vec<_>>();
                if imports.is_empty() && expression == "S{va¦}" {
                    assert_labels(
                        &items,
                        &[
                            "val", "ValueA", "ValueB", "ValueC", "ValueF", "ValueG", "ValueH",
                            "Validate",
                        ],
                        &["valuePrivate"],
                    );
                    // The qualified type and generic head can require a
                    // full proof in positional mode. Compare their edits too.
                }
                (items, docs)
            };
            let (full, full_docs) = run(false);
            let (light, light_docs) = run(true);
            assert_eq!(labels(&light), labels(&full), "{text}");
            for (a, b) in light.iter().zip(&full) {
                assert_eq!(a, b, "{text}");
            }
            assert_eq!(light_docs, full_docs, "{text}");
        }
    }
}

#[test]
fn inherited_constants_method_sets_and_uncertain_headers_keep_full_semantics() {
    let fixture = Fixture::new(1, 8, 16 * 1024);
    for (dependency, ty, route) in [
        (
            "const (Base uint32 = iota; ValueNext)",
            "uint32",
            "unreliable_syntax",
        ),
        (
            "const (Base uint32 = iota; ValueNext;)",
            "uint32",
            "inherited_const",
        ),
        (
            "type Widget struct{}\nfunc (Widget) Read(){}\nvar ValueReader Widget\nvar VerifyAccount Widget",
            "interface{Read()}",
            "method_set",
        ),
        (
            "func ValueCallback(x uint32) uint32 { return x }",
            "func(uint32) uint32",
            "complex_type",
        ),
        (
            "func get() uint32{return 1}\nvar ValueInferred = get()",
            "uint32",
            "inference",
        ),
        (
            "var ValueBeforeError uint32\nfunc incomplete( ",
            "uint32",
            "unreliable_syntax",
        ),
    ] {
        fixture.project.write(
            "model/generated.go",
            &format!("package model\n{dependency}\n"),
        );
        let run = |enabled| {
            let mut lsp = fixture.session();
            let disk = lsp.running().engine.state.shared_disk.clone();
            disk.force_export_slices(enabled);
            if enabled && route == "method_set" {
                let input = disk.read(&fixture.target, None, None).unwrap();
                assert!(disk.completion_locator(&input, None).unwrap().is_some());
            }
            let (text, position) = marked(&format!(
                "package main\ntype S struct{{val {ty}}}\nvar _ = S{{val: va¦}}\n"
            ));
            lsp.replace(&text, 2);
            let mut worker = worker::CompletionWorker::default();
            let (response, stats) = crate::telemetry::capture_completion_stats(|| {
                budget_worker_response(
                    &mut worker,
                    &lsp.running().engine,
                    &fixture.caller,
                    position,
                )
            });
            if enabled {
                let stats = json!(stats);
                assert!(
                    stats["export_routes"][route].as_u64().unwrap_or_default() > 0,
                    "{route} {stats}"
                );
                assert_eq!(disk.projection_counts(&fixture.target).1, 1);
                let reason = match route {
                    "method_set" => Some("required_methods"),
                    "complex_type" => Some("callable_signature"),
                    "inference" => Some("initializer_call"),
                    _ => None,
                };
                if let Some(reason) = reason {
                    assert_eq!(stats["export_fallback_reasons"][reason], 1, "{stats}");
                }
                let loads = &stats["declaration_loads"];
                let direct = loads["auto_import_candidate"]["producers"]
                    .as_u64()
                    .unwrap_or_default();
                if route == "unreliable_syntax" {
                    // A missing names summary may require a complete read
                    // while planning, before candidate expansion begins.
                    let planning = loads["auto_import_unknown_names"]["producers"]
                        .as_u64()
                        .unwrap_or_default();
                    assert_eq!(direct + planning, 1, "{loads}");
                } else {
                    assert_eq!(direct, 1, "{route} {loads}");
                }
                assert_eq!(loads["other"]["producers"].as_u64().unwrap_or_default(), 0);
                if route == "method_set" {
                    assert_eq!(stats["export_routes"][route], 1);
                    assert_eq!(disk.locator_builds(&fixture.target), 1);
                    assert!(disk.locator_stats().hits > 0);
                }
            }
            response
        };
        assert_eq!(run(false), run(true), "{route}");
    }
}

#[test]
fn sliced_disk_targets_are_invalidated_by_an_overlay_and_close() {
    let fixture = Fixture::new(1, 8, 16 * 1024);
    let mut lsp = fixture.session();
    let disk = lsp.running().engine.state.shared_disk.clone();
    disk.force_export_slices(true);
    let position = Position::new(CURSOR.0, CURSOR.1);
    lsp.complete(1, position);
    let items = lsp.complete_results(1);
    let original = item(&items, "ValueProbe");
    let first = lsp.resolve(2, original).result.unwrap();
    assert!(
        first["documentation"]["value"]
            .as_str()
            .unwrap()
            .contains("first documented probe")
    );
    assert_eq!(disk.locator_builds(&fixture.target), 1);
    lsp.running()
        .engine
        .open(
            fixture.target.clone(),
            "package model\n// Live probe.\nvar ValueProbe string\n".into(),
            1,
        )
        .unwrap();
    assert_eq!(lsp.resolve(3, original).error.unwrap().code, -32801);
    lsp.complete(4, position);
    let live = lsp.complete_results(4);
    let overlay = item(&live, "ValueProbe");
    let response = lsp.resolve(5, overlay).result.unwrap();
    assert!(
        response["documentation"]["value"]
            .as_str()
            .unwrap()
            .contains("Live probe.")
    );
    lsp.running().engine.close(&fixture.target);
    assert_eq!(lsp.resolve(6, overlay).error.unwrap().code, -32801);
    lsp.complete(7, position);
    let restored = lsp.complete_results(7);
    let last = lsp
        .resolve(8, item(&restored, "ValueProbe"))
        .result
        .unwrap();
    assert_eq!(first["documentation"], last["documentation"]);
    lsp.running()
        .engine
        .open(
            fixture.target.clone(),
            "package model\n// Next probe.\nvar ValueProbe string\n".into(),
            1,
        )
        .unwrap();
    assert_eq!(lsp.resolve(9, overlay).error.unwrap().code, -32801);
    assert_eq!(
        lsp.resolve(10, item(&restored, "ValueProbe"))
            .error
            .unwrap()
            .code,
        -32801
    );
    lsp.complete(11, position);
    let reopened = lsp.complete_results(11);
    let current = item(&reopened, "ValueProbe");
    let updated = lsp.resolve(12, current).result.unwrap();
    assert!(
        updated["documentation"]["value"]
            .as_str()
            .unwrap()
            .contains("Next probe.")
    );
    lsp.running().engine.close(&fixture.target);
    assert_eq!(lsp.resolve(13, current).error.unwrap().code, -32801);
    assert_eq!(disk.projection_counts(&fixture.target), (0, 0));
}

#[test]
fn sdk_slice_preserves_qualified_edits_and_signatures() {
    let (project, _, path) = engine();
    let run = |sliced| {
        let mut engine = Engine::new(project.root.clone());
        install(&mut engine, project.workspace(&["sample.go"], false), true);
        engine.state.shared_disk.force_export_slices(sliced);
        let (_, position) = open(
            &mut engine,
            &path,
            "package sample\nvar _, _ = json.Mar¦\n",
            1,
        );
        let (results, stats) = crate::telemetry::capture_completion_stats(|| {
            items(
                &mut engine,
                &path,
                position,
                &CompletionClientCapabilities::default(),
            )
        });
        if sliced {
            let stats = json!(stats);
            assert!(
                stats["export_routes"]["sdk_slice"]
                    .as_u64()
                    .unwrap_or_default()
                    > 0,
                "{stats}"
            );
        }
        assert!(item(&results, "Marshal").documentation.is_some());
        results
    };
    assert_eq!(run(false), run(true));
}

#[test]
fn slices_preserve_the_thousand_item_boundary() {
    let fixture = Fixture::new(1, 8, 16 * 1024);
    for count in [1000, 1001] {
        fixture.project.write(
            "model/generated.go",
            &budget_exports("model", "Result", count),
        );
        let run = |sliced| {
            let mut lsp = fixture.session();
            let disk = lsp.running().engine.state.shared_disk.clone();
            disk.force_export_slices(sliced);
            let (text, position) = marked("package main\nvar _ = model.Result¦\n");
            lsp.replace(&text, 2);
            lsp.complete(1, position);
            let response = lsp.completion_response(1);
            if sliced {
                assert_eq!(disk.projection_counts(&fixture.target).1, 0);
            }
            response
        };
        let full = run(false);
        let light = run(true);
        assert_eq!(light, full);
        match light {
            CompletionResponse::Array(items) => {
                assert_eq!(count, 1000);
                assert_eq!(items.len(), 1000);
            }
            CompletionResponse::List(list) => {
                assert_eq!(count, 1001);
                assert!(list.is_incomplete);
                assert_eq!(list.items.len(), 1000);
            }
        }
    }
}

#[test]
fn eager_and_lazy_targets_agree_and_existing_documentation_is_preserved() {
    let fixture = Fixture::new(1, 8, 16 * 1024);
    for markdown in [false, true] {
        let mut lazy = fixture.with_caps(feature_caps(
            &["documentation", "additionalTextEdits"],
            markdown,
        ));
        let mut eager = fixture.with_caps(feature_caps(&["additionalTextEdits"], markdown));
        let mut queried = Vec::new();
        for session in [&mut lazy, &mut eager] {
            session.complete(1, Position::new(CURSOR.0, CURSOR.1));
            queried.push(session.complete_results(1));
        }
        let eager_disk = eager.running().engine.state.shared_disk.clone();
        let lazy_disk = lazy.running().engine.state.shared_disk.clone();
        let before = eager_disk.doc_counts(&fixture.target);
        assert_eq!(before, (1, 21));
        assert_eq!(lazy_disk.doc_counts(&fixture.target), (0, 0));
        for (i, name) in fixture.names.iter().enumerate() {
            let plain = item(&queried[1], name);
            let deferred = item(&queried[0], name);
            assert!(plain.documentation.is_some() && deferred.documentation.is_none());
            assert!(plain.additional_text_edits.is_none());
            let id = 2 + i as i32;
            let loaded = lazy.resolve(id, deferred).result.unwrap();
            let edited = eager.resolve(id, plain).result.unwrap();
            assert_eq!(edited["documentation"], loaded["documentation"]);
            assert_eq!(
                edited["documentation"]["kind"],
                if markdown { "markdown" } else { "plaintext" }
            );
            assert_eq!(edited["additionalTextEdits"], loaded["additionalTextEdits"]);
        }
        assert_eq!(eager_disk.doc_counts(&fixture.target), before);
        assert_eq!(lazy_disk.doc_counts(&fixture.target), (1, 20));
        assert_eq!(eager_disk.presentation_builds(&fixture.target), 0);
        assert_eq!(lazy_disk.presentation_builds(&fixture.target), 0);
        let mut original = item(&queried[0], "VerifyAccount").clone();
        original.documentation = Some(lsp_types::Documentation::String("already supplied".into()));
        let result = lazy.resolve(31, &original).result.unwrap();
        assert_eq!(result["documentation"], "already supplied");
        assert_eq!(lazy_disk.doc_counts(&fixture.target), (1, 20));
    }
}

#[test]
fn cancelled_prefix_and_retry_share_the_inflight_declaration() {
    use crate::semantic::shared_disk::CacheEvent;
    use crossbeam_channel::bounded;

    let fixture = Fixture::new(1, 8, 16 * 1024);
    let mut lsp = fixture.session();
    let disk = lsp.running().engine.state.shared_disk.clone();
    let key = path_key(&fixture.target);
    let (entered, started) = bounded(1);
    let (joined, waiting) = bounded(1);
    let (release, blocked) = bounded(1);
    let timeout = Duration::from_secs(10);
    disk.set_hook(Some(Arc::new(move |path, event| {
        if path == key {
            match event {
                CacheEvent::Declarations => {
                    let _ = entered.try_send(());
                    let _ = blocked.recv_timeout(timeout * 3);
                }
                CacheEvent::WaitDeclarations => {
                    let _ = joined.try_send(());
                }
                _ => {}
            }
        }
    })));
    lsp.replace(&CALLER.replace("\t\tva\n", "\t\tv\n"), 2);
    lsp.complete(1, Position::new(CURSOR.0, CURSOR.1 - 1));
    lsp.start_completion_step();
    started.recv_timeout(timeout).unwrap();
    lsp.notify("$/cancelRequest", json!({"id":1}));
    lsp.error(1, -32800);
    lsp.step_completion();
    lsp.replace(CALLER, 3);
    lsp.complete(2, Position::new(CURSOR.0, CURSOR.1));
    lsp.start_completion_step();
    let retry = waiting.recv_timeout(timeout);
    disk.set_hook(None);
    let _ = release.send(());
    retry.expect("second request did not join the existing producer");
    assert_labels(
        &lsp.complete_results(2),
        &["val", "ValueProbe"],
        &["valuePrivate"],
    );
    assert_eq!(disk.projection_counts(&fixture.target).1, 1);
}

#[test]
fn profile_distinguishes_import_expansion_from_existing_bindings() {
    let fixture = Fixture::new(1, 8, 16 * 1024);
    for (marker, origin) in [
        (CALLER.replace("\t\tva", "\t\tva¦"), "auto_import_candidate"),
        (
            format!("package main\nimport \"{IMPORT}\"\nvar _ = model.Va¦\n"),
            "existing_import",
        ),
    ] {
        let mut lsp = fixture.session();
        let (text, position) = marked(&marker);
        lsp.replace(&text, 2);
        let mut worker = worker::CompletionWorker::default();
        let (response, stats) = crate::telemetry::capture_completion_stats(|| {
            budget_worker_response(
                &mut worker,
                &lsp.running().engine,
                &fixture.caller,
                position,
            )
        });
        let CompletionResponse::Array(items) = response else {
            panic!("unexpected omission")
        };
        assert_labels(&items, &["ValueProbe"], &["valuePrivate"]);
        let row = json!(stats);
        let counts = &row["declaration_loads"][origin];
        assert!(counts["requests"].as_u64().unwrap_or_default() > 0, "{row}");
        assert!(
            counts["disk_loads"].as_u64().unwrap_or_default() > 0,
            "{row}"
        );
        assert!(!row.to_string().contains("ValueProbe"));
    }
}

#[test]
#[ignore = "release control: evict even the elided syntax before each resolve sequence"]
fn resolve_without_retained_syntax() {
    let fixture = Fixture::new(RECORDS, CONSTANTS, 9 * MIB);
    let mut lsp = fixture.session();
    let disk = lsp.running().engine.state.shared_disk.clone();
    lsp.complete(1, Position::new(CURSOR.0, CURSOR.1));
    let candidates = lsp.complete_results(1);
    disk.clear_full_cache();
    disk.clear_declaration_cache();
    disk.clear_presentation_cache();
    let before = disk.projection_counts(&fixture.target);
    let mut cold = Vec::new();
    let mut twenty = Vec::new();
    let mut id = 2;
    for i in 0..WARMUPS + SAMPLES {
        disk.clear_completion_docs();
        let parses = disk.doc_counts(&fixture.target).0;
        let start = Instant::now();
        let mut first = Duration::ZERO;
        for (index, name) in fixture.names.iter().enumerate() {
            let response = lsp.resolve(id, item(&candidates, name));
            if index == 0 {
                first = start.elapsed();
            }
            assert!(
                response.result.unwrap()["documentation"]["value"]
                    .as_str()
                    .unwrap()
                    .contains(name)
            );
            id += 1;
        }
        let elapsed = start.elapsed();
        assert_eq!(disk.doc_counts(&fixture.target).0, parses);
        assert_eq!(disk.projection_counts(&fixture.target), before);
        assert_eq!(disk.presentation_builds(&fixture.target), 0);
        if i >= WARMUPS {
            cold.push(first.as_secs_f64() * 1000.);
            twenty.push(elapsed.as_secs_f64() * 1000.);
        }
    }
    println!(
        "syntax_evicted n={} cold_max_ms={} twenty_max_ms={} cold_ms={:?} twenty_ms={:?} usage={:?} locator_bytes={}",
        SAMPLES,
        cold.iter().copied().fold(0.0, f64::max),
        twenty.iter().copied().fold(0.0, f64::max),
        percentiles(cold),
        percentiles(twenty),
        disk.doc_cache_usage(),
        disk.locator_bytes()
    );
}

#[test]
#[ignore = "release baseline, generated dependency and 30 measured LSP sequences per fixture"]
fn completion_and_resolve() {
    for (name, records, constants, bytes) in [
        ("dense", RECORDS, CONSTANTS, 9 * MIB),
        ("padded", 1, 8, 9 * MIB),
        ("light", 1, 8, 16 * 1024),
    ] {
        let fixture = Fixture::new(records, constants, bytes);
        fixture.measure_weights(name, records, constants);
        let evicted = fixture.sample(true);
        println!(
            "evicted {name} cold_resolve_ms={} twenty_ms={} parses={}",
            evicted.times[2], evicted.times[5], evicted.parses
        );
        for _ in 0..WARMUPS {
            fixture.sample(false);
        }
        let mut samples = Vec::with_capacity(SAMPLES);
        for i in 0..SAMPLES {
            let sample = fixture.sample(false);
            println!(
                "sample {}",
                json!({"fixture":name,"i":i,"ms":sample.times,"builds":sample.builds})
            );
            samples.push(sample);
        }
        let mut summary = json!({"fixture":name,"warmups":WARMUPS,"n":SAMPLES});
        // Measure eager separately so the original lazy sequence remains
        // comparable to P0. Each call gets its own engine and cold caches.
        for _ in 0..WARMUPS {
            fixture.eager_first(&evicted);
        }
        let eager: Vec<_> = samples
            .iter()
            .map(|lazy| fixture.eager_first(lazy))
            .collect();
        summary["eager_first"] =
            json!({"max":eager.iter().copied().fold(0.0,f64::max),"p50_p95":percentiles(eager)});
        summary["doc_parses"] = json!(samples.iter().map(|s| s.parses).sum::<usize>());
        for (i, label) in [
            "cold_completion",
            "hot_completion",
            "cold_resolve",
            "hot_resolve",
            "sequence",
            "twenty_resolve",
        ]
        .iter()
        .enumerate()
        {
            let times: Vec<_> = samples.iter().map(|s| s.times[i]).collect();
            summary[label] = json!({"max":times.iter().copied().fold(0.0,f64::max),"p50_p95":percentiles(times)});
        }
        for (i, label) in [
            "cold_completion_builds",
            "hot_completion_builds",
            "twenty_resolve_builds",
            "hot_resolve_builds",
        ]
        .iter()
        .enumerate()
        {
            let totals: [usize; 3] =
                std::array::from_fn(|k| samples.iter().map(|s| s.builds[i][k]).sum());
            summary[label] = json!(totals);
        }
        println!("baseline {summary}");
    }
}

impl Fixture {
    fn eager_first(&self, lazy: &Sample) -> f64 {
        let mut lsp = self.with_caps(feature_caps(&[], true));
        let disk = lsp.running().engine.state.shared_disk.clone();
        let start = Instant::now();
        lsp.complete(1, Position::new(CURSOR.0, CURSOR.1));
        let items = lsp.complete_results(1);
        let ms = start.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(labels(&items), lazy.ordered_labels);
        for expected in &lazy.resolved {
            let mut eager = item(&items, &expected.label).clone();
            // The opaque resolve ticket is specific to a client and session.
            eager.data = None;
            assert_eq!(&eager, expected);
        }
        for (name, insert, imports) in [
            ("val", "val: ", 0),
            ("ValueProbe", "model.ValueProbe", 1),
            ("ValidateProbe", "model.ValidateProbe()", 1),
        ] {
            let accepted = apply(CALLER, item(&items, name)).replace("$0", "");
            assert!(accepted.contains(&format!("\t\t{insert}\n")), "{accepted}");
            assert_eq!(accepted.matches(IMPORT).count(), imports);
        }
        assert_eq!(disk.presentation_builds(&self.target), 0);
        if std::fs::metadata(&self.target).unwrap().len() >= 9 * MIB as u64 {
            assert_eq!(disk.projection_counts(&self.target), (0, 0));
            assert_eq!(disk.doc_counts(&self.target), (0, 0));
            assert_eq!(disk.locator_builds(&self.target), 1);
        }
        ms
    }
}

#[test]
fn dense_value_position_scores_the_sliced_function_result() {
    let fixture = Fixture::new(RECORDS, CONSTANTS, 9 * MIB);
    let mut lsp = fixture.session();
    let disk = lsp.running().engine.state.shared_disk.clone();
    let (text, position) = marked(&CALLER.replace("\t\tva\n", "\t\tval: va¦\n"));
    lsp.replace(&text, 2);
    let (response, stats) = crate::telemetry::capture_completion_stats(|| {
        budget_worker_response(
            &mut worker::CompletionWorker::default(),
            &lsp.running().engine,
            &fixture.caller,
            position,
        )
    });
    let CompletionResponse::Array(items) = response else {
        panic!("unexpected incomplete response")
    };
    assert_labels(&items, &["value", "ValueProbe", "ValidateProbe"], &["val"]);
    assert!(stats.expected_weight.full_scores > 0);
    assert!(stats.expected_weight.single_results > 0);
    assert_eq!(disk.projection_counts(&fixture.target), (0, 0));
    assert_eq!(disk.presentation_builds(&fixture.target), 0);
    let input = disk.read(&fixture.target, None, None).unwrap();
    let checked = disk
        .completion_locator(&input, None)
        .unwrap()
        .unwrap()
        .proof_bytes;
    println!("dense declaration proof input bytes={checked}");
    assert!(checked < 64 * 1024, "{checked}");
    assert_eq!(disk.locator_builds(&fixture.target), 1);
}

#[test]
fn review_eager_twenty_inherited_constants_parse_at_most_once() {
    let fixture = Fixture::new(1, 8, 16 * 1024);
    let names = (0..20)
        .map(|i| format!("Value{i:02}\n"))
        .collect::<String>();
    fixture.project.write(
        "model/generated.go",
        &format!("package model\n// Shared constant.\nconst (\nBase uint32 = iota\n{names})\n"),
    );
    let mut lsp = fixture.with_caps(feature_caps(&[], true));
    let disk = lsp.running().engine.state.shared_disk.clone();
    disk.force_export_slices(true);
    disk.set_doc_syntax_budget(1);
    lsp.complete(1, Position::new(CURSOR.0, CURSOR.1));
    let results = lsp.complete_results(1);
    for i in 0..20 {
        let doc = json!(&item(&results, &format!("Value{i:02}")).documentation);
        assert!(doc["value"].as_str().unwrap().contains("Shared constant."));
    }
    let (parses, builds) = disk.doc_counts(&fixture.target);
    assert_eq!(builds, 20);
    assert!(parses <= 1, "parsed {parses} times");
    assert_eq!(disk.doc_cache_usage()[0], (0, 0));
}
