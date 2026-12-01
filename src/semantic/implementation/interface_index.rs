use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
    ffi::OsString,
    ops::Range as IndexRange,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::Result;
use lsp_types::Range;

use super::{
    Location,
    interface_probe::Arity,
    method_sets::{InterfaceMethods, MethodShape},
    stats,
};

struct IndexedInterface {
    location: IndexedLocation,
    methods: InterfaceMethods,
}

struct IndexedLocation {
    file: usize,
    range: Range,
}

#[derive(Default)]
pub(super) struct InterfaceIndexBuilder {
    entries: Vec<IndexedInterface>,
    files: HashMap<OsString, usize>,
}

impl InterfaceIndexBuilder {
    pub(super) fn insert(&mut self, (file, range): Location, methods: InterfaceMethods) {
        if methods.method_names().next().is_some() {
            // Keep raw path spellings for the returned locations.
            let next = self.files.len();
            let file = *self.files.entry(file.into_os_string()).or_insert(next);
            self.entries.push(IndexedInterface {
                location: IndexedLocation { file, range },
                methods,
            });
        }
    }

    pub(super) fn finish(self, check_cancelled: impl Fn() -> Result<()>) -> Result<InterfaceIndex> {
        let mut anchors = Vec::with_capacity(self.entries.len());
        for (id, entry) in self.entries.iter().enumerate() {
            if id % 256 == 0 {
                check_cancelled()?;
            }
            let (name, arity) = entry.methods.anchor_shape().expect("indexed method set");
            anchors.push((name, arity, id));
        }
        anchors.sort_unstable();
        check_cancelled()?;

        let mut name_bytes = String::new();
        let mut methods = Vec::new();
        let mut buckets = Vec::new();
        let mut previous = None;
        for (offset, &(name, arity, _)) in anchors.iter().enumerate() {
            if offset % 256 == 0 {
                check_cancelled()?;
            }
            if previous.is_none_or(|(last, _)| last != name) {
                methods.push(MethodName {
                    start: name_bytes.len(),
                    first_bucket: buckets.len(),
                });
                name_bytes.push_str(name);
            }
            if previous != Some((name, arity)) {
                buckets.push(MethodBucket {
                    arity,
                    first_candidate: offset,
                });
            }
            previous = Some((name, arity));
        }
        // Package ordinals normally fit in u32. Keep wide ordinals for a package
        // that exceeds that range. Names/arity and offsets retain full width.
        let candidates = if u32::try_from(anchors.len().saturating_sub(1)).is_ok() {
            CandidateIds::Narrow(anchors.into_iter().map(|(_, _, id)| id as u32).collect())
        } else {
            CandidateIds::Wide(anchors.into_iter().map(|(_, _, id)| id).collect())
        };
        check_cancelled()?;
        let mut files: Vec<_> = self.files.into_iter().collect();
        files.sort_unstable_by_key(|&(_, id)| id);
        Ok(InterfaceIndex {
            entries: self.entries.into_boxed_slice(),
            files: files
                .into_iter()
                .map(|(file, _)| PathBuf::from(file))
                .collect(),
            name_bytes: name_bytes.into_boxed_str(),
            methods: methods.into_boxed_slice(),
            buckets: buckets.into_boxed_slice(),
            candidates,
        })
    }
}

#[derive(Default)]
pub(super) struct InterfaceIndex {
    entries: Box<[IndexedInterface]>,
    files: Box<[PathBuf]>,
    name_bytes: Box<str>,
    methods: Box<[MethodName]>,
    buckets: Box<[MethodBucket]>,
    candidates: CandidateIds,
}

#[derive(Clone, Copy)]
struct MethodId(usize);

struct MethodName {
    start: usize,
    first_bucket: usize,
}

struct MethodBucket {
    arity: Arity,
    first_candidate: usize,
}

enum CandidateIds {
    Narrow(Box<[u32]>),
    Wide(Box<[usize]>),
}

impl Default for CandidateIds {
    fn default() -> Self {
        Self::Narrow(Box::default())
    }
}

impl CandidateIds {
    fn get(&self, offset: usize) -> usize {
        match self {
            Self::Narrow(ids) => ids[offset] as usize,
            Self::Wide(ids) => ids[offset],
        }
    }

    fn bytes(&self) -> usize {
        match self {
            Self::Narrow(ids) => size_of_val(ids.as_ref()),
            Self::Wide(ids) => size_of_val(ids.as_ref()),
        }
    }
}

impl InterfaceIndex {
    fn method_id(&self, name: &str) -> Option<MethodId> {
        let (mut low, mut high) = (0, self.methods.len());
        while low < high {
            let mid = low + (high - low) / 2;
            match self.method_name(MethodId(mid)).cmp(name) {
                Ordering::Less => low = mid + 1,
                Ordering::Greater => high = mid,
                Ordering::Equal => return Some(MethodId(mid)),
            }
        }
        None
    }

    fn method_name(&self, MethodId(id): MethodId) -> &str {
        let start = self.methods[id].start;
        let end = self
            .methods
            .get(id + 1)
            .map_or(self.name_bytes.len(), |method| method.start);
        &self.name_bytes[start..end]
    }

    fn method_candidates(&self, shape: &MethodShape) -> Option<IndexRange<usize>> {
        let MethodId(id) = self.method_id(&shape.name)?;
        let start = self.methods[id].first_bucket;
        let end = self
            .methods
            .get(id + 1)
            .map_or(self.buckets.len(), |method| method.first_bucket);
        let arity = (shape.parameters, shape.results, shape.variadic);
        let bucket = start
            + self.buckets[start..end]
                .binary_search_by_key(&arity, |bucket| bucket.arity)
                .ok()?;
        let start = self.buckets[bucket].first_candidate;
        let end = self
            .buckets
            .get(bucket + 1)
            .map_or(self.entries.len(), |bucket| bucket.first_candidate);
        Some(start..end)
    }

    pub(super) fn candidates(
        self: Arc<Self>,
        shapes: Option<&HashSet<MethodShape>>,
    ) -> InterfaceCandidates {
        let cursor = match shapes {
            Some(shapes) => Cursor::Buckets(
                shapes
                    .iter()
                    .filter_map(|shape| self.method_candidates(shape))
                    .collect(),
            ),
            None => Cursor::All(self.entries.len()),
        };
        InterfaceCandidates {
            index: self,
            cursor,
        }
    }

    pub(super) fn report_memory(&self, package: &str, hierarchy: Option<&str>) {
        if stats::index_memory_enabled() {
            let entries = self.entries.len();
            crate::telemetry::event!("interface_index_memory", {
                "package": stats::index_package_key(package),
                "hierarchy": hierarchy,
                "entries": entries,
                "buckets": self.buckets.len(),
                "method_names": self.methods.len(),
                "files": self.files.len(),
                "structural_bytes": self.structural_bytes(),
                "entry_location_bytes": self.entry_location_bytes(),
                "semantic_inline_bytes": entries * size_of::<InterfaceMethods>(),
                "semantic_bytes": self.entries.iter().map(|entry| entry.methods.payload_bytes()).sum::<usize>(),
            });
        }
    }

    fn structural_bytes(&self) -> usize {
        // Include the outer Arc header. Occupied entries contain semantic
        // payload and locations, which are accounted for separately.
        2 * size_of::<usize>()
            + size_of::<Self>()
            + self.entries.len()
                * (size_of::<IndexedInterface>()
                    - size_of::<InterfaceMethods>()
                    - size_of::<IndexedLocation>())
            + self.name_bytes.len()
            + size_of_val(self.methods.as_ref())
            + size_of_val(self.buckets.as_ref())
            + self.candidates.bytes()
    }

    fn entry_location_bytes(&self) -> usize {
        self.entries.len() * size_of::<IndexedLocation>()
            + size_of_val(self.files.as_ref())
            + self.files.iter().map(PathBuf::capacity).sum::<usize>()
    }
}

pub(super) struct InterfaceCandidates {
    index: Arc<InterfaceIndex>,
    cursor: Cursor,
}

enum Cursor {
    Buckets(Vec<IndexRange<usize>>),
    All(usize),
}

impl InterfaceCandidates {
    pub(super) fn next(&mut self) -> Option<(&InterfaceMethods, (&Path, Range))> {
        let id = match &mut self.cursor {
            Cursor::Buckets(ranges) => loop {
                if let Some(offset) = ranges.last_mut()?.next_back() {
                    break self.index.candidates.get(offset);
                }
                ranges.pop();
            },
            Cursor::All(next) => {
                *next = next.checked_sub(1)?;
                *next
            }
        };
        let entry = &self.index.entries[id];
        Some((
            &entry.methods,
            (&self.index.files[entry.location.file], entry.location.range),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lsp_types::Position;

    fn shape(name: &str, (parameters, results, variadic): Arity) -> MethodShape {
        MethodShape {
            name: name.to_owned(),
            parameters,
            results,
            variadic,
        }
    }

    fn location(file: &str, line: u32) -> Location {
        (
            file.into(),
            Range::new(Position::new(line, 5), Position::new(line, 6)),
        )
    }

    fn collect(mut candidates: InterfaceCandidates) -> Vec<Location> {
        let mut locations = Vec::new();
        while let Some((_, (file, range))) = candidates.next() {
            locations.push((file.to_owned(), range));
        }
        locations
    }

    #[test]
    fn dense_buckets_match_legacy_anchors_and_preserve_bucket_order() {
        const ZERO: Arity = (0, 0, false);
        const ONE: Arity = (1, 0, false);
        const RETURNS: Arity = (1, 1, false);
        const VARIADIC: Arity = (1, 1, true);
        let fixtures: &[&[(&str, Arity)]] = &[
            &[("A", ZERO)],
            &[("A", ONE)],
            &[("A", RETURNS)],
            &[("A", VARIADIC)],
            &[("AB", ZERO), ("A", ONE)],
            &[("AB", ZERO), ("AA", RETURNS)],
            &[("AB", ZERO), ("ABA", ZERO)],
            &[("AB", ZERO), ("Åp", ZERO)],
            &[("Recovered", ZERO)],
            &[],
        ];
        let mut legacy: HashMap<MethodShape, Vec<Location>> = HashMap::new();
        let mut builder = InterfaceIndexBuilder::default();
        for (line, methods) in fixtures.iter().enumerate() {
            let location = location("file.go", line as u32);
            let methods = InterfaceMethods::with_shapes(methods);
            if let Some(anchor) = methods.method_shapes().max_by(|a, b| {
                (a.name.len(), &a.name, a.parameters, a.results, a.variadic).cmp(&(
                    b.name.len(),
                    &b.name,
                    b.parameters,
                    b.results,
                    b.variadic,
                ))
            }) {
                legacy.entry(anchor).or_default().push(location.clone());
            }
            builder.insert(location, methods);
        }
        let index = Arc::new(builder.finish(|| Ok(())).unwrap());
        assert_eq!(index.entries.len(), 9);
        assert_eq!(index.files.len(), 1);
        assert_eq!(index.buckets.len(), legacy.len());
        assert!(index.methods.len() < index.buckets.len());
        assert_eq!(
            index.candidates.bytes(),
            index.entries.len() * size_of::<u32>()
        );
        assert_eq!(
            index.entry_location_bytes(),
            9 * size_of::<IndexedLocation>() + size_of::<PathBuf>() + index.files[0].capacity(),
        );

        for queries in [
            HashSet::new(),
            HashSet::from([shape("A", RETURNS)]),
            HashSet::from([shape("A", RETURNS), shape("A", VARIADIC)]),
            HashSet::from([shape("AA", RETURNS), shape("AB", ZERO), shape("Åp", ZERO)]),
            HashSet::from([
                shape("A", ONE),
                shape("ABA", ZERO),
                shape("Recovered", ZERO),
            ]),
            HashSet::from([
                shape("B", ZERO),
                shape("AB", VARIADIC),
                shape("Nonexistent", ONE),
            ]),
        ] {
            let mut expected: Vec<_> = queries
                .iter()
                .filter_map(|shape| legacy.get(shape))
                .flatten()
                .cloned()
                .collect();
            expected.reverse();
            assert_eq!(
                collect(Arc::clone(&index).candidates(Some(&queries))),
                expected
            );
        }
        let mut all = collect(index.candidates(None));
        all.sort_by_key(|(_, range)| range.start);
        assert_eq!(
            all,
            (0..9)
                .map(|line| location("file.go", line))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn in_flight_cursor_owns_index_and_preserves_raw_location_paths() {
        let mut old = InterfaceIndexBuilder::default();
        let spelling = "folder//file.go";
        for (line, path) in [spelling, "folder/file.go"].into_iter().enumerate() {
            old.insert(
                location(path, line as u32),
                InterfaceMethods::with_shapes(&[("Old", (0, 0, false))]),
            );
        }
        let index = Arc::new(old.finish(|| Ok(())).unwrap());
        let weak = Arc::downgrade(&index);
        let candidates = Arc::clone(&index).candidates(None);
        let (ready, retired) = std::sync::mpsc::channel();
        let search = std::thread::spawn(move || {
            retired.recv().unwrap();
            collect(candidates)
        });

        drop(index);
        assert!(weak.upgrade().is_some());
        ready.send(()).unwrap();
        let locations = search.join().unwrap();
        assert_eq!(locations[1].0.as_os_str(), spelling);
        assert_ne!(locations[0].0.as_os_str(), locations[1].0.as_os_str());
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn cancelled_compaction_does_not_publish_partial_buckets() {
        let mut builder = InterfaceIndexBuilder::default();
        for line in 0..260 {
            builder.insert(
                location("file.go", line),
                InterfaceMethods::with_shapes(&[("Read", (1, 1, true))]),
            );
        }
        let checks = std::cell::Cell::new(0);
        let result = builder.finish(|| {
            checks.set(checks.get() + 1);
            anyhow::ensure!(checks.get() < 3, "cancelled");
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(checks.get(), 3);
    }
}
