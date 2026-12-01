use std::sync::{Mutex, atomic::AtomicU64, atomic::Ordering::Relaxed};
use std::time::Duration;

use serde_json::{Value, json};

use super::{CONTEXT, Context, DiskArtifact, DiskLookup, Entry, millis, object_hash};

const SAMPLE_LIMIT: usize = 16;
pub(super) const WINDOW: Duration = Duration::from_secs(30);
const SLOW_FLIGHT: Duration = Duration::from_millis(20);

macro_rules! labels {
    ($type:ident { $($variant:ident => $label:literal),+ $(,)? }) => {
        #[derive(Clone, Copy, PartialEq, Eq)]
        pub(crate) enum $type {
            $($variant),+
        }

        impl $type {
            pub(super) const LABELS: &'static [&'static str] = &[$($label),+];

            pub(crate) const fn name(self) -> &'static str {
                Self::LABELS[self as usize]
            }
        }
    };
}

labels!(FlightPhase {
    PoolQueue => "pool_queue",
    Metadata => "metadata",
    Read => "read",
    Parse => "parse",
    Index => "index",
    Handoff => "handoff",
});
labels!(WaitOutcome {
    Ready => "ready",
    Pending => "pending",
    Cancelled => "cancelled",
    Failed => "failed",
});
labels!(CacheKind {
    Text => "text",
    Declarations => "declarations",
    LargeDeclarations => "large_declarations",
    FullAst => "full_ast",
    Presentation => "presentation",
    PackageIndexes => "package_indexes",
    LivePackageIndexes => "live_package_indexes",
    PackageNames => "package_names",
    ReferenceIdentifiers => "reference_identifiers",
    BuiltinPaths => "builtin_paths",
});
labels!(Removal {
    Entries => "entries",
    Bytes => "bytes",
    Both => "both",
    OversizedReject => "oversized_reject",
    Replacement => "replacement",
    Watcher => "watcher",
    Modified => "modified",
    Closed => "closed",
    Missing => "missing",
    Validation => "validation",
    Recovery => "recovery",
});
labels!(StubKind { File => "file", Package => "package" });
labels!(StubOutcome {
    Parse => "parse",
    SourceRead => "source_read",
    OnDemandTextRead => "on_demand_text_read",
    PersistentHit => "persistent_hit",
    WeakStampVerify => "weak_stamp_verify",
    StampAccessError => "stamp_access_error",
});
labels!(PresentationAdmission {
    Admitted => "admitted",
    OldGeneration => "old_generation",
    MissingProof => "missing_proof",
    StalePath => "stale_path",
    Overlay => "overlay",
    Oversized => "oversized",
    AlreadyCached => "already_cached",
});
labels!(PresentationMemo {
    Hit => "hit",
    Miss => "miss",
    Eviction => "eviction",
    Bypass => "bypass",
});
#[derive(Clone, Copy)]
pub(crate) enum PackageOutcome {
    VerifyHit,
    VerifyMiss,
    Ready,
    Consumed,
}

/// Fixed-size counters keep JSON encoding, allocations and locks out of the common case.
#[derive(Default)]
pub(crate) struct CacheSummary {
    lookup: [[AtomicU64; 3]; DiskArtifact::LABELS.len()],
    wait: [[AtomicU64; WaitOutcome::LABELS.len()]; DiskArtifact::LABELS.len()],
    flight: [[AtomicU64; FlightPhase::LABELS.len()]; DiskArtifact::LABELS.len()],
    lru: [[AtomicU64; Removal::LABELS.len()]; CacheKind::LABELS.len()],
    large_core_hits: AtomicU64,
    stub: [[AtomicU64; StubOutcome::LABELS.len()]; StubKind::LABELS.len()],
    package: [AtomicU64; PackageOutcome::Consumed as usize + 1],
    presentation_admission: [AtomicU64; PresentationAdmission::LABELS.len()],
    presentation_memo: [AtomicU64; PresentationMemo::LABELS.len()],
    samples: Mutex<WindowSamples>,
}

#[derive(Clone, Copy)]
struct SlowFlight {
    id: u64,
    artifact: DiskArtifact,
    operation: &'static str,
    duration: Duration,
    context: Option<Context>,
    object: Option<u64>,
}

impl SlowFlight {
    fn fields(&self) -> Value {
        let mut fields = json!({
            "flight_id": self.id,
            "artifact": self.artifact.name(),
            "operation": self.operation,
            "duration_ms": millis(self.duration),
        });
        if let Some(context) = self.context {
            context.add_fields(fields.as_object_mut().unwrap());
        }
        if let Some(object) = self.object {
            fields["object"] = json!(object_hash(object));
        }
        fields
    }
}

#[derive(Clone, Copy)]
pub(crate) enum RejectionSize {
    SourceCapacity(usize),
    FileCount(usize),
}

pub(crate) struct Rejection {
    pub(crate) cache: CacheKind,
    pub(crate) object: u64,
    pub(crate) weight: usize,
    pub(crate) limit: usize,
    pub(crate) size: RejectionSize,
    pub(crate) largest: (&'static str, usize),
    pub(crate) flight_id: Option<u64>,
}

struct RejectionSample {
    rejection: Rejection,
    count: u64,
}

impl RejectionSample {
    fn fields(&self) -> Value {
        let rejection = &self.rejection;
        let mut fields = json!({
            "cache": rejection.cache.name(),
            "object": object_hash(rejection.object),
            "weight_bytes": rejection.weight,
            "limit_bytes": rejection.limit,
            "largest_component": rejection.largest.0,
            "largest_component_bytes": rejection.largest.1,
            "flight_id": rejection.flight_id,
            "count": self.count,
        });
        match rejection.size {
            RejectionSize::SourceCapacity(bytes) => fields["source_capacity"] = json!(bytes),
            RejectionSize::FileCount(count) => fields["file_count"] = json!(count),
        }
        fields
    }
}

#[derive(Default)]
struct WindowSamples {
    slow_flights: Vec<SlowFlight>,
    rejections: Vec<RejectionSample>,
}

impl WindowSamples {
    fn flight(&mut self, flight: SlowFlight) {
        let index = self
            .slow_flights
            .partition_point(|sample| (sample.duration, sample.id) >= (flight.duration, flight.id));
        if index < SAMPLE_LIMIT {
            if self.slow_flights.len() == SAMPLE_LIMIT {
                self.slow_flights.pop();
            }
            self.slow_flights.insert(index, flight);
        }
    }

    fn reject(&mut self, mut sample: RejectionSample) {
        let rejection = &sample.rejection;
        let index = self.rejections.iter().position(|current| {
            current.rejection.cache == rejection.cache
                && current.rejection.object == rejection.object
        });
        if let Some(index) = index {
            let previous = self.rejections.remove(index);
            sample.count += previous.count;
            if previous.rejection.weight > sample.rejection.weight {
                sample.rejection = previous.rejection;
            }
        }
        let index = self
            .rejections
            .partition_point(|previous| previous.rejection.weight >= sample.rejection.weight);
        if index < SAMPLE_LIMIT {
            if self.rejections.len() == SAMPLE_LIMIT {
                self.rejections.pop();
            }
            self.rejections.insert(index, sample);
        }
    }

    fn merge(&mut self, window: Self) {
        for flight in window.slow_flights {
            self.flight(flight);
        }
        for sample in window.rejections {
            self.reject(sample);
        }
    }
}

impl CacheSummary {
    pub(super) fn lookup(&self, artifact: DiskArtifact, outcome: DiskLookup) {
        self.lookup[artifact as usize][outcome as usize].fetch_add(1, Relaxed);
    }

    pub(crate) fn wait(&self, artifact: DiskArtifact, outcome: WaitOutcome) {
        self.wait[artifact as usize][outcome as usize].fetch_add(1, Relaxed);
    }

    pub(crate) fn phase(&self, artifact: DiskArtifact, phase: FlightPhase) {
        self.flight[artifact as usize][phase as usize].fetch_add(1, Relaxed);
    }

    pub(crate) fn completed(
        &self,
        id: u64,
        artifact: DiskArtifact,
        operation: &'static str,
        duration: Duration,
        object: Option<u64>,
    ) {
        if duration >= SLOW_FLIGHT {
            let sample = SlowFlight {
                id,
                artifact,
                operation,
                duration,
                context: CONTEXT.get(),
                object,
            };
            self.samples.lock().unwrap().flight(sample);
        }
    }

    pub(crate) fn removal(&self, cache: CacheKind, reason: Removal, count: usize) {
        self.lru[cache as usize][reason as usize].fetch_add(count as u64, Relaxed);
    }

    pub(crate) fn reject(&self, rejection: Rejection) {
        self.removal(rejection.cache, Removal::OversizedReject, 1);
        self.samples.lock().unwrap().reject(RejectionSample {
            rejection,
            count: 1,
        });
    }

    pub(crate) fn stub(&self, kind: StubKind, outcome: StubOutcome) {
        self.stub[kind as usize][outcome as usize].fetch_add(1, Relaxed);
    }

    pub(crate) fn package(&self, outcome: PackageOutcome) {
        self.package[outcome as usize].fetch_add(1, Relaxed);
    }

    pub(crate) fn presentation_admission(&self, outcome: PresentationAdmission) {
        self.presentation_admission[outcome as usize].fetch_add(1, Relaxed);
    }

    pub(crate) fn presentation_memo(&self, outcome: PresentationMemo) {
        self.presentation_memo[outcome as usize].fetch_add(1, Relaxed);
    }

    pub(crate) fn large_core_hit(&self) {
        self.large_core_hits.fetch_add(1, Relaxed);
    }

    fn take_counts(&self) -> Value {
        let package = |outcome: PackageOutcome| self.package[outcome as usize].swap(0, Relaxed);
        let mut lru = drain_grid(&self.lru, CacheKind::LABELS, Removal::LABELS);
        let hits = self.large_core_hits.swap(0, Relaxed);
        if hits != 0 {
            lru.entry(CacheKind::LargeDeclarations.name().to_owned())
                .or_insert_with(|| json!({}))["core_hit"] = json!(hits);
        }
        json!({
            "lookup": drain_grid(&self.lookup, DiskArtifact::LABELS,
                &["cache_hit", "producer_requested", "join"]),
            "wait": drain_grid(&self.wait, DiskArtifact::LABELS, WaitOutcome::LABELS),
            "flight": drain_grid(&self.flight, DiskArtifact::LABELS, FlightPhase::LABELS),
            "lru": lru,
            "stub": drain_grid(&self.stub, StubKind::LABELS, StubOutcome::LABELS),
            "package_verify": {
                "hit": package(PackageOutcome::VerifyHit),
                "miss": package(PackageOutcome::VerifyMiss),
            },
            "package_ready": package(PackageOutcome::Ready),
            "package_consumed": package(PackageOutcome::Consumed),
            "presentation": {
                "admission": drain_counts(&self.presentation_admission, PresentationAdmission::LABELS),
                "memo": drain_counts(&self.presentation_memo, PresentationMemo::LABELS),
            },
        })
    }
}

fn drain_counts(counters: &[AtomicU64], labels: &[&str]) -> serde_json::Map<String, Value> {
    counters
        .iter()
        .zip(labels)
        .filter_map(|(counter, label)| {
            let count = counter.swap(0, Relaxed);
            (count != 0).then(|| ((*label).to_owned(), json!(count)))
        })
        .collect()
}

fn drain_grid<const COLS: usize>(
    rows: &[[AtomicU64; COLS]],
    row_labels: &[&str],
    column_labels: &[&str],
) -> serde_json::Map<String, Value> {
    rows.iter()
        .zip(row_labels)
        .filter_map(|(row, label)| {
            let counts = drain_counts(row, column_labels);
            (!counts.is_empty()).then(|| ((*label).to_owned(), Value::Object(counts)))
        })
        .collect()
}

#[derive(Default)]
pub(super) struct CacheWindows {
    session: WindowSamples,
    elapsed: Duration,
}

impl CacheWindows {
    pub(super) fn entry(
        &mut self,
        summary: &CacheSummary,
        elapsed: Duration,
        shutdown: bool,
    ) -> Entry {
        let phase = if shutdown { "shutdown" } else { "window" };
        let window = std::mem::take(&mut *summary.samples.lock().unwrap());
        let mut fields = json!({
            "phase": phase,
            "window_start_ms": millis(self.elapsed),
            "window_end_ms": millis(elapsed),
            "counts": summary.take_counts(),
            "slow_flights": window.slow_flights.iter().map(SlowFlight::fields).collect::<Vec<_>>(),
            "rejections": window.rejections.iter().map(RejectionSample::fields).collect::<Vec<_>>(),
        });
        self.session.merge(window);
        if shutdown {
            fields["session_slow_flights"] = json!(
                self.session
                    .slow_flights
                    .iter()
                    .map(SlowFlight::fields)
                    .collect::<Vec<_>>()
            );
            fields["session_rejections"] = json!(
                self.session
                    .rejections
                    .iter()
                    .map(RejectionSample::fields)
                    .collect::<Vec<_>>()
            );
        }
        self.elapsed = elapsed;
        Entry {
            event: "cache_summary",
            ts_ms: millis(elapsed),
            fields,
        }
    }
}
