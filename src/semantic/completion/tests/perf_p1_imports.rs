use crate::telemetry::capture_completion_stats;

use super::super::prefilter::SOURCE_LIMIT;
use super::*;

#[test]
fn expected_weight_reuses_scores_across_import_batches() {
    let (project, mut engine, path) = engine();
    let import_path = "example.test/dep";
    let count = 2 * SOURCE_LIMIT + 1;
    let mut files = Vec::with_capacity(count);
    for i in 0..count {
        let filename = format!("part_{i:02}.go");
        let mut source = format!("package dep\nvar Pick{i:02} Box\n");
        if i == 0 {
            source.push_str("type Box struct{}\nfunc (Box) Fit(int) int { return 0 }\n");
        }
        project.write(&format!("dep/{filename}"), &source);
        files.push(filename);
    }
    let files = files.iter().map(String::as_str).collect::<Vec<_>>();
    let mut caller = pkg(
        &project.root,
        "example.test/sample",
        "sample",
        &["sample.go"],
    );
    // The graph can list the package while the caller's remapped import is
    // unresolved. Completion then searches the existing binding in batches.
    caller["Imports"] = json!([import_path]);
    caller["ImportMap"] = json!({import_path: "example.test/absent"});
    let dependency = pkg(project.root.join("dep"), import_path, "dep", &files);
    let workspace = listing(&project, &[caller, dependency], false);
    assert!(workspace.package(import_path).is_some());
    assert!(
        workspace
            .resolve_import(workspace.package_of_file(&path).unwrap(), import_path)
            .is_none()
    );
    install(&mut engine, workspace, false);
    let (_, position) = open(
        &mut engine,
        &path,
        concat!(
            "package sample\nimport dep \"example.test/dep\"\n",
            "type Contract interface { Fit(int) int }\n",
            "func use() { var _ Contract = dep.Pick¦ }\n",
        ),
        1,
    );
    let caps = CompletionClientCapabilities {
        resolve_documentation: true,
        ..Default::default()
    };
    let QueryProgress::Searching(mut task) = engine.complete(&path, position, None, &caps).unwrap()
    else {
        panic!("expected a batched import search");
    };

    let mut batches = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(Instant::now() < deadline, "import batches did not complete");
        if !task.ready(&engine) {
            let _ = engine
                .completion_imports
                .wake()
                .recv_timeout(Duration::from_secs(1));
        }
        let (finished, stats) = capture_completion_stats(|| task.advance(&mut engine).unwrap());
        let scoring = stats.expected_weight;
        if scoring.full_scores + scoring.request_cache_hits != 0 {
            batches.push((scoring.full_scores, scoring.request_cache_hits));
        }
        if finished {
            break;
        }
    }
    assert_eq!(batches, [(1, SOURCE_LIMIT - 1), (0, SOURCE_LIMIT), (0, 1)]);
    let CompletionResponse::Array(items) = task.finish() else {
        panic!("expected a complete response");
    };
    assert_eq!(items.len(), count);
    assert_eq!(items[0].label, "Pick00");
    assert_eq!(items[count - 1].label, format!("Pick{:02}", count - 1));
    assert!(
        items
            .iter()
            .all(|item| item.additional_text_edits.is_none())
    );
}
