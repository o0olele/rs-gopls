//! Attribution lives only for the active completion capture. A lookup can touch
//! the request cache, enter the disk loader, or actually start a producer.
use std::collections::{BTreeMap, HashSet};

use super::*;

#[derive(Clone, Copy, Default, Eq, PartialEq, Ord, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DeclarationOrigin {
    AutoImportUnknownNames,
    AutoImportCandidate,
    ExistingImport,
    CandidateSemantics,
    TypeOrSymbol,
    #[default]
    Other,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ExportRoute {
    GraphSlice,
    SdkSlice,
    PriorFallback,
    GroupBatch,
    Overlay,
    CachedIndex,
    SmallFile,
    UnverifiedText,
    UnreliableSyntax,
    InheritedConst,
    MissingName,
    PackageMismatch,
    ComplexType,
    MethodSet,
    Inference,
}

pub(crate) fn export_route(route: ExportRoute) {
    completion_stats(|stats| {
        *stats.declarations.export_routes.entry(route).or_default() += 1;
    });
}

#[derive(Default, Serialize)]
struct Loads {
    requests: usize,
    disk_loads: usize,
    disk_ms: f64,
    producers: usize,
    joins: usize,
}

#[derive(Default, Serialize)]
pub(super) struct DeclarationStats {
    #[serde(skip)]
    active: (DeclarationOrigin, bool),
    #[serde(skip)]
    last_lookup: Option<(DiskLookup, Option<u64>)>,
    #[serde(skip)]
    fallback_files: HashSet<u64>,
    package_index_fallback_unique_files: usize,
    package_index_fallback_loads: usize,
    package_index_fallback_producers: usize,
    // Verified name summaries only. P2 export records must be counted separately.
    pub(super) export_name_hits: usize,
    declaration_loads: BTreeMap<DeclarationOrigin, Loads>,
    export_routes: BTreeMap<ExportRoute, usize>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    export_fallback_reasons: BTreeMap<&'static str, usize>,
    slow_declaration_waits: Vec<Value>,
}

const MAX_WAITS: usize = 16;

impl DeclarationStats {
    pub(super) fn merge(&mut self, other: &Self) {
        self.fallback_files.extend(&other.fallback_files);
        self.package_index_fallback_unique_files = self.fallback_files.len();
        self.package_index_fallback_loads += other.package_index_fallback_loads;
        self.package_index_fallback_producers += other.package_index_fallback_producers;
        self.export_name_hits += other.export_name_hits;
        for (&route, count) in &other.export_routes {
            *self.export_routes.entry(route).or_default() += count;
        }
        for (&reason, count) in &other.export_fallback_reasons {
            *self.export_fallback_reasons.entry(reason).or_default() += count;
        }
        for (&origin, counts) in &other.declaration_loads {
            let total = self.declaration_loads.entry(origin).or_default();
            total.requests += counts.requests;
            total.disk_loads += counts.disk_loads;
            total.disk_ms += counts.disk_ms;
            total.producers += counts.producers;
            total.joins += counts.joins;
        }
        self.slow_declaration_waits.extend(
            other
                .slow_declaration_waits
                .iter()
                .take(MAX_WAITS - self.slow_declaration_waits.len())
                .cloned(),
        );
    }
}

pub(crate) struct DeclarationScope((DeclarationOrigin, bool));

impl Drop for DeclarationScope {
    fn drop(&mut self) {
        completion_stats(|stats| stats.declarations.active = self.0);
    }
}

pub(crate) fn declaration_scope(
    origin: DeclarationOrigin,
    fallback: bool,
) -> Option<DeclarationScope> {
    COMPLETION_STATS.with_borrow_mut(|stats| {
        let stats = &mut stats.as_mut()?.declarations;
        stats.declaration_loads.entry(origin).or_default().requests += 1;
        Some(DeclarationScope(std::mem::replace(
            &mut stats.active,
            (origin, fallback),
        )))
    })
}

pub(crate) fn flight_context() -> Option<Context> {
    let mut context = context()?;
    context.declaration_origin = COMPLETION_STATS
        .with_borrow(|stats| stats.as_ref().map(|s| s.declarations.active.0))
        .or(context.declaration_origin);
    Some(context)
}

pub(crate) fn fallback_file(path: &Path) {
    completion_stats(|stats| {
        stats.package_index_fallback_files += 1;
        let files = &mut stats.declarations.fallback_files;
        files.insert(object_key(&crate::workspace::path_key(path)));
        stats.declarations.package_index_fallback_unique_files = files.len();
    });
}

pub(crate) fn declaration_load(start: Instant) {
    completion_stats(|stats| {
        let stats = &mut stats.declarations;
        let (origin, fallback) = stats.active;
        let counts = stats.declaration_loads.entry(origin).or_default();
        counts.disk_loads += 1;
        counts.disk_ms += elapsed(start);
        stats.package_index_fallback_loads += usize::from(fallback);
    });
}

pub(crate) fn declaration_lookup(outcome: DiskLookup, flight: Option<u64>) {
    completion_stats(|stats| {
        let stats = &mut stats.declarations;
        stats.last_lookup = Some((outcome, flight));
        let (origin, fallback) = stats.active;
        match outcome {
            DiskLookup::Hit => {}
            DiskLookup::Produce => {
                stats.declaration_loads.entry(origin).or_default().producers += 1;
                stats.package_index_fallback_producers += usize::from(fallback);
            }
            DiskLookup::Join => stats.declaration_loads.entry(origin).or_default().joins += 1,
        }
    });
}

// This synchronous call only acquires the full index for the selected file.
// A ready request projection can bypass the shared flight machinery entirely.
pub(crate) fn trace_export_fallback<T>(
    key: &Path,
    revision: &impl Hash,
    route: ExportRoute,
    detail: Option<(&'static str, &'static str)>,
    load: impl FnOnce() -> anyhow::Result<Option<T>>,
) -> anyhow::Result<Option<T>> {
    if let Some((_, reason)) = detail {
        completion_stats(|s| {
            *s.declarations
                .export_fallback_reasons
                .entry(reason)
                .or_default() += 1
        });
    }
    if !enabled() {
        return load();
    }
    completion_stats(|s| s.declarations.last_lookup = None);
    let started = Instant::now();
    let result = load();
    let duration = elapsed(started);
    let lookup = COMPLETION_STATS.with_borrow(|s| s.as_ref()?.declarations.last_lookup);
    let outcome = match (&result, lookup) {
        (_, Some((kind, _))) => kind.name(),
        (Ok(Some(_)), None) => "index_reuse",
        (Ok(None), None) => "unavailable",
        (Err(_), None) => "interrupted",
    };
    event!("completion_export_fallback", {
        "object": path_key(key), "revision": revision_hash(revision), "route": route,
        "candidate_kind": detail.map(|d| d.0), "reason": detail.map(|d| d.1),
        "declaration_lookup": outcome, "flight_id": lookup.and_then(|(_, f)| f),
        "full_index_ms": duration, "ready": matches!(&result, Ok(Some(_))),
    });
    result
}

pub(crate) fn declaration_wait(
    id: u64,
    object: u64,
    producer: Option<Context>,
    start: Instant,
    outcome: WaitOutcome,
) {
    let duration = start.elapsed();
    if duration < Duration::from_millis(20) {
        return;
    }
    completion_stats(|stats| {
        let stats = &mut stats.declarations;
        if stats.slow_declaration_waits.len() < MAX_WAITS {
            stats.slow_declaration_waits.push(json!({
                "origin": stats.active.0, "flight_id": id, "object": object_hash(object),
                "producer_req_id": producer.map(Context::req_id), "wait_ms": millis(duration),
                "outcome": outcome.name(),
            }));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_visits_loads_and_joins_are_distinct_across_replays() {
        let mut combined = CompletionStats::default();
        let file = Path::new("private-folder/probe.go");
        let origin = DeclarationOrigin::TypeOrSymbol;
        for _ in 0..2 {
            let (_, attempt) = capture_completion_stats(|| {
                fallback_file(file);
                fallback_file(file);
                fallback_file(Path::new("filtered.go"));
                let _outer = declaration_scope(DeclarationOrigin::AutoImportCandidate, false);
                {
                    let _inner = declaration_scope(origin, true);
                    declaration_load(Instant::now());
                    declaration_lookup(DiskLookup::Join, Some(1099));
                    declaration_wait(
                        1099,
                        object_key(file),
                        Some(Context::request(&109.into())),
                        Instant::now() - Duration::from_millis(25),
                        WaitOutcome::Ready,
                    );
                }
                declaration_load(Instant::now());
                declaration_lookup(DiskLookup::Produce, None);
                verified_export_names();
            });
            combined.merge(&attempt);
        }
        let row = json!(combined);
        assert_eq!(row["package_index_fallback_files"], 6);
        assert_eq!(row["package_index_fallback_unique_files"], 2);
        assert_eq!(row["package_index_fallback_loads"], 2);
        assert_eq!(row["package_index_fallback_producers"], 0);
        assert_eq!(row["export_name_hits"], 2);
        let sources = &row["declaration_loads"];
        assert_eq!(sources["type_or_symbol"]["joins"], 2);
        assert_eq!(sources["auto_import_candidate"]["producers"], 2);
        let wait = &row["slow_declaration_waits"][0];
        assert_eq!(wait["flight_id"], 1099);
        assert_eq!(wait["producer_req_id"], 109);
        assert_eq!(wait["object"], object_hash(object_key(file)));
        assert_eq!(wait["origin"], "type_or_symbol");
        assert!(!row.to_string().contains("private-folder"));
    }
}
