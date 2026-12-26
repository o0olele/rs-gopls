use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use crate::{telemetry, workspace::path_key};

static NEXT_FLIGHT: AtomicU64 = AtomicU64::new(1);

pub(super) use telemetry::DiskArtifact as Artifact;
pub(super) use telemetry::{CacheKind, FlightPhase, Removal, WaitOutcome};

#[derive(Clone, Copy)]
pub(super) struct FlightTrace {
    id: u64,
    artifact: Artifact,
    operation: Operation,
    started: Option<Instant>,
    object: u64,
    producer: Option<telemetry::Context>,
}

#[derive(Clone, Copy)]
pub(super) enum Operation {
    Source,
    Validation,
}

impl Operation {
    const fn name(self) -> &'static str {
        match self {
            Self::Source => "source",
            Self::Validation => "validation",
        }
    }
}

impl FlightTrace {
    pub(super) fn new(artifact: Artifact, operation: Operation, path: &Path) -> Option<Self> {
        telemetry::enabled().then(|| Self {
            id: NEXT_FLIGHT.fetch_add(1, Ordering::Relaxed),
            artifact,
            operation,
            started: telemetry::cache_summary().map(|_| Instant::now()),
            object: telemetry::object_key(&path_key(path)),
            producer: telemetry::flight_context(),
        })
    }

    pub(super) fn id(self) -> u64 {
        self.id
    }

    pub(super) fn producer_req_id(self) -> Option<serde_json::Value> {
        self.producer.map(telemetry::Context::req_id)
    }

    pub(super) fn completed(self) {
        if let Some((started, summary)) = self.started.zip(telemetry::cache_summary()) {
            summary.completed(
                self.id,
                self.artifact,
                self.operation.name(),
                started.elapsed(),
                self.object,
                self.producer,
            );
        }
    }

    pub(super) fn presentation_admission(self, outcome: telemetry::PresentationAdmission) {
        if let Some(summary) = telemetry::cache_summary() {
            summary.presentation_admission(outcome);
        } else if telemetry::verbose() {
            telemetry::event!("presentation_admission", {
                "flight_id": self.id, "outcome": outcome.name(),
                "object": telemetry::object_hash(self.object),
            });
        }
    }

    pub(super) fn phase(
        self,
        phase: FlightPhase,
        duration_ms: f64,
        parse_mode: Option<&'static str>,
    ) {
        if let Some(summary) = telemetry::cache_summary() {
            summary.phase(self.artifact, phase, duration_ms);
        } else if telemetry::verbose() {
            telemetry::event!("shared_disk_flight", {
                "flight_id": self.id, "artifact": self.artifact.name(), "phase": phase.name(),
                "object": telemetry::object_hash(self.object),
                "operation": self.operation.name(),
                "duration_ms": duration_ms, "parse_mode": parse_mode,
            });
        }
    }

    pub(super) fn handoff(self, producer: Self) {
        if let Some(summary) = telemetry::cache_summary() {
            summary.phase(self.artifact, FlightPhase::Handoff, 0.0);
        } else if telemetry::verbose() {
            telemetry::event!("shared_disk_flight", {
                "flight_id": self.id, "artifact": self.artifact.name(), "phase": "handoff",
                "object": telemetry::object_hash(self.object),
                "operation": self.operation.name(),
                "producer_flight_id": producer.id,
            });
        }
    }

    pub(super) fn wait(self, start: Option<Instant>, outcome: WaitOutcome) {
        if matches!(self.artifact, Artifact::Declarations)
            && let Some(start) = start
        {
            telemetry::declaration_wait(self.id, self.object, self.producer, start, outcome);
        }
        if let Some(summary) = telemetry::cache_summary() {
            summary.wait(self.artifact, outcome);
        } else if let Some(start) = start {
            telemetry::event!("shared_disk_wait", {
                "flight_id": self.id, "artifact": self.artifact.name(),
                "object": telemetry::object_hash(self.object),
                "producer_req_id": self.producer.map(telemetry::Context::req_id),
                "operation": self.operation.name(),
                "wait_ms": telemetry::elapsed(start), "outcome": outcome.name(),
            });
        }
    }

    pub(super) fn report_stats(self, stats: telemetry::SharedDiskStats) {
        if !telemetry::verbose() || stats == telemetry::SharedDiskStats::default() {
            return;
        }
        let mut fields = serde_json::json!({
            "flight_id": self.id, "artifact": self.artifact.name(),
            "object": telemetry::object_hash(self.object),
            "operation": self.operation.name(), "phase": "cache_stats",
        });
        stats.add_fields(&mut fields);
        telemetry::emit("shared_disk_flight", fields);
    }
}

pub(super) fn measure<T>(
    trace: Option<FlightTrace>,
    phase: FlightPhase,
    parse_mode: Option<&'static str>,
    run: impl FnOnce() -> T,
) -> T {
    let start = trace.map(|_| Instant::now());
    let result = run();
    if let Some(trace) = trace {
        trace.phase(phase, start.map_or(0.0, telemetry::elapsed), parse_mode);
    }
    result
}

pub(super) fn verbose_now() -> Option<Instant> {
    telemetry::verbose().then(Instant::now)
}

pub(super) fn lookup(
    artifact: Artifact,
    outcome: telemetry::DiskLookup,
    trace: Option<FlightTrace>,
) {
    telemetry::disk_lookup(artifact, outcome);
    if matches!(artifact, Artifact::Declarations) {
        telemetry::declaration_lookup(outcome, trace.map(FlightTrace::id));
    }
    if let Some(trace) = trace
        && telemetry::verbose()
    {
        telemetry::event!("shared_disk_lookup", {
            "artifact": artifact.name(),
            "outcome": match outcome {
                telemetry::DiskLookup::Hit => "cache_hit",
                telemetry::DiskLookup::Produce => "producer_requested",
                telemetry::DiskLookup::Join => "join",
            },
            "flight_id": trace.id,
            "object": telemetry::object_hash(trace.object),
            "producer_req_id": trace.producer.map(telemetry::Context::req_id),
            "operation": trace.operation.name(),
        });
    }
}

impl Removal {
    pub(super) fn report(self, cache: CacheKind, count: usize) {
        if count == 0 {
            return;
        }
        if let Some(summary) = telemetry::cache_summary() {
            summary.removal(cache, self, count);
        } else if telemetry::verbose() {
            telemetry::event!("shared_disk_lru", {
                "cache": cache.name(), "reason": self.name(), "count": count,
            });
        }
    }
}

pub(super) fn oversized_package(
    cache: CacheKind,
    id: &str,
    file_count: usize,
    index_bytes: usize,
    proof_bytes: usize,
) {
    if let Some(summary) = telemetry::cache_summary() {
        let largest = if index_bytes >= proof_bytes {
            ("index_bytes", index_bytes)
        } else {
            ("key_or_proof_bytes", proof_bytes)
        };
        summary.reject(telemetry::Rejection {
            cache,
            object: telemetry::text_key(id),
            weight: index_bytes + proof_bytes,
            limit: super::PACKAGE_INDEX_ITEM_BYTES,
            size: telemetry::RejectionSize::FileCount(file_count),
            largest,
            flight_id: None,
        });
    } else if telemetry::verbose() {
        telemetry::event!("shared_disk_lru", {
            "cache": cache.name(), "reason": Removal::OversizedReject.name(), "count": 1,
            "package": telemetry::hash(id), "file_count": file_count,
            "weight_bytes": index_bytes + proof_bytes, "limit_bytes": super::PACKAGE_INDEX_ITEM_BYTES,
            "index_bytes": index_bytes, "key_or_proof_bytes": proof_bytes,
        });
    }
}

pub(in crate::semantic) struct Retired<K, V> {
    pub(super) entries: Vec<(K, V)>,
    pub(super) counts: [usize; 5],
}

impl<K, V> Retired<K, V> {
    const LRU_REASONS: [Removal; 5] = [
        Removal::Entries,
        Removal::Bytes,
        Removal::Both,
        Removal::OversizedReject,
        Removal::Replacement,
    ];

    pub(super) fn empty() -> Self {
        Self {
            entries: Vec::new(),
            counts: [0; 5],
        }
    }

    pub(super) fn report(self, cache: CacheKind) {
        if telemetry::enabled() {
            for (reason, count) in Self::LRU_REASONS.into_iter().zip(self.counts) {
                reason.report(cache, count);
            }
        }
        drop(self.entries);
    }

    pub(super) fn record(&mut self, reason: Removal, count: usize) {
        self.counts[reason as usize] += count;
    }

    pub(in crate::semantic) fn record_completion_cache_removals(
        &self,
        stats: &mut telemetry::CompletionCacheStats,
    ) {
        for (reason, count) in Self::LRU_REASONS.into_iter().zip(self.counts) {
            stats.record_removal(reason, count);
        }
    }
}
