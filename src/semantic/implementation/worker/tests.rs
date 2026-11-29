use std::time::Duration;

use lsp_types::Range;
use serde_json::json;

use super::*;
use crate::semantic::StaleImplementation;
use crate::test_support::TestProject;

#[test]
fn disk_conflict_prevents_another_in_flight_result_from_publishing() {
    let project = TestProject::new();
    let contract = project.write(
        "api/api.go",
        "package api\ntype Reader interface { Read() }\ntype Writer interface { Write() }\n",
    );
    let reader = project.write(
        "reader/reader.go",
        "package reader\ntype R struct{}\nfunc (R) Read() {}\n",
    );
    let writer = project.write(
        "writer/writer.go",
        "package writer\ntype W struct{}\nfunc (W) Write() {}\n",
    );
    let listing = [
        json!({"Dir": contract.parent().unwrap(), "ImportPath": "api", "Name": "api", "GoFiles": ["api.go"]}),
        json!({"Dir": reader.parent().unwrap(), "ImportPath": "reader", "Name": "reader", "GoFiles": ["reader.go"]}),
        json!({"Dir": writer.parent().unwrap(), "ImportPath": "writer", "Name": "writer", "GoFiles": ["writer.go"]}),
    ]
    .map(|package| package.to_string())
    .join("\n");
    let mut engine = Engine::new(project.root.clone());
    engine.include_tests = true;
    assert!(engine.install_workspace(
        engine.workspace_load(),
        Workspace::from_test_listing(std::slice::from_ref(&project.root), &listing, true),
    ));
    while engine.implementation_sources.pending() {
        if engine.implementation_index_ready() {
            engine.advance_implementation_index().unwrap();
        } else {
            engine
                .implementation_wake()
                .recv_timeout(Duration::from_secs(10))
                .expect("postings should become ready");
        }
    }

    let (queue, jobs) = bounded(2);
    engine.implementation_worker.queue = Some(queue);
    let request = |engine: &mut Engine, line| match engine
        .implementation_request(&contract, Position::new(line, 6))
        .unwrap()
    {
        QueryProgress::Searching(request) => request,
        _ => panic!("expected a new implementation request"),
    };
    let mut reader_request = request(&mut engine, 1);
    let mut writer_request = request(&mut engine, 2);
    assert!(!reader_request.advance(&mut engine).unwrap());
    assert!(!writer_request.advance(&mut engine).unwrap());
    let mut reader_job = jobs.try_recv().unwrap();
    let mut writer_job = jobs.try_recv().unwrap();
    let reader_postings = reader_job.postings.try_recv().unwrap();
    let writer_postings = writer_job.postings.try_recv().unwrap();
    assert!(Arc::ptr_eq(&reader_postings, &writer_postings));

    let writer_output = writer_job
        .input
        .run(&writer_job.cancelled, || Ok(writer_postings))
        .unwrap();
    let [(file, range)] = writer_output.matches.as_slice() else {
        panic!("the old postings should match one writer");
    };
    assert_eq!(path_key(file), path_key(&writer));
    assert_eq!(*range, Range::new(Position::new(1, 5), Position::new(1, 6)));
    writer_job.result.send(Ok(writer_output));

    let reader_key = path_key(&reader);
    engine.state.shared_disk.invalidate(&reader_key);
    assert!(reader_postings.disk_proofs[&reader_key].upgrade().is_none());
    project.write(
        "reader/reader.go",
        "package reader\ntype R struct{}\nfunc (R) Read(string) {}\n",
    );
    project.write(
        "writer/writer.go",
        "package writer\ntype W struct{}\nfunc (W) Write(string) {}\n",
    );
    let Err(error) = reader_job
        .input
        .run(&reader_job.cancelled, || Ok(reader_postings))
    else {
        panic!("expected a disk-read conflict against the old postings");
    };
    assert!(error.is::<ChangedImplementationFile>());
    reader_job.result.send(Err(error));

    let previous = engine.implementation_revision();
    assert!(
        reader_request
            .advance(&mut engine)
            .unwrap_err()
            .is::<StaleImplementation>()
    );
    assert!(previous != engine.implementation_revision());
    assert!(engine.implementation_sources.pending());
    assert!(writer_request.ready(&engine));
    assert!(
        writer_request
            .advance(&mut engine)
            .unwrap_err()
            .is::<StaleImplementation>()
    );
    assert!(
        !engine
            .implementation_cache
            .results
            .contains_key(&writer_request.key)
    );
    let _retry = request(&mut engine, 2);
}
