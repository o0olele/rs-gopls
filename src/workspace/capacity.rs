use std::alloc::Layout;
use std::collections::{HashMap, HashSet};
use std::mem::{align_of, size_of, size_of_val};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{Value, json};

use super::{FileId, PackageListing, Workspace};
use crate::telemetry;

pub(crate) fn trace_storage_capacity() -> bool {
    static CAPACITY: OnceLock<bool> = OnceLock::new();
    telemetry::verbose()
        && *CAPACITY.get_or_init(|| {
            std::env::var_os("RS_GOPLS_TRACE_CAPACITY").is_some_and(|value| value == "1")
        })
}

#[derive(Default)]
pub(super) struct RetainedGraphCapacity {
    id: u64,
    bytes: usize,
}

struct LiveGraphs {
    last_id: u64,
    count: usize,
    core_bytes: usize,
}

static LIVE_GRAPHS: Mutex<LiveGraphs> = Mutex::new(LiveGraphs {
    last_id: 0,
    count: 0,
    core_bytes: 0,
});

impl RetainedGraphCapacity {
    pub(super) fn register(&mut self, bytes: usize, fields: &mut Value) {
        debug_assert_eq!(self.bytes, 0);
        let mut live = LIVE_GRAPHS.lock().unwrap();
        fields["older_live_graphs"] = json!(live.count);
        fields["older_live_core_bytes"] = json!(live.core_bytes);
        live.last_id += 1;
        live.count += 1;
        live.core_bytes += bytes;
        self.id = live.last_id;
        self.bytes = bytes;
        fields["capacity_graph_id"] = json!(self.id);
        fields["live_graph_core_bytes"] = json!(live.core_bytes);
    }
}

impl Drop for RetainedGraphCapacity {
    fn drop(&mut self) {
        if self.bytes == 0 {
            return;
        }
        let (count, core_bytes) = {
            let mut live = LIVE_GRAPHS.lock().unwrap();
            live.count -= 1;
            live.core_bytes -= self.bytes;
            (live.count, live.core_bytes)
        };
        telemetry::emit(
            "workspace_capacity_retire",
            json!({
                "capacity_graph_id": self.id,
                "retired_core_bytes": self.bytes,
                "live_graphs": count,
                "live_graph_core_bytes": core_bytes,
            }),
        );
    }
}

/// Counts the requested allocation size of each shared allocation once.
#[derive(Default)]
pub(crate) struct StorageCapacity {
    seen: HashSet<*const ()>,
}

impl StorageCapacity {
    pub(crate) fn path(&mut self, value: &Arc<Path>) -> usize {
        self.shared(value.as_ref())
    }

    pub(crate) fn string(&mut self, value: &Arc<str>) -> usize {
        self.shared(value.as_ref())
    }

    fn shared<T: ?Sized>(&mut self, value: &T) -> usize {
        if !self.seen.insert(std::ptr::from_ref(value).cast::<()>()) {
            return 0;
        }
        // The graph and SDK use byte-aligned Arc<Path> and Arc<str> payloads.
        // Their two reference counters determine the allocation alignment.
        arc_storage(size_of_val(value))
    }
}

fn arc_storage(payload: usize) -> usize {
    (size_of::<[usize; 2]>() + payload).next_multiple_of(align_of::<usize>())
}

fn vector<T>(items: &Vec<T>) -> usize {
    items.capacity() * size_of::<T>()
}

fn path_vec(paths: &Vec<PathBuf>) -> usize {
    vector(paths) + paths.iter().map(PathBuf::capacity).sum::<usize>()
}

// The replay toolchain's std HashMap uses hashbrown's power-of-two groups and
// reserves 1/8 of the buckets above the two minimum table sizes. These tables
// only insert, so their public capacity has no tombstones to account for.
fn hash_table<K, V>(map: &HashMap<K, V>) -> usize {
    hash_capacity::<K, V>(map.capacity())
}

fn hash_capacity<K, V>(capacity: usize) -> usize {
    let buckets = match capacity {
        0 => return 0,
        3 => 4,
        7 => 8,
        capacity => capacity / 7 * 8,
    };
    let group = if cfg!(all(target_arch = "x86_64", target_feature = "sse2")) {
        16
    } else {
        size_of::<usize>()
    };
    let items = Layout::array::<(K, V)>(buckets).expect("allocated graph table layout");
    items.size().next_multiple_of(group.max(items.align())) + buckets + group
}

impl PackageListing {
    pub(super) fn storage_capacity(&self) -> Value {
        let files = &self.files.files;
        let mut shared = StorageCapacity::default();
        let names = hash_table(&self.names.ids)
            + vector(&self.names.values)
            + self
                .names
                .values
                .iter()
                .map(|name| shared.string(&name.value))
                .sum::<usize>();
        let file_storage = vector(&files.paths)
            + vector(&files.keys)
            + hash_table(&files.by_key)
            + hash_capacity::<Arc<Path>, FileId>(self.files.original_index_capacity())
            + files
                .paths
                .iter()
                .map(|file| shared.path(&file.path))
                .sum::<usize>()
            + files
                .keys
                .iter()
                .map(|key| shared.path(&key.path))
                .sum::<usize>();
        let packages = vector(&self.packages)
            + hash_capacity::<Arc<Path>, ()>(self.directories.capacity())
            + self
                .packages
                .iter()
                .map(|package| {
                    shared.path(&package.data.directory)
                        + size_of_val(package.data.file_ids())
                        + vector(&package.data.groups)
                        + hash_table(&package.imports)
                })
                .sum::<usize>();
        let edges = vector(&self.group_imports)
            + self.group_imports.iter().map(hash_table).sum::<usize>()
            + hash_table(&self.importers)
            + self.importers.values().map(vector).sum::<usize>()
            + hash_table(&self.alternate_ids)
            + self.alternate_ids.values().map(vector).sum::<usize>();
        let staged_graph_bytes = names + file_storage + packages + edges;
        let live = LIVE_GRAPHS.lock().unwrap();
        json!({
            "staged_graph_bytes": staged_graph_bytes,
            "staged_name_bytes": names,
            "staged_file_bytes": file_storage,
            "staged_package_bytes": packages,
            "staged_edge_bytes": edges,
            "older_live_graphs": live.count,
            "older_live_core_bytes": live.core_bytes,
            "staged_and_live_bytes": staged_graph_bytes + live.core_bytes,
        })
    }
}

impl Workspace {
    pub(crate) fn seed_storage_capacity(&self, shared: &mut StorageCapacity) {
        for name in &self.names.values {
            shared.string(&name.value);
        }
        for package in &self.packages {
            shared.path(&package.directory);
        }
        for file in &self.files.paths {
            shared.path(&file.path);
        }
        for key in &self.files.keys {
            shared.path(&key.path);
        }
    }

    pub(super) fn storage_capacity(&self) -> Value {
        let mut shared = StorageCapacity::default();
        let name_allocations: usize = self
            .names
            .values
            .iter()
            .map(|name| shared.string(&name.value))
            .sum();
        let names = vector(&self.names.values) + hash_table(&self.names.ids);
        let directories: usize = self
            .packages
            .iter()
            .map(|package| shared.path(&package.directory))
            .sum();
        let raw_paths: usize = self
            .files
            .paths
            .iter()
            .map(|file| shared.path(&file.path))
            .sum();
        let key_paths: usize = self
            .files
            .keys
            .iter()
            .map(|key| shared.path(&key.path))
            .sum();
        let raw = vector(&self.files.paths);
        let keys = vector(&self.files.keys) + hash_table(&self.files.by_key);
        let package_table = vector(&self.packages) + size_of_val(self.package_order.as_ref());
        let groups: usize = self
            .packages
            .iter()
            .map(|package| vector(&package.groups))
            .sum();
        let package_files: usize = self
            .packages
            .iter()
            .map(|package| size_of_val(package.file_ids()))
            .sum();
        let imports: usize = self
            .packages
            .iter()
            .map(|package| size_of_val(package.import_map.as_ref()))
            .sum();
        let aliases = vector(&self.group_imports)
            + self
                .group_imports
                .iter()
                .map(|row| size_of_val(row.as_ref()))
                .sum::<usize>();
        let reverse = vector(&self.importers)
            + self
                .importers
                .iter()
                .map(|row| size_of_val(row.as_ref()))
                .sum::<usize>();
        let owner = arc_storage(size_of::<Self>());
        let graph = owner
            + names
            + name_allocations
            + directories
            + raw_paths
            + key_paths
            + raw
            + keys
            + package_table
            + groups
            + package_files
            + imports
            + aliases
            + reverse;

        let scopes = vector(&self.group_scopes)
            + self
                .group_scopes
                .iter()
                .map(|scope| path_vec(&scope.folders) + path_vec(&scope.roots))
                .sum::<usize>();
        let roots = path_vec(&self.roots);
        let errors = vector(&self.package_errors)
            + self
                .package_errors
                .iter()
                .map(|error| {
                    error.import_path.capacity()
                        + error.package_id.as_ref().map_or(0, String::capacity)
                        + error.package_dir.as_ref().map_or(0, PathBuf::capacity)
                        + error.package_name.capacity()
                        + error.for_test.capacity()
                        + error.message.capacity()
                        + vector(&error.import_stack)
                        + error
                            .import_stack
                            .iter()
                            .map(String::capacity)
                            .sum::<usize>()
                        + error.path.as_ref().map_or(0, PathBuf::capacity)
                })
                .sum::<usize>();
        let modules = vector(&self.module_paths)
            + self
                .module_paths
                .iter()
                .map(String::capacity)
                .sum::<usize>();
        let scope_bytes = roots + scopes + modules;
        let support = errors
            + vector(&self.stub_contexts)
            + self.sdk_root.get().map_or(0, PathBuf::capacity)
            + self.builtin_source.get().map_or(0, |result| {
                result
                    .as_ref()
                    .map_or_else(String::capacity, PathBuf::capacity)
            });
        json!({
            "core_bytes": graph + scope_bytes,
            "scope_bytes": scope_bytes,
            "unchanged_support_bytes": support,
            "owner_bytes": owner,
            "packages": self.packages.len(),
            "package_table_bytes": package_table + groups,
            "package_file_members": self.packages.iter().map(|package| package.file_count()).sum::<usize>(),
            "package_file_bytes": package_files,
            "original_files": self.files.paths.len(),
            "original_path_bytes": raw_paths,
            "original_file_row_bytes": raw,
            "normalized_keys": self.files.keys.len(),
            "normalized_key_extra_path_bytes": key_paths,
            "normalized_key_row_bytes": keys,
            "selected_files_with_stat": self.files.keys.iter().filter(|file| file.stamp.is_some()).count(),
            "directory_bytes": directories,
            "pooled_names": self.names.values.len(),
            "pooled_name_allocation_bytes": name_allocations,
            "pooled_name_table_bytes": names,
            "positive_edges": self.packages.iter().map(|package| package.import_map.len()).sum::<usize>(),
            "positive_edge_bytes": imports,
            "reverse_edges": self.importers.iter().map(|row| row.len()).sum::<usize>(),
            "reverse_edge_bytes": reverse,
            "group_aliases": self.group_imports.iter().map(|row| row.len()).sum::<usize>(),
            "group_alias_bytes": aliases,
        })
    }
}
