use std::process::{Child, Command, Stdio};
use std::time::Instant;

use super::*;
use crate::semantic::shared_disk::persistent::codec::encode_record;

const WAIT: Duration = Duration::from_secs(10);
const FIXTURE_ROOT: &str = "RS_GOPLS_TEST_STUB_STORE_ROOT";
const FIXTURE_MODE: &str = "RS_GOPLS_TEST_STUB_STORE_MODE";
static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new() -> Self {
        let directory = std::env::temp_dir().join(format!(
            "rs-gopls-stub-store-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT_DIRECTORY.fetch_add(1, Relaxed),
        ));
        fs::create_dir(&directory).unwrap();
        Self(directory)
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn file_id(ordinal: usize) -> RecordId {
    let mut key = [0; 32];
    key[..size_of::<usize>()].copy_from_slice(&ordinal.to_le_bytes());
    RecordId {
        kind: RecordKind::File,
        key,
    }
}

fn bytes(id: RecordId, revision: u8) -> Vec<u8> {
    encode_record(
        id.kind,
        &id.key,
        &[revision; 32],
        &[revision],
        &[revision; 4096],
    )
    .unwrap()
}

fn put(store: &PersistentStore, id: RecordId, revision: u8) {
    let deadline = Instant::now() + WAIT;
    while !store.write(id.kind, id.key, [revision; 32], 4097, move || {
        Some(move |buffers: &mut RecordBuffers| {
            buffers.raw(
                id.kind,
                &id.key,
                &[revision; 32],
                &[revision],
                &[revision; 4096],
            )
        })
    }) {
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
    assert!(store.flush(WAIT));
}

fn queued_write(
    id: RecordId,
    revision: u8,
    encode: impl FnOnce(&mut RecordBuffers) -> Option<()> + Send + 'static,
) -> (RecordId, Work) {
    (
        id,
        Work {
            write: Some(WriteTask {
                revision: [revision; 32],
                weight: 1,
                prepare: Box::new(move || Some(Box::new(encode))),
            }),
            ..Work::default()
        },
    )
}

#[test]
fn batch_encodes_one_record_at_a_time_and_discards_rejected_records() {
    let root = TestDirectory::new();
    let worker = Worker {
        root: Arc::from(root.0.clone()),
        pending: Arc::default(),
        counts: Arc::default(),
        deferred: Arc::default(),
        quota: Quota {
            limit: STORAGE_LIMIT,
            target: EVICTION_TARGET,
        },
    };
    drop(lock_root(&root.0).unwrap());
    let [first, wrong_revision, failed, last] = [1, 2, 3, 4].map(file_id);
    let package = RecordId {
        kind: RecordKind::Package,
        key: [5; 32],
    };
    let package_path = package.path(&root.0);
    fs::create_dir_all(package_path.parent().unwrap()).unwrap();
    fs::write(&package_path, bytes(package, 5)).unwrap();

    let lock_path = root.0.join("writer.lock");
    let first_path = first.path(&root.0);
    let first_storage = Arc::new(AtomicU64::new(0));
    let saved_storage = first_storage.clone();
    let mut buffers = RecordBuffers::default();
    worker
        .process(
            Batch {
                work: vec![
                    queued_write(first, 1, move |out| {
                        let writer_lock = OpenOptions::new()
                            .read(true)
                            .write(true)
                            .open(lock_path)
                            .unwrap();
                        assert!(writer_lock.try_lock().is_ok());
                        drop(writer_lock);
                        out.raw(first.kind, &first.key, &[1; 32], &[1], &[1; 4096])?;
                        first_storage.store(out.bytes().as_ptr() as u64, Relaxed);
                        Some(())
                    }),
                    queued_write(wrong_revision, 1, move |out| {
                        assert_eq!(fs::read(first_path).unwrap(), bytes(first, 1));
                        assert!(out.bytes().is_empty());
                        out.raw(
                            wrong_revision.kind,
                            &wrong_revision.key,
                            &[2; 32],
                            &[2],
                            &[2; 4096],
                        )?;
                        assert_eq!(out.bytes().as_ptr() as u64, saved_storage.load(Relaxed));
                        Some(())
                    }),
                    queued_write(package, 7, move |out| {
                        assert!(out.bytes().is_empty());
                        out.raw(package.kind, &package.key, &[7; 32], &[5], &[7; 4096])
                    }),
                    queued_write(failed, 1, move |out| {
                        assert!(out.bytes().is_empty());
                        out.raw(failed.kind, &failed.key, &[1; 32], &[1], &[1; 4096])?;
                        None
                    }),
                    queued_write(last, 1, move |out| {
                        assert!(out.bytes().is_empty());
                        out.raw(last.kind, &last.key, &[1; 32], &[1], &[1; 4096])
                    }),
                ],
                purges: vec![Box::new(|metadata| metadata == [5])],
            },
            false,
            &mut buffers,
            false,
        )
        .unwrap();

    assert_eq!(worker.counts.writes.load(Relaxed), 2);
    assert_eq!(worker.counts.invalidated.load(Relaxed), 1);
    for id in [wrong_revision, failed, package] {
        assert!(!id.path(&root.0).exists());
    }
    assert_eq!(fs::read(last.path(&root.0)).unwrap(), bytes(last, 1));
    assert!(buffers.bytes().is_empty());
}

fn get(store: &PersistentStore, id: RecordId) -> Option<u8> {
    store.read(id.kind, id.key, |metadata, body| {
        let &[revision] = metadata else { return None };
        (body.len() == 4096 && body.iter().all(|&byte| byte == revision)).then_some(revision)
    })
}

#[test]
fn deferred_writes_resume_after_the_last_reader_and_allow_flush() {
    let root = TestDirectory::new();
    let store = PersistentStore::open(root.0.clone()).unwrap();
    let first = file_id(1);
    let second = file_id(2);
    let first_reader = store.defer_writes();
    let last_reader = store.defer_writes();
    let (started, notice) = bounded(1);
    assert!(store.write(first.kind, first.key, [1; 32], 4097, move || {
        started.send(()).unwrap();
        Some(move |buffers: &mut RecordBuffers| {
            buffers.raw(first.kind, &first.key, &[1; 32], &[1], &[1; 4096])
        })
    }));
    drop(first_reader);
    assert!(matches!(
        notice.recv_timeout(Duration::from_millis(20)),
        Err(crossbeam_channel::RecvTimeoutError::Timeout)
    ));
    drop(last_reader);
    notice.recv_timeout(WAIT).unwrap();
    assert!(store.flush(WAIT));
    assert_eq!(get(&store, first), Some(1));

    let _reader = store.defer_writes();
    put(&store, second, 2);
    assert_eq!(get(&store, second), Some(2));
}

#[test]
fn configuration_respects_disable_override_and_platform_default() {
    let override_root = PathBuf::from("explicit-cache-directory");
    let environment = |key: &str| match key {
        DIRECTORY_ENV => Some(override_root.clone().into_os_string()),
        _ => None,
    };
    assert_eq!(configured_root(environment), Some(override_root.clone()));
    assert_eq!(
        configured_root(|key| match key {
            ENABLE_ENV => Some("0".into()),
            _ => environment(key),
        }),
        None
    );
    let home = PathBuf::from("test-user");
    let system = |key: &str| match key {
        "LOCALAPPDATA" | "HOME" => Some(home.clone().into_os_string()),
        DIRECTORY_ENV => Some(OsString::new()),
        _ => None,
    };
    #[cfg(windows)]
    let expected = home.clone();
    #[cfg(target_os = "macos")]
    let expected = home.join("Library").join("Caches");
    #[cfg(not(any(windows, target_os = "macos")))]
    let expected = home.join(".cache");
    assert_eq!(
        configured_root(system),
        Some(expected.join("rs-gopls").join("stub-cache"))
    );
    assert_eq!(configured_root(|_| None), None);
}

#[test]
fn bad_records_are_rechecked_removed_and_rebuilt() {
    let root = TestDirectory::new();
    let store = PersistentStore::open(root.0.clone()).unwrap();
    let id = file_id(0x45);
    let path = id.path(&root.0);
    assert!(store.flush(WAIT));
    put(&store, id, 1);
    assert_eq!(get(&store, id), Some(1));

    let mut truncated = bytes(id, 1);
    truncated.pop();
    let mut tampered = bytes(id, 1);
    *tampered.last_mut().unwrap() ^= 1;
    let mut wrong_schema = bytes(id, 1);
    wrong_schema[8..10].copy_from_slice(&0_u16.to_le_bytes());
    let invalid_payload = encode_record(id.kind, &id.key, &[1; 32], &[1], b"wrong").unwrap();
    for bad in [
        truncated,
        tampered,
        wrong_schema,
        bytes(file_id(0x46), 1),
        invalid_payload,
    ] {
        fs::write(&path, bad).unwrap();
        assert_eq!(get(&store, id), None);
        assert!(store.flush(WAIT));
        assert!(!path.exists());
        put(&store, id, 2);
        assert_eq!(get(&store, id), Some(2));
    }
    assert_eq!(store.counts.corrupt.load(Relaxed), 5);
    assert_eq!(store.counts.repaired.load(Relaxed), 5);
}

#[test]
fn repair_does_not_delete_a_replacement_published_under_the_writer_lock() {
    let root = TestDirectory::new();
    let store = PersistentStore::open(root.0.clone()).unwrap();
    let id = file_id(0x41);
    let path = id.path(&root.0);
    put(&store, id, 1);

    let other_writer = lock_root(&root.0).unwrap();
    fs::write(&path, b"interrupted envelope").unwrap();
    assert_eq!(get(&store, id), None);
    // An independent publisher repairs the path before the cleanup worker gets the lock.
    let replacement = path.with_extension("new");
    fs::write(&replacement, bytes(id, 2)).unwrap();
    fs::rename(replacement, &path).unwrap();
    drop(other_writer);
    assert!(store.flush(WAIT));
    assert_eq!(get(&store, id), Some(2));
    assert_eq!(store.counts.corrupt.load(Relaxed), 1);
    assert_eq!(store.counts.repaired.load(Relaxed), 0);
}

#[test]
fn access_failure_is_a_miss_and_a_later_write_can_recover() {
    let root = TestDirectory::new();
    let blocked = root.0.join("blocked");
    fs::write(&blocked, b"not a cache directory").unwrap();
    let store = PersistentStore::open(blocked.clone()).unwrap();
    assert!(store.flush(WAIT));
    let id = file_id(1);
    assert_eq!(get(&store, id), None);
    put(&store, id, 1);
    assert!(store.counts.access_errors.load(Relaxed) > 0);
    assert_eq!(fs::read(&blocked).unwrap(), b"not a cache directory");
    fs::remove_file(&blocked).unwrap();
    put(&store, id, 2);
    assert_eq!(get(&store, id), Some(2));
}

#[cfg(windows)]
#[test]
fn windows_locked_read_falls_back_and_share_delete_allows_replacement() {
    use std::os::windows::fs::OpenOptionsExt;

    let root = TestDirectory::new();
    let store = PersistentStore::open(root.0.clone()).unwrap();
    let id = file_id(5);
    let path = id.path(&root.0);
    put(&store, id, 1);
    let exclusive = OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&path)
        .unwrap();
    assert_eq!(get(&store, id), None);
    assert_eq!(store.counts.access_errors.load(Relaxed), 1);
    drop(exclusive);
    let reader = OpenOptions::new()
        .read(true)
        .share_mode(0x1 | 0x2 | 0x4)
        .open(&path)
        .unwrap();
    put(&store, id, 2);
    assert_eq!(get(&store, id), Some(2));
    let mut still_open = Vec::new();
    (&reader).read_to_end(&mut still_open).unwrap();
    assert_eq!(still_open, bytes(id, 1));
}

#[test]
fn queue_coalesces_writes_and_enforces_slots_and_weight() {
    let mut queue = Pending::default();
    let id = file_id(1);
    let write = |revision: u8, weight| {
        Update::Write(WriteTask {
            revision: [revision; 32],
            weight,
            prepare: Box::new(|| unreachable!()),
        })
    };
    assert!(queue.insert(id, write(1, MAX_PENDING_BYTES - 1)));
    assert!(!queue.insert(file_id(2), write(1, 2)));
    assert!(queue.insert(id, write(2, MAX_PENDING_BYTES)));
    assert_eq!(queue.weight, MAX_PENDING_BYTES);
    assert_eq!(queue.order.len(), 1);
    assert!(queue.insert(id, Update::Invalidate([1; 32])));
    assert_eq!(queue.weight, MAX_PENDING_BYTES);
    assert!(queue.insert(id, Update::Invalidate([2; 32])));
    assert_eq!(queue.weight, 0);
    for index in 2..=MAX_PENDING {
        assert!(queue.insert(file_id(index), Update::Touch));
    }
    assert!(!queue.insert(file_id(MAX_PENDING + 1), Update::Touch));
    assert!(queue.insert(id, Update::Touch));
    let (_, revocations) = bounded(1);
    let batch = queue.batch(&revocations);
    assert_eq!(batch.work.len(), BATCH);
    assert_eq!(batch.work[0].1.invalidate, Some([2; 32]));
    assert!(batch.work[0].1.write.is_none());
}

#[test]
fn invalidation_is_revision_specific_and_uses_reserved_capacity() {
    let root = TestDirectory::new();
    let store = PersistentStore::open(root.0.clone()).unwrap();
    let id = file_id(20);
    put(&store, id, 1);
    store.invalidate(id.kind, id.key, [2; 32]);
    assert!(store.flush(WAIT));
    assert_eq!(get(&store, id), Some(1));
    let dropped = store.counts.dropped.load(Relaxed);
    let pending = store.pending.lock().unwrap();
    store.invalidate(id.kind, id.key, [1; 32]);
    drop(pending);
    assert!(store.flush(WAIT));
    assert_eq!(get(&store, id), None);
    assert_eq!(store.counts.dropped.load(Relaxed), dropped);
}

#[test]
fn package_purge_removes_only_matching_validated_metadata() {
    let root = TestDirectory::new();
    let store = PersistentStore::open(root.0.clone()).unwrap();
    let invalidated = RecordId {
        kind: RecordKind::Package,
        key: [1; 32],
    };
    let kept = RecordId {
        kind: RecordKind::Package,
        key: [2; 32],
    };
    let same_metadata_file = file_id(1);
    put(&store, invalidated, 1);
    put(&store, kept, 2);
    put(&store, same_metadata_file, 1);

    store.invalidate_packages(|metadata| metadata == [1]);
    assert!(store.flush(WAIT));
    assert_eq!(get(&store, invalidated), None);
    assert_eq!(get(&store, kept), Some(2));
    assert_eq!(get(&store, same_metadata_file), Some(1));
    assert_eq!(store.counts.invalidated.load(Relaxed), 1);
}

#[test]
fn a_blocked_writer_keeps_reads_and_producers_running_with_bounded_backlog() {
    let root = TestDirectory::new();
    let store = PersistentStore::open(root.0.clone()).unwrap();
    let id = file_id(1);
    put(&store, id, 1);

    let lock = lock_root(&root.0).unwrap();
    thread::scope(|scope| {
        let groups = 4;
        let writes = (MAX_PENDING + BATCH + 1).div_ceil(groups);
        for group in 0..groups {
            let store = &store;
            scope.spawn(move || {
                for offset in 0..writes {
                    assert_eq!(get(store, id), Some(1));
                    let key = file_id(2 + group * writes + offset).key;
                    store.write(RecordKind::File, key, [1; 32], 1, || {
                        None::<fn(&mut RecordBuffers) -> Option<()>>
                    });
                }
            });
        }
    });
    assert!(store.counts.dropped.load(Relaxed) > 0);
    assert!(store.pending.lock().unwrap().work.len() <= MAX_PENDING);
    assert!(!store.flush(Duration::from_millis(10)));
    drop(lock);
    assert!(store.flush(WAIT));
}

#[test]
fn touches_keep_recent_records_during_eviction() {
    let root = TestDirectory::new();
    let [a, b, c, d] = [1, 2, 3, 4].map(file_id);
    let size = bytes(a, 1).len() as u64;
    let store = PersistentStore::with_quota(
        root.0.clone(),
        Quota {
            limit: 3 * size,
            target: 2 * size,
        },
    )
    .unwrap();
    for id in [a, b, c] {
        put(&store, id, 1);
    }
    let now = SystemTime::now() - Duration::from_secs(3600);
    for (index, id) in [a, b, c].into_iter().enumerate() {
        OpenOptions::new()
            .write(true)
            .open(id.path(&root.0))
            .unwrap()
            .set_modified(now + Duration::from_secs(index as u64))
            .unwrap();
    }
    let deadline = Instant::now() + WAIT;
    while store.counts.touches.load(Relaxed) == 0 {
        assert!(Instant::now() < deadline);
        assert_eq!(get(&store, a), Some(1));
        assert!(store.flush(WAIT));
    }
    assert_eq!(store.counts.touches.load(Relaxed), 1);
    put(&store, d, 1);
    assert_eq!(get(&store, a), Some(1));
    assert_eq!(get(&store, b), None);
    assert_eq!(get(&store, c), None);
    assert_eq!(get(&store, d), Some(1));
    assert_eq!(store.counts.evicted.load(Relaxed), 2);
    assert_eq!(store.counts.evicted_bytes.load(Relaxed), size * 2);
    assert_eq!(Inventory::load(&root.0).unwrap().bytes, 2 * size);
}

#[test]
fn publication_reserves_space_for_both_existing_record_and_temporary_file() {
    let root = TestDirectory::new();
    let id = file_id(1);
    let size = bytes(id, 1).len() as u64;
    let store = PersistentStore::with_quota(
        root.0.clone(),
        Quota {
            limit: size * 2 - 1,
            target: size,
        },
    )
    .unwrap();
    put(&store, id, 1);
    put(&store, id, 2);
    assert_eq!(store.counts.quota_skipped.load(Relaxed), 1);
    assert_eq!(Inventory::load(&root.0).unwrap().bytes, size);
    assert_eq!(get(&store, id), Some(1));
}

#[test]
fn over_quota_inventory_is_trimmed_and_includes_old_schema_and_orphans() {
    let root = TestDirectory::new();
    let older_path = root
        .0
        .join("v0")
        .join("package")
        .join("55")
        .join(format!("{}.stub", "55".repeat(32)));
    let new_path = root
        .0
        .join("v9999")
        .join("package")
        .join("55")
        .join(format!("{}.stub", "55".repeat(32)));
    let a = file_id(1).path(&root.0);
    let b = file_id(2).path(&root.0);
    let orphan = abandoned_temp(&root.0);
    for (path, length) in [
        (&older_path, 1024),
        (&new_path, 1024),
        (&a, STORAGE_LIMIT / 2),
        (&b, STORAGE_LIMIT / 2),
        (&orphan, 1024),
    ] {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        File::create(path).unwrap().set_len(length).unwrap();
    }
    OpenOptions::new()
        .write(true)
        .open(&a)
        .unwrap()
        .set_modified(SystemTime::UNIX_EPOCH)
        .unwrap();
    assert_eq!(
        Inventory::load(&root.0).unwrap().bytes,
        STORAGE_LIMIT + 3072
    );
    let store = PersistentStore::open(root.0.clone()).unwrap();
    assert!(store.flush(WAIT));
    assert!(!older_path.exists());
    assert!(!orphan.exists());
    assert!(!a.exists());
    assert!(b.exists());
    assert!(new_path.exists());
    assert!(Inventory::load(&root.0).unwrap().bytes <= EVICTION_TARGET);
    assert_eq!(store.counts.evicted_bytes.load(Relaxed), STORAGE_LIMIT / 2);
}

fn abandoned_temp(root: &Path) -> PathBuf {
    let id = file_id(1);
    id.path(root)
        .with_file_name(format!(".{}.1.0.tmp", hex_digest(&id.key)))
}

fn spawn_fixture(root: &Path, mode: &str, enabled: &str) -> Child {
    let (_, module) = module_path!().split_once("::").unwrap();
    Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("{module}::store_process_fixture"),
            "--nocapture",
        ])
        .env(FIXTURE_ROOT, root)
        .env(FIXTURE_MODE, mode)
        .env(DIRECTORY_ENV, root)
        .env(ENABLE_ENV, enabled)
        .stdout(Stdio::null())
        .spawn()
        .unwrap()
}

#[test]
fn store_process_fixture() {
    let Some(mode) = std::env::var_os(FIXTURE_MODE) else {
        return;
    };
    let root = PathBuf::from(std::env::var_os(FIXTURE_ROOT).unwrap());
    if mode == "disabled" {
        assert!(PersistentStore::from_environment().is_none());
        return;
    }
    if mode == "abandon" {
        let _lock = lock_root(&root).unwrap();
        let orphan = abandoned_temp(&root);
        fs::create_dir_all(orphan.parent().unwrap()).unwrap();
        fs::write(orphan, b"interrupted").unwrap();
        fs::write(root.join("helper.ready"), b"").unwrap();
        thread::sleep(Duration::from_secs(30));
        panic!("parent did not stop fixture");
    }
    let store = PersistentStore::from_environment().unwrap();
    assert_eq!(store.root.as_ref(), root);
    let start = if mode == "writer-a" { 1 } else { 32 };
    for revision in start..start + 16 {
        put(&store, file_id(1), revision);
    }
    assert_eq!(store.counts.writes.load(Relaxed), 16);
}

#[test]
fn concurrent_process_publish_and_interrupted_writer_recover() {
    let root = TestDirectory::new();
    assert!(
        spawn_fixture(&root.0, "disabled", "0")
            .wait()
            .unwrap()
            .success()
    );
    let store = PersistentStore::open(root.0.clone()).unwrap();
    let id = file_id(1);
    put(&store, id, 80);
    let mut a = spawn_fixture(&root.0, "writer-a", "1");
    let mut b = spawn_fixture(&root.0, "writer-b", "1");
    let deadline = Instant::now() + WAIT;
    loop {
        // Keep decoding while the two independent writers replace the same pathname.
        let revision = get(&store, id).expect("atomic publication");
        assert!(revision == 80 || (1..17).contains(&revision) || (32..48).contains(&revision));
        if let (Some(a), Some(b)) = (a.try_wait().unwrap(), b.try_wait().unwrap()) {
            assert!(a.success() && b.success());
            break;
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(1));
    }
    let mut aborted = spawn_fixture(&root.0, "abandon", "1");
    let deadline = Instant::now() + WAIT;
    while !root.0.join("helper.ready").exists() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(1));
    }
    assert!(get(&store, id).is_some());
    aborted.kill().unwrap();
    aborted.wait().unwrap();
    assert!(abandoned_temp(&root.0).exists());
    let restarted = PersistentStore::open(root.0.clone()).unwrap();
    assert!(restarted.flush(WAIT));
    assert!(!abandoned_temp(&root.0).exists());
    assert!(get(&restarted, id).is_some());
    assert_eq!(store.counts.corrupt.load(Relaxed), 0);
}
