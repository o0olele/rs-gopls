use super::*;
use crate::test_support::TestProject;
use lsp_types::{Position, Range};

const WAIT: Duration = Duration::from_secs(15);

fn input(project: &TestProject, cache: &SharedDiskCache) -> (PathBuf, NavigationText) {
    let body = ".".repeat(1024 * 1024);
    let path = project.write(
        "model.go",
        &format!(
            "package model\nimport t \"time\"\n// Shared documentation.\nvar Value t.Time\ntype local struct {{ Field []uint32 }}\nvar data = []int{{1, 2, 3}}\nfunc body(){{/*{body}*/}}\n"
        ),
    );
    let text = cache.read(&path, None, None).unwrap();
    (path, text)
}

// Hold the first producer outside the cache lock. No timing assumption about
// which completion or documentation subscriber gets scheduled first.
fn hold(cache: &SharedDiskCache) -> (Receiver<()>, Receiver<()>, Sender<()>) {
    let (enter, started) = bounded(1);
    let (join, joined) = bounded(8);
    let (release, ready) = bounded(1);
    cache.set_hook(Some(Arc::new(move |_, event| match event {
        CacheEvent::LocatorBuild => {
            enter.send(()).unwrap();
            ready.recv_timeout(WAIT).unwrap();
        }
        CacheEvent::LocatorJoin => join.send(()).unwrap(),
        _ => {}
    })));
    (started, joined, release)
}

#[test]
fn concurrent_completion_and_documentation_share_one_scan_when_the_first_cancels() {
    let project = TestProject::new();
    let cache = SharedDiskCache::default();
    let (path, text) = input(&project, &cache);
    let (started, joined, release) = hold(&cache);
    let cancel = AtomicBool::new(false);
    thread::scope(|scope| {
        let leader = scope.spawn(|| cache.completion_locator(&text, Some(&cancel)));
        started.recv_timeout(WAIT).unwrap();
        let other = scope.spawn(|| cache.completion_locator(&text, None).unwrap().unwrap());
        let third = scope.spawn(|| cache.completion_locator(&text, None).unwrap().unwrap());
        let doc = scope.spawn(|| {
            cache.eager_completion_doc(
                &path,
                &text,
                Range::new(Position::new(3, 4), Position::new(3, 9)),
                None,
                false,
                None,
            )
        });
        for _ in 0..3 {
            joined.recv_timeout(WAIT).unwrap();
        }
        cancel.store(true, Ordering::Release);
        assert!(leader.join().unwrap().is_err());
        assert_eq!(cache.locator_stats().entries, 0);
        release.send(()).unwrap();
        let first = other.join().unwrap();
        assert!(Arc::ptr_eq(&first, &third.join().unwrap()));
        assert_eq!(
            doc.join().unwrap().unwrap().as_deref(),
            Some("Shared documentation.")
        );
        assert!(Arc::ptr_eq(
            &first,
            &cache.completion_locator(&text, None).unwrap().unwrap()
        ));
    });
    let stats = cache.locator_stats();
    assert_eq!(
        (stats.producers, stats.joins, stats.hits, stats.entries),
        (1, 3, 1, 1)
    );
    assert_eq!(stats.abandoned, 0);
    assert_eq!(cache.locator_builds(&path), 1);
    assert_eq!(cache.locator_imports(&path), 1);
    assert_eq!(cache.doc_counts(&path), (0, 1));
    assert!(cache.locators.lock().unwrap().loading.is_empty());
}

#[test]
fn document_worker_can_claim_a_pending_scan_without_another_pool_slot() {
    let project = TestProject::new();
    let cache = SharedDiskCache::default();
    let (path, text) = input(&project, &cache);
    let (queued, pending) = bounded(1);
    let (release, ready) = bounded(1);
    cache.set_hook(Some(Arc::new(move |_, event| {
        if event == CacheEvent::LocatorQueued {
            queued.send(()).unwrap();
            ready.recv_timeout(WAIT).unwrap();
        }
    })));
    thread::scope(|scope| {
        let completion = scope.spawn(|| cache.completion_locator(&text, None));
        pending.recv_timeout(WAIT).unwrap();
        // The completion scan cannot start until the doc job has returned.
        let doc = cache
            .eager_completion_doc(
                &path,
                &text,
                Range::new(Position::new(3, 4), Position::new(3, 9)),
                None,
                false,
                None,
            )
            .unwrap();
        assert_eq!(doc.as_deref(), Some("Shared documentation."));
        release.send(()).unwrap();
        assert!(completion.join().unwrap().unwrap().is_some());
    });
    let stats = cache.locator_stats();
    assert_eq!((stats.producers, stats.joins, stats.entries), (1, 1, 1));
    assert_eq!(cache.locator_builds(&path), 1);
    assert_eq!(cache.locator_imports(&path), 1);
}

#[test]
fn all_subscribers_cancel_before_a_clean_retry() {
    let project = TestProject::new();
    let cache = SharedDiskCache::default();
    let (path, text) = input(&project, &cache);
    let (started, joined, release) = hold(&cache);
    let cancel = AtomicBool::new(false);
    thread::scope(|scope| {
        let first = scope.spawn(|| cache.completion_locator(&text, Some(&cancel)));
        started.recv_timeout(WAIT).unwrap();
        let other = scope.spawn(|| cache.completion_locator(&text, Some(&cancel)));
        joined.recv_timeout(WAIT).unwrap();
        let old = cache
            .locators
            .lock()
            .unwrap()
            .loading
            .values()
            .next()
            .unwrap()
            .producer
            .clone();
        cancel.store(true, Ordering::Release);
        assert!(first.join().unwrap().is_err());
        assert!(other.join().unwrap().is_err());
        assert!(cache.locators.lock().unwrap().loading.is_empty());
        assert!(old.abandoned.load(Ordering::Acquire));
        cache.set_hook(None);
        release.send(()).unwrap();
        assert!(old.result.wait(Some(&SHARED_LOAD)).is_err());
    });
    let stats = cache.locator_stats();
    assert_eq!(
        (
            stats.producers,
            stats.joins,
            stats.abandoned,
            stats.entries,
            stats.bytes
        ),
        (1, 1, 1, 0, 0)
    );
    assert_eq!(cache.locator_builds(&path), 0);
    assert!(cache.completion_locator(&text, None).unwrap().is_some());
    assert_eq!(cache.locator_stats().producers, 2);
    assert_eq!(cache.locator_builds(&path), 1);
}

#[test]
fn dropped_doc_subscriber_does_not_publish_the_locator() {
    let project = TestProject::new();
    let cache = SharedDiskCache::default();
    let (path, text) = input(&project, &cache);
    let (started, _, release) = hold(&cache);
    let key = (
        text.read_ticket.as_ref().unwrap().source_revision(),
        Range::new(Position::new(3, 4), Position::new(3, 9)),
    );
    let SourceRequest::Produce(doc) = cache
        .request_doc(&path, &text, &key, None, None, None)
        .unwrap()
    else {
        panic!("expected a cold document flight");
    };
    started.recv_timeout(WAIT).unwrap();
    let finished = doc.finished.clone();
    drop(doc);
    release.send(()).unwrap();
    let start = Instant::now();
    while !finished.load(Ordering::Acquire) {
        assert!(start.elapsed() < WAIT);
        thread::yield_now();
    }
    let stats = cache.locator_stats();
    assert_eq!((stats.entries, stats.abandoned, stats.producers), (0, 1, 1));
    assert_eq!(cache.locator_builds(&path), 0);
    assert_eq!(cache.doc_counts(&path), (0, 0));
    assert_eq!(cache.doc_cache_usage(), [(0, 0); 2]);
    assert!(!cache.has_completion_doc(&key));
    assert!(cache.locators.lock().unwrap().loading.is_empty());
}

#[test]
fn failed_inline_producer_releases_its_slot_and_retry_does_not_pin_source() {
    let project = TestProject::new();
    let cache = SharedDiskCache::default();
    let (_, mut text) = input(&project, &cache);
    // Isolate this allocation from the normal disk-text cache.
    text.text = Arc::new((*text.text).clone());
    let bytes = Arc::downgrade(&text.text);
    let mut parser = super::super::tests::parser();
    cache.set_hook(Some(Arc::new(|_, event| {
        if event == CacheEvent::LocatorBuild {
            panic!("injected producer failure");
        }
    })));
    assert!(
        cache
            .locate(&text, None, Some(&mut parser), || true)
            .is_err()
    );
    let stats = cache.locator_stats();
    assert_eq!((stats.entries, stats.failures, stats.producers), (0, 1, 1));
    assert!(cache.locators.lock().unwrap().loading.is_empty());
    cache.set_hook(None);
    let locator = cache
        .locate(&text, None, Some(&mut parser), || true)
        .unwrap()
        .unwrap();
    drop(text);
    assert!(bytes.upgrade().is_none());
    assert!(locator.has_imports());
    let stats = cache.locator_stats();
    assert_eq!((stats.entries, stats.failures, stats.producers), (1, 1, 2));
}

#[test]
fn malformed_input_cannot_publish_a_partial_locator() {
    let project = TestProject::new();
    let cache = SharedDiskCache::default();
    let file = project.write("bad.go", "package sample\nvar Value int\nfunc broken() {\n");
    let text = cache.read(&file, None, None).unwrap();
    for _ in 0..2 {
        assert!(cache.completion_locator(&text, None).unwrap().is_none());
    }
    let stats = cache.locator_stats();
    assert_eq!(
        (
            stats.entries,
            stats.peak_bytes,
            stats.failures,
            stats.producers
        ),
        (0, 0, 2, 2)
    );
    assert!(cache.locators.lock().unwrap().loading.is_empty());
}

#[test]
fn locator_limits_account_for_eviction_rejection_and_release() {
    let project = TestProject::new();
    let cache = SharedDiskCache::default();
    let code = "package model\nimport t \"time\"\n// Shared documentation.\nvar Value t.Time\n";
    let files = ["a.go", "b.go", "c.go"].map(|name| project.write(name, code));
    let texts = files
        .each_ref()
        .map(|file| cache.read(file, None, None).unwrap());
    let lookup = |i: usize| {
        cache
            .locate(
                &texts[i],
                None,
                Some(&mut super::super::tests::parser()),
                || true,
            )
            .unwrap()
            .unwrap()
    };
    let defaults = cache.locator_stats();
    assert_eq!(
        (
            defaults.entry_limit,
            defaults.byte_limit,
            defaults.item_limit
        ),
        (32, 16 * 1024 * 1024, 8 * 1024 * 1024)
    );
    drop(lookup(0));
    let weight = cache.locator_bytes();
    assert!(weight > 0);
    // First bind only the entry limit, then only the byte budget.
    for (entries, bytes) in [(2, weight * 3), (4, weight * 2)] {
        cache.set_locator_limits(entries, bytes, weight);
        let a = lookup(0);
        let b = Arc::downgrade(&lookup(1));
        assert!(Arc::ptr_eq(&a, &lookup(0)));
        let c = lookup(2);
        assert!(b.upgrade().is_none());
        let stats = cache.locator_stats();
        assert_eq!(
            (stats.entries, stats.bytes, stats.peak_bytes),
            (2, 2 * weight, 2 * weight)
        );
        assert_eq!(
            (
                stats.evictions,
                stats.retired_bytes,
                stats.oversized_rejects
            ),
            (1, weight, 0)
        );
        assert_eq!((stats.producers, stats.hits), (3, 1));
        let rebuilt = lookup(1);
        let mut parser = super::super::tests::parser();
        for (i, locator) in [(0, a), (1, rebuilt), (2, c)] {
            assert_eq!(
                locator
                    .documentation(
                        &mut parser,
                        &files[i],
                        &texts[i].text,
                        Range::new(Position::new(3, 4), Position::new(3, 9))
                    )
                    .unwrap()
                    .as_deref(),
                Some("Shared documentation.")
            );
        }
        assert_eq!(cache.locator_stats().evictions, 2);
        assert_eq!(cache.locator_stats().retired_bytes, 2 * weight);
    }
    cache.set_locator_limits(4, weight * 3, weight);
    let small = lookup(0);
    let larger = project.write("oversize.go", &format!("{code}var Extra int\n"));
    let extra = cache.read(&larger, None, None).unwrap();
    let rejected = cache
        .locate(
            &extra,
            None,
            Some(&mut super::super::tests::parser()),
            || true,
        )
        .unwrap()
        .unwrap();
    let weak = Arc::downgrade(&rejected);
    drop(rejected);
    assert!(weak.upgrade().is_none());
    assert!(Arc::ptr_eq(&lookup(0), &small));
    let stats = cache.locator_stats();
    assert_eq!(
        (stats.entries, stats.bytes, stats.peak_bytes),
        (1, weight, weight)
    );
    assert_eq!(
        (
            stats.evictions,
            stats.retired_bytes,
            stats.oversized_rejects
        ),
        (0, 0, 1)
    );
}

#[test]
fn review_dropped_doc_reader_still_finishes_the_joined_completion() {
    let project = TestProject::new();
    let cache = SharedDiskCache::default();
    let (path, text) = input(&project, &cache);
    let (started, joined, release) = hold(&cache);
    let key = (
        text.read_ticket.as_ref().unwrap().source_revision(),
        Range::new(Position::new(3, 4), Position::new(3, 9)),
    );
    let SourceRequest::Produce(doc) = cache
        .request_doc(&path, &text, &key, None, None, None)
        .unwrap()
    else {
        panic!()
    };
    started.recv_timeout(WAIT).unwrap();
    let finished = doc.finished.clone();
    thread::scope(|scope| {
        let subscriber = scope.spawn(|| cache.completion_locator(&text, None));
        joined.recv_timeout(WAIT).unwrap();
        drop(doc);
        release.send(()).unwrap();
        assert!(subscriber.join().unwrap().unwrap().is_some());
    });
    let start = Instant::now();
    while !finished.load(Ordering::Acquire) {
        assert!(start.elapsed() < WAIT);
        thread::yield_now();
    }
    let stats = cache.locator_stats();
    assert_eq!(
        (stats.producers, stats.joins, stats.entries, stats.abandoned),
        (1, 1, 1, 0)
    );
    assert_eq!(cache.doc_counts(&path), (0, 0));
    assert!(!cache.has_completion_doc(&key));
}
