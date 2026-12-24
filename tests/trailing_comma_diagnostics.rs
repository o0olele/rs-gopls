use serde_json::{Value, json};

mod support;
use support::{Client, Mode, Project};

const ORIGINAL: &str = "package main\n\ntype S struct {\n\tval uint32\n}\n\nfunc main() {\n\ta := S{\n\t\tval: 1\n\t}\n}\n";
const MESSAGE: &str = "Missing ',' before newline in composite literal";

fn assert_literal(items: &Value, start: u32, end: u32) {
    assert_eq!(
        items,
        &json!([{
            "source":"rs-gopls", "code":"syntax.error", "severity":1, "message":MESSAGE,
            "range":{"start":{"line":8,"character":start},"end":{"line":8,"character":end}}
        }])
    );
}

fn matrix(mode: Mode) {
    for (eol, value, start, end) in [
        ("\n", "1", 7, 8),
        ("\r\n", "1", 7, 8),
        ("\r\n", "/*🙂*/ 123", 14, 17),
    ] {
        let original = ORIGINAL
            .replace("a :=", "_ =")
            .replace("val: 1", &format!("val: {value}"))
            .replace('\n', eol);
        let fixed = original.replace(&format!("{value}{eol}"), &format!("{value},{eol}"));
        for (file, saved) in [("main.go", true), ("draft.go", false)] {
            let project = Project::new(false);
            project.write("base.go", "package main\n");
            if saved {
                project.write(file, &original);
            }
            let uri = project.uri(file);
            let mut client = Client::start(&project, mode);
            let mut previous = None;
            for (version, text) in [(1, &original), (2, &fixed), (3, &original)] {
                if version == 1 {
                    client.open(&uri, text);
                } else {
                    client.change(&uri, version, text);
                }
                let items = if mode == Mode::Pull {
                    let report = client.pull(&uri, previous.as_deref());
                    assert_eq!(report["kind"], "full", "{report}");
                    let id = report["resultId"].as_str().unwrap();
                    assert!(!id.is_empty());
                    assert_ne!(previous.as_deref(), Some(id));
                    client.unchanged(&uri, id);
                    previous = Some(id.to_owned());
                    report["items"].clone()
                } else {
                    client.publication(&uri, Some(version))
                };
                if version == 2 {
                    assert_eq!(items, json!([]));
                } else {
                    assert_literal(&items, start, end);
                }
            }
            client.close(&uri);
            if mode == Mode::Pull {
                let closed = client.pull(&uri, previous.as_deref());
                assert_eq!(closed["kind"], "full");
                if saved {
                    assert_literal(&closed["items"], start, end);
                } else {
                    assert_eq!(closed["items"], json!([]));
                }
                client.unchanged(&uri, closed["resultId"].as_str().unwrap());
            } else {
                assert_eq!(client.publication(&uri, None), json!([]));
            }
            client.finish();
            assert_eq!(project.0.join(file).exists(), saved);
        }
    }
}

#[test]
fn pull_saved_and_draft_files() {
    matrix(Mode::Pull);
}

#[test]
fn push_saved_and_draft_files() {
    matrix(Mode::Push);
}

#[test]
fn original_unused_variable_is_independent_of_the_missing_comma() {
    for text in [ORIGINAL.to_owned(), ORIGINAL.replace('\n', "\r\n")] {
        let project = Project::new(false);
        project.write("base.go", "package main\n");
        project.write("main.go", &text);
        let uri = project.uri("main.go");
        let mut client = Client::start(&project, Mode::Pull);
        client.open(&uri, &text);
        let report = client.pull(&uri, None);
        let items = report["items"].as_array().unwrap();
        assert_eq!(items.len(), 2, "{report}");
        assert_eq!(items[0]["code"], "var.unused");
        assert_eq!(
            items[0]["range"],
            json!({"start":{"line":7,"character":1},"end":{"line":7,"character":2}})
        );
        assert_literal(&json!([items[1]]), 7, 8);
        client.change(&uri, 2, &text.replace("val: 1", "val: 1,"));
        assert_eq!(client.pull(&uri, None)["items"], json!([items[0]]));
        client.finish();
    }
}

#[test]
fn completion_edits_use_original_ranges_after_syntax_diagnostics() {
    let project = Project::new(false);
    project.write("base.go", "package main\n");
    let uri = project.uri("draft.go");
    let mut client = Client::start(&project, Mode::Pull);
    let prefix = "package main\r\ntype S struct{ val uint32 }\r\nvar value uint32\r\nfunc main(){ _ = S{\r\n\t/*🙂*/ ";
    for (i, (input, label, start, end, replacement)) in [
        ("va", "val", 8, 10, "val: "),
        ("va: 1", "val", 8, 10, "val"),
        ("val: va", "value", 13, 15, "value"),
        ("val: ", "value", 13, 13, "value"),
    ]
    .into_iter()
    .enumerate()
    {
        let text = format!("{prefix}{input}\r\n}} }}\r\n");
        if i == 0 {
            client.open(&uri, &text);
        } else {
            client.change(&uri, i as i32 + 1, &text);
        }
        let report = client.pull(&uri, None);
        assert!(
            report["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|d| d["code"] == "syntax.error"),
            "{report}"
        );
        let results = client.request(
            "textDocument/completion",
            json!({
                "textDocument":{"uri":uri}, "position":{"line":4,"character":end},
            }),
        );
        let item = results
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["label"] == label)
            .unwrap_or_else(|| panic!("missing {label} for {input}"));
        assert_eq!(
            item["textEdit"],
            json!({
                "newText":replacement,
                "range":{"start":{"line":4,"character":start},"end":{"line":4,"character":end}}
            }),
            "{input}"
        );
    }
    client.finish();
}
