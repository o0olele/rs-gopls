//! Exact-revision locator flights shared by completion workers and document
//! jobs. Neither the LRU nor a completed locator owns the input bytes.
use super::*;
use crate::semantic::completion::exports::{Locator, ScanMetrics};
use crate::telemetry::{DiskLookup, LocatorStats};

#[cfg(test)]
mod tests;

const ENTRIES: usize = 32;
pub(super) const BYTES: usize = 16 * 1024 * 1024;
// No one file can displace more than half the locator budget on its own.
const ITEM_BYTES: usize = 8 * 1024 * 1024;

type Product = Option<Arc<Locator>>;

struct Producer {
    queued: Option<Instant>,
    result: Flight<Product>,
    // Taking the input is the claim. A queued job holds only a Weak, so
    // cancellation or inline takeover can free the source before dequeue.
    input: Mutex<Option<NavigationText>>,
    abandoned: AtomicBool,
}

struct Loading {
    producer: Arc<Producer>,
    subscribers: usize,
}

pub(super) struct LocatorCache {
    ready: Lru<DiskSourceRev, Arc<Locator>>,
    loading: HashMap<DiskSourceRev, Loading>,
    stats: LocatorStats,
}

impl Default for LocatorCache {
    fn default() -> Self {
        Self::new(ENTRIES, BYTES, ITEM_BYTES)
    }
}

impl LocatorCache {
    fn new(entry_limit: usize, byte_limit: usize, item_limit: usize) -> Self {
        assert!(entry_limit > 0 && item_limit <= byte_limit);
        Self {
            ready: Lru::new(entry_limit, byte_limit),
            loading: HashMap::new(),
            stats: LocatorStats {
                entry_limit,
                byte_limit,
                item_limit,
                ..Default::default()
            },
        }
    }

    fn report(&self) {
        if let Some(summary) = telemetry::cache_summary() {
            summary.locators(self.stats);
        } else if telemetry::verbose() {
            telemetry::event!("completion_locator_cache", {"stats":self.stats});
        }
    }

    fn admit(
        &mut self,
        rev: DiskSourceRev,
        locator: &Arc<Locator>,
        weight: usize,
    ) -> Retired<DiskSourceRev, Arc<Locator>> {
        if weight > self.stats.item_limit {
            self.stats.oversized_rejects += 1;
            let mut retired = Retired::empty();
            retired.record(Removal::OversizedReject, 1);
            return retired;
        }
        let before = self.ready.bytes();
        let retired = self
            .ready
            .insert_with_counts(rev, locator.clone(), weight, true);
        self.stats.entries = self.ready.len();
        self.stats.bytes = self.ready.bytes();
        self.stats.peak_bytes = self.stats.peak_bytes.max(self.stats.bytes);
        self.stats.evictions += retired.entries.len();
        // Bytes released from the LRU. An active request may still own an Arc.
        self.stats.retired_bytes += before + weight - self.stats.bytes;
        retired
    }
}

impl SharedDiskCache {
    /// Completion queues work so even the first subscriber can cancel. A
    /// documentation job already occupies a pool thread: it claims an unstarted
    /// flight inline instead of waiting for another slot in the same pool.
    pub(in crate::semantic) fn completion_locator(
        &self,
        text: &NavigationText,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Product> {
        self.locate(text, cancelled, None, || true)
    }

    pub(super) fn locate(
        &self,
        text: &NavigationText,
        cancelled: Option<&AtomicBool>,
        inline: Option<&mut Parser>,
        has_reader: impl Fn() -> bool,
    ) -> Result<Product> {
        let Some(ticket) = text.read_ticket.as_ref() else {
            return Ok(None);
        };
        let rev = ticket.source_revision();
        let started = telemetry::now();
        let token = cancelled.unwrap_or(&SHARED_LOAD);
        let (producer, slot, outcome) = loop {
            check_cancelled(token)?;
            let mut cache = self.locators.lock().unwrap();
            if let Some(locator) = cache.ready.get(&rev).cloned() {
                cache.stats.hits += 1;
                cache.report();
                drop(cache);
                trace::lookup(Artifact::CompletionLocator, DiskLookup::Hit, None);
                telemetry::event!("completion_locator", {
                    "phase":"shared_hit", "object":rev.object_hash(), "revision":telemetry::revision_hash(&rev),
                    "flight_id":locator.flight_id, "source_bytes":text.text.len(),
                });
                return Ok(Some(locator));
            }
            if let Some(load) = cache.loading.get_mut(&rev) {
                load.subscribers += 1;
                let producer = load.producer.clone();
                cache.stats.joins += 1;
                cache.report();
                break (producer, None, DiskLookup::Join);
            }
            let slot = if inline.is_some() {
                None
            } else {
                match self.queue_wake.try_reserve() {
                    Ok(slot) => Some(slot),
                    Err(pending) => {
                        drop(cache);
                        pending.wait_for_slot(Some(token))?;
                        continue;
                    }
                }
            };
            let producer = Arc::new(Producer {
                queued: telemetry::now(),
                result: Flight::traced(&self.wake.0, Artifact::CompletionLocator, &ticket.key),
                input: Mutex::new(Some(text.clone())),
                abandoned: AtomicBool::new(false),
            });
            cache.loading.insert(
                rev.clone(),
                Loading {
                    producer: producer.clone(),
                    subscribers: 1,
                },
            );
            cache.stats.producers += 1;
            cache.report();
            break (producer, slot, DiskLookup::Produce);
        };
        trace::lookup(Artifact::CompletionLocator, outcome, producer.result.trace);
        #[cfg(test)]
        if matches!(outcome, DiskLookup::Join) {
            self.test_event(&ticket.key, CacheEvent::LocatorJoin);
        }
        if let Some(parser) = inline {
            self.produce_locator(parser, &producer, &has_reader);
        } else if let Some(slot) = slot {
            let cache = self.clone();
            let task = Arc::downgrade(&producer);
            #[cfg(test)]
            self.test_event(&ticket.key, CacheEvent::LocatorQueued);
            if let Err(error) = slot.submit_traced(
                producer.result.trace,
                Box::new(move |parser| {
                    if let Some(task) = task.upgrade() {
                        cache.produce_locator(parser, &task, &|| true);
                    }
                }),
            ) && producer.input.lock().unwrap().take().is_some()
            {
                producer.result.finish(Err(error));
            }
        }

        // Publication belongs to the first successful, still interested
        // subscriber. Dropping the last waiter stops only this generation.
        let result = producer.result.wait(Some(token));
        let wait_ms = started.map(telemetry::elapsed);
        let mut cache = self.locators.lock().unwrap();
        let result = check_cancelled(token).and(result);
        let mut admission = "other_subscriber";
        let mut weight_bytes = None;
        let mut removed = None;
        let limit = cache.stats.item_limit;
        if let Some(load) = cache.loading.get_mut(&rev)
            && Arc::ptr_eq(&load.producer, &producer)
        {
            load.subscribers -= 1;
            let abandoned = token.load(Ordering::Acquire) || !has_reader();
            if !abandoned && let Ok(Some(locator)) = &result {
                cache.loading.remove(&rev);
                let weight = locator
                    .weight()
                    .saturating_add(size_of::<DiskSourceRev>())
                    .saturating_add(ticket.path_capacity())
                    .saturating_add(2 * size_of::<usize>());
                weight_bytes = Some(weight);
                admission = if weight > limit {
                    "oversized_reject"
                } else {
                    "admitted"
                };
                removed = Some(cache.admit(rev.clone(), locator, weight));
                cache.report();
            } else if load.subscribers == 0 {
                cache.loading.remove(&rev);
                if abandoned {
                    admission = "abandoned";
                    producer.abandoned.store(true, Ordering::Release);
                    cache.stats.abandoned += 1;
                } else {
                    admission = if result.is_err() {
                        "failed"
                    } else {
                        "unreliable_syntax"
                    };
                    cache.stats.failures += 1;
                }
                cache.report();
            }
        }
        drop(cache);
        if let Some(trace) = producer.result.trace {
            telemetry::event!("completion_locator", {
                "phase":"subscriber", "lookup":outcome.name(),
                "object":rev.object_hash(), "revision":telemetry::revision_hash(&rev),
                "flight_id":trace.id(), "producer_req_id":trace.producer_req_id(),
                "wait_ms":wait_ms, "cancelled":token.load(Ordering::Acquire),
                "admission":admission, "weight_bytes":weight_bytes, "limit_bytes":limit,
                "evicted":removed.as_ref().map_or(0, |r| r.entries.len()),
                "source_bytes":text.text.len(),
            });
        }
        if let Some(retired) = removed {
            if telemetry::enabled() {
                for (old, locator) in &retired.entries {
                    telemetry::event!("completion_locator", {
                        "phase":"evicted", "object":old.object_hash(),
                        "revision":telemetry::revision_hash(old), "flight_id":locator.flight_id,
                    });
                }
            }
            retired.report(CacheKind::CompletionLocators);
        }
        result
    }

    fn produce_locator(
        &self,
        parser: &mut Parser,
        producer: &Producer,
        has_reader: &dyn Fn() -> bool,
    ) {
        let Some(text) = producer.input.lock().unwrap().take() else {
            return;
        };
        let started = telemetry::now();
        let queue_ms = producer.queued.map(telemetry::elapsed);
        let mut metrics = ScanMetrics {
            flight_id: producer.result.trace.map(FlightTrace::id),
            ..Default::default()
        };
        // An inline producer is also a subscriber. Keep unwinding from
        // bypassing its normal unsubscribe and leaving a failed flight pinned.
        let result = catch_unwind(AssertUnwindSafe(|| {
            trace::measure(producer.result.trace, FlightPhase::Index, None, || {
                check_cancelled(&producer.abandoned)?;
                #[cfg(test)]
                self.test_event(
                    &text.read_ticket.as_ref().unwrap().key,
                    CacheEvent::LocatorBuild,
                );
                // A doc worker may have lost its last reader since dequeue.
                // A concurrent completion still owns its own subscription.
                if !has_reader() {
                    let rev = text.read_ticket.as_ref().unwrap().source_revision();
                    let mut cache = self.locators.lock().unwrap();
                    if !has_reader()
                        && cache.loading.get(&rev).is_some_and(|load| {
                            load.subscribers == 1 && std::ptr::eq(load.producer.as_ref(), producer)
                        })
                    {
                        cache.loading.remove(&rev);
                        cache.stats.abandoned += 1;
                        cache.report();
                        producer.abandoned.store(true, Ordering::Release);
                        return Ok(None);
                    }
                }
                check_cancelled(&producer.abandoned)?;
                let locator = Locator::scan_measured(
                    parser,
                    &text.text,
                    Some(&producer.abandoned),
                    &mut metrics,
                )?
                .map(Arc::new);
                check_cancelled(&producer.abandoned)?;
                #[cfg(test)]
                if let Some(locator) = &locator {
                    let key = &text.read_ticket.as_ref().unwrap().key;
                    let mut checks = self.checks.lock().unwrap();
                    *checks.locator_builds.entry(key.clone()).or_default() += 1;
                    if locator.has_imports() {
                        *checks.locator_imports.entry(key.clone()).or_default() += 1;
                    }
                    checks
                        .locator_refs
                        .insert(key.clone(), Arc::downgrade(locator));
                }
                Ok(locator)
            })
        }))
        .unwrap_or_else(|_| {
            parser.reset();
            let _ = parser.set_included_ranges(&[]);
            Err(anyhow::anyhow!("locator scan aborted"))
        });
        if let (Some(start), Some(trace), Some(ticket)) =
            (started, producer.result.trace, &text.read_ticket)
        {
            let production_ms = telemetry::elapsed(start);
            let rev = ticket.source_revision();
            telemetry::event!("completion_locator", {
                "phase":"production", "flight_id":trace.id(), "producer_req_id":trace.producer_req_id(),
                "object":rev.object_hash(), "revision":telemetry::revision_hash(&rev),
                "source_bytes":text.text.len(), "proof_bytes":metrics.proof_bytes,
                "proof_batches":metrics.proof_batches, "proof_omitted_count":metrics.proof_omitted_count,
                "queue_ms":queue_ms, "scan_ms":metrics.scan_ms, "verify_ms":metrics.verify_ms,
                "production_ms":production_ms, "total_ms":producer.queued.map(telemetry::elapsed),
                "cancelled":producer.abandoned.load(Ordering::Acquire), "ready":matches!(&result, Ok(Some(_))),
            });
        }
        drop(text);
        producer.result.finish(result);
    }

    #[cfg(test)]
    pub(in crate::semantic) fn locator_stats(&self) -> LocatorStats {
        self.locators.lock().unwrap().stats
    }

    #[cfg(test)]
    pub(in crate::semantic) fn set_locator_limits(
        &self,
        entries: usize,
        bytes: usize,
        item: usize,
    ) {
        let mut cache = self.locators.lock().unwrap();
        assert!(cache.loading.is_empty());
        let retired = std::mem::replace(&mut *cache, LocatorCache::new(entries, bytes, item));
        drop(cache);
        drop(retired);
    }

    #[cfg(test)]
    pub(in crate::semantic) fn locator_refs(&self, path: &Path) -> usize {
        self.checks
            .lock()
            .unwrap()
            .locator_refs
            .get(&path_key(path))
            .map_or(0, Weak::strong_count)
    }

    #[cfg(test)]
    pub(in crate::semantic) fn locator_imports(&self, path: &Path) -> usize {
        self.checks
            .lock()
            .unwrap()
            .locator_imports
            .get(&path_key(path))
            .copied()
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub(in crate::semantic) fn clear_locators(&self) {
        self.set_locator_limits(ENTRIES, BYTES, ITEM_BYTES);
    }
}
