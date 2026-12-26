use super::*;
use crate::test_support::TestProject;
use lsp_types::Position;

#[test]
fn review_balanced_recovery_matches_full_docs_cold_display_and_declarations() {
    for broken in [
        "var Broken = (1 + )",
        "type Broken struct { F [] }",
        "type Broken interface { M(x +) }",
        "type Broken struct { A int /*\n*/ B int }",
        "type Broken interface { A() /*\n*/ B() }",
        "var Broken = []int{1, 2 + }",
    ] {
        let project = TestProject::new();
        let path = project.write(
            "bad.go",
            &format!("package p\n{broken}\n// Show is documented.\nvar Show int\n"),
        );
        let line = 2 + broken.lines().count() as u32;
        let range = Range::new(Position::new(line, 4), Position::new(line, 8));
        for state in 0..3 {
            let read = |sliced| {
                let disk = SharedDiskCache::default();
                disk.force_export_slices(sliced);
                let mut parser = super::super::tests::parser();
                let text = disk.read(&path, None, None).unwrap();
                if state == 1 {
                    let display = disk
                        .presentation_snapshot(&mut parser, &path, &text, None)
                        .unwrap();
                    assert!(
                        !disk
                            .can_document_presentation(&text, &display, false)
                            .unwrap(),
                        "{broken}"
                    );
                } else if state == 2 {
                    disk.load_declarations(&mut parser, &path, Some(text.clone()), None, None)
                        .unwrap();
                }
                let doc = disk
                    .eager_completion_doc(&path, &text, range, None, false, None)
                    .unwrap();
                assert_eq!(disk.locator_stats().entries, 0);
                assert_eq!(disk.doc_cache_usage(), [(0, 0); 2]);
                doc
            };
            let full = read(false);
            assert_eq!(
                full.as_deref(),
                (state == 2).then_some("Show is documented."),
                "{broken} state={state}"
            );
            assert_eq!(read(true), full, "{broken} state={state}");
        }
    }
}

#[test]
fn review_eager_fallback_is_file_local_even_for_recovery_and_rejected_trees() {
    for broken in [false, true] {
        let project = TestProject::new();
        let names = (0..20)
            .map(|i| format!("Value{i:02}\n"))
            .collect::<String>();
        let tail = if broken { "var Broken = (1 + )\n" } else { "" };
        let path = project.write(
            "const.go",
            &format!("package p\n// Shared.\nconst (\nBase = iota\n{names})\n{tail}"),
        );
        let disk = SharedDiskCache::default();
        disk.force_export_slices(true);
        disk.set_doc_syntax_budget(1);
        let text = disk.read(&path, None, None).unwrap();
        let context = EagerFileDocs::new(None);
        for i in 4..24 {
            let range = Range::new(Position::new(i, 0), Position::new(i, 7));
            let doc = disk
                .eager_completion_doc_with_locator(
                    &path,
                    &text,
                    range,
                    None,
                    false,
                    None,
                    Some(&context),
                )
                .unwrap();
            assert_eq!(doc.as_deref(), (!broken).then_some("Shared."));
        }
        assert_eq!(disk.doc_counts(&path), (1, 20));
        assert_eq!(disk.doc_cache_usage()[0], (0, 0));
        let tree = Arc::downgrade(&context.fallback.get().unwrap().0);
        drop(context);
        assert!(tree.upgrade().is_none());
    }
}

#[test]
fn review_abandoned_document_does_not_store_syntax_after_parse() {
    let project = TestProject::new();
    let path = project.write("doc.go", "package sample\n// Documented.\nvar Value int\n");
    let disk = SharedDiskCache::default();
    let text = disk.read(&path, None, None).unwrap();
    let key = (
        text.read_ticket.as_ref().unwrap().source_revision(),
        Range::new(Position::new(2, 4), Position::new(2, 9)),
    );
    let (entered, started) = bounded(1);
    let (release, unblock) = bounded(1);
    let limit = Duration::from_secs(15);
    disk.set_hook(Some(Arc::new(move |_, event| {
        if event == CacheEvent::DocParse {
            entered.send(()).unwrap();
            unblock.recv_timeout(limit).unwrap();
        }
    })));
    let SourceRequest::Produce(flight) = disk
        .request_doc(&path, &text, &key, None, None, None)
        .unwrap()
    else {
        panic!()
    };
    started.recv_timeout(limit).unwrap();
    let finished = flight.finished.clone();
    drop(flight);
    release.send(()).unwrap();
    let start = Instant::now();
    while !finished.load(Ordering::Acquire) {
        assert!(start.elapsed() < limit);
        thread::yield_now();
    }
    assert_eq!(disk.doc_counts(&path), (1, 0));
    assert_eq!(disk.doc_cache_usage(), [(0, 0); 2]);
}
