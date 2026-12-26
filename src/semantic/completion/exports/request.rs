//! Shorter-lived than the shared LRU. Bound pins even when several files
//! exceed shared admission, and include any eager documentation retained here.
use super::*;
use crate::semantic::shared_disk::{DiskSourceRev, FileReadTicket, Lru};
use std::collections::HashSet;

const BYTES: usize = 16 * 1024 * 1024;
const ENTRIES: usize = 32;

pub(in crate::semantic) struct RequestLocator {
    pub(in crate::semantic) locator: Option<Arc<Locator>>,
    pub(in crate::semantic) docs: HashMap<lsp_types::Range, Option<Arc<str>>>,
    fallback: Option<Route>,
    doc_allocations: HashSet<usize>,
    retained: usize,
}

pub(in crate::semantic) struct RequestLocators {
    entries: Lru<DiskSourceRev, RequestLocator>,
}

impl Default for RequestLocators {
    fn default() -> Self {
        Self {
            entries: Lru::new(ENTRIES, BYTES),
        }
    }
}

impl RequestLocators {
    fn put(&mut self, rev: DiskSourceRev, entry: RequestLocator) {
        let weight = entry
            .retained
            .saturating_add(entry.locator.as_ref().map_or(0, |l| l.weight()));
        self.entries.insert_untracked(rev, entry, weight);
    }

    pub(in crate::semantic::completion) fn lookup(
        &mut self,
        ticket: &FileReadTicket,
        load: impl FnOnce() -> Result<Option<Arc<Locator>>>,
    ) -> Result<(Option<Arc<Locator>>, Option<Route>)> {
        let rev = ticket.source_revision();
        if let Some(entry) = self.entries.get(&rev) {
            crate::telemetry::event!("completion_locator", {
                "phase":"request_hit", "object":rev.object_hash(),
                "flight_id":entry.locator.as_ref().and_then(|l| l.flight_id),
                "revision":crate::telemetry::revision_hash(&rev),
                "prior_fallback":entry.fallback, "has_locator":entry.locator.is_some(),
            });
            return Ok((entry.locator.clone(), entry.fallback));
        }
        let locator = load()?;
        self.put(
            rev,
            RequestLocator {
                locator: locator.clone(),
                fallback: None,
                docs: HashMap::new(),
                doc_allocations: HashSet::new(),
                retained: size_of::<(DiskSourceRev, RequestLocator)>()
                    .saturating_add(ticket.path_capacity())
                    .saturating_add(2 * size_of::<usize>()),
            },
        );
        // Oversized products remain usable by the current expansion only.
        Ok((locator, None))
    }

    pub(in crate::semantic::completion) fn fallback(&mut self, rev: &DiskSourceRev, reason: Route) {
        if let Some((key, mut entry)) = self.entries.remove_entry(rev) {
            entry.locator = None;
            entry.fallback = Some(reason);
            self.put(key, entry);
        }
    }

    pub(in crate::semantic::completion) fn remember_doc(
        &mut self,
        rev: &DiskSourceRev,
        range: lsp_types::Range,
        doc: Option<Arc<str>>,
    ) {
        let Some((key, mut entry)) = self.entries.remove_entry(rev) else {
            return;
        };
        if let std::collections::hash_map::Entry::Vacant(slot) = entry.docs.entry(range) {
            if let Some(text) = &doc
                && entry.doc_allocations.insert(text.as_ptr() as usize)
            {
                // The corresponding Arc remains in docs for this entry's lifetime.
                entry.retained = entry
                    .retained
                    .saturating_add(text.len())
                    .saturating_add(2 * size_of::<usize>());
            }
            // Reserve hash-table slack for both the range and identity maps.
            entry.retained = entry
                .retained
                .saturating_add(2 * size_of::<(lsp_types::Range, Option<Arc<str>>, usize)>());
            slot.insert(doc);
        }
        self.put(key, entry);
    }

    pub(in crate::semantic::completion) fn take(
        &mut self,
        rev: &DiskSourceRev,
    ) -> Option<RequestLocator> {
        self.entries.remove(rev)
    }
}

#[cfg(test)]
#[test]
fn review_request_limits_rejected_locator_pins_and_eager_doc_allocations() {
    use crate::semantic::shared_disk::SharedDiskCache;
    use crate::test_support::TestProject;
    use lsp_types::{Position, Range};
    let project = TestProject::new();
    let disk = SharedDiskCache::default();
    disk.set_locator_limits(32, BYTES, 1);
    let files = ["a.go", "b.go", "c.go"].map(|name| {
        let path = project.write(name, "package sample\nvar Value int\n");
        disk.read(&path, None, None).unwrap()
    });
    let get = |memo: &mut RequestLocators, i: usize| {
        let text = &files[i];
        memo.lookup(text.read_ticket.as_ref().unwrap(), || {
            let result = disk.completion_locator(text, None)?;
            // A rejected result wakes the subscriber before the worker drops
            // its flight. Establish sole ownership before testing request pins.
            if let Some(locator) = &result {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while Arc::strong_count(locator) > 1 {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "rejected locator still pinned by producer"
                    );
                    std::thread::yield_now();
                }
            }
            Ok(result)
        })
        .unwrap()
        .0
        .unwrap()
    };
    let mut memo = RequestLocators::default();
    drop(get(&mut memo, 0));
    let weight = memo.entries.bytes();
    assert!(weight > 0);
    for (limit, budget) in [(2, weight * 3), (4, weight * 2)] {
        memo.entries = Lru::new(limit, budget);
        let a = Arc::downgrade(&get(&mut memo, 0));
        let b = Arc::downgrade(&get(&mut memo, 1));
        assert!(Arc::ptr_eq(&a.upgrade().unwrap(), &get(&mut memo, 0)));
        let c = Arc::downgrade(&get(&mut memo, 2));
        assert_eq!((memo.entries.len(), memo.entries.bytes()), (2, weight * 2));
        assert!(b.upgrade().is_none());
        assert!(a.upgrade().is_some() && c.upgrade().is_some());
        let rev = files[2].read_ticket.as_ref().unwrap().source_revision();
        drop(memo.take(&rev));
        assert!(c.upgrade().is_none());
    }
    assert_eq!(disk.locator_stats().entries, 0);
    memo.entries = Lru::new(4, weight - 1);
    let weak = Arc::downgrade(&get(&mut memo, 0));
    assert!(weak.upgrade().is_none());
    assert_eq!(memo.entries.bytes(), 0);
    memo = RequestLocators::default();
    let weak = Arc::downgrade(&get(&mut memo, 0));
    let rev = files[0].read_ticket.as_ref().unwrap().source_revision();
    let doc: Arc<str> = "x".repeat(256 * 1024).into();
    for line in 0..256 {
        let range = Range::new(Position::new(line, 0), Position::new(line, 5));
        memo.remember_doc(&rev, range, Some(doc.clone()));
    }
    assert!((doc.len()..2 * doc.len()).contains(&memo.entries.bytes()));
    memo.fallback(&rev, Route::ComplexType);
    assert!(weak.upgrade().is_none());
    drop(memo);
    assert_eq!(Arc::strong_count(&doc), 1);
}
