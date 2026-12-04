use super::super::tests::parser;
use super::*;
use crate::test_support::TestProject;

const LIMIT: Duration = Duration::from_secs(5);

#[test]
fn scalar_projection_keeps_original_summary_digest_and_full_ast_separate() {
    use sha2::{Digest, Sha256};

    let project = TestProject::new();
    let interior = "\r\n\t0x2A, 0x00,\r\n";
    let text = format!(
        "package p\r\nvar (\r\n Payload = []byte{{{interior}}}\r\n)\r\n\
         func F() {{ _ = []byte{{{interior}}} }}\r\n"
    );
    let path = project.write("data.go", &text);
    let enabled = LargeFileMemoryOpt::with_thresholds(1, 8);
    let make_cache = |config| {
        let mut cache = SharedDiskCache::with_large_file_memory(config);
        cache.file_store = persistent::PersistentStore::open(project.root.join("stubs"));
        assert!(cache.file_store.is_some());
        cache.set_stub_toolchain(Some([17; 32]));
        cache
    };
    let cache = make_cache(enabled);
    let mut parser = parser();
    let projection = cache
        .load_declarations(&mut parser, &path, None, None, None)
        .unwrap();
    assert!(projection.declarations.scalar_elided);
    assert!(projection.declarations.reliable_package_scope);
    let digest: [u8; 32] = Sha256::digest(interior.as_bytes()).into();
    let summary = projection.declarations.summary.as_ref().unwrap();
    assert_eq!(
        summary
            .records()
            .windows(digest.len())
            .filter(|bytes| *bytes == digest)
            .count(),
        1,
        "only the package initializer is represented in the summary",
    );
    assert!(
        cache
            .cached_parse(&path, projection.text.as_ref().unwrap())
            .is_none()
    );

    // A second engine can persist the full summary while the first engine
    // still has its independent scalar projection for exactly these bytes.
    let writer = make_cache(LargeFileMemoryOpt::default());
    let unelided = writer
        .load_declarations(&mut parser, &path, None, None, None)
        .unwrap();
    assert!(!unelided.declarations.scalar_elided);
    writer.enqueue_prepared_stub(&unelided, true);
    assert!(writer.file_store.as_ref().unwrap().flush(LIMIT));
    let hydrated = make_cache(enabled)
        .load_file_stub(&path, None)
        .unwrap()
        .unwrap();
    assert!(!hydrated.declarations.scalar_elided);
    assert_eq!(hydrated.declarations.summary, unelided.declarations.summary);

    let full = cache
        .load(&mut parser, &path, None, None)
        .unwrap()
        .into_indexed();
    assert!(full.scalar_holes().is_empty());
    assert!(full.tree.root_node().to_sexp().contains("int_literal"));
    assert_ne!(full.declaration_summary().unwrap(), summary);
    assert!(
        cache
            .cached_declarations(projection.text.as_ref().unwrap())
            .unwrap()
            .scalar_elided
    );
    assert!(cache.file_store.as_ref().unwrap().flush(LIMIT));
    let restarted = make_cache(LargeFileMemoryOpt::default());
    let hydrated = restarted.load_file_stub(&path, None).unwrap().unwrap();
    assert_eq!(hydrated.declarations.summary, unelided.declarations.summary);

    let shifted = format!("\r\n{text}");
    let edited = text.replacen("0x2A", "0x2B", 1);
    for (name, content, unchanged) in [
        ("shifted.go", &shifted, true),
        ("edited.go", &edited, false),
    ] {
        let other = project.write(name, content);
        let other = cache
            .load_declarations(&mut parser, &other, None, None, None)
            .unwrap();
        assert!(other.declarations.scalar_elided);
        assert_eq!(
            other.declarations.summary.as_ref().unwrap() == summary,
            unchanged
        );
    }

    project.write("data.go", &edited);
    cache.invalidate(&path_key(&path));
    let replacement = cache
        .load_declarations(&mut parser, &path, None, None, None)
        .unwrap();
    assert!(replacement.declarations.scalar_elided);
    assert_ne!(replacement.declarations.summary.as_ref().unwrap(), summary);
    assert!(cache.file_store.as_ref().unwrap().flush(LIMIT));
    assert!(
        make_cache(LargeFileMemoryOpt::default())
            .load_file_stub(&path, None)
            .unwrap()
            .is_none()
    );
}

#[test]
fn scalar_projection_never_offers_a_saved_overlay_stub() {
    let project = TestProject::new();
    let text = "package p\nvar Data = []byte{0x00, 0xff,}\n";
    let path = project.write("data.go", text);
    let config = LargeFileMemoryOpt::with_thresholds(1, 1);
    let mut cache = SharedDiskCache::with_large_file_memory(config);
    cache.file_store = persistent::PersistentStore::open(project.root.join("stubs"));
    cache.set_stub_toolchain(Some([11; 32]));
    let mut parser = parser();
    let source = Source::parse_open(&mut parser, path.clone(), text.into(), config).unwrap();
    let source = IndexedSource::new(source, Some(1));
    assert!(
        source
            .shared_declarations(&SHARED_LOAD)
            .unwrap()
            .scalar_elided
    );
    cache.enqueue_saved_stub(&path, &source);
    assert!(cache.file_store.as_ref().unwrap().flush(LIMIT));
    assert!(cache.load_file_stub(&path, None).unwrap().is_none());

    let full = Source::parse(&mut parser, path.clone(), text.into(), None).unwrap();
    let full = IndexedSource::new(full, Some(2));
    assert!(
        !full
            .shared_declarations(&SHARED_LOAD)
            .unwrap()
            .scalar_elided
    );
    for _ in 0..3 {
        cache.enqueue_saved_stub(&path, &full);
        assert!(cache.file_store.as_ref().unwrap().flush(LIMIT));
        if cache.load_file_stub(&path, None).unwrap().is_some() {
            return;
        }
    }
    panic!("an unelided overlay should publish a file Stub");
}

#[test]
fn v4_file_stub_is_a_miss_and_rebuilds_export_names() {
    use lsp_types::CompletionItemKind;
    use sha2::{Digest, Sha256};

    let project = TestProject::new();
    let path = project.write(
        "data.go",
        "package p\n// Deprecated: use New.\nconst Old = 1\n",
    );
    let root = project.root.join("stubs");
    let make_cache = || {
        let mut cache = SharedDiskCache::default();
        cache.file_store = persistent::PersistentStore::open(root.clone());
        cache.set_stub_toolchain(Some([19; 32]));
        cache
    };
    let writer = make_cache();
    writer
        .load_declarations(&mut parser(), &path, None, None, None)
        .unwrap();
    assert!(writer.file_store.as_ref().unwrap().flush(LIMIT));
    drop(writer);

    let current = root.join("v5");
    let shard = std::fs::read_dir(current.join("file"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let record = std::fs::read_dir(shard)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let legacy = root.join("v4").join(record.strip_prefix(&current).unwrap());
    std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
    let mut bytes = std::fs::read(&record).unwrap();
    bytes[8..10].copy_from_slice(&4_u16.to_le_bytes());
    let mut checksum = Sha256::new();
    checksum.update(&bytes[..16]);
    checksum.update(&bytes[48..]);
    bytes[16..48].copy_from_slice(&checksum.finalize());
    std::fs::write(legacy, bytes).unwrap();
    std::fs::remove_file(record).unwrap();

    let restarted = make_cache();
    assert!(restarted.load_file_stub(&path, None).unwrap().is_none());
    let rebuilt = restarted
        .load_declarations(&mut parser(), &path, None, None, None)
        .unwrap();
    let index = &rebuilt.declarations.index;
    let range = index.symbols.declaration("Old").unwrap().range;
    let item = index
        .completion_description(range, "Old", CompletionItemKind::VARIABLE, true)
        .unwrap();
    assert_eq!(item.kind, CompletionItemKind::CONSTANT);
    assert!(item.deprecated);
    assert_eq!(
        index
            .export_names
            .as_ref()
            .unwrap()
            .iter()
            .collect::<Vec<_>>(),
        [("Old", false)]
    );
    assert!(restarted.file_store.as_ref().unwrap().flush(LIMIT));
    assert!(make_cache().load_file_stub(&path, None).unwrap().is_some());
}

#[test]
fn full_first_supplies_concurrent_declarations() {
    let project = TestProject::new();
    let path = project.write("p.go", "package p\nfunc F() { println(1) }\n");
    let cache = SharedDiskCache::default();
    let (started, full_started) = bounded(1);
    let (joined, declarations_joined) = bounded(1);
    let (release, blocked) = bounded(1);
    cache.set_hook(Some(Arc::new(move |_, event| match event {
        CacheEvent::Parse => {
            started.send(()).unwrap();
            blocked.recv_timeout(LIMIT).unwrap();
        }
        CacheEvent::WaitDeclarations => joined.send(()).unwrap(),
        _ => {}
    })));
    thread::scope(|scope| {
        let full = scope.spawn(|| cache.load(&mut parser(), &path, Some(&SHARED_LOAD), None));
        full_started.recv_timeout(LIMIT).unwrap();
        let declarations = scope.spawn(|| {
            cache.load_declarations(&mut parser(), &path, None, Some(&SHARED_LOAD), None)
        });
        let joined = declarations_joined.recv_timeout(LIMIT);
        release.send(()).unwrap();
        joined.unwrap();
        full.join().unwrap().unwrap();
        let declarations = declarations.join().unwrap().unwrap();
        assert!(Arc::ptr_eq(
            &declarations.declarations,
            &cache
                .cached_declarations(declarations.text.as_ref().unwrap())
                .unwrap()
        ));
    });
    assert_eq!(cache.projection_counts(&path), (1, 1));
    assert_eq!(cache.counts(&path), (1, 1));
}

#[test]
fn malformed_stub_hands_off_to_running_full_parse() {
    let project = TestProject::new();
    let path = project.write("p.go", "package p\nvar Broken = (\n");
    let cache = SharedDiskCache::default();
    let (stub_started, stub_entered) = bounded(1);
    let (full_started, full_entered) = bounded(1);
    let (release_stub, blocked_stub) = bounded(1);
    let (release_full, blocked_full) = bounded(1);
    cache.set_hook(Some(Arc::new(move |_, event| match event {
        CacheEvent::Declarations => {
            stub_started.send(()).unwrap();
            blocked_stub.recv_timeout(LIMIT).unwrap();
        }
        CacheEvent::Parse => {
            full_started.send(()).unwrap();
            blocked_full.recv_timeout(LIMIT).unwrap();
        }
        _ => {}
    })));
    thread::scope(|scope| {
        let stub = scope.spawn(|| {
            cache.load_declarations(&mut parser(), &path, None, Some(&SHARED_LOAD), None)
        });
        stub_entered.recv_timeout(LIMIT).unwrap();
        let full = scope.spawn(|| cache.load(&mut parser(), &path, Some(&SHARED_LOAD), None));
        let started = full_entered.recv_timeout(LIMIT);
        release_stub.send(()).unwrap();
        started.unwrap();
        let deadline = std::time::Instant::now() + LIMIT;
        while std::time::Instant::now() < deadline {
            let parsed = cache.parsed.lock().unwrap();
            if parsed
                .loading
                .values()
                .any(|loads| matches!(loads.declarations, Some((DeclarationProducer::Full, _))))
            {
                break;
            }
            drop(parsed);
            thread::sleep(CANCELLATION_INTERVAL);
        }
        release_full.send(()).unwrap();
        assert!(std::time::Instant::now() < deadline);
        let stub = stub.join().unwrap().unwrap();
        let full = full.join().unwrap().unwrap().into_indexed();
        assert!(full.tree.root_node().has_error());
        assert!(!stub.declarations.reliable_declarations);
        let key = ContentKey::new(stub.text.as_ref().unwrap());
        assert!(matches!(
            cache.parsed.lock().unwrap().declarations.peek(&key),
            Some(DeclarationProjection::FullRecovery(_))
        ));
        let retired = cache.parsed.lock().unwrap().declarations.remove_entry(&key);
        drop(retired);
        let refilled = cache.source_declarations(&full, None).unwrap();
        assert!(!refilled.reliable_declarations);
        assert!(matches!(
            cache.parsed.lock().unwrap().declarations.peek(&key),
            Some(DeclarationProjection::FullRecovery(cached)) if Arc::ptr_eq(cached, &refilled)
        ));
    });
    assert_eq!(cache.projection_counts(&path), (1, 2));
}

#[test]
fn ordinary_eviction_and_oversized_text_leave_the_large_core_resident() {
    let project = TestProject::new();
    let first = project.write("one.go", "package p\nvar One int\n");
    let second = project.write("two.go", "package p\nvar Two int\n");
    let large = project.write(
        "large.go",
        &format!(
            "package p\nfunc F() {{/*{}*/}}\n",
            " ".repeat(LARGE_DECLARATION_ITEM_BYTES)
        ),
    );
    let cache = SharedDiskCache::default();
    cache
        .parsed
        .lock()
        .unwrap()
        .declarations
        .ordinary
        .entry_limit = 1;
    let mut parser = parser();
    let first_result = cache
        .load_declarations(&mut parser, &first, None, None, None)
        .unwrap();
    let first_weak = Arc::downgrade(&first_result.declarations);
    let first_text = first_result.text.clone().unwrap();
    drop(first_result);
    let second_result = cache
        .load_declarations(&mut parser, &second, None, None, None)
        .unwrap();
    assert!(first_weak.upgrade().is_none());
    assert!(cache.cached_declarations(&first_text).is_none());
    let large = cache
        .load_declarations(&mut parser, &large, None, None, None)
        .unwrap();
    assert!(large.declarations.index.symbols.declaration("F").is_some());
    assert!(
        cache
            .cached_declarations(large.text.as_ref().unwrap())
            .is_some()
    );
    assert!(
        cache
            .load_cached_core(&large.path, &path_key(&large.path), None, None)
            .unwrap()
            .unwrap()
            .text
            .is_none()
    );
    assert!(
        cache
            .cached_declarations(second_result.text.as_ref().unwrap())
            .is_some()
    );
    assert!(cache.parsed.lock().unwrap().loading.is_empty());
}

fn large_file(project: &TestProject, index: usize) -> PathBuf {
    project.write(
        &format!("big{index}.go"),
        &format!(
            "package p\n// Symbol{index} is the original.\nfunc Symbol{index}() {{/*{}*/}}\n",
            " ".repeat(DECLARATION_ITEM_BYTES + index * 4096)
        ),
    )
}

#[test]
fn large_declaration_pool_keeps_nine_cold_flights_and_reuses_warm_text_after_restart() {
    let project = TestProject::new();
    let paths: Vec<_> = (0..9).map(|index| large_file(&project, index)).collect();
    let isolated_cache = |toolchain| {
        let mut cache = SharedDiskCache::default();
        cache.file_store = persistent::PersistentStore::open(project.root.join("stubs"));
        assert!(cache.file_store.is_some());
        cache.set_stub_toolchain(Some([toolchain; 32]));
        cache
    };
    let cold = isolated_cache(1);
    let (started, reading) = bounded(1);
    let (joined, waiting) = bounded(1);
    let (release, blocked) = bounded(1);
    cold.set_hook(Some(Arc::new(move |_, event| match event {
        CacheEvent::Declarations => {
            started.send(()).unwrap();
            blocked.recv_timeout(LIMIT).unwrap();
        }
        CacheEvent::WaitDeclarations => joined.send(()).unwrap(),
        _ => {}
    })));

    for (index, path) in paths.iter().enumerate() {
        let text = cold.read(path, None, None).unwrap();
        let load = || {
            cold.load_declarations(
                &mut parser(),
                path,
                Some(text.clone()),
                Some(&SHARED_LOAD),
                None,
            )
            .unwrap()
        };
        let product = thread::scope(|scope| {
            let first = scope.spawn(load);
            reading.recv_timeout(LIMIT).unwrap();
            let second = scope.spawn(load);
            let observed_join = waiting.recv_timeout(LIMIT);
            release.send(()).unwrap();
            observed_join.unwrap();
            let first = first.join().unwrap();
            let second = second.join().unwrap();
            assert!(Arc::ptr_eq(&first.declarations, &second.declarations));
            first
        });
        assert!(
            product
                .declarations
                .index
                .symbols
                .declaration(&format!("Symbol{index}"))
                .is_some()
        );
        // Explicitly offer through the blocking background path so this fixed
        // fixture never depends on acquiring a best-effort foreground lock.
        cold.enqueue_prepared_stub(&product, true);
        assert_eq!(cold.counts(path), (1, 1));
    }
    cold.set_hook(None);
    let (min_weight, max_weight, sum_weight) = {
        assert_eq!(cold.parsed.lock().unwrap().declarations.ordinary.len(), 0);
        let files = cold.files.lock().unwrap();
        let large = &files.large_core;
        assert_eq!(large.len(), 9);
        let weights = large.iter().map(|(_, weight, _)| weight);
        (
            weights.clone().min().unwrap(),
            weights.max().unwrap(),
            large.bytes,
        )
    };
    assert!(0 < min_weight && min_weight < DECLARATION_ITEM_BYTES);
    assert!(max_weight <= LARGE_CORE_ITEM_BYTES && sum_weight <= LARGE_DECLARATION_BYTES);
    println!("nine fixture declarations: min={min_weight} max={max_weight} total={sum_weight}");
    for path in &paths {
        let text = cold.cached_read(path, &path_key(path)).unwrap();
        let declaration = cold.cached_declarations(&text).unwrap();
        let stamp = text.read_ticket.as_ref().unwrap().observation.stamp;
        assert!(Arc::ptr_eq(
            &declaration,
            &cold
                .cached_declaration_revision(&path_key(path), stamp)
                .unwrap()
        ));
        assert_eq!(cold.counts(path), (1, 1));
    }
    for (path, requests) in paths
        .iter()
        .zip([1122, 1017, 799, 668, 262, 193, 159, 148, 139])
    {
        let text = cold.cached_read(path, &path_key(path)).unwrap();
        let mut parser = parser();
        let declaration = cold.cached_declarations(&text).unwrap();
        for _ in 0..requests {
            let next = cold
                .load_declarations(&mut parser, path, Some(text.clone()), None, None)
                .unwrap();
            assert!(Arc::ptr_eq(&declaration, &next.declarations));
        }
        assert_eq!(cold.counts(path), (1, 1));
    }
    assert!(cold.file_store.as_ref().unwrap().flush(LIMIT));
    drop(cold);

    let restart = isolated_cache(1);
    for (index, path) in paths.iter().enumerate() {
        let text = restart.read(path, None, None).unwrap();
        assert!(restart.cached_declarations(&text).is_none());
        let product = if index % 2 == 0 {
            restart
                .load_declarations(
                    &mut parser(),
                    path,
                    (index == 0).then_some(text),
                    None,
                    None,
                )
                .unwrap()
        } else {
            let memo = QueryReadMemo::default();
            let deadline = Instant::now() + LIMIT;
            loop {
                match restart.load_declarations_foreground(path, &memo, None) {
                    Err(error) if error.is::<SharedLoadPending>() => {
                        let pending = error.downcast::<SharedLoadPending>().unwrap();
                        while !pending.ready() {
                            restart
                                .wake()
                                .recv_deadline(deadline)
                                .expect("foreground source wake");
                        }
                    }
                    product => break product.unwrap(),
                }
            }
        };
        let name = format!("Symbol{index}");
        let symbol = product
            .declarations
            .index
            .symbols
            .declaration(&name)
            .unwrap();
        let text = product
            .text
            .clone()
            .unwrap_or_else(|| restart.read(path, None, None).unwrap());
        let display = restart
            .presentation_snapshot(&mut parser(), path, &text, None)
            .unwrap();
        let (_, doc) = display.presentation[&symbol.range].hover().unwrap();
        assert_eq!(doc, format!("{name} is the original."));
        assert_eq!(restart.counts(path), (1, 0), "{path:?}");
    }

    let path = &paths[0];
    let captured_cache = isolated_cache(1);
    let captured = captured_cache.read(path, None, None).unwrap().capture();
    project.write("big0.go", "package p\n// Edited is new.\nvar Edited int\n");
    let prior = captured_cache
        .load_declarations(&mut parser(), path, Some(captured), None, None)
        .unwrap();
    assert!(prior.is_captured());
    assert!(
        prior
            .declarations
            .index
            .symbols
            .declaration("Symbol0")
            .is_some()
    );
    assert!(
        captured_cache
            .files
            .lock()
            .unwrap()
            .stubs
            .ready(&path_key(path))
            .is_none()
    );
    assert_eq!(captured_cache.counts(path), (1, 0));

    let edited = restart
        .load_declarations(&mut parser(), path, None, None, None)
        .unwrap();
    let edited_symbol = edited
        .declarations
        .index
        .symbols
        .declaration("Edited")
        .unwrap();
    assert!(
        edited
            .declarations
            .index
            .symbols
            .declaration("Symbol0")
            .is_none()
    );
    let display = restart
        .presentation_snapshot(&mut parser(), path, edited.text.as_ref().unwrap(), None)
        .unwrap();
    assert_eq!(
        display.presentation[&edited_symbol.range]
            .hover()
            .unwrap()
            .1,
        "Edited is new."
    );
    assert_eq!(restart.counts(path).1, 1);

    let replacement = project.write("replacement.go", "package p\nvar Replacement int\n");
    fs::rename(replacement, path).unwrap();
    let replaced = restart
        .load_declarations(&mut parser(), path, None, None, None)
        .unwrap();
    assert!(
        replaced
            .declarations
            .index
            .symbols
            .declaration("Replacement")
            .is_some()
    );
    assert!(
        replaced
            .declarations
            .index
            .symbols
            .declaration("Edited")
            .is_none()
    );
    assert_eq!(restart.counts(path).1, 2);

    let changed_build = isolated_cache(2);
    let path = &paths[1];
    let text = changed_build.read(path, None, None).unwrap();
    let new_build = changed_build
        .load_declarations(&mut parser(), path, Some(text), None, None)
        .unwrap();
    assert!(
        new_build
            .declarations
            .index
            .symbols
            .declaration("Symbol1")
            .is_some()
    );
    assert_eq!(changed_build.counts(path), (1, 1));
    assert!(changed_build.file_store.as_ref().unwrap().flush(LIMIT));
    assert!(restart.file_store.as_ref().unwrap().flush(LIMIT));
}

#[test]
fn large_declaration_pool_evicts_its_oldest_entry_independently() {
    let project = TestProject::new();
    let cache = SharedDiskCache::default();
    let mut parser = parser();
    let ordinary_path = project.write("small.go", "package p\nvar Small int\n");
    let ordinary = cache
        .load_declarations(&mut parser, &ordinary_path, None, None, None)
        .unwrap();
    let mut loaded = Vec::new();
    for index in 0..=LARGE_DECLARATION_ENTRIES {
        if index == LARGE_DECLARATION_ENTRIES {
            assert!(cache.cached_declarations(&loaded[0]).is_some());
        }
        let path = large_file(&project, index);
        let large = cache
            .load_declarations(&mut parser, &path, None, None, None)
            .unwrap();
        loaded.push(large.text.unwrap());
    }
    for (index, text) in loaded.iter().enumerate() {
        assert_eq!(cache.cached_declarations(text).is_some(), index != 1);
    }
    assert!(
        cache
            .cached_declarations(ordinary.text.as_ref().unwrap())
            .is_some()
    );
    let files = cache.files.lock().unwrap();
    assert_eq!(files.large_core.len(), LARGE_DECLARATION_ENTRIES);
    assert!(files.large_core.bytes <= LARGE_DECLARATION_BYTES);
}

#[test]
fn registration_defers_new_contents_when_all_slots_are_occupied() {
    let cache = SharedDiskCache::default();
    let mut registered = Vec::new();
    for index in 0..SOURCE_FLIGHTS {
        let key = ContentKey::disk(
            index as u64,
            Arc::new(format!("package p\nvar N{index} int\n")),
        );
        let flight = Arc::new(Flight::new(Some(cache.wake.0.clone())));
        cache.parsed.lock().unwrap().loading.insert(
            key.clone(),
            SourceFlights {
                declarations: Some((DeclarationProducer::Stub, flight.clone())),
                ..Default::default()
            },
        );
        registered.push((key, flight));
    }
    let text = NavigationText {
        text: Arc::new("package p\nvar NewlyRequested int\n".to_owned()),
        stamp: None,
        read_ticket: None,
    };
    let result = cache.declarations_snapshot(&mut parser(), Path::new("p.go"), text, None, None);
    let pending = result
        .err()
        .unwrap()
        .downcast::<SharedLoadPending>()
        .unwrap();
    assert!(!pending.ready());
    assert_eq!(cache.parsed.lock().unwrap().loading.len(), SOURCE_FLIGHTS);
    for (key, flight) in registered {
        let mut parsed = cache.parsed.lock().unwrap();
        parsed.loading.remove(&key);
        flight.finish(Err(anyhow::anyhow!("test released registration")));
    }
    assert!(pending.ready());
}

#[test]
fn watched_change_during_stub_build_cannot_bind_old_declarations() {
    let project = TestProject::new();
    let path = project.write("p.go", "package p\nvar Old int\n");
    let cache = SharedDiskCache::default();
    let (started, waiting) = bounded(1);
    let (release, blocked) = bounded(1);
    let first = AtomicBool::new(true);
    cache.set_hook(Some(Arc::new(move |_, event| {
        if event == CacheEvent::Declarations && first.swap(false, Ordering::Relaxed) {
            started.send(()).unwrap();
            blocked.recv_timeout(LIMIT).unwrap();
        }
    })));
    thread::scope(|scope| {
        let reader = scope.spawn(|| {
            cache.load_declarations(&mut parser(), &path, None, Some(&SHARED_LOAD), None)
        });
        waiting.recv_timeout(LIMIT).unwrap();
        project.write("p.go", "package p\nvar Replacement int\n");
        cache.invalidate(&path_key(&path));
        release.send(()).unwrap();
        let actual = reader.join().unwrap().unwrap();
        assert!(
            actual
                .declarations
                .index
                .symbols
                .declaration("Replacement")
                .is_some()
        );
        assert!(
            actual
                .declarations
                .index
                .symbols
                .declaration("Old")
                .is_none()
        );
        assert!(cache.validates_read(&path, actual.text.as_ref().unwrap()));
    });
    assert_eq!(cache.projection_counts(&path), (0, 2));
}

#[test]
fn cancelled_declaration_producer_and_subscriber_leave_other_waiter_intact() {
    let project = TestProject::new();
    let path = project.write("p.go", "package p\nfunc F() { println(1) }\n");
    let cache = SharedDiskCache::default();
    let (started, waiting) = bounded(1);
    let (joined, subscribers) = bounded(2);
    let (release, blocked) = bounded(1);
    cache.set_hook(Some(Arc::new(move |_, event| match event {
        CacheEvent::Declarations => {
            started.send(()).unwrap();
            blocked.recv_timeout(LIMIT).unwrap();
        }
        CacheEvent::WaitDeclarations => joined.send(()).unwrap(),
        _ => {}
    })));
    let producer_cancelled = &AtomicBool::new(false);
    let subscriber_cancelled = &AtomicBool::new(false);
    thread::scope(|scope| {
        let load =
            |cancelled| cache.load_declarations(&mut parser(), &path, None, Some(cancelled), None);
        let producer = scope.spawn(move || load(producer_cancelled));
        waiting.recv_timeout(LIMIT).unwrap();
        let subscriber = scope.spawn(move || load(subscriber_cancelled));
        let survivor = scope.spawn(move || load(&SHARED_LOAD));
        subscribers.recv_timeout(LIMIT).unwrap();
        subscribers.recv_timeout(LIMIT).unwrap();
        producer_cancelled.store(true, Ordering::Relaxed);
        subscriber_cancelled.store(true, Ordering::Relaxed);
        assert!(producer.join().unwrap().is_err());
        assert!(subscriber.join().unwrap().is_err());
        release.send(()).unwrap();
        let survivor = survivor.join().unwrap().unwrap();
        assert!(Arc::ptr_eq(
            &survivor.declarations,
            &cache
                .cached_declarations(survivor.text.as_ref().unwrap())
                .unwrap()
        ));
    });
    assert_eq!(cache.projection_counts(&path), (0, 1));
}
