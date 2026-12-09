use std::fmt::Write;

use crate::telemetry::capture_completion_stats;
use crate::workspace::CancelToken;

use super::perf_p0::{percentiles, ready, response_digest};
use super::*;

const WARMUPS: usize = 5;
const SAMPLES: usize = 30;

fn capabilities() -> CompletionClientCapabilities {
    CompletionClientCapabilities {
        snippet_support: true,
        label_details_support: true,
        insert_replace_support: true,
        resolve_documentation: true,
        ..Default::default()
    }
}

struct Fixture {
    project: TestProject,
    engine: Engine,
    path: PathBuf,
    position: Position,
}

impl Fixture {
    fn new(receivers: usize, unrelated_methods: usize) -> Self {
        let project = TestProject::new();
        let mut files = vec!["sample.go".to_owned()];
        for start in (0..receivers).step_by(16) {
            let mut receiver_file = String::from("package sample\n");
            let mut method_file = String::from("package sample\n");
            for i in start..(start + 16).min(receivers) {
                writeln!(
                    receiver_file,
                    "type Box{i:03}[T any] struct {{ Leaf{i:03}[T] }}"
                )
                .unwrap();
                writeln!(method_file, "type Leaf{i:03}[T any] struct {{ Field T }}").unwrap();
                for j in 0..unrelated_methods {
                    writeln!(
                        method_file,
                        "func (Leaf{i:03}[T]) Unrelated{j:02}(map[string][]T) []T {{ return nil }}"
                    )
                    .unwrap();
                }
                for j in 0..=(i % 4) {
                    writeln!(
                        method_file,
                        "func (Leaf{i:03}[T]) Need{j}(x T) T {{ return x }}"
                    )
                    .unwrap();
                }
                let argument = if i % 5 == 4 { "string" } else { "int" };
                for suffix in ['A', 'B'] {
                    writeln!(
                        receiver_file,
                        "var Pick{i:03}Value{suffix} Box{i:03}[{argument}]"
                    )
                    .unwrap();
                    writeln!(
                        receiver_file,
                        "func Pick{i:03}Make{suffix}() Box{i:03}[{argument}] {{ panic(0) }}"
                    )
                    .unwrap();
                }
            }
            for (name, text) in [("receivers", receiver_file), ("methods", method_file)] {
                let file = format!("{name}_{start:03}.go");
                project.write(&file, &text);
                files.push(file);
            }
        }
        let (source, position) = marked(concat!(
            "package sample\n",
            "type Contract interface { Need0(int) int; Need1(int) int; Need2(int) int; Need3(int) int }\n",
            "func use() { var _ Contract = Pi¦ck }\n",
        ));
        let path = project.write("sample.go", &source);
        let mut engine = Engine::new(project.root.clone());
        let files: Vec<_> = files.iter().map(String::as_str).collect();
        install(&mut engine, project.workspace(&files, false), false);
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
            capabilities(),
            trace,
            CancelToken::default(),
            false,
        )
    }
}

#[test]
#[ignore = "release benchmark with real disk files and 30 measured requests per fixture"]
fn expected_weight_hot_method_sets() {
    for (name, receivers, unrelated_methods, baseline) in [
        (
            "stress",
            256,
            32,
            "f5c0b099ad29a8aaa38a0f8c966fd3ab9f9ac1c8905921068228303c88f7f4f5",
        ),
        (
            "light",
            4,
            1,
            "af736e536ad145d5726ee2a8e51a941c105252b78b678b58041620a9aa668ab2",
        ),
    ] {
        let fixture = Fixture::new(receivers, unrelated_methods);
        let mut worker = CompletionWorker::default();
        let expected = ready(worker.run(fixture.capture(None)));
        let response: CompletionResponse = serde_json::from_value(expected.clone()).unwrap();
        let CompletionResponse::Array(items) = response else {
            panic!("expected complete {name} response: {response:?}");
        };
        assert_eq!(items.len(), receivers * 4, "{name}");
        let digest = response_digest(expected.clone(), &fixture.project.root);
        assert_eq!(digest, baseline, "{name}: response changed from baseline");
        assert!(item(&items, "Pick003ValueA").sort_text < item(&items, "Pick000ValueA").sort_text);
        for _ in 1..WARMUPS {
            assert_eq!(ready(worker.run(fixture.capture(None))), expected, "{name}");
        }

        let mut overall = Vec::with_capacity(SAMPLES);
        let mut scoring = Vec::with_capacity(SAMPLES);
        let mut counters = json!(null);
        for _ in 0..SAMPLES {
            let trace = Trace::for_test(&fixture.path, fixture.position);
            let input = fixture.capture(Some(trace.clone()));
            let started = Instant::now();
            let (outcome, stats) = capture_completion_stats(|| worker.run(input));
            overall.push(started.elapsed().as_secs_f64() * 1000.0);
            scoring.push(trace.phases()["expected_weight"]);
            assert_eq!(ready(outcome), expected, "{name}");
            assert_eq!(
                trace.body_reads(),
                (0, 0),
                "{name}: measured a cold request"
            );
            counters = serde_json::to_value(stats.expected_weight).unwrap();
        }
        println!(
            "{}",
            json!({
                "case": name,
                "receivers": receivers,
                "unrelated_methods_per_receiver": unrelated_methods,
                "candidates": items.len(),
                "warmups": WARMUPS,
                "samples": SAMPLES,
                "percentiles": [50, 95],
                "expected_weight_ms": percentiles(scoring),
                "completion_ms": percentiles(overall),
                "response_sha256": digest,
                "last_request_counters": counters,
            })
        );
    }
}

const SEMANTIC_HEADER: &str = concat!(
    "package sample\nimport \"example.test/dep\"\n",
    "type Contract interface { Fit(int) int }\n",
    "type ChoiceGood = Box[int]\ntype ChoiceWrong = Box[string]\n",
    "var PickGood ChoiceGood\nvar PickWrong ChoiceWrong\n",
    "var PickPointer *PointerBox\nvar PickValue PointerBox\n",
    "var PickMissing struct{}\nvar PickShadow Shadow\nvar PickAmbiguous Ambiguous\n",
    "var PickForeign dep.Foreign\nvar PickLocal Local\n",
    "func PickMake() ChoiceGood { panic(0) }\n",
    "type Fn func() Fn\nfunc OfferGood() Fn { return nil }\n",
    "func OfferBad() string { return \"\" }\n",
);

#[test]
fn expected_weight_preserves_response_and_method_set_semantics() {
    let project = TestProject::new();
    let path = project.write("sample.go", SEMANTIC_HEADER);
    project.write(
        "receivers.go",
        concat!(
            "package sample\n",
            "type Box[T any] struct { Leaf[T] }\n",
            "type Leaf[T any] struct{}\ntype PointerBox struct{}\n",
            "type Shadow struct { Leaf[int]; Fit int }\n",
            "type Left struct { Leaf[int] }\ntype Right struct { Leaf[int] }\n",
            "type Ambiguous struct { Left; Right }\n",
            "type Local struct{}\n",
        ),
    );
    project.write(
        "methods.go",
        concat!(
            "package sample\n",
            "func (Leaf[T]) Fit(x T) T { return x }\n",
            "func (Leaf[T]) Irrelevant() {}\n",
            "func (*PointerBox) Fit(x int) int { return x }\n",
            "func (Local) seal() {}\n",
        ),
    );
    project.write(
        "dep/lib.go",
        concat!(
            "package dep\ntype Private interface { seal() }\n",
            "type Foreign struct{}\nfunc (Foreign) seal() {}\n",
        ),
    );
    project.write(
        "extra/lib.go",
        concat!(
            "package extra\ntype Value struct{}\n",
            "func (Value) Fit(x int) int { return x }\n",
            "func PickGood() Value { return Value{} }\n",
            "func PickWrong() int { return 0 }\n",
        ),
    );
    let mut engine = Engine::new(project.root.clone());
    install(
        &mut engine,
        listing(
            &project,
            &[
                pkg(
                    &project.root,
                    "example.test/sample",
                    "sample",
                    &["sample.go", "receivers.go", "methods.go"],
                ),
                pkg(
                    project.root.join("dep"),
                    "example.test/dep",
                    "dep",
                    &["lib.go"],
                ),
                pkg(
                    project.root.join("extra"),
                    "example.test/extra",
                    "extra",
                    &["lib.go"],
                ),
            ],
            false,
        ),
        false,
    );
    let mut worker = CompletionWorker::default();
    let cases = [
        ("interface", "func use() { var _ Contract = Pick¦ }\n"),
        ("private", "func use() { var _ dep.Private = Pick¦ }\n"),
        ("assertion", "func use(x Contract) { _ = x.(Choice¦) }\n"),
        (
            "type_case",
            "func use(x Contract) { switch x.(type) { case Choice¦: } }\n",
        ),
        ("prefix", "func use() { var _ Contract = PickPo¦inter }\n"),
        (
            "function_value",
            "func use() { var _ func() Fn = Offer¦ }\n",
        ),
        ("function_result", "func use() { var _ Fn = Offer¦ }\n"),
        (
            "auto_import",
            "func use() { var _ Contract = extra.Pick¦ }\n",
        ),
    ];
    for (i, (name, suffix)) in cases.into_iter().enumerate() {
        let (source, position) = open(
            &mut engine,
            &path,
            &format!("{SEMANTIC_HEADER}{suffix}"),
            i as i32 + 1,
        );
        let input = engine.capture_completion(
            &path,
            position,
            capabilities(),
            None,
            CancelToken::default(),
            false,
        );
        let response = ready(worker.run(input));
        let CompletionResponse::Array(items) = serde_json::from_value(response.clone()).unwrap()
        else {
            panic!("expected complete {name} response: {response}");
        };
        let score = |label| {
            499 - item(&items, label).sort_text.as_ref().unwrap()[1..4]
                .parse::<i32>()
                .unwrap()
        };
        match name {
            "interface" => {
                assert_eq!(score("PickPointer"), score("PickGood"));
                assert_eq!(score("PickMake"), score("PickGood"));
                assert_eq!(edit(item(&items, "PickMake")).new_text, "PickMake()$0");
                for label in [
                    "PickWrong",
                    "PickValue",
                    "PickMissing",
                    "PickShadow",
                    "PickAmbiguous",
                ] {
                    assert_eq!(score("PickGood") - score(label), 5, "{label}");
                }
            }
            "private" => assert_eq!(score("PickForeign") - score("PickLocal"), 5),
            "assertion" | "type_case" => assert_eq!(score("ChoiceGood") - score("ChoiceWrong"), 5),
            "prefix" => {
                assert_eq!(labels(&items), ["PickPointer"]);
                let replacement = edit(&items[0]);
                assert_eq!(
                    replacement.range.start,
                    Position::new(position.line, position.character - 6)
                );
                assert_eq!(
                    replacement.range.end,
                    Position::new(position.line, position.character + 5)
                );
            }
            "function_value" => {
                assert_eq!(score("OfferGood") - score("OfferBad"), 5);
                assert_eq!(edit(item(&items, "OfferGood")).new_text, "OfferGood");
            }
            "function_result" => {
                assert_eq!(score("OfferGood") - score("OfferBad"), 9);
                assert_eq!(edit(item(&items, "OfferGood")).new_text, "OfferGood()$0");
            }
            "auto_import" => {
                assert_eq!(score("PickGood") - score("PickWrong"), 5);
                let applied = apply(&source, item(&items, "PickGood"));
                assert!(applied.contains("\"example.test/extra\""), "{applied}");
                assert!(applied.contains("extra.PickGood()"), "{applied}");
            }
            _ => unreachable!(),
        }
        println!("{name}: {}", response_digest(response, &project.root));
    }
}
