use lsp_types::{FileChangeType, Position, Range, TextDocumentContentChangeEvent};
use serde_json::{Value, json};

use super::*;
use crate::test_support::TestProject;

fn start_build(engine: &mut Engine) {
    assert!(engine.implementation_sources.pending());
    while engine.implementation_sources.build.is_none() {
        wait_for_index_step(engine);
        engine.advance_implementation_index().unwrap();
    }
}

fn wait_for_index_step(engine: &Engine) {
    while !engine.implementation_sources.idle_ready() {
        engine
            .implementation_wake()
            .recv_timeout(Duration::from_secs(10))
            .expect("idle postings work should become ready");
    }
}

fn finish_idle(engine: &mut Engine) {
    while engine.implementation_sources.pending() {
        wait_for_index_step(engine);
        engine.advance_implementation_index().unwrap();
    }
}

fn implementations(engine: &mut Engine, path: &Path, line: u32) -> Vec<(PathBuf, Range)> {
    match engine
        .implementations(path, Position::new(line, 6))
        .unwrap()
    {
        QueryProgress::Ready(results) => results,
        QueryProgress::Searching(mut search) => {
            while !search.advance(engine).unwrap() {}
            search.finish()
        }
        QueryProgress::Pending(_) => panic!("expected the installed test view"),
    }
}

fn replace_source(engine: &mut Engine, path: &Path, text: &str, version: i32) {
    engine
        .edit(
            path,
            &[TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: text.to_owned(),
            }],
            version,
        )
        .unwrap();
}

fn install_view(engine: &mut Engine, project: &TestProject, packages: &[Value], tests: bool) {
    let listing = packages
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    engine.include_tests = tests;
    assert!(engine.install_workspace(
        engine.workspace_load(),
        Workspace::from_test_listing(std::slice::from_ref(&project.root), &listing, tests),
    ));
}

fn location(path: &Path, name: &str, start: u32) -> (PathBuf, Range) {
    (
        path_key(path),
        Range::new(
            Position::new(1, start),
            Position::new(1, start + name.encode_utf16().count() as u32),
        ),
    )
}

fn implementation_locations(engine: &mut Engine, contract: &Path) -> HashSet<(PathBuf, Range)> {
    let results = implementations(engine, contract, 1);
    let count = results.len();
    let unique: HashSet<_> = results
        .into_iter()
        .map(|(path, range)| (path_key(&path), range))
        .collect();
    assert_eq!(
        unique.len(),
        count,
        "test variants must deduplicate locations"
    );
    unique
}

#[test]
fn postings_admit_project_text_and_release_scan_only_dependencies() {
    let project = TestProject::new();
    let local = project.write("sample.go", "package sample\ntype Local struct{}\n");
    let sdk = project.write("sdk/types.go", "package sdk\ntype Standard struct{}\n");
    let module = project.write("cache/types.go", "package dep\ntype Dependency struct{}\n");
    let mut engine = Engine::new(project.root.clone());
    install_view(
        &mut engine,
        &project,
        &[
            json!({"Dir": project.root, "ImportPath": "sample", "Name": "sample", "GoFiles": ["sample.go"], "Imports": ["sdk", "example.test/dep"]}),
            json!({"Dir": project.root.join("sdk"), "ImportPath": "sdk", "Name": "sdk", "GoFiles": ["types.go"], "Goroot": true}),
            json!({"Dir": project.root.join("cache"), "ImportPath": "example.test/dep", "Name": "dep", "GoFiles": ["types.go"], "Module": {"Path": "example.test/dep", "Version": "v1.0.0"}}),
        ],
        true,
    );
    finish_idle(&mut engine);
    let proof = &engine
        .implementation_sources
        .postings
        .as_ref()
        .unwrap()
        .disk_proofs;
    assert!(proof.get(&path_key(&local)).unwrap().upgrade().is_some());
    assert!(proof.get(&path_key(&sdk)).unwrap().upgrade().is_none());
    assert!(proof.get(&path_key(&module)).unwrap().upgrade().is_none());
}

fn queue_idle_probes(engine: &mut Engine) -> Receiver<ProbeJob> {
    let (queue, jobs) = bounded(1);
    engine.implementation_sources.worker.probe_queue = Some(queue);
    jobs
}

fn next_idle_probe(engine: &mut Engine, jobs: &Receiver<ProbeJob>) -> ProbeJob {
    while jobs.is_empty() {
        wait_for_index_step(engine);
        engine.advance_implementation_index().unwrap();
    }
    jobs.try_recv().unwrap()
}

fn run_idle_probe(job: ProbeJob) {
    assert!((1..=PROBE_BATCH_FILES).contains(&job.len()));
    thread::spawn(move || job.run()).join().unwrap();
}

fn finish_controlled_probes(engine: &mut Engine, jobs: &Receiver<ProbeJob>) -> usize {
    let mut batches = 0;
    while engine.implementation_sources.pending() {
        if let Ok(job) = jobs.try_recv() {
            assert!(!engine.implementation_index_ready());
            run_idle_probe(job);
            batches += 1;
        }
        wait_for_index_step(engine);
        engine.advance_implementation_index().unwrap();
    }
    batches
}

#[test]
fn disconnected_postings_result_wakes_the_event_loop_and_pauses_idle_build() {
    let project = TestProject::new();
    project.write("sample.go", "package sample\ntype T struct{}\n");
    let mut engine = Engine::new(project.root.clone());
    install_view(
        &mut engine,
        &project,
        &[
            json!({"Dir": project.root, "ImportPath": "sample", "Name": "sample", "GoFiles": ["sample.go"]}),
        ],
        true,
    );
    let (queue, jobs) = bounded(1);
    engine.implementation_sources.worker.queue = Some(queue);
    start_build(&mut engine);
    let job = jobs.try_recv().unwrap();
    assert!(!engine.implementation_index_ready());
    while engine.implementation_wake().try_recv().is_ok() {}

    drop(jobs);
    drop(job);
    engine
        .implementation_wake()
        .recv_timeout(Duration::from_secs(5))
        .expect("abandoned postings job should wake the event loop");
    assert!(engine.implementation_index_ready());
    engine.advance_idle_implementation_index();
    assert!(!engine.implementation_index_ready());
    assert_eq!(
        engine
            .advance_implementation_index()
            .unwrap_err()
            .to_string(),
        "Go type postings worker dropped its result"
    );
    finish_idle(&mut engine);
}

#[test]
fn implementation_worker_uses_async_probe_revision_even_after_an_unobserved_edit() {
    for keep_captured_text in [true, false] {
        let project = TestProject::new();
        let contract = project.write(
            "api/api.go",
            "package api\ntype Reader interface { Read() }\n",
        );
        let implementation = project.write(
            "sample/cold.go",
            "package sample\ntype Receiver struct{}\nfunc (Receiver) Read() {}\n",
        );
        let mut engine = Engine::new(project.root.clone());
        install_view(
            &mut engine,
            &project,
            &[
                json!({"Dir": contract.parent().unwrap(), "ImportPath": "api", "Name": "api", "GoFiles": ["api.go"]}),
                json!({"Dir": implementation.parent().unwrap(), "ImportPath": "sample", "Name": "sample", "GoFiles": ["cold.go"], "Module": {"Path": "sample", "Version": "v1.0.0"}}),
            ],
            true,
        );
        let captured = keep_captured_text.then(|| {
            engine
                .state
                .shared_disk
                .read(&implementation, None, None)
                .unwrap()
                .capture()
        });
        let QueryProgress::Searching(mut request) = engine
            .implementation_request(&contract, Position::new(1, 6))
            .unwrap()
        else {
            panic!("expected a cold implementation request");
        };
        assert!(!request.advance(&mut engine).unwrap());
        finish_idle(&mut engine);

        let key = path_key(&implementation);
        let postings = engine.implementation_sources.postings().unwrap();
        let proof = &postings.disk_proofs[&key];
        assert_eq!(proof.upgrade().is_some(), keep_captured_text);
        project.write(
            "sample/cold.go",
            "package sample\ntype Receiver struct{}\nfunc (Receiver) Read(string) {}\n",
        );

        let result = loop {
            if request.ready(&engine) {
                match request.advance(&mut engine) {
                    Ok(true) => break Ok(request.finish()),
                    Ok(false) => continue,
                    Err(error) => break Err(error),
                }
            }
            engine
                .implementation_wake()
                .recv_timeout(Duration::from_secs(10))
                .expect("implementation worker should wake the request");
        };
        if let Some(_captured) = captured {
            let matches = result.unwrap();
            assert_eq!(matches.len(), 1);
            assert_eq!(
                (path_key(&matches[0].0), matches[0].1),
                location(&implementation, "Receiver", 5),
            );
        } else {
            assert!(
                result
                    .unwrap_err()
                    .is::<crate::semantic::StaleImplementation>()
            );
            assert!(
                engine.implementation_sources.pending(),
                "discard the old postings"
            );
            let QueryProgress::Searching(mut retry) = engine
                .implementation_request(&contract, Position::new(1, 6))
                .unwrap()
            else {
                panic!("expected a fresh search at the same position");
            };
            loop {
                if retry.ready(&engine) {
                    if retry.advance(&mut engine).unwrap() {
                        break;
                    }
                } else {
                    engine
                        .implementation_wake()
                        .recv_timeout(Duration::from_secs(10))
                        .expect("the rebuilt postings should wake the retry");
                }
            }
            assert!(
                retry.finish().is_empty(),
                "the revised method has a different signature"
            );
            let rebuilt = engine.implementation_sources.postings().unwrap();
            assert!(
                rebuilt.disk_proofs[&key]
                    .read_ticket()
                    .unwrap()
                    .fingerprint()
                    != proof.read_ticket().unwrap().fingerprint()
            );
        }
    }
}

#[test]
fn interface_contract_worker_checks_pointer_method_sets_and_keeps_only_candidate_proofs() {
    let project = TestProject::new();
    let interface = "type I interface { Run(); End() }";
    let child = "import \"api\"; type D interface { api.I; Run() }";
    let api = project.write("api/api.go", &format!("package api\n{interface}\n"));
    let derived = project.write("child/child.go", &format!("package child\n{child}\n"));
    let receiver = project.write(
        "sample/receiver.go",
        "package sample\ntype Receiver struct{}\nfunc (*Receiver) Run() {}\nfunc (*Receiver) End() {}\n",
    );
    let unrelated = project.write(
        "other/other.go",
        "package other\ntype Different interface { Run(string) }\n",
    );
    let mut engine = Engine::new(project.root.clone());
    install_view(
        &mut engine,
        &project,
        &[
            json!({"Dir": api.parent().unwrap(), "ImportPath": "api", "Name": "api", "GoFiles": ["api.go"]}),
            json!({"Dir": derived.parent().unwrap(), "ImportPath": "child", "Name": "child", "GoFiles": ["child.go"], "Imports": ["api"]}),
            json!({"Dir": receiver.parent().unwrap(), "ImportPath": "sample", "Name": "sample", "GoFiles": ["receiver.go"]}),
            json!({"Dir": unrelated.parent().unwrap(), "ImportPath": "other", "Name": "other", "GoFiles": ["other.go"]}),
        ],
        true,
    );
    let group = engine
        .state
        .workspace
        .as_ref()
        .unwrap()
        .group_for_path(&receiver)
        .unwrap();
    let position = Position::new(2, 17);
    let QueryProgress::Searching(mut request) = engine
        .interface_contract_request(&receiver, position, group)
        .unwrap()
    else {
        panic!("expected a cold contract lookup");
    };
    let contracts = loop {
        if request.ready(&engine) {
            if request.advance(&mut engine).unwrap() {
                break request.finish();
            }
        } else {
            engine
                .implementation_wake()
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
        }
    };
    assert_eq!(
        contracts
            .methods
            .iter()
            .map(|(file, range)| (path_key(file), *range))
            .collect::<HashSet<_>>(),
        HashSet::from([
            location(&api, "Run", interface.find("Run").unwrap() as u32),
            location(&derived, "Run", child.find("Run").unwrap() as u32),
        ]),
    );
    assert!(contracts.observed.contains_key(&path_key(&receiver)));
    assert!(contracts.observed.contains_key(&path_key(&api)));
    assert!(contracts.observed.contains_key(&path_key(&derived)));
    assert!(!contracts.observed.contains_key(&path_key(&unrelated)));
    let QueryProgress::Ready(cached) = engine
        .interface_contract_request(&receiver, position, group)
        .unwrap()
    else {
        panic!("expected previously checked contracts to retain their file proofs");
    };
    assert_eq!(cached.methods, contracts.methods);
    assert!(Arc::ptr_eq(&cached.observed, &contracts.observed));
}

#[test]
fn idle_extraction_covers_cold_files_overlays_drafts_and_test_views_in_bounded_batches() {
    let project = TestProject::new();
    let contract = project.write(
        "api/api.go",
        "package api\ntype Reader interface { Read() }\n",
    );
    let cold = project.write(
        "sample/cold.go",
        "package sample\ntype /*😀*/ Cold struct{}\nfunc (Cold) Read() {}\n",
    );
    let overlay = project.write(
        "sample/overlay.go",
        "package sample\ntype DiskOnly struct{}\n",
    );
    let draft = cold.with_file_name("draft.go");
    let internal = project.write(
        "sample/cold_test.go",
        "package sample\ntype Internal struct{}\nfunc (Internal) Read() {}\n",
    );
    let external = project.write(
        "sample/external_test.go",
        "package sample_test\ntype External struct{}\nfunc (External) Read() {}\n",
    );
    let mut production = vec!["cold.go".to_owned(), "overlay.go".to_owned()];
    for index in 0..40 {
        let name = format!("filler{index}.go");
        project.write(&format!("sample/{name}"), "package sample\n");
        production.push(name);
    }
    let mut internal_files = production.clone();
    internal_files.push("cold_test.go".to_owned());
    let directory = cold.parent().unwrap();
    let packages = [
        json!({"Dir": contract.parent().unwrap(), "ImportPath": "api", "Name": "api", "GoFiles": ["api.go"]}),
        json!({"Dir": directory, "ImportPath": "sample", "Name": "sample", "GoFiles": production}),
        json!({"Dir": directory, "ImportPath": "sample [sample.test]", "ForTest": "sample", "Name": "sample", "GoFiles": internal_files}),
        json!({"Dir": directory, "ImportPath": "sample_test [sample.test]", "ForTest": "sample", "Name": "sample_test", "GoFiles": ["external_test.go"]}),
    ];
    let open = || {
        let mut engine = Engine::new(project.root.clone());
        install_view(&mut engine, &project, &packages, true);
        engine
            .open(
                overlay.clone(),
                "package sample\ntype Overlay struct{}\nfunc (Overlay) Read() {}\n".into(),
                1,
            )
            .unwrap();
        engine
            .open(
                draft.clone(),
                "package sample\ntype Draft struct{}\nfunc (Draft) Read() {}\n".into(),
                1,
            )
            .unwrap();
        engine
    };

    let mut engine = open();
    let jobs = queue_idle_probes(&mut engine);
    let first = next_idle_probe(&mut engine, &jobs);
    assert_eq!(jobs.capacity(), Some(1));
    assert!(engine.implementation_sources.files.is_empty());
    assert_eq!(engine.implementation_sources.sync_file_probes, 0);
    assert!(
        !engine.implementation_index_ready(),
        "extraction is still held"
    );
    engine.advance_implementation_index().unwrap();
    assert!(
        jobs.is_empty(),
        "only one extraction batch can be in flight"
    );

    run_idle_probe(first);
    assert!(engine.implementation_sources.files.is_empty());
    assert!(
        finish_controlled_probes(&mut engine, &jobs) > 0,
        "the worker must split the selected files into batches",
    );
    assert_eq!(engine.implementation_sources.sync_file_probes, 0);
    assert!(engine.implementation_sources.background_file_probes >= 46);
    assert!(!engine.state.navigation_texts.contains_key(&path_key(&cold)));
    assert!(!engine.state.disk_index.contains_key(&path_key(&cold)));
    let sources = &engine.implementation_sources;
    for (id, file) in [
        ("sample", &draft),
        ("sample [sample.test]", &internal),
        ("sample_test [sample.test]", &external),
    ] {
        assert!(
            sources.packages[id]
                .files
                .iter()
                .any(|path| path_key(path) == path_key(file))
        );
    }
    let actual = implementation_locations(&mut engine, &contract);
    assert_eq!(
        actual,
        HashSet::from([
            location(&cold, "Cold", 12),
            location(&overlay, "Overlay", 5),
            location(&draft, "Draft", 5),
            location(&internal, "Internal", 5),
            location(&external, "External", 5),
        ])
    );
    assert_eq!(actual, implementation_locations(&mut open(), &contract));
}

#[test]
fn idle_batches_ready_before_edits_view_upgrades_and_disk_events_publish_nothing() {
    let project = TestProject::new();
    let contract = project.write(
        "api/api.go",
        "package api\ntype Reader interface { Read() }\n",
    );
    let cold = project.write(
        "sample/cold.go",
        "package sample\ntype BeforeDisk struct{}\nfunc (BeforeDisk) Read() {}\n",
    );
    let overlay = project.write("sample/overlay.go", "package sample\n");
    let internal = project.write(
        "sample/sample_test.go",
        "package sample\ntype Internal struct{}\nfunc (Internal) Read() {}\n",
    );
    let directory = cold.parent().unwrap();
    let packages = [
        json!({"Dir": contract.parent().unwrap(), "ImportPath": "api", "Name": "api", "GoFiles": ["api.go"]}),
        json!({"Dir": directory, "ImportPath": "sample", "Name": "sample", "GoFiles": ["cold.go", "overlay.go"]}),
        json!({"Dir": directory, "ImportPath": "sample [sample.test]", "ForTest": "sample", "Name": "sample", "GoFiles": ["cold.go", "overlay.go", "sample_test.go"]}),
    ];
    let before = "package sample\ntype BeforeOverlay struct{}\nfunc (BeforeOverlay) Read() {}\n";
    let after = "package sample\ntype AfterOverlay struct{}\nfunc (AfterOverlay) Read() {}\n";
    let mut engine = Engine::new(project.root.clone());
    install_view(&mut engine, &project, &packages[..2], false);
    engine.open(overlay.clone(), before.into(), 1).unwrap();
    let jobs = queue_idle_probes(&mut engine);
    let ready_batch = |engine: &mut Engine| {
        let job = next_idle_probe(engine, &jobs);
        let cancelled = job.cancelled.clone();
        run_idle_probe(job);
        assert!(engine.implementation_sources.idle_ready());
        assert!(engine.implementation_sources.files.is_empty());
        assert_eq!(engine.implementation_sources.background_file_probes, 0);
        cancelled
    };

    let old_edit = ready_batch(&mut engine);
    replace_source(&mut engine, &overlay, after, 2);
    assert!(old_edit.load(Relaxed));

    let old_view = ready_batch(&mut engine);
    install_view(&mut engine, &project, &packages, true);
    assert!(old_view.load(Relaxed));

    let old_disk = ready_batch(&mut engine);
    project.write(
        "sample/cold.go",
        "package sample\ntype UpdatedDisk struct{}\nfunc (UpdatedDisk) Read() {}\n",
    );
    engine.file_changed(&cold, FileChangeType::CHANGED);
    assert!(old_disk.load(Relaxed));
    assert!(engine.implementation_sources.files.is_empty());
    assert_eq!(engine.implementation_sources.background_file_probes, 0);
    assert!(engine.implementation_sources.postings.is_none());

    install_view(&mut engine, &project, &packages, true);
    engine.implementation_sources.worker.probe_queue = None;
    finish_idle(&mut engine);
    assert_eq!(engine.implementation_sources.sync_file_probes, 0);
    assert_eq!(
        engine
            .implementation_sources
            .worker
            .probe_queue
            .as_ref()
            .unwrap()
            .capacity(),
        Some(1),
    );
    let actual = implementation_locations(&mut engine, &contract);
    assert_eq!(
        actual,
        HashSet::from([
            location(&cold, "UpdatedDisk", 5),
            location(&overlay, "AfterOverlay", 5),
            location(&internal, "Internal", 5),
        ])
    );

    let mut rebuilt = Engine::new(project.root.clone());
    install_view(&mut rebuilt, &project, &packages, true);
    rebuilt.open(overlay, after.into(), 2).unwrap();
    assert_eq!(actual, implementation_locations(&mut rebuilt, &contract));
}

#[test]
fn idle_publication_rejects_a_disk_revision_changed_after_extraction() {
    let project = TestProject::new();
    let path = project.write(
        "sample.go",
        "package sample\ntype T struct{}\nfunc (T) Before() {}\n",
    );
    let mut engine = Engine::new(project.root.clone());
    assert!(engine.install_workspace(
        engine.workspace_load(),
        project.workspace(&["sample.go"], false),
    ));
    let jobs = queue_idle_probes(&mut engine);
    run_idle_probe(next_idle_probe(&mut engine, &jobs));
    assert!(engine.implementation_index_ready());

    project.write(
        "sample.go",
        "package sample\ntype T struct{}\nfunc (T) AfterReplacement() {}\n",
    );
    engine.advance_implementation_index().unwrap();
    assert!(
        !engine
            .implementation_sources
            .files
            .contains_key(&path_key(&path))
    );
    assert_eq!(engine.implementation_sources.background_file_probes, 0);
    assert_eq!(engine.implementation_sources.sync_file_probes, 0);

    assert_eq!(finish_controlled_probes(&mut engine, &jobs), 1);
    let postings = engine.implementation_sources.postings.as_ref().unwrap();
    assert!(!postings.has_receiver_method("Before"));
    assert!(postings.has_receiver_method("AfterReplacement"));
}

#[test]
fn equivalent_edits_keep_in_flight_and_published_postings() {
    let project = TestProject::new();
    let disk = concat!(
        "package sample\ntype Contract interface { Read(int) }\n",
        "func exercise() { type Local struct { Receiver }; _ = Local{} }\n",
        "type Receiver struct{}\nfunc (Receiver) Read(int) {}\n",
    );
    let path = project.write("sample.go", disk);
    let open = |text: &str| {
        let mut engine = Engine::new(project.root.clone());
        engine.include_tests = true;
        assert!(engine.install_workspace(
            engine.workspace_load(),
            project.workspace(&["sample.go"], true),
        ));
        engine.open(path.clone(), text.into(), 1).unwrap();
        engine
    };
    let mut engine = open(disk);
    let (queue, jobs) = bounded(1);
    engine.implementation_sources.worker.queue = Some(queue);
    start_build(&mut engine);
    let build = jobs.try_recv().unwrap();

    let body_edit = disk.replace("_ = Local{}", "\n _ = Local{}\n _ = 1");
    replace_source(&mut engine, &path, &body_edit, 2);
    assert!(!build.cancelled.load(Relaxed));
    build.run();
    engine.advance_implementation_index().unwrap();
    assert!(!engine.implementation_sources.pending());
    assert_eq!(implementations(&mut engine, &path, 1).len(), 1);

    let comment = "// Contract reads a value.\n";
    let at = Position::new(1, 0);
    engine
        .edit(
            &path,
            &[TextDocumentContentChangeEvent {
                range: Some(Range::new(at, at)),
                range_length: None,
                text: comment.into(),
            }],
            3,
        )
        .unwrap();
    assert!(!engine.implementation_sources.pending());
    let shifted = implementations(&mut engine, &path, 2);
    assert_eq!(shifted[0].1.start, Position::new(6, 5));
    let current = body_edit
        .replace("type Contract", &format!("{comment}type Contract"))
        .replace("_ = 1", "_ = 2");
    replace_source(&mut engine, &path, &current, 4);
    assert!(!engine.implementation_sources.pending());
    assert!(jobs.is_empty());
    let actual = implementations(&mut engine, &path, 2);
    assert_eq!(actual, shifted);
    assert_eq!(actual, implementations(&mut open(&current), &path, 2));
}

#[test]
fn local_types_import_bindings_signatures_and_recovery_rebuild_postings() {
    let project = TestProject::new();
    let disk = concat!(
        "package sample\nimport alias \"left\"\n",
        "type Contract interface { alias.Reader }\n",
        "type Receiver struct{}\nfunc (Receiver) Read(int) {}\n",
        "func exercise() { type Local struct { Receiver }; _ = Local{} }\n",
    );
    let path = project.write("sample.go", disk);
    project.write(
        "left/types.go",
        "package left\ntype Reader interface { Read(int) }\n",
    );
    project.write(
        "right/types.go",
        "package right\ntype Reader interface { Read(string) }\n",
    );
    let listing = [
        json!({"Dir": project.root, "ImportPath": "sample", "Name": "sample", "GoFiles": ["sample.go"], "Imports": ["left", "right"]}),
        json!({"Dir": project.root.join("left"), "ImportPath": "left", "Name": "left", "GoFiles": ["types.go"]}),
        json!({"Dir": project.root.join("right"), "ImportPath": "right", "Name": "right", "GoFiles": ["types.go"]}),
    ]
    .map(|package| package.to_string())
    .join("\n");
    let open = |text: &str| {
        let mut engine = Engine::new(project.root.clone());
        engine.include_tests = true;
        assert!(engine.install_workspace(
            engine.workspace_load(),
            Workspace::from_test_listing(std::slice::from_ref(&project.root), &listing, true),
        ));
        engine.open(path.clone(), text.into(), 1).unwrap();
        engine
    };
    let has_receiver = |locations: &[(PathBuf, Range)]| {
        locations
            .iter()
            .any(|(file, range)| file == &path && range.start == Position::new(3, 5))
    };
    let mut engine = open(disk);
    assert!(has_receiver(&implementations(&mut engine, &path, 2)));

    let mut text = disk.to_owned();
    for (index, (old, new, expected)) in [
        ("struct { Receiver }", "struct { *Receiver }", true),
        ("\"left\"", "\"right\"", false),
        ("Read(int)", "Read(string)", true),
        ("_ = Local{}", "_ =", true),
    ]
    .into_iter()
    .enumerate()
    {
        text = text.replace(old, new);
        assert!(!engine.implementation_sources.pending());
        replace_source(&mut engine, &path, &text, 2 + index as i32);
        assert_eq!(
            engine.state.documents[&path_key(&path)]
                .tree
                .root_node()
                .has_error(),
            new == "_ =",
        );
        assert!(engine.implementation_sources.pending(), "edit of {old:?}");
        let actual = implementations(&mut engine, &path, 2);
        assert_eq!(actual, implementations(&mut open(&text), &path, 2));
        assert_eq!(has_receiver(&actual), expected, "edit of {old:?}");
    }
}

#[test]
fn large_open_discards_postings_probed_before_the_overlay_was_parsed() {
    let project = TestProject::new();
    let disk = "package sample\ntype T struct{}\nfunc (T) Before() {}\n";
    let path = project.write("sample.go", disk);
    let mut engine = Engine::new(project.root.clone());
    assert!(engine.install_workspace(
        engine.workspace_load(),
        project.workspace(&["sample.go"], false)
    ));
    let overlay = disk.replace("Before", "After") + &" ".repeat(source::LARGE_OPEN_BYTES);
    engine.open(path.clone(), overlay, 1).unwrap();
    assert!(engine.document_parse_pending(&path));

    let (queue, jobs) = bounded(1);
    engine.implementation_sources.worker.queue = Some(queue);
    start_build(&mut engine);
    let disk_build = jobs.try_recv().unwrap();

    let parsed = engine
        .open_parse_wake()
        .recv_timeout(Duration::from_secs(10))
        .unwrap();
    assert_eq!(engine.complete_open_parse(parsed).unwrap(), Some(path));
    assert!(disk_build.cancelled.load(Relaxed));
    start_build(&mut engine);
    jobs.try_recv().unwrap().run();
    engine.advance_implementation_index().unwrap();
    let postings = engine.implementation_sources.postings.as_ref().unwrap();
    assert!(!postings.has_receiver_method("Before"));
    assert!(postings.has_receiver_method("After"));
}

#[test]
fn source_edit_and_view_upgrade_discard_work_before_publication() {
    let project = TestProject::new();
    let disk = "package sample\ntype T struct{}\nfunc (T) Before() {}\n";
    let path = project.write("sample.go", disk);
    let mut engine = Engine::new(project.root.clone());
    assert!(engine.install_workspace(
        engine.workspace_load(),
        project.workspace(&["sample.go"], false)
    ));
    engine.open(path.clone(), disk.to_owned(), 1).unwrap();

    // Hold the job off-thread until the test chooses when it can complete.
    let (queue, jobs) = bounded(1);
    engine.implementation_sources.worker.queue = Some(queue);
    start_build(&mut engine);
    let old = jobs.try_recv().unwrap();
    assert!(!engine.implementation_index_ready());
    assert!(engine.implementation_sources.postings.is_none());

    engine
        .edit(
            &path,
            &[TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: "package sample\ntype T struct{}\nfunc (T) After() {}\n".to_owned(),
            }],
            2,
        )
        .unwrap();
    assert!(old.cancelled.load(Relaxed));
    old.run();
    start_build(&mut engine);
    let production = jobs.try_recv().unwrap();
    let cancelled = production.cancelled.clone();
    production.run();
    assert!(engine.implementation_sources.idle_ready());
    assert!(engine.implementation_sources.postings.is_none());

    project.write(
        "sample_test.go",
        "package sample\ntype TestOnly struct{}\nfunc (TestOnly) TestMethod() {}\n",
    );
    engine.include_tests = true;
    assert!(engine.install_workspace(
        engine.workspace_load(),
        project.workspace(&["sample.go", "sample_test.go"], true)
    ));
    assert!(cancelled.load(Relaxed));
    start_build(&mut engine);
    jobs.try_recv().unwrap().run();
    assert!(engine.implementation_sources.postings.is_none());
    engine.advance_implementation_index().unwrap();
    let postings = engine.implementation_sources.postings.as_ref().unwrap();
    assert!(!postings.has_receiver_method("Before"));
    assert!(postings.has_receiver_method("After"));
    assert!(postings.has_receiver_method("TestMethod"));
    assert!(!engine.implementation_index_ready());
}

#[test]
fn idle_postings_wait_for_repaired_overlay_and_quiet_period() {
    let project = TestProject::new();
    let initial = "package sample\ntype T struct{}\nfunc (T) Before() {}\nfunc exercise() {}\n";
    let path = project.write("sample.go", initial);
    let sibling = project.write("peer.go", "package sample\ntype Peer struct{}\n");
    let key = path_key(&path);
    let sibling_key = path_key(&sibling);
    let mut engine = Engine::new(project.root.clone());
    assert!(engine.install_workspace(
        engine.workspace_load(),
        project.workspace(&["sample.go", "peer.go"], false),
    ));
    engine.open(path.clone(), initial.to_owned(), 1).unwrap();
    finish_idle(&mut engine);
    let sibling_spellings = Arc::clone(
        engine.implementation_sources.files[&sibling_key]
            .as_ref()
            .unwrap(),
    );
    let (queue, jobs) = bounded(1);
    engine.implementation_sources.worker.queue = Some(queue);

    for version in 2..=17 {
        let malformed = initial.replace(
            "exercise() {}",
            &format!("exercise() {{ _ = {version} + }}"),
        );
        replace_source(&mut engine, &path, &malformed, version);
        let sources = &engine.implementation_sources;
        assert_eq!(
            sources.edited_overlays[&key].state,
            OverlayPostingsState::Malformed
        );
        assert_eq!(
            sources.edited_overlays[&key].content,
            engine.state.documents[&key].content_revision
        );
        let late = sources.idle_after_edit.unwrap() + Duration::from_secs(1);
        assert!(engine.implementation_index_deadline(late).is_none());
        assert!(!engine.implementation_index_ready_at(late));
        engine.advance_idle_implementation_index_at(late);
        assert!(engine.implementation_sources.build.is_none());
        assert!(engine.implementation_sources.probe.is_none());
        assert!(jobs.is_empty());
    }

    replace_source(&mut engine, &path, &initial.replace("Before", "After"), 18);
    let sources = &engine.implementation_sources;
    assert_eq!(
        sources.edited_overlays[&key].state,
        OverlayPostingsState::Parsed
    );
    let deadline = sources.idle_after_edit.unwrap();
    let before = deadline - Duration::from_millis(1);
    assert_eq!(engine.implementation_index_deadline(before), Some(deadline));
    assert!(engine.implementation_index_deadline(deadline).is_none());
    engine.advance_idle_implementation_index_at(before);
    assert!(engine.implementation_sources.probe.is_none());
    while engine.implementation_sources.build.is_none() {
        wait_for_index_step(&engine);
        engine.advance_idle_implementation_index_at(deadline);
    }
    jobs.try_recv().unwrap().run();
    engine.advance_idle_implementation_index_at(deadline);
    let sources = &engine.implementation_sources;
    let postings = sources.postings().unwrap();
    assert!(postings.has_receiver_method("After"));
    assert!(!postings.has_receiver_method("Before"));
    assert!(sources.edited_overlays.is_empty());
    assert!(Arc::ptr_eq(
        &sibling_spellings,
        sources.files[&sibling_key].as_ref().unwrap()
    ));
    engine.advance_idle_implementation_index_at(deadline + Duration::from_secs(1));
    assert!(jobs.is_empty());
}

#[test]
fn workspace_replacement_releases_the_idle_hold_for_pruned_overlays() {
    let original = TestProject::new();
    let removed = original.write("removed.go", "package sample\ntype Removed struct{}\n");
    let original_workspace = original.workspace(&["removed.go"], false);
    let replacement = TestProject::new();
    replacement.write("current.go", "package sample\ntype Current struct{}\n");
    let replacement_workspace = replacement.workspace(&["current.go"], false);
    let cache = SharedDiskCache::default();
    let now = Instant::now();
    let mut sources = InterfaceSources::default();
    sources.retain_workspace(&original_workspace);
    sources.invalidate_after_edit(
        &path_key(&removed),
        &cache,
        OverlayPostingsRevision {
            open: 1,
            content: 2,
            state: OverlayPostingsState::Parsed,
        },
        now,
    );

    sources.retain_workspace(&original_workspace);
    assert!(sources.idle_deferred(now));
    assert_eq!(
        sources.idle_edit_deadline(now),
        Some(now + POSTINGS_EDIT_QUIET_PERIOD)
    );

    sources.retain_workspace(&replacement_workspace);
    assert!(sources.edited_overlays.is_empty());
    assert!(!sources.idle_deferred(now));
    assert!(sources.idle_edit_deadline(now).is_none());
}

#[test]
fn pending_edit_transitions_only_when_current_syntax_is_installed() {
    let project = TestProject::new();
    let initial = "package sample\ntype T struct{}\nfunc (T) Before() {}\n";
    let path = project.write("sample.go", initial);
    let key = path_key(&path);
    let mut engine = Engine::new(project.root.clone());
    assert!(engine.install_workspace(
        engine.workspace_load(),
        project.workspace(&["sample.go"], false),
    ));
    engine
        .open(
            path.clone(),
            initial.to_owned() + &" ".repeat(source::LARGE_OPEN_BYTES),
            1,
        )
        .unwrap();
    assert!(engine.document_parse_pending(&path));
    replace_source(&mut engine, &path, &initial.replace("Before", "After"), 2);
    let pending = engine.implementation_sources.edited_overlays[&key];
    assert_eq!(pending.state, OverlayPostingsState::Pending);
    let late = engine.implementation_sources.idle_after_edit.unwrap() + Duration::from_secs(1);
    assert!(!engine.implementation_index_ready_at(late));
    assert!(engine.implementation_index_deadline(late).is_none());

    while engine.document_parse_pending(&path) {
        let parsed = engine
            .open_parse_wake()
            .recv_timeout(Duration::from_secs(10))
            .unwrap();
        engine.complete_open_parse(parsed).unwrap();
    }
    let sources = &engine.implementation_sources;
    let current = sources.edited_overlays[&key];
    assert_eq!(
        current,
        OverlayPostingsRevision {
            state: OverlayPostingsState::Parsed,
            ..pending
        }
    );
    let deadline = sources.idle_after_edit.unwrap();
    assert_eq!(
        engine.implementation_index_deadline(deadline - Duration::from_millis(1)),
        Some(deadline)
    );
    assert!(engine.implementation_index_ready_at(deadline));
}

#[test]
fn explicit_implementation_uses_current_overlay_while_idle_postings_are_held() {
    let project = TestProject::new();
    let initial =
        "package sample\ntype Before struct{}\nfunc (Before) Read() {}\nfunc exercise() {}\n";
    let contract = project.write(
        "contract.go",
        "package sample\ntype Contract interface { Read() }\n",
    );
    let path = project.write("receiver.go", initial);
    let mut engine = Engine::new(project.root.clone());
    engine.include_tests = true;
    assert!(engine.install_workspace(
        engine.workspace_load(),
        project.workspace(&["contract.go", "receiver.go"], true),
    ));
    engine.open(path.clone(), initial.to_owned(), 1).unwrap();
    finish_idle(&mut engine);
    let malformed = initial
        .replace("Before", "After")
        .replace("exercise() {}", "exercise() { _ = }")
        .replace("type After", "\ntype After");
    replace_source(&mut engine, &path, &malformed, 2);
    assert!(engine.implementation_sources.has_unparsed_edits());
    let QueryProgress::Searching(mut query) = engine
        .implementation_request(&contract, Position::new(1, 6))
        .unwrap()
    else {
        panic!("expected an explicit implementation query");
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(
            Instant::now() < deadline,
            "explicit implementation did not finish"
        );
        if query.ready(&engine) {
            if query.advance(&mut engine).unwrap() {
                break;
            }
        } else {
            engine
                .implementation_wake()
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
        }
    }
    let current = query.finish();
    assert_eq!(
        current,
        vec![(path, Range::new(Position::new(2, 5), Position::new(2, 10)))]
    );
    engine.implementation_cache.clear();
    let position = Position::new(1, 6);
    let QueryProgress::Searching(mut exact) = engine.implementations(&contract, position).unwrap()
    else {
        panic!("expected an exact implementation search");
    };
    exact.package_filter = None;
    exact.packages = engine
        .state
        .workspace
        .as_ref()
        .unwrap()
        .navigation_packages()
        .map(|package| package.id().to_owned())
        .collect();
    while !exact.advance(&mut engine).unwrap() {}
    assert_eq!(current, exact.finish());
    assert!(engine.implementation_sources.has_unparsed_edits());
    assert!(!engine.implementation_index_ready());
}

#[test]
fn background_publication_preserves_conservative_candidates() {
    let project = TestProject::new();
    let bad = project.write("bad/base.go", "package bad\ntype Incomplete struct {\n");
    let error = project.write("underlying/error.go", "package underlying\n");
    let derived = project.write("wrapper/wrap.go", "package wrapper\nimport b \"bad\"\ntype Derived struct { b.Unseen }\nfunc f() { type Local struct{} }\n");
    let listing = [
        json!({"Dir": project.root.join("bad"), "ImportPath": "bad", "Name": "bad", "GoFiles": ["base.go"]}),
        json!({"Dir": project.root.join("underlying"), "ImportPath": "underlying", "Name": "underlying", "GoFiles": ["error.go"], "Error": {"Err": "package listing incomplete"}}),
        json!({"Dir": project.root.join("wrapper"), "ImportPath": "wrapper", "Name": "wrapper", "GoFiles": ["wrap.go"], "Imports": ["bad"]}),
    ].map(|package| package.to_string()).join("\n");
    let workspace =
        Workspace::from_test_listing(std::slice::from_ref(&project.root), &listing, false);
    let mut engine = Engine::new(project.root.clone());
    assert!(engine.install_workspace(engine.workspace_load(), workspace));
    start_build(&mut engine);
    while !engine.implementation_index_ready() {
        engine
            .implementation_wake()
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
    }
    assert!(engine.implementation_sources.postings.is_none());
    engine.advance_implementation_index().unwrap();
    let sources = &engine.implementation_sources;
    let workspace = engine.state.workspace.as_deref().unwrap();
    let mut candidates = CandidatePackages::new(PackageProbeKey::Implementations(Vec::new()));
    candidates.collect(workspace, &sources.postings().unwrap(), &[0]);
    assert_eq!(
        candidates.eligible,
        HashSet::from([
            "bad".to_owned(),
            "underlying".to_owned(),
            "wrapper".to_owned()
        ])
    );
    assert!(candidates.types["wrapper"].names.contains("Derived"));
    let files = sources.embedding_files(&derived, "Local", true).unwrap();
    assert_eq!(
        files,
        HashSet::from([path_key(&bad), path_key(&derived), path_key(&error)])
    );
}

fn shape(name: &str, parameters: usize, results: usize) -> MethodShape {
    MethodShape {
        name: name.to_owned(),
        parameters,
        results,
        variadic: false,
    }
}

fn candidate_declarations(candidates: &CandidatePackages) -> HashMap<&str, HashSet<&str>> {
    candidates
        .types
        .iter()
        .map(|(package, types)| {
            (
                package.as_str(),
                types.names.iter().map(String::as_str).collect(),
            )
        })
        .collect()
}

#[test]
fn dense_postings_match_legacy_candidate_sets() {
    use super::super::interface_probe::interface_spellings_cancellable;

    let project = TestProject::new();
    let base = concat!(
        "package base\n",
        "type Root struct{}\nfunc (*Root) M(int) {}\n",
        "type Forward = Root\n",
        "type Reverse = Missing\nfunc (Reverse) M(int) {}\n",
        "type Unknown struct{}\nfunc (Unknown) M(string) {}\n",
        "type Wrong struct{}\nfunc (Wrong) M(int, int) {}\n",
        "type Unseen interface { error }\n",
        "type BaseContract interface { seal() }\n",
    );
    let wrapper = concat!(
        "package wrapper\nimport . \"base\"\n",
        "type ByEmbedding struct { Forward }\n",
        "type Promoted struct { ByEmbedding }\n",
        "type ThroughMissing struct { Missing }\n",
        "type Recovered struct { unresolved.Foo }\n",
        "type RecoveredUser struct { Recovered }\n",
        "type WrapperContract interface { seal() }\n",
        "func f() { type Local struct{} }\n",
    );
    let base_path = project.write("base/base.go", base);
    let wrapper_path = project.write("wrapper/wrap.go", wrapper);
    let listing = [
        json!({"Dir": project.root.join("base"), "ImportPath": "base", "Name": "base", "GoFiles": ["base.go"]}),
        json!({"Dir": project.root.join("wrapper"), "ImportPath": "wrapper", "Name": "wrapper", "GoFiles": ["wrap.go"], "Imports": ["base"]}),
    ]
    .map(|package| package.to_string())
    .join("\n");
    let workspace =
        Workspace::from_test_listing(std::slice::from_ref(&project.root), &listing, false);
    let cancelled = AtomicBool::new(false);
    let mut base = interface_spellings_cancellable(base, &cancelled).unwrap();
    // Inject the shape produced when recovery identifies a method name but cannot
    // determine its arity. Keep the actual Go parser input deterministic.
    let unknown = base
        .receiver_methods
        .iter_mut()
        .find(|method| method.receiver == "Unknown")
        .unwrap();
    unknown.arity = None;
    let wrapper = interface_spellings_cancellable(wrapper, &cancelled).unwrap();
    let files = HashMap::from([
        (path_key(&base_path), Some(Arc::new(base))),
        (path_key(&wrapper_path), Some(Arc::new(wrapper))),
    ]);
    let packages = workspace
        .navigation_packages()
        .map(|package| {
            (
                package.id().to_owned(),
                Arc::new(PackageSpellings {
                    files: workspace
                        .package_files(package)
                        .map(Path::to_owned)
                        .collect(),
                    next: package.file_count(),
                    load_error: false,
                }),
            )
        })
        .collect();
    let postings = TypePostings::build(&workspace, &packages, &files, &cancelled).unwrap();
    let PostingsIndex::Compact(index) = &postings.index else {
        panic!("the fixture fits in compact postings");
    };
    let root = index.type_id("base", "Root").unwrap();
    let selected = workspace.package("base").unwrap().file_ids()[0];
    assert!(std::ptr::eq(
        index.files(root).next().unwrap(),
        workspace.file_path_arc(selected).as_ref(),
    ));
    let collect = |key| {
        let mut candidates = CandidatePackages::new(key);
        candidates.collect(&workspace, &postings, &[0]);
        candidates
    };
    let candidates = collect(PackageProbeKey::Implementations(vec![shape("M", 1, 0)]));
    assert_eq!(
        candidate_declarations(&candidates),
        HashMap::from([
            (
                "base",
                HashSet::from(["Forward", "Reverse", "Root", "Unknown"])
            ),
            (
                "wrapper",
                HashSet::from([
                    "ByEmbedding",
                    "Promoted",
                    "ThroughMissing",
                    "Recovered",
                    "RecoveredUser",
                ]),
            ),
        ]),
    );
    assert_eq!(candidates.types["base"].files, HashSet::from([base_path]));
    assert_eq!(
        candidates.types["wrapper"].files,
        HashSet::from([wrapper_path])
    );

    let candidates = collect(PackageProbeKey::Implementations(vec![shape("M", 2, 0)]));
    assert_eq!(
        candidate_declarations(&candidates),
        HashMap::from([
            ("base", HashSet::from(["Unknown", "Wrong"])),
            ("wrapper", HashSet::from(["Recovered", "RecoveredUser"])),
        ]),
    );
    let candidates = collect(PackageProbeKey::InterfaceContract {
        shape: shape("seal", 0, 0),
        private_owner: Some("base".to_owned()),
    });
    assert_eq!(
        candidate_declarations(&candidates),
        HashMap::from([("base", HashSet::from(["BaseContract"]))]),
    );
    let candidates = collect(PackageProbeKey::InterfaceMethod("Error".to_owned()));
    assert_eq!(
        candidates.eligible,
        HashSet::from(["base".to_owned(), "wrapper".to_owned()]),
    );
    assert!(candidates.types.is_empty());
}

#[test]
fn running_postings_reader_survives_replacement_and_releases_old_generation() {
    let project = TestProject::new();
    let before = "package sample\ntype T struct{}\nfunc (T) Before() {}\n";
    let path = project.write("sample.go", before);
    let mut engine = Engine::new(project.root.clone());
    engine.include_tests = true;
    assert!(engine.install_workspace(
        engine.workspace_load(),
        project.workspace(&["sample.go"], true),
    ));
    engine.open(path.clone(), before.to_owned(), 1).unwrap();
    finish_idle(&mut engine);
    let workspace = engine.state.workspace.clone().unwrap();
    let old = engine.implementation_sources.postings().unwrap();
    let probe = Arc::downgrade(&old);
    let (start, proceed) = bounded(0);
    let reader = thread::spawn(move || {
        proceed.recv_timeout(Duration::from_secs(10)).unwrap();
        let mut candidates = CandidatePackages::new(PackageProbeKey::Implementations(vec![shape(
            "Before", 0, 0,
        )]));
        candidates.collect(&workspace, &old, &[0]);
        assert_eq!(
            candidate_declarations(&candidates),
            HashMap::from([("example.test/sample", HashSet::from(["T"]))]),
        );
        assert!(!old.has_receiver_method("After"));
    });

    replace_source(&mut engine, &path, &before.replace("Before", "After"), 2);
    finish_idle(&mut engine);
    let current = engine.implementation_sources.postings().unwrap();
    assert!(current.has_receiver_method("After"));
    assert!(!current.has_receiver_method("Before"));
    assert!(probe.upgrade().is_some());
    start.send(()).unwrap();
    reader.join().unwrap();
    engine.state.shared_disk.wait_for_overlay_retirement();
    assert!(probe.upgrade().is_none());
}

#[test]
fn rarest_postings_anchor_uses_distinct_packages_in_each_build_group() {
    let project = TestProject::new();
    for folder in ["one", "two"] {
        project.write(
            &format!("{folder}/go.mod"),
            "module example.test/group\n\ngo 1.22\n",
        );
    }
    let one = project.write(
        "one/root.go",
        concat!(
            "package group\ntype One struct{}\n",
            "func (One) Read() {}\nfunc (One) Write() {}\n"
        ),
    );
    let two = project.write(
        "two/root.go",
        concat!(
            "package group\ntype Two struct{}\n",
            "func (Two) Read() {}\nfunc (Two) Write() {}\n"
        ),
    );
    project.write(
        "one/readers/read.go",
        concat!(
            "package readers\ntype A struct{}\ntype B struct{}\n",
            "func (A) Read() {}\nfunc (B) Read() {}\n"
        ),
    );
    project.write(
        "two/writers/write.go",
        concat!(
            "package writers\ntype C struct{}\ntype D struct{}\n",
            "func (C) Write() {}\nfunc (D) Write() {}\n"
        ),
    );
    let folders = [project.root.join("one"), project.root.join("two")];
    let workspace = Workspace::load_roots(&folders, false).unwrap();
    let mut engine = Engine::new(project.root.clone());
    assert!(engine.install_workspace(engine.workspace_load(), workspace));
    finish_idle(&mut engine);
    let workspace = engine.state.workspace.as_deref().unwrap();
    let postings = engine.implementation_sources.postings().unwrap();
    let one = workspace.package_of_file(&one).unwrap();
    let two = workspace.package_of_file(&two).unwrap();
    assert_ne!(one.id(), two.id());
    assert_ne!(one.groups(), two.groups());
    for (package, ty) in [(one, "One"), (two, "Two")] {
        let mut candidates = CandidatePackages::new(PackageProbeKey::Implementations(vec![
            shape("Read", 0, 0),
            shape("Write", 0, 0),
        ]));
        candidates.collect(workspace, &postings, package.groups());
        assert_eq!(
            candidate_declarations(&candidates),
            HashMap::from([(package.id(), HashSet::from([ty]))]),
        );
    }
}
