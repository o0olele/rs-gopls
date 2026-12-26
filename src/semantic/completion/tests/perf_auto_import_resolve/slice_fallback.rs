//! B-2 controls. Each sample starts with a new engine and a ready package graph.
use super::*;

struct Case {
    project: TestProject,
    caller: PathBuf,
    target: PathBuf,
}

fn position() -> Position {
    Position::new(DIVERSE_CURSOR.0, DIVERSE_CURSOR.1)
}

impl Case {
    fn new(records: usize, bytes: usize, varied: bool, complex: bool) -> Self {
        Self::with_dependency(&diverse(records, bytes, varied, complex))
    }

    fn with_dependency(dependency: &str) -> Self {
        let project = TestProject::new();
        project.write("go.mod", MODULE);
        let caller = project.write("app/main.go", DIVERSE_CALLER);
        let target = project.write("values/generated.go", dependency);
        Self {
            project,
            caller,
            target,
        }
    }

    fn session(&self) -> LspSession {
        self.with_caps(false)
    }

    fn with_caps(&self, eager: bool) -> LspSession {
        let workspace = listing(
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
                    VALUES_IMPORT,
                    "values",
                    &["generated.go"],
                ),
            ],
            false,
        );
        let mut lsp = LspSession::new(
            &self.caller,
            feature_caps(
                if eager {
                    &[]
                } else {
                    &["documentation", "detail", "additionalTextEdits"]
                },
                true,
            ),
        );
        lsp.open(DIVERSE_CALLER);
        install(&mut lsp.running().engine, workspace, false);
        lsp
    }

    // Force the control in a separate cache. No preloading of measured samples.
    fn control(&self, name: &str) -> Vec<CompletionItem> {
        let mut lsp = self.session();
        let disk = lsp.running().engine.state.shared_disk.clone();
        disk.force_export_slices(false);
        lsp.complete(1, position());
        let result = lsp.complete_results(1);
        assert!(disk.projection_counts(&self.target).1 > 0);
        assert_labels(&result, &COMPLEX_NAMES, &[]);
        assert_labels(&result, &["val", "value"], &[]);
        let source = std::fs::read(&self.target).unwrap();
        let mut engine = Engine::new(self.project.root.clone());
        let cache = engine.state.shared_disk.clone();
        let prepared = cache
            .load_declarations(engine.snapshot().parser(), &self.target, None, None, None)
            .unwrap();
        assert!(prepared.declarations.reliable_package_scope);
        println!(
            "S3 weights {}",
            json!({
                "case":name,"seed":DIVERSE_SEED,"bytes":source.len(),"sha256":format!("{:x}",Sha256::digest(&source)),
                "core":prepared.declarations.cache_weight(),"parts":prepared.declarations.weights(),
                "rejections":cache.large_core_rejections(&self.target)
            })
        );
        result
    }

    fn sample(&self, cold_docs: bool, reference: &[CompletionItem]) -> [f64; 8] {
        let mut lsp = self.session();
        let disk = lsp.running().engine.state.shared_disk.clone();
        assert_eq!(disk.projection_counts(&self.target), (0, 0));
        let start = Instant::now();
        lsp.complete(1, position());
        let cold = lsp.complete_results(1);
        let completion = start.elapsed();
        let counts = disk.projection_counts(&self.target);
        let locator = disk.locator_stats();
        if locator.entries > 0 {
            assert_eq!(counts, (0, 0), "cold list constructed the dependency");
        }
        let doc_names = doc_targets();
        if cold_docs {
            disk.clear_full_cache();
            disk.clear_declaration_cache();
            disk.clear_presentation_cache();
            disk.clear_completion_docs();
        }
        let mut first = Duration::ZERO;
        let mut resolved = Vec::new();
        let resolve_start = Instant::now();
        for (i, name) in doc_names.iter().enumerate() {
            let candidate = item(&cold, name);
            let before = Instant::now();
            let reply = lsp.resolve(i as i32 + 2, candidate);
            if i == 0 {
                first = before.elapsed();
            }
            resolved.push(reply.result.unwrap());
        }
        let twenty = resolve_start.elapsed();
        let sequence = start.elapsed();
        assert_eq!(disk.projection_counts(&self.target), counts);
        let before = Instant::now();
        lsp.complete(22, position());
        let hot = lsp.complete_results(22);
        let hot_time = before.elapsed();
        let target = item(&hot, &doc_names[0]);
        let before = Instant::now();
        let again = lsp.resolve(23, target).result.unwrap();
        let repeat = before.elapsed();
        assert_eq!(resolved[0], again);
        assert_eq!(cold, hot);
        assert_eq!(cold.len(), reference.len());
        for (a, b) in cold.iter().zip(reference) {
            let (mut a, mut b) = (a.clone(), b.clone());
            a.data = None;
            b.data = None;
            assert_eq!(a, b);
        }
        for (name, result) in doc_names.iter().zip(&resolved) {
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
                    .contains(VALUES_IMPORT)
            );
        }
        let mut scan = 0.;
        let mut verify = 0.;
        if locator.entries > 0 && !cold_docs {
            // Read the original producer's measurements only after timing the hot request.
            let text = disk.read(&self.target, None, None).unwrap();
            let loc = disk.completion_locator(&text, None).unwrap().unwrap();
            scan = loc.scan_ms;
            verify = loc.proof_ms;
            assert_eq!(disk.locator_builds(&self.target), 1);
            assert_eq!(disk.counts(&self.target).1, 0);
            assert_eq!(disk.large_core_rejections(&self.target), (0, 0));
            assert_eq!(locator.oversized_rejects, 0);
            if text.text.len() == FIELD_BYTES {
                assert!(loc.proof_batches >= 2 && loc.proof_omitted_count > 2500);
                assert!(loc.proof_bytes * 20 < FIELD_BYTES);
            }
        }
        let ms = |t: Duration| t.as_secs_f64() * 1000.;
        [
            ms(completion),
            ms(hot_time),
            ms(first),
            ms(repeat),
            ms(twenty),
            ms(sequence),
            scan,
            verify,
        ]
    }

    fn inspect(&self, name: &str) {
        let mut lsp = self.session();
        let disk = lsp.running().engine.state.shared_disk.clone();
        let (response, stats) = crate::telemetry::capture_completion_stats(|| {
            budget_worker_response(
                &mut worker::CompletionWorker::default(),
                &lsp.running().engine,
                &self.caller,
                position(),
            )
        });
        let CompletionResponse::Array(items) = response else {
            panic!("incomplete responses")
        };
        assert_labels(&items, &COMPLEX_NAMES, &[]);
        let locator = disk.locator_stats();
        let slice_parse = stats.slice_parse;
        let counts = disk.projection_counts(&self.target);
        if name == "diverse_complex" {
            assert_eq!(counts, (0, 0));
            assert_eq!((locator.producers, locator.oversized_rejects), (1, 0));
            assert!(stats.expected_weight.full_scores > 0);
            assert!(stats.expected_weight.single_results > 0);
            assert_eq!(json!(&stats)["export_routes"]["graph_slice"], 29);
        }
        let stats = json!(stats);
        let (proof, scan, verify, batches, omissions) = if locator.entries > 0 {
            let input = disk.read(&self.target, None, None).unwrap();
            let loc = disk.completion_locator(&input, None).unwrap().unwrap();
            (
                loc.proof_bytes,
                loc.scan_ms,
                loc.proof_ms,
                loc.proof_batches,
                loc.proof_omitted_count,
            )
        } else {
            (0, 0., 0., 0, 0)
        };
        if name == "many_intervals" {
            assert!(batches >= 2 && omissions > 2500 && proof > 0 && proof * 20 < FIELD_BYTES);
            assert_eq!(counts, (0, 0));
            assert_eq!(disk.counts(&self.target).1, 0);
            assert_eq!(disk.large_core_rejections(&self.target), (0, 0));
            assert_eq!((locator.producers, locator.oversized_rejects), (1, 0));
            assert!(
                stats["export_fallback_reasons"]
                    .as_object()
                    .is_none_or(|m| m.is_empty()),
                "{stats}"
            );
            assert_labels(
                &items,
                &[
                    "ValueInt",
                    "ValueRef",
                    "ValueLocal",
                    "ValueBoolean",
                    "ValueNamedCast",
                ],
                &[],
            );
        }
        if name == "diverse_complex" {
            assert!(
                proof > 0 && proof * 10 <= 9 * MIB && proof * 5 <= 9_417_568,
                "{proof}"
            );
            assert!(locator.bytes > 0 && locator.bytes <= 8 * MIB);
        } else if name == "light" {
            assert_eq!(locator.producers, 0);
            assert_eq!(stats["export_routes"]["small_file"], 1);
        }
        println!(
            "S3 inspect {}",
            json!({"case":name,"items":items.len(),"locator":locator,"slice_parse":slice_parse,
            "projection_counts":counts, "proof_bytes":proof,"scan_ms":scan,"verify_ms":verify,
            "proof_batches":batches,"proof_omitted_count":omissions,
            "routes":stats["export_routes"],"declarations":stats["declaration_loads"]["auto_import_candidate"]})
        );
    }
}

#[test]
fn diverse_pair_and_recovery_controls() {
    for complex in [true, false] {
        let case = Case::new(4, 384 * 1024, true, complex);
        let reference = case.control("small");
        case.inspect("small");
        case.sample(false, &reference);
    }
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&tree_sitter_go::LANGUAGE.into())
        .unwrap();
    for broken in BROKEN_DECLARATIONS {
        let source = format!(
            "package values\n// Before is documented.\nvar Before int\n{broken}\n// After is documented.\nvar After int\n"
        );
        assert!(
            crate::semantic::completion::exports::Locator::scan(&mut parser, &source, None)
                .unwrap()
                .is_none(),
            "{broken}"
        );
    }
}

#[test]
#[ignore = "release B-2 baseline, paired 9 MiB controls and independent cold sessions"]
fn diverse_baseline() {
    for (name, records, bytes, varied, complex) in [
        ("repeat_complex", 480, 9 * MIB, false, true),
        ("diverse_basic", 480, 9 * MIB, true, false),
        ("diverse_complex", 480, 9 * MIB, true, true),
        ("light", 1, 16 * 1024, true, true),
    ] {
        let case = Case::new(records, bytes, varied, complex);
        benchmark_case(name, case);
    }
    benchmark_case("many_intervals", Case::with_dependency(&many_intervals()));
}

fn benchmark_case(name: &str, case: Case) {
    let reference = case.control(name);
    for _ in 0..if matches!(name, "diverse_complex" | "many_intervals") {
        3
    } else {
        1
    } {
        case.inspect(name);
    }
    let mut samples = Vec::new();
    for i in 0..WARMUPS + SAMPLES {
        let mut sample = case.sample(false, &reference).to_vec();
        if matches!(name, "diverse_complex" | "light" | "many_intervals") {
            let evicted = case.sample(true, &reference);
            sample.extend([evicted[2], evicted[4]]);
        }
        if i >= WARMUPS {
            println!("S3 sample {name} {}", json!(sample));
            samples.push(sample);
        }
    }
    let mut summary = json!({"case":name,"warmups":WARMUPS,"n":SAMPLES});
    for (i, key) in [
        "cold",
        "hot",
        "first",
        "repeat",
        "twenty",
        "sequence",
        "scan",
        "verify",
        "evicted_first",
        "evicted_twenty",
    ]
    .into_iter()
    .take(samples[0].len())
    .enumerate()
    {
        let times: Vec<_> = samples.iter().map(|s| s[i]).collect();
        summary[key] =
            json!({"max":times.iter().copied().fold(0.,f64::max),"p50_p95":percentiles(times)});
    }
    println!("S3 summary {summary}");
}

#[test]
#[ignore = "release B-2 alternating light and dense requests with balanced order"]
fn interleaved_light_and_dense() {
    let light = Case::new(1, 16 * 1024, true, true);
    let reference = light.control("interleaved_light");
    let dense = Fixture::new(RECORDS, CONSTANTS, 9 * MIB);
    // Reuse the original samples verbatim, including their hot list and doc
    // assertions. Each pair starts with new engines. Reverse order each round.
    let small = || light.sample(false, &reference);
    let large = || dense.sample(false).times;
    for i in 0..WARMUPS + SAMPLES {
        let light_first = i % 2 == 0;
        let (a, b) = if light_first {
            (small(), large())
        } else {
            let b = large();
            (small(), b)
        };
        if i >= WARMUPS {
            println!(
                "paired {}",
                json!({
                    "i":i-WARMUPS, "light_first":light_first,
                    "light":&a[..4], "dense":&b[..4],
                })
            );
        }
    }
}

#[test]
fn diverse_complex_dependency_never_builds_a_full_core() {
    let case = Case::new(480, 9 * MIB, true, true);
    case.inspect("diverse_complex");
    let mut lsp = case.with_caps(true);
    let disk = lsp.running().engine.state.shared_disk.clone();
    lsp.complete(1, position());
    let items = lsp.complete_results(1);
    assert_labels(&items, &COMPLEX_NAMES, &[]);
    assert!(item(&items, "ValueDoc00").documentation.is_some());
    assert_eq!(disk.projection_counts(&case.target), (0, 0));
    assert_eq!(disk.locator_builds(&case.target), 1);
    let before = disk.locator_stats();
    lsp.complete(2, position());
    assert_eq!(lsp.complete_results(2), items);
    for (i, (prefix, target)) in [
        ("newV", "NewValue"),
        ("Va", "ValueConfig"),
        ("va", "Values"),
    ]
    .into_iter()
    .enumerate()
    {
        let (text, pos) = marked(&DIVERSE_CALLER.replace("\t\tva\n", &format!("\t\t{prefix}¦\n")));
        lsp.replace(&text, i as i32 + 2);
        lsp.complete(i as i32 + 3, pos);
        assert_labels(&lsp.complete_results(i as i32 + 3), &[target], &[]);
    }
    let after = disk.locator_stats();
    assert!(after.hits > before.hits);
    assert_eq!(
        (after.producers, after.oversized_rejects, after.evictions),
        (1, 0, 0)
    );
    assert_eq!(disk.projection_counts(&case.target), (0, 0));
}

#[test]
fn local_type_evidence_matches_full_scoring_edits_and_docs() {
    let case = Case::new(1, 16 * 1024, true, true);
    let mut dependency = diverse(1, 16 * 1024, true, true);
    dependency.push_str(INIT_DECLS);
    dependency.push_str(
        r#"
type private = ValueConfig
type chain = private
type ValueDefined chain
type ValueInterface interface{ Read() }
type ValueGeneric[T any] struct{ Field T }
type ValueList[T any] []T
type ValueMapChain map[string]*chain
var ValueWrapped ValueGeneric[*chain]
var ValueCollection ValueList[uint32]
var ValueArray [7]uint32
var ValueArrayOther [8]uint32
var ValueStream <-chan chain
var ValueCallback func(*chain, []uint32) map[string]chain
var ValueInline struct{ ID uint32 }
var ValueEmpty interface{}
var ValueZero uint32
var ValueSingle *uint32
var ValueDouble **uint32
var ValueIndirect chain
func ValueNamed(x map[string][]*chain) (out *chain) { return nil }
func ValuePair() (uint32, string) { return 0, "" }
func ValueVoid() {}
"#,
    );
    case.project.write("values/generated.go", &dependency);
    for (ty, expression) in [
        ("uint32", "S{va¦}"),
        ("uint32", "Holder{va¦}"),
        ("uint32", "S{val: va¦}"),
        ("uint32", "S{x: 1, va¦}"),
        ("uint32", "va¦"),
        ("uint32", "newV¦"),
        ("bool", "S{val: va¦}"),
        ("string", "S{val: va¦}"),
        ("float64", "S{val: va¦}"),
        ("int", "S{val: va¦}"),
        ("map[string]int", "S{val: va¦}"),
        ("*uint32", "S{val: va¦}"),
        ("**uint32", "S{val: va¦}"),
        ("[]uint32", "S{val: va¦}"),
        ("[7]uint32", "S{val: va¦}"),
        ("map[string]*ValueConfig", "S{val: va¦}"),
        ("<-chan ValueConfig", "S{val: va¦}"),
        ("ValueConfig", "S{val: va¦}"),
    ] {
        let (text, position) = marked(&format!(
            "package main\ntype ValueConfig struct{{ ID uint32 }}\ntype S struct{{val, x {ty}}}\ntype Holder struct{{val S}}\nvar _ = {expression}\n"
        ));
        for eager in [false, true] {
            let run = |sliced| {
                let mut lsp = case.with_caps(eager);
                let disk = lsp.running().engine.state.shared_disk.clone();
                disk.force_export_slices(sliced);
                lsp.replace(&text, 2);
                lsp.complete(1, position);
                let items = lsp.complete_results(1);
                if expression == "newV¦" {
                    assert_labels(&items, &["NewValue"], &[]);
                } else if expression != "S{x: 1, va¦}" {
                    assert_labels(
                        &items,
                        &[
                            "ValueMapChain",
                            "ValueInt",
                            "ValueBool",
                            "ValueAddress",
                            "ValueCast",
                            "ValueMap",
                            "ValueRef",
                            "ValueNamed",
                            "ValueAlias",
                            "ValueWrapped",
                            "ValueSingle",
                            "ValueDouble",
                            "ValueVoid",
                            "ValuePair",
                            "ValueInterface",
                        ],
                        &["private", "chain"],
                    );
                }
                if expression == "S{val: va¦}" && matches!(ty, "uint32" | "*uint32" | "**uint32") {
                    let winner = match ty {
                        "uint32" => "ValueZero",
                        "*uint32" => "ValueSingle",
                        _ => "ValueDouble",
                    };
                    let ranked = labels(&items);
                    assert_eq!(
                        ranked
                            .iter()
                            .find(|s| matches!(**s, "ValueZero" | "ValueSingle" | "ValueDouble"))
                            .copied(),
                        Some(winner)
                    );
                }
                if sliced {
                    assert_eq!(
                        disk.projection_counts(&case.target),
                        (0, 0),
                        "list {ty} {expression} eager={eager}"
                    );
                }
                let docs: Vec<_> = items
                    .iter()
                    .filter(|i| i.label.starts_with("Value") || i.label == "NewValue")
                    .enumerate()
                    .map(|(i, item)| lsp.resolve(i as i32 + 2, item).result.unwrap())
                    .collect();
                if sliced {
                    assert_eq!(
                        disk.projection_counts(&case.target),
                        (0, 0),
                        "{ty} {expression} eager={eager}"
                    );
                }
                let accepted = docs
                    .iter()
                    .map(|doc| {
                        let item: CompletionItem = serde_json::from_value(doc.clone()).unwrap();
                        apply(&text, &item)
                    })
                    .collect::<Vec<_>>();
                (items, docs, accepted)
            };
            assert_eq!(run(false), run(true), "{ty} {expression} eager={eager}");
        }
    }
}

#[test]
fn shadowing_and_unknown_aliases_keep_their_identity_and_fallback_reason() {
    let fixture = Fixture::new(1, 8, 16 * 1024);
    for (target, sibling, reason) in [
        ("type uint32 = string\nvar ValueShadow uint32", "", None),
        ("type Local = uint32\nvar ValueAlias Local", "", None),
        (
            "var ValueRemote = remote()",
            "func remote() uint32 { return 1 }",
            Some("nonlocal_value_call"),
        ),
        (
            "var ValueRemote = remote",
            "var remote uint32",
            Some("nonlocal_value_reference"),
        ),
        (
            "var ValueRemote = true",
            "const true = false",
            Some("nonlocal_value_reference"),
        ),
        ("var ValueFlag = true\nconst true = false", "", None),
        ("var ValueCalc = 1 + 2", "", Some("untyped_value_init")),
        (
            "var ValueShadow uint32",
            "type uint32 = string",
            Some("shadowed_builtin"),
        ),
        (
            "type inner = Remote\nvar ValueAlias inner",
            "type Remote = uint32",
            Some("nonlocal_type_identity"),
        ),
        (
            "type first = second\ntype second = first\nvar ValueCycle first",
            "",
            Some("type_cycle"),
        ),
    ] {
        fixture.project.write(
            "model/generated.go",
            &format!("package model\n{target}\nfunc NewValue() uint32 {{return 0}}\n"),
        );
        fixture
            .project
            .write("model/small.go", &format!("package model\n{sibling}\n"));
        let run = |sliced| {
            let mut lsp = fixture.session();
            let disk = lsp.running().engine.state.shared_disk.clone();
            disk.force_export_slices(sliced);
            let (text, pos) =
                marked("package main\ntype S struct{ val uint32 }\nvar _ = S{val: va¦}\n");
            lsp.replace(&text, 2);
            let (response, stats) = crate::telemetry::capture_completion_stats(|| {
                budget_worker_response(
                    &mut worker::CompletionWorker::default(),
                    &lsp.running().engine,
                    &fixture.caller,
                    pos,
                )
            });
            let CompletionResponse::Array(items) = response else {
                panic!("incomplete")
            };
            assert!(!items.is_empty());
            assert_labels(&items, &[], &["NewValue"]);
            if sliced {
                let stats = json!(stats);
                if let Some(reason) = reason {
                    assert_eq!(
                        stats["export_fallback_reasons"][reason], 1,
                        "{target} {stats}"
                    );
                }
                assert_eq!(
                    disk.projection_counts(&fixture.target),
                    (0, usize::from(reason.is_some())),
                    "{target} {stats}"
                );
            }
            items
        };
        assert_eq!(run(false), run(true), "{target}");
    }
}

#[test]
fn a_filtered_name_neither_forces_full_loading_nor_masks_a_valid_sibling() {
    let fixture = Fixture::new(1, 8, 16 * 1024);
    for (first, second, code) in [
        (
            "var ValueChoice uint32",
            "var ValueChoice = expensive()",
            "var _ = S{val: va¦}",
        ),
        (
            "var ValueChoice = expensive()",
            "type ValueChoice struct{}",
            "var x Va¦",
        ),
    ] {
        fixture
            .project
            .write("model/generated.go", &format!("package model\n{first}\n"));
        let sibling = fixture
            .project
            .write("model/small.go", &format!("package model\n{second}\n"));
        let run = |sliced| {
            let mut lsp = fixture.session();
            let disk = lsp.running().engine.state.shared_disk.clone();
            disk.force_export_slices(sliced);
            let (text, position) = marked(&format!(
                "package main\ntype S struct{{val uint32}}\n{code}\n"
            ));
            lsp.replace(&text, 2);
            lsp.complete(1, position);
            let items = lsp.complete_results(1);
            let matches: Vec<_> = items.iter().filter(|i| i.label == "ValueChoice").collect();
            assert_eq!(matches.len(), 1, "{code} {:?}", labels(&items));
            if code.starts_with("var x") {
                assert_eq!(matches[0].kind, Some(Kind::STRUCT));
            }
            if sliced {
                for path in [&fixture.target, &sibling] {
                    assert_eq!(disk.projection_counts(path), (0, 0), "{code} {path:?}");
                }
            }
            items
        };
        assert_eq!(run(false), run(true), "{code}");
    }
}

#[test]
fn review_package_mismatch_does_not_shadow_a_valid_item_or_use_the_budget() {
    let fixture = Fixture::new(1, 8, 16 * 1024);
    let other = "package another\nvar Result0000 string\nvar ResultExtra string\n";
    for count in [1000, 1001] {
        let valid = fixture
            .project
            .write("model/small.go", &budget_exports("model", "Result", count));
        for overlay in [false, true] {
            for sliced in [false, true] {
                fixture.project.write(
                    "model/generated.go",
                    "package model\nvar Result0000 string\n",
                );
                let mut lsp = fixture.session();
                lsp.running()
                    .engine
                    .state
                    .shared_disk
                    .force_export_slices(sliced);
                if overlay {
                    lsp.running()
                        .engine
                        .open(fixture.target.clone(), other.into(), 1)
                        .unwrap();
                } else {
                    fixture.project.write("model/generated.go", other);
                }
                let (text, pos) = marked("package main\nvar _ = model.Result¦\n");
                lsp.replace(&text, 2);
                lsp.complete(1, pos);
                let items = match lsp.completion_response(1) {
                    CompletionResponse::Array(items) => {
                        assert_eq!(count, 1000);
                        items
                    }
                    CompletionResponse::List(list) => {
                        assert!(list.is_incomplete);
                        assert_eq!(count, 1001);
                        list.items
                    }
                };
                assert_eq!(items.len(), 1000);
                assert_labels(&items, &["Result0000", "Result0999"], &["ResultExtra"]);
                let target = &item(&items, "Result0000").data.as_ref().unwrap()["target"]["file"];
                assert_eq!(
                    path_key(Path::new(target.as_str().unwrap())),
                    path_key(&valid)
                );
            }
        }
    }
}

#[test]
fn review_earlier_type_and_expanding_generics_match_full_resolution() {
    use std::fmt::Write;
    let fixture = Fixture::new(1, 8, 16 * 1024);
    let mut growth = String::from("type Pair[X,Y any] struct{}\n");
    for n in 0..24 {
        writeln!(growth, "type A{n}[T any] = A{}[Pair[T,T]]", n + 1).unwrap();
    }
    growth.push_str("type A24[T any] = T\nvar Value A0[uint32]");
    for (first, second, reason) in [
        (
            "type base = uint32",
            "type base struct{}\ntype Value = base",
            "earlier_type_declaration",
        ),
        ("", growth.as_str(), "type_expansion_limit"),
    ] {
        fixture
            .project
            .write("model/generated.go", &format!("package model\n{first}\n"));
        fixture
            .project
            .write("model/small.go", &format!("package model\n{second}\n"));
        let run = |sliced| {
            let mut lsp = fixture.session();
            lsp.running()
                .engine
                .state
                .shared_disk
                .force_export_slices(sliced);
            let (text, pos) =
                marked("package main\ntype S struct{ val uint32 }\nvar _ = S{val: va¦}\n");
            lsp.replace(&text, 2);
            let (response, stats) = crate::telemetry::capture_completion_stats(|| {
                budget_worker_response(
                    &mut worker::CompletionWorker::default(),
                    &lsp.running().engine,
                    &fixture.caller,
                    pos,
                )
            });
            let CompletionResponse::Array(items) = response else {
                panic!("unexpected truncation")
            };
            assert_labels(&items, &["Value"], &[]);
            if sliced {
                let stats = json!(stats);
                assert_eq!(
                    stats["export_fallback_reasons"][reason], 1,
                    "{reason} {stats}"
                );
            }
            items
        };
        assert_eq!(run(false), run(true), "{reason}");
    }
}

#[test]
fn invalid_import_does_not_load_recovery_or_hide_a_valid_same_name() {
    let project = TestProject::new();
    let caller = project.write("app/main.go", "package main\n");
    let broken = project.write(
        "bad/broken.go",
        "package bad\nvar ValueChoice uint32\nfunc Broken( ",
    );
    let usable = project.write("good/values.go", "package good\nvar ValueChoice uint32\n");
    let workspace = listing(
        &project,
        &[
            pkg(
                caller.parent().unwrap(),
                "example.test/bench/app",
                "main",
                &["main.go"],
            ),
            pkg(
                broken.parent().unwrap(),
                "example.test/bad;invalid",
                "bad",
                &["broken.go"],
            ),
            pkg(
                usable.parent().unwrap(),
                "example.test/good",
                "good",
                &["values.go"],
            ),
        ],
        false,
    );
    let mut lsp = LspSession::new(&caller, feature_caps(&[], true));
    let (text, pos) = marked("package main\ntype S struct{val uint32}\nvar _ = S{val: va¦}\n");
    lsp.open(&text);
    install(&mut lsp.running().engine, workspace, false);
    let disk = lsp.running().engine.state.shared_disk.clone();
    disk.force_export_slices(true);
    lsp.complete(1, pos);
    let items = lsp.complete_results(1);
    let choices: Vec<_> = items.iter().filter(|i| i.label == "ValueChoice").collect();
    assert_eq!(choices.len(), 1);
    assert!(apply(&text, choices[0]).contains("example.test/good"));
    assert_eq!(disk.projection_counts(&broken), (0, 0));
    assert_eq!(disk.projection_counts(&usable), (0, 0));
}

#[test]
fn many_intervals_and_initializers_keep_the_target_sliced() {
    let case = Case::with_dependency(&many_intervals());
    case.inspect("many_intervals");
}
