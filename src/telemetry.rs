use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::hash::{BuildHasher, Hash, RandomState};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, LazyLock, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossbeam_channel::{Receiver, Sender, TrySendError, bounded, never, select_biased, tick};
use lsp_server::RequestId;
use serde::Serialize;
use serde_json::{Value, json};

use crate::go_environment::{EnvironmentOverrides, GoEnvironment};
use crate::semantic::diagnostics::{DiagnosticItem, DiagnosticProvenance, DiagnosticReport};

mod cache;
mod completion;
pub(crate) use cache::{
    CacheKind, CompletionDocPath, DeclarationWeights, FlightPhase, LocatorStats, PackageOutcome,
    PresentationAdmission, PresentationMemo, Rejection, RejectionSize, Removal, StubKind,
    StubOutcome, WaitOutcome,
};
use cache::{CachePhase, CacheSummary, CacheWindows};
pub(crate) use completion::{
    DeclarationOrigin, ExportRoute, declaration_load, declaration_lookup, declaration_scope,
    declaration_wait, export_route, fallback_file, flight_context, trace_export_fallback,
};

#[cfg(test)]
mod tests;

pub(crate) const FILE_ENV: &str = "RS_GOPLS_LOG_FILE";
pub(crate) const REDACT_ENV: &str = "RS_GOPLS_LOG_REDACT";
pub(crate) const VERBOSE_ENV: &str = "RS_GOPLS_LOG_VERBOSE";
const COMPLETION_PROFILE_ENV: &str = "RS_GOPLS_COMPLETION_PROFILE";
const EXPECTED_WEIGHT_BUDGET_MS: f64 = 20.0;
const EXPECTED_WEIGHT_BUDGET_MISSES: usize = 128;
const CAPACITY: usize = 4096;
const FLUSH_INTERVAL: Duration = Duration::from_millis(50);
static ENABLED: AtomicBool = AtomicBool::new(false);
static LOGGER: OnceLock<Logger> = OnceLock::new();
static SESSION_CLOCK: OnceLock<SessionClock> = OnceLock::new();
static HASH_KEY: LazyLock<RandomState> = LazyLock::new(RandomState::new);
static PATH_HASH_GENERATION: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static CONTEXT: Cell<Option<Context>> = const { Cell::new(None) };
    static SHARED_DISK_STATS: RefCell<Option<SharedDiskStats>> = const { RefCell::new(None) };
    static COMPLETION_STATS: RefCell<Option<CompletionStats>> = const { RefCell::new(None) };
    static PATH_HASHES: RefCell<PathHashes> = RefCell::default();
}

#[derive(Default, Serialize)]
pub(crate) struct CompletionStats {
    #[cfg(test)]
    #[serde(skip)]
    pub(crate) slice_parse: (usize, usize, f64),
    #[serde(flatten)]
    declarations: completion::DeclarationStats,
    #[serde(skip)]
    pub(crate) expected_weight: ExpectedWeightStats,
    metadata_recheck: MetadataRecheck,
    pub(crate) delivery_disk_reads: usize,
    pub(crate) declaration_read_reuses: usize,
    pub(crate) private_package_index_builds: usize,
    pub(crate) request_declarations: CompletionCacheStats,
    pub(crate) request_sources: CompletionCacheStats,
    shared_declarations: CompletionCacheStats,
    symbol_memo_positive_hits: usize,
    symbol_memo_negative_hits: usize,
    package_index_fallbacks: PackageIndexFallbacks,
    package_index_fallback_files: usize,
}

#[derive(Clone, Copy, Default, Serialize)]
pub(crate) struct ExpectedWeightStats {
    pub(crate) scoring_ms: f64,
    memo_key_ms: f64,
    memo_keys_built: usize,
    type_key_ms: f64,
    pub(crate) type_keys_built: usize,
    method_traversal_ms: f64,
    pub(crate) method_traversals: usize,
    signature_ms: f64,
    pub(crate) signatures_built: usize,
    pub(crate) unrelated_signatures_built: usize,
    single_result_ms: f64,
    pub(crate) single_results: usize,
    pub(crate) request_cache_hits: usize,
    pub(crate) shared_cache_hits: usize,
    pub(crate) type_key_cache_hits: usize,
    pub(crate) underlying_key_cache_hits: usize,
    pub(crate) signature_cache_hits: usize,
    pub(crate) full_scores: usize,
    pub(crate) expensive_misses: usize,
    pub(crate) budget_triggers: usize,
    #[serde(skip)]
    scoring_active: bool,
}

pub(crate) enum ExpectedWeightPhase {
    Scoring,
    MemoKey,
    TypeKey,
    MethodTraversal,
    Signature,
    UnrelatedSignature,
    SingleResult,
}

pub(crate) struct ExpectedWeightTimer(ExpectedWeightPhase, Option<Instant>);

#[derive(Clone, Copy, Default, Serialize)]
struct MetadataRecheck {
    elapsed_ms: f64,
    path_stats: usize,
    handle_probes: usize,
}

#[derive(Clone, Copy, Default, Serialize)]
pub(crate) struct CompletionCacheStats {
    pub(crate) hits: usize,
    pub(crate) entry_evictions: usize,
    pub(crate) byte_evictions: usize,
    pub(crate) oversized: usize,
    pub(crate) peak_entries: usize,
    pub(crate) peak_bytes: usize,
}

#[derive(Clone, Copy, Default, Serialize)]
struct PackageIndexFallbacks {
    disabled: usize,
    incompatible_source_mode: usize,
    missing_or_unverified: usize,
}

pub(crate) enum PackageIndexFallback {
    Disabled,
    IncompatibleSourceMode,
    MissingOrUnverified,
}

impl CompletionCacheStats {
    pub(crate) fn record_removal(&mut self, reason: Removal, count: usize) {
        match reason {
            Removal::Entries => self.entry_evictions += count,
            Removal::Bytes => self.byte_evictions += count,
            Removal::Both => {
                self.entry_evictions += count;
                self.byte_evictions += count;
            }
            Removal::OversizedReject => self.oversized += count,
            _ => {}
        }
    }

    pub(crate) fn record_peak(&mut self, entries: usize, bytes: usize) {
        self.peak_entries = self.peak_entries.max(entries);
        self.peak_bytes = self.peak_bytes.max(bytes);
    }

    fn merge(&mut self, other: Self) {
        self.hits += other.hits;
        self.entry_evictions += other.entry_evictions;
        self.byte_evictions += other.byte_evictions;
        self.oversized += other.oversized;
        self.record_peak(other.peak_entries, other.peak_bytes);
    }
}

impl CompletionStats {
    pub(crate) fn merge(&mut self, other: &Self) {
        #[cfg(test)]
        {
            self.slice_parse.0 += other.slice_parse.0;
            self.slice_parse.1 += other.slice_parse.1;
            self.slice_parse.2 += other.slice_parse.2;
        }
        self.declarations.merge(&other.declarations);
        self.expected_weight.merge(other.expected_weight);
        self.metadata_recheck.elapsed_ms += other.metadata_recheck.elapsed_ms;
        self.metadata_recheck.path_stats += other.metadata_recheck.path_stats;
        self.metadata_recheck.handle_probes += other.metadata_recheck.handle_probes;
        self.delivery_disk_reads += other.delivery_disk_reads;
        self.declaration_read_reuses += other.declaration_read_reuses;
        self.private_package_index_builds += other.private_package_index_builds;
        self.request_declarations.merge(other.request_declarations);
        self.request_sources.merge(other.request_sources);
        self.shared_declarations.merge(other.shared_declarations);
        self.symbol_memo_positive_hits += other.symbol_memo_positive_hits;
        self.symbol_memo_negative_hits += other.symbol_memo_negative_hits;
        self.package_index_fallbacks.disabled += other.package_index_fallbacks.disabled;
        self.package_index_fallbacks.incompatible_source_mode +=
            other.package_index_fallbacks.incompatible_source_mode;
        self.package_index_fallbacks.missing_or_unverified +=
            other.package_index_fallbacks.missing_or_unverified;
        self.package_index_fallback_files += other.package_index_fallback_files;
    }
}

impl ExpectedWeightStats {
    fn observe_budget(&mut self) {
        self.budget_triggers = usize::from(
            self.scoring_ms >= EXPECTED_WEIGHT_BUDGET_MS
                || self.expensive_misses >= EXPECTED_WEIGHT_BUDGET_MISSES,
        );
    }

    fn merge(&mut self, other: Self) {
        self.scoring_ms += other.scoring_ms;
        self.memo_key_ms += other.memo_key_ms;
        self.memo_keys_built += other.memo_keys_built;
        self.type_key_ms += other.type_key_ms;
        self.type_keys_built += other.type_keys_built;
        self.method_traversal_ms += other.method_traversal_ms;
        self.method_traversals += other.method_traversals;
        self.signature_ms += other.signature_ms;
        self.signatures_built += other.signatures_built;
        self.unrelated_signatures_built += other.unrelated_signatures_built;
        self.single_result_ms += other.single_result_ms;
        self.single_results += other.single_results;
        self.request_cache_hits += other.request_cache_hits;
        self.shared_cache_hits += other.shared_cache_hits;
        self.type_key_cache_hits += other.type_key_cache_hits;
        self.underlying_key_cache_hits += other.underlying_key_cache_hits;
        self.signature_cache_hits += other.signature_cache_hits;
        self.full_scores += other.full_scores;
        self.expensive_misses += other.expensive_misses;
        self.observe_budget();
    }
}

struct CompletionStatsGuard(Option<CompletionStats>);

impl Drop for CompletionStatsGuard {
    fn drop(&mut self) {
        COMPLETION_STATS.replace(self.0.take());
    }
}

pub(crate) fn capture_completion_stats<T>(run: impl FnOnce() -> T) -> (T, CompletionStats) {
    let _guard = CompletionStatsGuard(COMPLETION_STATS.replace(Some(CompletionStats::default())));
    let result = run();
    let mut stats = COMPLETION_STATS.replace(None).unwrap_or_default();
    stats.expected_weight.observe_budget();
    (result, stats)
}

pub(crate) fn completion_stats_active() -> bool {
    COMPLETION_STATS.with_borrow(Option::is_some)
}

pub(crate) fn completion_stats(update: impl FnOnce(&mut CompletionStats)) {
    COMPLETION_STATS.with_borrow_mut(|stats| {
        if let Some(stats) = stats {
            update(stats);
        }
    });
}

pub(crate) fn expected_weight_stats(update: impl FnOnce(&mut ExpectedWeightStats)) {
    completion_stats(|stats| update(&mut stats.expected_weight));
}

pub(crate) fn expected_weight_phase(phase: ExpectedWeightPhase) -> ExpectedWeightTimer {
    let active = if matches!(phase, ExpectedWeightPhase::Scoring) {
        let mut active = false;
        // A candidate can score a function and its single result, or resolve and
        // score an inferred variable. Measure enclosing scoring work only once.
        expected_weight_stats(|stats| {
            active = !std::mem::replace(&mut stats.scoring_active, true);
        });
        active
    } else {
        completion_stats_active()
    };
    ExpectedWeightTimer(phase, active.then(Instant::now))
}

impl Drop for ExpectedWeightTimer {
    fn drop(&mut self) {
        let Some(started) = self.1 else {
            return;
        };
        let duration = elapsed(started);
        expected_weight_stats(|stats| match self.0 {
            ExpectedWeightPhase::Scoring => {
                stats.scoring_active = false;
                stats.scoring_ms += duration;
            }
            ExpectedWeightPhase::MemoKey => {
                stats.memo_key_ms += duration;
                stats.memo_keys_built += 1;
            }
            ExpectedWeightPhase::TypeKey => {
                stats.type_key_ms += duration;
                stats.type_keys_built += 1;
            }
            ExpectedWeightPhase::MethodTraversal => {
                stats.method_traversal_ms += duration;
                stats.method_traversals += 1;
            }
            ExpectedWeightPhase::Signature | ExpectedWeightPhase::UnrelatedSignature => {
                stats.signature_ms += duration;
                stats.signatures_built += 1;
                stats.unrelated_signatures_built +=
                    usize::from(matches!(self.0, ExpectedWeightPhase::UnrelatedSignature));
            }
            ExpectedWeightPhase::SingleResult => {
                stats.single_result_ms += duration;
                stats.single_results += 1;
            }
        });
    }
}

pub(crate) fn metadata_path_stat<T>(run: impl FnOnce() -> T) -> T {
    metadata_probe(run, |counts| counts.path_stats += 1)
}

pub(crate) fn metadata_handle_probe<T>(run: impl FnOnce() -> T) -> T {
    metadata_probe(run, |counts| counts.handle_probes += 1)
}

fn metadata_probe<T>(run: impl FnOnce() -> T, record: impl FnOnce(&mut MetadataRecheck)) -> T {
    let started = completion_stats_active().then(Instant::now);
    let result = run();
    if let Some(started) = started {
        let elapsed_ms = elapsed(started);
        completion_stats(|stats| {
            record(&mut stats.metadata_recheck);
            stats.metadata_recheck.elapsed_ms += elapsed_ms;
        });
    }
    result
}

pub(crate) fn completion_shared_declarations(update: impl FnOnce(&mut CompletionCacheStats)) {
    completion_stats(|stats| update(&mut stats.shared_declarations));
}

pub(crate) fn completion_symbol_memo_hit(positive: bool) {
    completion_stats(|stats| {
        if positive {
            stats.symbol_memo_positive_hits += 1;
        } else {
            stats.symbol_memo_negative_hits += 1;
        }
    });
}

pub(crate) fn completion_package_index_fallback(reason: PackageIndexFallback) {
    completion_stats(|stats| {
        let counts = &mut stats.package_index_fallbacks;
        match reason {
            PackageIndexFallback::Disabled => counts.disabled += 1,
            PackageIndexFallback::IncompatibleSourceMode => counts.incompatible_source_mode += 1,
            PackageIndexFallback::MissingOrUnverified => counts.missing_or_unverified += 1,
        }
    });
}

pub(crate) fn verified_export_names() {
    completion_stats(|stats| stats.declarations.export_name_hits += 1);
}

#[derive(Clone, Copy)]
pub(crate) enum DiskArtifact {
    Text,
    Declarations,
    FullAst,
    Presentation,
    CompletionDoc,
    CompletionLocator,
}

impl DiskArtifact {
    const LABELS: &'static [&'static str] = &[
        "text",
        "declarations",
        "full_ast",
        "presentation",
        "completion_doc",
        "completion_locator",
    ];

    pub(crate) const fn name(self) -> &'static str {
        Self::LABELS[self as usize]
    }
}

#[derive(Clone, Copy)]
pub(crate) enum DiskLookup {
    Hit,
    Produce,
    Join,
}

impl DiskLookup {
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Hit => "cache_hits",
            Self::Produce => "producer_requested",
            Self::Join => "joins",
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq)]
pub(crate) struct SharedDiskStats {
    completion_docs: [u64; CompletionDocPath::LABELS.len()],
    lookups: [[u64; 3]; DiskArtifact::LABELS.len()],
    presentation_memo: [u64; PresentationMemo::LABELS.len()],
    mutex_acquired: u64,
    mutex_wait: Duration,
    try_lock_busy: u64,
}

impl SharedDiskStats {
    pub(crate) fn merge(&mut self, other: Self) {
        for (count, increment) in self.completion_docs.iter_mut().zip(other.completion_docs) {
            *count += increment;
        }
        for (counts, other) in self.lookups.iter_mut().zip(other.lookups) {
            for (count, increment) in counts.iter_mut().zip(other) {
                *count += increment;
            }
        }
        for (count, increment) in self
            .presentation_memo
            .iter_mut()
            .zip(other.presentation_memo)
        {
            *count += increment;
        }
        self.mutex_acquired += other.mutex_acquired;
        self.mutex_wait += other.mutex_wait;
        self.try_lock_busy += other.try_lock_busy;
    }

    pub(crate) fn add_fields(self, fields: &mut Value) {
        if self == Self::default() {
            return;
        }
        let mut summary = json!({
            "mutex_acquired": self.mutex_acquired,
            "mutex_wait_ms": millis(self.mutex_wait),
            "try_lock_busy": self.try_lock_busy,
        });
        for kind in [DiskLookup::Hit, DiskLookup::Produce, DiskLookup::Join] {
            let mut total = 0;
            for artifact in [
                DiskArtifact::Text,
                DiskArtifact::Declarations,
                DiskArtifact::FullAst,
                DiskArtifact::Presentation,
                DiskArtifact::CompletionDoc,
                DiskArtifact::CompletionLocator,
            ] {
                let count = self.lookups[artifact as usize][kind as usize];
                if count > 0 {
                    summary["artifacts"][artifact.name()][kind.name()] = json!(count);
                    total += count;
                }
            }
            summary[kind.name()] = json!(total);
        }
        for outcome in [
            PresentationMemo::Hit,
            PresentationMemo::Miss,
            PresentationMemo::Eviction,
            PresentationMemo::Bypass,
        ] {
            let count = self.presentation_memo[outcome as usize];
            if count != 0 {
                summary["presentation_memo"][outcome.name()] = json!(count);
            }
        }
        for path in [
            CompletionDocPath::TargetSyntax,
            CompletionDocPath::DiskPresentation,
            CompletionDocPath::TargetHit,
            CompletionDocPath::TargetBuild,
            CompletionDocPath::RecoverySkipped,
        ] {
            let count = self.completion_docs[path as usize];
            if count != 0 {
                summary["completion_docs"][path.name()] = json!(count);
            }
        }
        fields["shared_disk"] = summary;
    }
}

#[inline]
fn update_shared_disk_stats(update: impl FnOnce(&mut SharedDiskStats)) {
    SHARED_DISK_STATS.with_borrow_mut(|stats| {
        if let Some(active) = stats {
            update(active);
        }
    });
}

pub(crate) fn disk_lookup(artifact: DiskArtifact, outcome: DiskLookup) {
    if disk_stats_enabled() {
        update_shared_disk_stats(|stats| stats.lookups[artifact as usize][outcome as usize] += 1);
        if let Some(summary) = cache_summary() {
            summary.lookup(artifact, outcome);
        }
    }
    if matches!(
        (artifact, outcome),
        (DiskArtifact::Declarations, DiskLookup::Hit)
    ) {
        completion_shared_declarations(|stats| stats.hits += 1);
    }
}

#[inline]
pub(crate) fn disk_stats_enabled() -> bool {
    #[cfg(test)]
    if SHARED_DISK_STATS.with_borrow(Option::is_some) {
        return true;
    }
    enabled()
}

#[cfg(test)]
pub(crate) fn capture_shared_disk_stats<T>(run: impl FnOnce() -> T) -> (T, SharedDiskStats) {
    struct Restore(Option<SharedDiskStats>);
    impl Drop for Restore {
        fn drop(&mut self) {
            SHARED_DISK_STATS.replace(self.0.take());
        }
    }
    let _restore = Restore(SHARED_DISK_STATS.replace(Some(SharedDiskStats::default())));
    let result = run();
    (result, take_shared_disk_stats())
}

pub(crate) fn completion_doc(path: CompletionDocPath) {
    if disk_stats_enabled() {
        update_shared_disk_stats(|stats| stats.completion_docs[path as usize] += 1);
    }
}

pub(crate) fn presentation_memo(outcome: PresentationMemo) {
    if enabled() {
        update_shared_disk_stats(|stats| stats.presentation_memo[outcome as usize] += 1);
        if let Some(summary) = cache_summary() {
            summary.presentation_memo(outcome);
        }
    }
}

pub(crate) fn disk_mutex(wait: Option<Duration>) {
    update_shared_disk_stats(|stats| match wait {
        Some(wait) => {
            stats.mutex_acquired += 1;
            stats.mutex_wait += wait;
        }
        None => stats.try_lock_busy += 1,
    });
}

pub(crate) fn take_shared_disk_stats() -> SharedDiskStats {
    SHARED_DISK_STATS
        .with_borrow_mut(|stats| stats.as_mut().map(std::mem::take).unwrap_or_default())
}

pub(crate) fn merge_shared_disk_stats(stats: SharedDiskStats) {
    update_shared_disk_stats(|active| active.merge(stats));
}

#[derive(Clone, Copy)]
enum RedactedRequestId {
    Number(i64),
    Hash(u64),
}

impl RedactedRequestId {
    fn new(id: &RequestId) -> Self {
        match json!(id) {
            Value::String(id) => Self::Hash(HASH_KEY.hash_one(("text", id.as_str()))),
            id => Self::Number(id.as_i64().expect("numeric JSON-RPC request ID")),
        }
    }

    fn field(self) -> Value {
        match self {
            Self::Number(id) => json!(id),
            Self::Hash(id) => json!(format!("h:{id:016x}")),
        }
    }
}

pub(super) fn request_id(id: &RequestId) -> Value {
    RedactedRequestId::new(id).field()
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Context {
    declaration_origin: Option<DeclarationOrigin>,
    request: Option<RedactedRequestId>,
    job_seq: Option<u64>,
    diagnostic: Option<DiagnosticProvenance>,
}

impl Context {
    pub(crate) fn request(id: &RequestId) -> Self {
        Self {
            request: Some(RedactedRequestId::new(id)),
            ..Self::default()
        }
    }

    pub(crate) fn with_job_seq(mut self, job_seq: u64) -> Self {
        self.job_seq = Some(job_seq);
        self
    }

    pub(crate) fn diagnostic(attempt: DiagnosticProvenance) -> Self {
        Self {
            diagnostic: Some(attempt),
            ..Self::default()
        }
    }

    pub(super) fn req_id(self) -> Value {
        self.request.map_or(Value::Null, RedactedRequestId::field)
    }

    fn add_fields(self, fields: &mut serde_json::Map<String, Value>) {
        if let Some(origin) = self.declaration_origin {
            fields
                .entry("declaration_origin")
                .or_insert_with(|| json!(origin));
        }
        if let Some(request) = self.request {
            fields.entry("req_id").or_insert_with(|| request.field());
        }
        if let Some(job_seq) = self.job_seq {
            fields.entry("job_seq").or_insert_with(|| json!(job_seq));
        }
        if let Some(attempt) = self.diagnostic {
            fields.entry("job").or_insert_with(|| json!(attempt.job));
            fields.entry("run").or_insert_with(|| json!(attempt.run));
            fields
                .entry("stage")
                .or_insert_with(|| json!(attempt.stage.as_str()));
            fields.entry("lane").or_insert_with(|| json!(attempt.lane));
        }
    }
}

#[inline]
pub(crate) fn context() -> Option<Context> {
    enabled().then(|| CONTEXT.get()).flatten()
}

pub(super) struct ContextGuard {
    context: Option<Context>,
    stats: Option<SharedDiskStats>,
}

impl Drop for ContextGuard {
    fn drop(&mut self) {
        let stats = SHARED_DISK_STATS.replace(self.stats).unwrap_or_default();
        if stats != SharedDiskStats::default() {
            let mut fields = json!({});
            stats.add_fields(&mut fields);
            emit("shared_disk_summary", fields);
        }
        CONTEXT.set(self.context);
    }
}

pub(super) fn enter_context(context: Option<Context>) -> Option<ContextGuard> {
    enabled().then(|| ContextGuard {
        context: CONTEXT.replace(context),
        stats: SHARED_DISK_STATS.replace(Some(SharedDiskStats::default())),
    })
}

#[inline]
pub(crate) fn with_context<T>(context: Option<Context>, run: impl FnOnce() -> T) -> T {
    let _guard = enter_context(context);
    run()
}

struct SessionClock {
    origin: Instant,
    started_at_unix_ms: u64,
}

impl SessionClock {
    fn capture() -> Self {
        Self {
            origin: Instant::now(),
            started_at_unix_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
        }
    }
}

struct Entry {
    event: &'static str,
    ts_ms: f64,
    fields: Value,
}

struct Logger {
    events: Sender<Entry>,
    snapshots: Sender<Sender<()>>,
    stop: Sender<()>,
    finished: Receiver<()>,
    dropped: Arc<AtomicU64>,
    summary: Option<Arc<CacheSummary>>,
    origin: Instant,
    source: &'static str,
}

#[inline]
pub(crate) fn enabled() -> bool {
    ENABLED.load(Relaxed)
}

#[inline]
pub(crate) fn verbose() -> bool {
    enabled() && LOGGER.get().is_some_and(|logger| logger.summary.is_none())
}

#[inline]
pub(crate) fn cache_summary() -> Option<&'static CacheSummary> {
    if enabled() {
        LOGGER.get()?.summary.as_deref()
    } else {
        None
    }
}

macro_rules! event {
    ($name:expr, $fields:tt) => {
        if $crate::telemetry::enabled() {
            $crate::telemetry::emit($name, serde_json::json!($fields));
        }
    };
}
pub(crate) use event;

pub(crate) fn stub_event(
    kind: StubKind,
    outcome: StubOutcome,
    key: &Path,
    error: Option<io::ErrorKind>,
) {
    if let Some(summary) = cache_summary() {
        summary.stub(kind, outcome);
    } else if verbose() {
        let mut fields = json!({
            "outcome": outcome.name(), "kind": kind.name(), "document": path_key(key),
        });
        if let Some(error) = error {
            fields["error_kind"] = json!(format!("{error:?}"));
        }
        emit("stub_cache", fields);
    }
}

pub(super) struct Session;

impl Session {
    pub(super) fn start() -> Self {
        SESSION_CLOCK.get_or_init(SessionClock::capture);
        let verbose = process_verbose();
        if let Some(file) = std::env::var_os(FILE_ENV).filter(|path| !path.is_empty()) {
            start(file.into(), "process_env", verbose);
        } else if let Some(file) =
            std::env::var_os(COMPLETION_PROFILE_ENV).filter(|path| !path.is_empty())
        {
            start(file.into(), "completion_profile_env", verbose);
        }
        Self
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(logger) = LOGGER.get() {
            ENABLED.store(false, Relaxed);
            logger.stop_writer(Duration::from_millis(250));
        }
    }
}

pub(super) fn start_options(overrides: &mut EnvironmentOverrides) {
    let file = overrides.remove(FILE_ENV);
    overrides.remove(REDACT_ENV);
    let verbose = overrides.remove(VERBOSE_ENV);
    if !enabled()
        && let Some(file) = file.filter(|value| !value.is_empty())
    {
        let verbose = process_verbose() || verbose.is_some_and(|value| value == "1");
        start(file.into(), "initialization_options", verbose);
    }
}

fn process_verbose() -> bool {
    std::env::var_os(VERBOSE_ENV).is_some_and(|value| value == "1")
}

fn start(file: PathBuf, source: &'static str, verbose: bool) {
    let clock = SESSION_CLOCK.get_or_init(SessionClock::capture);
    match Logger::spawn(file, clock.origin, source, CAPACITY, verbose) {
        Ok(logger) => {
            logger.send(
                "session_start",
                json!({
                    "pid": std::process::id(),
                    "version": env!("CARGO_PKG_VERSION"),
                    "started_at_unix_ms": clock.started_at_unix_ms,
                    "source": source,
                    "redact": true,
                    "git_sha": option_env!("RS_GOPLS_BUILD_GIT_SHA").filter(|sha| !sha.is_empty()),
                    "profile": env!("RS_GOPLS_BUILD_PROFILE"),
                    "mode": if verbose { "verbose" } else { "default" },
                }),
            );
            if LOGGER.set(logger).is_ok() {
                ENABLED.store(true, Relaxed);
            }
        }
        Err(error) => report_writer_error(&error),
    }
}

pub(super) fn session_config(roots: &[PathBuf], environment: &GoEnvironment) {
    if !enabled() {
        return;
    }
    let logger = LOGGER.get().unwrap();
    let module = environment
        .get("GO111MODULE")
        .and_then(|mode| mode.to_str());
    let module = match module {
        Some(mode @ ("on" | "off" | "auto" | "")) => mode,
        Some(_) => "unknown",
        None => "",
    };
    let gopath_segments = environment
        .get("GOPATH")
        .into_iter()
        .flat_map(std::env::split_paths)
        .filter(|path| !path.as_os_str().is_empty())
        .count();
    logger.send(
        "session_config",
        json!({
            "workspace_folders": roots.len(),
            "go111module": module,
            "gopath_segments": gopath_segments,
            "source": logger.source,
        }),
    );
}

pub(crate) fn emit(event: &'static str, mut fields: Value) {
    if enabled()
        && let Some(logger) = LOGGER.get()
    {
        if let (Some(context), Value::Object(fields)) = (CONTEXT.get(), &mut fields) {
            context.add_fields(fields);
        }
        logger.send(event, fields);
    }
}

pub(crate) fn now() -> Option<Instant> {
    enabled().then(Instant::now)
}

pub(crate) fn elapsed(start: Instant) -> f64 {
    millis(start.elapsed())
}

pub(crate) fn timestamp(at: Instant) -> Option<f64> {
    enabled().then(|| millis(at.saturating_duration_since(LOGGER.get().unwrap().origin)))
}

pub(super) fn millis(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

#[derive(Default)]
struct PathHashes {
    generation: u64,
    entries: HashMap<PathBuf, String>,
}

pub(super) fn invalidate_path_hashes() {
    if enabled() {
        PATH_HASH_GENERATION.fetch_add(1, Relaxed);
    }
}

pub(crate) fn path(path: &Path) -> String {
    PATH_HASHES.with_borrow_mut(|cache| {
        let generation = PATH_HASH_GENERATION.load(Relaxed);
        if cache.generation != generation {
            cache.generation = generation;
            cache.entries.clear();
        }
        if let Some(hash) = cache.entries.get(path) {
            return hash.clone();
        }
        const PATHS: usize = 256;
        if cache.entries.len() == PATHS {
            cache.entries.clear();
        }
        let hash = canonical_path_hash(path);
        cache.entries.insert(path.to_owned(), hash.clone());
        hash
    })
}

fn canonical_path_hash(path: &Path) -> String {
    let canonical = path.canonicalize().unwrap_or_else(|_| {
        // A watcher deletion or unsaved document can have a canonical parent only.
        if let Some((parent, name)) = path.parent().zip(path.file_name())
            && let Ok(parent) = parent.canonicalize()
        {
            return parent.join(name);
        }
        std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
    });
    path_key(&crate::workspace::path_key(&canonical))
}

pub(crate) fn path_key(key: &Path) -> String {
    digest(("path", key))
}

pub(crate) fn object_key(key: &Path) -> u64 {
    HASH_KEY.hash_one(("path", key))
}

pub(crate) fn revision_hash(revision: &impl Hash) -> String {
    digest(("revision", revision))
}

pub(crate) fn text_key(value: &str) -> u64 {
    HASH_KEY.hash_one(("text", value))
}

pub(super) fn hash(value: &str) -> String {
    digest(("text", value))
}

fn digest(value: impl Hash) -> String {
    object_hash(HASH_KEY.hash_one(value))
}

pub(crate) fn object_hash(object: u64) -> String {
    format!("h:{object:016x}")
}

pub(crate) fn diagnostic_codes(items: &[DiagnosticItem]) -> Value {
    let mut counts = std::collections::BTreeMap::new();
    for item in items {
        *counts.entry(item.code.as_str()).or_insert(0u32) += 1;
    }
    json!(counts)
}

pub(crate) fn diagnostic_report_fields(
    report: &DiagnosticReport,
    job: Option<u64>,
    lane: Option<&'static str>,
) -> Value {
    json!({
        "document": path(&report.snapshot.path_key),
        "job": job,
        "doc_version": report.snapshot.version,
        "stage": report.diagnostic_stage.as_str(),
        "context_completeness": report.context_completeness.as_str(),
        "lane": lane,
        "result_id": hash(&report.result_id),
        "diagnostic_codes": diagnostic_codes(&report.items),
    })
}

pub(crate) struct LoopOp {
    op: &'static str,
    threshold_ms: f64,
    start: Instant,
}

pub(crate) fn loop_start(op: &'static str, threshold_ms: f64) -> Option<LoopOp> {
    let start = now()?;
    emit("loop_op_start", json!({ "op": op }));
    Some(LoopOp {
        op,
        threshold_ms,
        start,
    })
}

impl Drop for LoopOp {
    fn drop(&mut self) {
        let duration_ms = elapsed(self.start);
        if duration_ms >= self.threshold_ms {
            emit(
                "loop_long_op",
                json!({ "op": self.op, "duration_ms": duration_ms }),
            );
        }
    }
}

pub(super) fn shutdown_snapshot() {
    if let Some(logger) = LOGGER.get().filter(|_| enabled()) {
        logger.snapshot(Duration::from_millis(250));
    }
}

impl Logger {
    // The writer signals after its final flush. Never join a thread blocked
    // in filesystem I/O on the protocol exit path.
    fn stop_writer(&self, timeout: Duration) {
        let _ = self.stop.try_send(());
        let _ = self.finished.recv_timeout(timeout);
    }

    // Use a separate control channel: a full event queue must not drop the barrier.
    fn snapshot(&self, timeout: Duration) -> bool {
        if self.summary.is_none() {
            return false;
        }
        let (ack, flushed) = bounded(1);
        self.snapshots.try_send(ack).is_ok() && flushed.recv_timeout(timeout).is_ok()
    }

    fn spawn(
        file: PathBuf,
        origin: Instant,
        source: &'static str,
        capacity: usize,
        verbose: bool,
    ) -> io::Result<Self> {
        let (events, receiver) = bounded(capacity);
        let (snapshots, barriers) = bounded(1);
        let (stop, stopped) = bounded(1);
        let dropped = Arc::new(AtomicU64::new(0));
        let writer_dropped = dropped.clone();
        let summary = (!verbose).then(|| Arc::new(CacheSummary::default()));
        let writer_summary = summary.clone();
        let (done, finished) = bounded(1);
        thread::Builder::new()
            .name("go-diagnostic-log".into())
            .spawn(move || {
                if let Err(error) = write_log(
                    &file,
                    receiver,
                    barriers,
                    stopped,
                    &writer_dropped,
                    origin,
                    writer_summary.as_deref(),
                    cache::WINDOW,
                ) {
                    report_writer_error(&error);
                }
                let _ = done.try_send(());
            })?;
        Ok(Self {
            events,
            snapshots,
            stop,
            finished,
            dropped,
            summary,
            origin,
            source,
        })
    }

    fn send(&self, event: &'static str, fields: Value) {
        let entry = Entry {
            event,
            ts_ms: elapsed(self.origin),
            fields,
        };
        if matches!(self.events.try_send(entry), Err(TrySendError::Full(_))) {
            self.dropped.fetch_add(1, Relaxed);
        }
    }
}

fn report_writer_error(error: &io::Error) {
    eprintln!("rs-gopls: diagnostic log unavailable ({})", error.kind());
}

fn write_log(
    file: &Path,
    events: Receiver<Entry>,
    snapshots: Receiver<Sender<()>>,
    stopped: Receiver<()>,
    dropped: &AtomicU64,
    origin: Instant,
    summary: Option<&CacheSummary>,
    window: Duration,
) -> io::Result<()> {
    if let Some(parent) = file
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)?;
    }
    let file = OpenOptions::new().create(true).append(true).open(file)?;
    let mut output = BufWriter::with_capacity(64 * 1024, file);
    let mut last_ts = 0.0;
    let mut reported_drops = 0;
    let mut last_flush = Instant::now();
    let windows = if summary.is_some() {
        tick(window)
    } else {
        never()
    };
    let mut cache_windows = CacheWindows::default();
    loop {
        let entry = select_biased! {
            recv(stopped) -> _ => break,
            recv(snapshots) -> ack => {
                let Ok(ack) = ack else { break };
                // Bound the drain even when other workers are still sending.
                for entry in events.try_iter().take(events.len()) {
                    write_entry(&mut output, entry, &mut last_ts)?;
                }
                if let Some(summary) = summary {
                    let entry = cache_windows.entry(summary, origin.elapsed(), CachePhase::ShutdownRequest);
                    write_entry(&mut output, entry, &mut last_ts)?;
                }
                write_drops(&mut output, dropped, origin, &mut last_ts, &mut reported_drops)?;
                output.flush()?;
                let _ = ack.try_send(());
                last_flush = Instant::now();
                continue;
            },
            recv(windows) -> _ => {
                let entry = cache_windows.entry(summary.unwrap(), origin.elapsed(), CachePhase::Window);
                write_entry(&mut output, entry, &mut last_ts)?;
                write_drops(&mut output, dropped, origin, &mut last_ts, &mut reported_drops)?;
                output.flush()?;
                last_flush = Instant::now();
                continue;
            },
            recv(events) -> entry => match entry {
                Ok(entry) => entry,
                Err(_) => break,
            },
        };
        let flush = write_entry(&mut output, entry, &mut last_ts)?;
        if flush || events.is_empty() || last_flush.elapsed() >= FLUSH_INTERVAL {
            write_drops(
                &mut output,
                dropped,
                origin,
                &mut last_ts,
                &mut reported_drops,
            )?;
            output.flush()?;
            last_flush = Instant::now();
        }
    }
    while let Ok(entry) = events.try_recv() {
        write_entry(&mut output, entry, &mut last_ts)?;
    }
    write_drops(
        &mut output,
        dropped,
        origin,
        &mut last_ts,
        &mut reported_drops,
    )?;
    if let Some(summary) = summary {
        let entry = cache_windows.entry(summary, origin.elapsed(), CachePhase::Shutdown);
        write_entry(&mut output, entry, &mut last_ts)?;
    }
    output.flush()
}

fn write_drops(
    output: &mut impl Write,
    dropped: &AtomicU64,
    origin: Instant,
    last_ts: &mut f64,
    reported: &mut u64,
) -> io::Result<()> {
    let total = dropped.load(Relaxed);
    if total != *reported {
        write_entry(
            output,
            Entry {
                event: "log_dropped",
                ts_ms: elapsed(origin),
                fields: json!({ "dropped": total, "since_last": total - *reported }),
            },
            last_ts,
        )?;
        *reported = total;
    }
    Ok(())
}

fn write_entry(output: &mut impl Write, entry: Entry, last_ts: &mut f64) -> io::Result<bool> {
    let Entry {
        event,
        ts_ms,
        mut fields,
    } = entry;
    let flush = event.ends_with("_start")
        || event == "workspace_load_cmd"
            && fields.get("phase").and_then(Value::as_str) == Some("cmd_start");
    *last_ts = last_ts.max(ts_ms);
    fields["event"] = json!(event);
    fields["ts_ms"] = json!(*last_ts);
    serde_json::to_writer(&mut *output, &fields)?;
    output.write_all(b"\n")?;
    Ok(flush)
}
