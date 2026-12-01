use std::fmt::Write as _;

use crate::symbols::collect_diagnostic_outline;
use crate::test_support::TestProject;

use super::tests::parser;
use super::*;

const MIB: usize = 1024 * 1024;

fn generated_source(records: usize, source_bytes: usize) -> String {
    let mut text = String::with_capacity(source_bytes);
    text.push_str("// Code generated for the declaration cache test. DO NOT EDIT.\npackage p\n");
    text.push_str("type Item struct{}\n");
    for record in 0..records {
        writeln!(&mut text, "type Record{record:03} struct {{").unwrap();
        for member in 0..96 {
            writeln!(&mut text, "\tField{member:02} map[string][]*Item").unwrap();
        }
        writeln!(
            &mut text,
            "}}\nfunc (*Record{record:03}) Count() int {{ return 96 }}"
        )
        .unwrap();
    }
    text.push_str("func generatedData() {\n/*\n");
    let end = "\n*/\n}\n";
    const PADDING: &str = concat!(
        "generated payload ...............................................",
        "...............................................................\n",
    );
    let remaining = source_bytes.checked_sub(text.len() + end.len()).unwrap();
    for _ in 0..remaining / PADDING.len() {
        text.push_str(PADDING);
    }
    text.push_str(&PADDING[..remaining % PADDING.len()]);
    text.push_str(end);
    assert_eq!(text.len(), source_bytes);
    text
}

#[test]
fn four_generated_hotspots_keep_source_free_cores_within_budget() {
    const FIXTURE: &str = "RS_GOPLS_TEST_LARGE_CORE_FIXTURE";
    if std::env::var_os(FIXTURE).is_some() {
        let _session = telemetry::Session::start();
        check_four_generated_hotspots();
        return;
    }

    let project = TestProject::new();
    let log = project.root.join("large-core.jsonl");
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "semantic::shared_disk::large_core_tests::four_generated_hotspots_keep_source_free_cores_within_budget",
            "--nocapture",
        ])
        .env(FIXTURE, "1")
        .env(telemetry::FILE_ENV, &log)
        .env(telemetry::VERBOSE_ENV, "0")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    print!("{}", String::from_utf8_lossy(&output.stdout));

    let rows: Vec<serde_json::Value> = fs::read_to_string(log)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(
        rows.iter()
            .any(|row| row["event"] == "cache_summary" && row["phase"] == "shutdown")
    );
    let count = |field| {
        rows.iter()
            .filter(|row| row["event"] == "cache_summary")
            .filter_map(|row| row["counts"]["lru"]["large_declarations"][field].as_u64())
            .sum::<u64>()
    };
    let hits = count("core_hit");
    let rejections = count("oversized_reject");
    assert!(hits >= 12);
    assert_eq!(rejections, 0);
    println!("large pool telemetry: hits={hits} oversized_reject={rejections}");
}

fn check_four_generated_hotspots() {
    let project = TestProject::new();
    let cache = SharedDiskCache::default();
    let mut parser = parser();
    let mut samples = Vec::new();
    for (ordinal, (records, source_bytes, index_mib)) in [
        (248, 8_716_642, 13..=17),
        (86, 5_376_635, 4..=7),
        (64, 2_609_510, 3..=5),
        (54, 945_502, 2..=4),
    ]
    .into_iter()
    .enumerate()
    {
        let text = generated_source(records, source_bytes);
        let path = project.write(&format!("generated-{ordinal}.go"), &text);
        let outline_bytes = {
            // Measure the old outline charge separately from the hot cache path.
            let source = Source::parse(&mut parser, path.clone(), text, None).unwrap();
            collect_diagnostic_outline(&source.tree, &source.text, None)
                .unwrap()
                .heap_weight()
        };
        let prepared = cache
            .load_declarations(&mut parser, &path, None, None, None)
            .unwrap();
        assert!(prepared.declarations.reliable_package_scope);
        assert!(
            cache
                .cached_diagnostic_outline(&prepared.declarations)
                .is_none()
        );
        let index_bytes = prepared.declarations.weights().index;
        let index = &prepared.declarations.index;
        let symbols_bytes = index.symbols.heap_weight();
        let display_bytes = index.completion.heap_weight();
        let buckets = |capacity: usize| (capacity * 8).div_ceil(7);
        let symbol_buckets = buckets(index.symbols.declarations.capacity())
            + index
                .symbols
                .member_groups()
                .map(|(_, group)| buckets(group.capacity()))
                .sum::<usize>();
        let layout_savings = symbol_buckets * size_of::<usize>();
        let core_bytes = prepared.declarations.cache_weight();
        let cached_bytes = cache.cached_core_weight(&path).unwrap();
        let body = prepared
            .text
            .unwrap_or_else(|| cache.read(&path, None, None).unwrap());
        let source_capacity = body.text.capacity();
        let with_source_and_outline = core_bytes + source_capacity + outline_bytes;
        assert_eq!(body.text.len(), source_bytes);
        assert!(
            *index_mib.start() * MIB <= index_bytes && index_bytes <= *index_mib.end() * MIB,
            "unexpected index for fixture {ordinal}: {index_bytes} B"
        );
        assert!(with_source_and_outline > 4 * MIB);
        assert!(index_bytes <= core_bytes && core_bytes <= cached_bytes);
        assert!(cached_bytes <= LARGE_CORE_ITEM_BYTES);
        assert_eq!(cache.projection_counts(&path).1, 1);
        println!(
            "fixture {ordinal}: source={source_capacity} B outline={outline_bytes} B \
             index={index_bytes} B symbols={symbols_bytes} B display={display_bytes} B \
             symbol_layout_savings={layout_savings} B core={core_bytes} B admitted={cached_bytes} B"
        );
        samples.push((
            path,
            Arc::downgrade(&body.text),
            prepared.declarations.clone(),
            cached_bytes,
        ));
    }
    cache.clear_full_cache();
    let text_cache = {
        let mut files = cache.files.lock().unwrap();
        let empty = Lru::new(files.cached.entry_limit, files.cached.byte_limit);
        std::mem::replace(&mut files.cached, empty)
    };
    drop(text_cache);

    for (path, body, core, _) in &samples {
        assert!(body.upgrade().is_none(), "pooled core pinned source bytes");
        for visit in 0..3 {
            let warm = if visit == 0 {
                cache
                    .load_cached_core(path, &path_key(path), None, None)
                    .unwrap()
                    .unwrap()
            } else {
                cache
                    .load_declarations(&mut parser, path, None, None, None)
                    .unwrap()
            };
            assert!(warm.text.is_none());
            assert!(warm.ticket.is_some());
            assert!(!warm.produced);
            assert!(Arc::ptr_eq(core, &warm.declarations));
            assert!(
                warm.declarations
                    .index
                    .symbols
                    .member("Record000", "Field00")
                    .is_some()
            );
        }
        assert_eq!(cache.projection_counts(path).1, 1);
    }
    let compared: usize = samples.iter().map(|(_, _, _, weight)| *weight).sum();
    let files = cache.files.lock().unwrap();
    assert_eq!(files.large_core.len(), 4);
    assert_eq!(files.large_core.bytes, compared);
    assert!(compared <= LARGE_DECLARATION_BYTES);
    println!("four hot cores: total={compared} B");
    drop(files);

    let (path, _, core, _) = samples.remove(0);
    let retired = Arc::downgrade(&core);
    drop(core);
    cache.invalidate(&path_key(&path));
    assert!(cache.cached_core_weight(&path).is_none());
    assert!(retired.upgrade().is_none());
}

#[test]
fn large_v5_stub_hydrates_into_the_source_free_pool_after_restart() {
    use lsp_types::CompletionItemKind;

    let project = TestProject::new();
    let source = generated_source(12, 1_350_000);
    let path = project.write("generated.go", &source);
    let ordinary = project.write("ordinary.go", "package p\nconst Plain = 1\n");
    let store_path = project.root.join("stubs");
    let make_cache = || {
        let mut cache = SharedDiskCache::default();
        cache.file_store = persistent::PersistentStore::open(store_path.clone());
        cache.set_stub_toolchain(Some([19; 32]));
        cache
    };
    let mut parser = parser();
    let writer = make_cache();
    let original = writer
        .load_declarations(&mut parser, &path, None, None, None)
        .unwrap();
    let kind = CompletionItemKind::FIELD;
    let member = original
        .declarations
        .index
        .symbols
        .member("Record000", "Field00")
        .unwrap();
    let range = member.range;
    let description = original
        .declarations
        .index
        .completion_description(range, "Field00", kind, true)
        .unwrap();
    assert!(!original.declarations.scalar_elided);
    assert!(writer.cached_core_weight(&path).is_some());
    writer.enqueue_prepared_stub(&original, true);
    let ordinary_original = writer
        .load_declarations(&mut parser, &ordinary, None, None, None)
        .unwrap();
    writer.enqueue_prepared_stub(&ordinary_original, true);
    assert!(
        writer
            .file_store
            .as_ref()
            .unwrap()
            .flush(Duration::from_secs(5))
    );
    drop(writer);

    let reader = make_cache();
    let hydrated = reader
        .load_declarations(&mut parser, &path, None, None, None)
        .unwrap();
    assert!(!hydrated.produced);
    assert!(hydrated.text.is_none());
    assert!(hydrated.ticket.as_ref().unwrap().source_sha256().is_some());
    let warm = reader
        .load_cached_core(&path, &path_key(&path), None, None)
        .unwrap()
        .unwrap();
    assert!(Arc::ptr_eq(&warm.declarations, &hydrated.declarations));
    let member = warm
        .declarations
        .index
        .symbols
        .member("Record000", "Field00")
        .unwrap();
    assert_eq!(member.range, range);
    let warm_description = warm
        .declarations
        .index
        .completion_description(member.range, "Field00", kind, true)
        .unwrap();
    assert_eq!(warm_description.detail, description.detail);
    assert_eq!(reader.projection_counts(&path), (0, 0));

    let ordinary_hydrated = reader
        .load_declarations(&mut parser, &ordinary, None, None, None)
        .unwrap();
    assert!(!ordinary_hydrated.produced);
    assert!(
        ordinary_hydrated
            .declarations
            .index
            .symbols
            .declaration("Plain")
            .is_some()
    );
    assert!(reader.cached_core_weight(&ordinary).is_none());
    assert_eq!(reader.projection_counts(&ordinary), (0, 0));
}
