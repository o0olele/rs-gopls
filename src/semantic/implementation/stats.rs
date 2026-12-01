use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::semantic::index::ImplementationRead;

pub(super) fn enabled() -> bool {
    crate::telemetry::enabled() || clock().is_some()
}

pub(super) fn index_memory_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    crate::telemetry::verbose()
        && *ENABLED.get_or_init(|| {
            std::env::var_os("RS_GOPLS_IMPLEMENTATION_INDEX_MEMORY")
                .is_some_and(|value| value == "1")
        })
}

pub(super) fn index_package_key(package: &str) -> u64 {
    // The opt-in probe needs equivalent package keys across paired processes.
    let mut hasher = DefaultHasher::new();
    package.hash(&mut hasher);
    hasher.finish()
}

pub(in crate::semantic) fn clock() -> Option<Instant> {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    ENABLED
        .get_or_init(|| {
            std::env::var_os("RS_GOPLS_IMPLEMENTATION_STATS").is_some_and(|value| value == "1")
        })
        .then(Instant::now)
}

#[derive(Default)]
pub(super) struct IndexStats {
    scheduled: Option<Instant>,
    build: Duration,
    reads: usize,
    bytes: usize,
}

impl IndexStats {
    pub(super) fn new() -> Self {
        Self {
            scheduled: clock(),
            ..Self::default()
        }
    }

    pub(super) fn begin(&mut self) {
        if self.scheduled.is_none() {
            self.scheduled = clock();
        }
    }

    pub(super) fn read(&mut self, bytes: usize) {
        if self.scheduled.is_some() {
            self.reads += 1;
            self.bytes += bytes;
        }
    }

    pub(super) fn add_build(&mut self, started: Instant) {
        if self.scheduled.is_some() {
            self.add_duration(started.elapsed());
        }
    }

    pub(super) fn add_duration(&mut self, duration: Duration) {
        if self.scheduled.is_some() {
            self.build += duration;
        }
    }

    pub(super) fn ready(&mut self, packages: usize, files: usize) {
        let stats = std::mem::take(self);
        if let Some(started) = stats.scheduled {
            eprintln!(
                "rs-gopls-wp2 {{\"kind\":\"index\",\"packages\":{packages},\"files\":{files},\"build_us\":{},\"ready_us\":{},\"disk_reads\":{},\"disk_bytes\":{}}}",
                stats.build.as_micros(),
                started.elapsed().as_micros(),
                stats.reads,
                stats.bytes,
            );
        }
    }
}

#[derive(Default)]
pub(super) struct QueryStats {
    pub(super) preparation: Duration,
    pub(super) index_wait: Duration,
    pub(super) probe: Duration,
    pub(super) parse: Duration,
    pub(super) matching: Duration,
    pub(super) candidate_files: usize,
    pub(super) candidate_types: usize,
    pub(super) slices: usize,
    pub(super) longest_slice: Duration,
}

impl QueryStats {
    pub(super) fn report(&self, read: &ImplementationRead) {
        let read = read.stats();
        crate::telemetry::event!("implementation_trace", {
            "prepare_ms": crate::telemetry::millis(self.preparation),
            "declaration_load_ms": crate::telemetry::millis(self.parse),
            "match_ms": crate::telemetry::millis(self.matching),
            "candidate_files": self.candidate_files,
            "candidate_types": self.candidate_types,
            "slices": self.slices,
            "longest_worker_slice_ms": crate::telemetry::millis(self.longest_slice),
            "indexed_package_lookups": read.indexed_package_lookups,
            "package_index_builds": read.package_index_builds,
            "package_index_reuses": read.package_index_reuses,
            "package_index_files": read.package_index_files,
            "package_linear_fallbacks": read.package_linear_fallbacks,
            "declaration_workset_hits": read.declaration_workset_hits,
            "captured_declaration_hits": read.captured_declaration_hits,
            "large_declaration_productions": read.large_declaration_productions,
            "shared_large_declaration_reuses": read.shared_large_declaration_reuses,
            "declaration_metadata_validations": read.declaration_metadata_validations,
        });
        if clock().is_some() {
            eprintln!(
                "rs-gopls-wp2 {{\"kind\":\"implementation\",\"prepare_us\":{},\"index_wait_us\":{},\"probe_us\":{},\"parse_us\":{},\"match_us\":{},\"package_index_builds\":{},\"package_index_reuses\":{},\"large_declaration_productions\":{},\"shared_large_declaration_reuses\":{},\"package_linear_fallbacks\":{}}}",
                self.preparation.as_micros(),
                self.index_wait.as_micros(),
                self.probe.as_micros(),
                self.parse.as_micros(),
                self.matching.as_micros(),
                read.package_index_builds,
                read.package_index_reuses,
                read.large_declaration_productions,
                read.shared_large_declaration_reuses,
                read.package_linear_fallbacks,
            );
        }
    }
}
