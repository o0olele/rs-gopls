use super::*;
use crate::semantic::Engine;
use crate::semantic::index::{overlay_revision, track_overlay};
use crate::semantic::open_overlay::PendingOpen;

pub(in crate::semantic) const DECLARATION_WINDOW: usize = 16;

#[derive(Default)]
pub(super) struct QueryBatch {
    next_id: u64,
    window: Option<Window>,
    completed: bool,
    failures: HashMap<PathBuf, Arc<anyhow::Error>>,
    overlay_revisions: HashMap<PathBuf, Option<(u64, u64)>>,
}

struct Window {
    id: u64,
    entries: Vec<Entry>,
}

struct Entry {
    path: PathBuf,
    key: PathBuf,
    overlay: Option<(u64, u64)>,
    state: EntryState,
}

enum EntryState {
    Waiting(SharedLoadPending),
    Ready,
    Failed(Arc<anyhow::Error>),
}

impl EntryState {
    fn collect(result: Result<Option<PreparedDeclarations>>) -> Self {
        match result {
            Ok(_) => Self::Ready,
            Err(error) => match error.downcast::<SharedLoadPending>() {
                Ok(pending) => Self::Waiting(pending),
                Err(error) => Self::Failed(Arc::new(error)),
            },
        }
    }
}

pub(in crate::semantic) struct BatchReader<'a> {
    pub(in crate::semantic) cache: &'a SharedDiskCache,
    pub(in crate::semantic) documents: &'a HashMap<PathBuf, IndexedSource>,
    pub(in crate::semantic) pending_documents: Option<&'a HashMap<PathBuf, PendingOpen>>,
}

impl BatchReader<'_> {
    fn overlay(&self, key: &Path) -> Option<(u64, u64)> {
        overlay_revision(key, self.documents, self.pending_documents)
    }

    fn poll_file(
        &self,
        path: &Path,
        key: &Path,
        memo: &QueryReadMemo,
        probe: Option<&NavigationProbe>,
    ) -> Result<Option<PreparedDeclarations>> {
        if let Some(pending) = self.pending_documents.and_then(|files| files.get(key)) {
            return Err(pending.ready.pending().into());
        }
        if let Some(source) = self.documents.get(key) {
            if source.cached_file_index().is_none() {
                self.cache.source_declarations_foreground(source, memo)?;
            }
            return Ok(None);
        }
        self.cache
            .load_declarations_batch_item(path, memo, probe)
            .map(Some)
    }

    pub(in crate::semantic) fn lookup<'p>(
        &self,
        mut paths: impl Iterator<Item = &'p Path>,
        key: &Path,
        memo: &QueryReadMemo,
        probe: Option<&NavigationProbe>,
    ) -> Result<Option<PreparedDeclarations>> {
        let file = paths.next().expect("lookup starts at the requested file");
        let pending_window = memo
            .batch
            .borrow()
            .window
            .as_ref()
            .and_then(|window| (window.entries[0].path == *file).then_some(window.id));
        if let Some(id) = pending_window
            && let Some(pending) = self.advance(memo, id, probe)
        {
            return Err(pending.into());
        }
        // The request owns the prefix it actually traverses. A changed
        // speculative suffix matters only if ordered lookup reaches it.
        let overlay = self.overlay(key);
        if memo
            .batch
            .borrow()
            .overlay_revisions
            .get(key)
            .is_some_and(|captured| *captured != overlay)
        {
            return Err(changed_source(file));
        }
        track_overlay(memo, key, self.documents, self.pending_documents);
        if let Some(error) = memo.batch.borrow().failures.get(file) {
            return Err(clone_load_error(error.clone()));
        }
        let first = memo.collect_batch_inputs(|| self.poll_file(file, key, memo, probe));
        let Some(pending) = first
            .as_ref()
            .err()
            .and_then(|error| error.downcast_ref::<SharedLoadPending>())
        else {
            return first;
        };
        let entries = memo.collect_batch_inputs(|| {
            std::iter::once(Entry {
                path: file.to_owned(),
                key: key.to_owned(),
                overlay,
                state: EntryState::Waiting(pending.clone()),
            })
            .chain(paths.take(DECLARATION_WINDOW - 1).map(|path| {
                let key = path_key(path);
                let overlay = self.overlay(&key);
                let state = EntryState::collect(self.poll_file(path, &key, memo, probe));
                Entry {
                    path: path.to_owned(),
                    key,
                    overlay,
                    state,
                }
            }))
            .collect()
        });
        let id = {
            let mut batch = memo.batch.borrow_mut();
            if let Some(pending) = batch.window.as_ref().and_then(Window::pending) {
                // A caller may enter a replay directly instead of advancing its token.
                return Err(pending.into());
            }
            batch.next_id += 1;
            let id = batch.next_id;
            batch.window = Some(Window { id, entries });
            id
        };
        if let Some(pending) = self.advance(memo, id, probe) {
            return Err(pending.into());
        }
        if let Some(error) = memo.batch.borrow().failures.get(file) {
            return Err(clone_load_error(error.clone()));
        }
        self.poll_file(file, key, memo, probe)
    }

    fn advance(
        &self,
        memo: &QueryReadMemo,
        id: u64,
        probe: Option<&NavigationProbe>,
    ) -> Option<SharedLoadPending> {
        let mut batch = memo.batch.borrow_mut();
        let window = batch.window.as_mut().filter(|window| window.id == id)?;
        for entry in &mut window.entries {
            if self.overlay(&entry.key) != entry.overlay {
                entry.state = EntryState::Failed(Arc::new(changed_source(&entry.path)));
            } else if matches!(&entry.state, EntryState::Waiting(pending) if pending.ready()) {
                entry.state =
                    EntryState::collect(self.poll_file(&entry.path, &entry.key, memo, probe));
            }
        }
        if let Some(pending) = window.pending() {
            return Some(pending);
        }
        let window = batch.window.take().unwrap();
        batch.completed = true;
        for entry in window.entries {
            batch
                .overlay_revisions
                .entry(entry.key)
                .or_insert(entry.overlay);
            if let EntryState::Failed(error) = entry.state {
                batch.failures.insert(entry.path, error);
            }
        }
        None
    }

    fn has_stale_waiter(&self, memo: &QueryReadMemo, id: u64) -> bool {
        memo.batch.borrow().window.as_ref().is_some_and(|window| {
            window.id == id
                && window.entries.iter().any(|entry| {
                    matches!(entry.state, EntryState::Waiting(_))
                        && self.overlay(&entry.key) != entry.overlay
                })
        })
    }
}

impl Window {
    fn pending(&self) -> Option<SharedLoadPending> {
        let dependencies: Arc<[_]> = self
            .entries
            .iter()
            .filter_map(|entry| match &entry.state {
                EntryState::Waiting(pending) => Some(pending.clone()),
                _ => None,
            })
            .collect();
        (!dependencies.is_empty())
            .then_some(SharedLoadPending(PendingLoad::Batch(self.id, dependencies)))
    }
}

impl QueryReadMemo {
    pub(in crate::semantic) fn has_completed_declaration_batch(&self) -> bool {
        self.batch.borrow().completed
    }
}

impl Engine {
    fn query_batch_reader(&self) -> BatchReader<'_> {
        BatchReader {
            cache: &self.state.shared_disk,
            documents: &self.state.documents,
            pending_documents: Some(&self.state.pending_documents),
        }
    }

    pub(crate) fn query_batch_has_stale_waiter(&self, memo: &QueryReadMemo, id: u64) -> bool {
        self.query_batch_reader().has_stale_waiter(memo, id)
    }

    pub(crate) fn advance_query_batch(
        &self,
        memo: &QueryReadMemo,
        id: u64,
    ) -> Option<SharedLoadPending> {
        self.query_batch_reader().advance(memo, id, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestProject;

    #[test]
    fn full_loader_queue_resumes_a_window_without_resubscription() {
        let project = TestProject::new();
        let paths: Vec<_> = (0..DECLARATION_WINDOW)
            .map(|index| {
                project.write(
                    &format!("f{index:02}.go"),
                    &format!("package p\nvar V{index:02} int\n"),
                )
            })
            .collect();
        let cache = SharedDiskCache::default();
        let reader = BatchReader {
            cache: &cache,
            documents: &HashMap::new(),
            pending_documents: None,
        };
        let memo = QueryReadMemo::default();
        let (held, capacity) = cache.queue_wake.hold_test_slots(cache.wake());
        let initial = reader.lookup(
            paths.iter().map(PathBuf::as_path),
            &path_key(&paths[0]),
            &memo,
            None,
        );
        drop(held);
        assert!(capacity.ready());
        let mut pending = initial
            .err()
            .unwrap()
            .downcast::<SharedLoadPending>()
            .unwrap();
        let id = pending.batch_id().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            while !pending.ready() {
                cache
                    .wake()
                    .recv_deadline(deadline)
                    .expect("window can advance after a queue wake");
            }
            let Some(next) = reader.advance(&memo, id, None) else {
                break;
            };
            assert_eq!(next.batch_id(), Some(id));
            pending = next;
        }
        assert!(memo.has_completed_declaration_batch());
        for (ordinal, path) in paths.iter().enumerate() {
            assert!(
                reader
                    .lookup(
                        paths.iter().skip(ordinal).map(PathBuf::as_path),
                        &path_key(path),
                        &memo,
                        None
                    )
                    .unwrap()
                    .is_some()
            );
            assert_eq!(cache.counts(path), (1, 1));
        }
    }
}
