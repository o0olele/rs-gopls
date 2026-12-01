use crate::telemetry;
use crate::workspace::{StorageCapacity, trace_storage_capacity};

use super::super::prefilter::FileNames;
use super::*;

impl ImportCache {
    pub(super) fn report_storage_capacity(
        &self,
        workspace: &Workspace,
        names: &HashMap<Arc<Path>, FileNames>,
    ) {
        if !trace_storage_capacity() {
            return;
        }
        let mut own = Measure::default();
        let mut joint = Measure::default();
        workspace.seed_storage_capacity(&mut joint.strings);
        let graph_bytes = own.graph(self);
        let mut joint_extra = joint.graph(self);
        let mut catalog_packages = 0;
        let mut catalog_files = 0;
        let mut catalog_names = 0;
        let mut catalog_bytes = 0;
        if let Some(catalog) = &self.sdk {
            catalog.with_data(|packages, names| {
                catalog_packages = packages.len();
                catalog_files = packages.iter().map(|entry| entry.files.len()).sum();
                catalog_names = names.len();
                catalog_bytes = own.catalog(packages, names);
                joint_extra += joint.catalog(packages, names);
            });
        }
        let (matches_bytes, subset_indices) = own.matches(&self.sdk_matches);
        joint_extra += joint.matches(&self.sdk_matches).0;
        let package_match_bytes = self
            .package_matches
            .iter()
            .map(|(_, bytes, _)| bytes)
            .sum::<usize>();
        joint_extra += package_match_bytes;
        let names_bytes = own.names(names);
        joint_extra += joint.names(names);
        let total = graph_bytes + catalog_bytes + matches_bytes + names_bytes + package_match_bytes;
        telemetry::event!("completion_identity_capacity", {
            "graph_packages": self.graph.len(),
            "catalog_packages": catalog_packages,
            "catalog_files": catalog_files,
            "catalog_names": catalog_names,
            "names_entries": names.len(),
            "match_packages": self.sdk_matches.len(),
            "subset_indices": subset_indices,
            "graph_bytes": graph_bytes,
            "catalog_bytes": catalog_bytes,
            "matches_bytes": matches_bytes,
            "package_match_bytes": package_match_bytes,
            "names_bytes": names_bytes,
            "total_bytes": total,
            "workspace_shared_bytes": total - joint_extra,
            "joint_extra_bytes": joint_extra
        });
    }
}

#[derive(Default)]
struct Measure {
    strings: StorageCapacity,
    entries: HashSet<*const Importable>,
    revisions: HashSet<*const ()>,
}

impl Measure {
    fn graph(&mut self, cache: &ImportCache) -> usize {
        size_of::<ImportCache>()
            + cache.graph.capacity() * size_of::<Arc<Importable>>()
            + cache
                .graph
                .iter()
                .map(|entry| self.entry(entry))
                .sum::<usize>()
    }

    fn catalog(
        &mut self,
        packages: &[Arc<Importable>],
        names: &HashMap<Arc<Path>, FileNames>,
    ) -> usize {
        arc_bytes::<Catalog>()
            + size_of::<[usize; 2]>()
            + std::mem::size_of_val(packages)
            + packages
                .iter()
                .map(|entry| self.entry(entry))
                .sum::<usize>()
            + self.names(names)
    }

    fn names(&mut self, names: &HashMap<Arc<Path>, FileNames>) -> usize {
        table_bytes(names)
            + names
                .iter()
                .map(|(key, names)| {
                    self.strings.path(key) + names.revision_capacity(&mut self.revisions)
                })
                .sum::<usize>()
    }

    fn entry(&mut self, entry: &Arc<Importable>) -> usize {
        if !self.entries.insert(Arc::as_ptr(entry)) {
            return 0;
        }
        arc_bytes::<Importable>()
            + self.strings.string(&entry.path)
            + self.strings.string(&entry.name)
            + self.strings.path(&entry.directory)
            + entry
                .vendor_parent
                .as_ref()
                .map_or(0, |parent| self.strings.path(parent))
            + entry
                .package_id
                .as_ref()
                .map_or(0, |id| self.strings.string(id))
            + size_of::<[usize; 2]>()
            + std::mem::size_of_val(&*entry.files)
            + entry
                .files
                .iter()
                .map(|file| self.strings.path(&file.path) + self.strings.path(&file.key))
                .sum::<usize>()
    }

    fn matches(&mut self, matches: &HashMap<Arc<str>, SdkMatches>) -> (usize, usize) {
        let mut bytes = table_bytes(matches);
        let mut count = 0;
        for (path, matches) in matches {
            bytes += self.strings.string(path)
                + self.entry(&matches.parent)
                + matches.binding.heap_weight();
            if let Cow::Owned(prefix) = &matches.matcher.prefix {
                bytes += prefix.capacity();
            }
            if let Some(Cow::Owned(qualifier)) = &matches.matcher.qualified_prefix {
                bytes += qualifier.capacity();
            }
            if let SelectedFiles::Subset(indices) = &matches.files {
                bytes += (size_of::<[usize; 2]>() + std::mem::size_of_val(&**indices))
                    .next_multiple_of(align_of::<usize>());
                count += indices.len();
            }
        }
        (bytes, count)
    }
}

fn arc_bytes<T>() -> usize {
    std::alloc::Layout::new::<[usize; 2]>()
        .extend(std::alloc::Layout::new::<T>())
        .unwrap()
        .0
        .pad_to_align()
        .size()
}

fn table_bytes<K, V>(table: &HashMap<K, V>) -> usize {
    if table.capacity() == 0 {
        return 0;
    }
    // x64 hashbrown allocates a power-of-two bucket area followed by SSE2
    // control groups. The fresh steady-state tables have no tombstones.
    #[cfg(target_arch = "x86_64")]
    {
        let buckets = (table.capacity() + 1).next_power_of_two();
        let entries = buckets * size_of::<(K, V)>();
        entries.next_multiple_of(16.max(align_of::<(K, V)>())) + buckets + 16
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        table.capacity() * size_of::<(K, V)>()
    }
}
