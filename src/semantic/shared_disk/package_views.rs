use super::persistent::{Digest, read_package_stub};
use super::*;
use crate::semantic::package_index::PackageLookup;
use crate::semantic::resolver::is_predeclared_type;
use crate::symbols::{SymbolKind, TypeRef, TypeRefKind};
use telemetry::PackageOutcome;

#[derive(Clone, Eq, Hash, PartialEq)]
pub(in crate::semantic) struct LivePackageKey {
    pub(in crate::semantic) graph: u64,
    pub(in crate::semantic) id: String,
}

pub(in crate::semantic) struct PackageViewFile {
    pub(in crate::semantic) key: PathBuf,
    pub(in crate::semantic) overlay: Option<(u64, u64)>,
    pub(in crate::semantic) disk: Option<(FileObservation, u64)>,
    pub(in crate::semantic) fingerprint: u64,
}

pub(in crate::semantic) struct LivePackageView {
    key: LivePackageKey,
    directory: PathBuf,
    files: Arc<[PackageViewFile]>,
    index: Arc<PackageDeclIndex>,
    pub(super) valid: AtomicBool,
    pub(super) persistent: OnceLock<(Digest, Digest)>,
    loaded_from_record: bool,
    load_timing: Option<(Option<Instant>, AtomicBool)>,
}

impl LivePackageView {
    fn new(
        key: LivePackageKey,
        directory: PathBuf,
        files: Arc<[PackageViewFile]>,
        index: Arc<PackageDeclIndex>,
    ) -> Self {
        Self {
            key,
            directory,
            files,
            index,
            valid: AtomicBool::new(true),
            persistent: OnceLock::new(),
            loaded_from_record: false,
            load_timing: None,
        }
    }

    fn index(self: &Arc<Self>, memo: Option<&QueryReadMemo>) -> Option<Arc<PackageDeclIndex>> {
        if !self.current(self.key.graph) {
            return None;
        }
        if let Some(memo) = memo {
            memo.package_views
                .borrow_mut()
                .entry(self.key.clone())
                .or_insert_with(|| {
                    if let Some((loaded, reported)) = &self.load_timing
                        && !reported.swap(true, Ordering::Relaxed)
                    {
                        if let Some(summary) = telemetry::cache_summary() {
                            summary.package(PackageOutcome::Consumed);
                        } else if let Some(loaded) = loaded {
                            telemetry::event!("stub_cache_package_consumed", {
                                "document": telemetry::path_key(&self.directory),
                                "ready_to_consume_ms": telemetry::elapsed(*loaded),
                            });
                        }
                    }
                    self.clone()
                });
        }
        Some(self.index.clone())
    }

    pub(super) fn current(&self, graph: u64) -> bool {
        self.key.graph == graph && self.valid.load(Ordering::Acquire)
    }

    pub(super) fn contains(&self, key: &Path) -> bool {
        self.files.iter().any(|file| file.key == key)
    }
}

pub(in crate::semantic) enum PackageViewStart {
    Ready(Arc<PackageDeclIndex>),
    Vacant(u64),
    Deferred(SharedLoadPending),
    Unavailable,
}

type Views = Vec<Weak<LivePackageView>>;

struct BuildingPackageView {
    flight: Arc<Flight<()>>,
    files: Arc<[PackageViewFile]>,
}

struct CapturedPackageView {
    index: Arc<PackageDeclIndex>,
    files: Vec<PackageViewFile>,
}

pub(super) struct PackageViews {
    epoch: u64,
    cached: Lru<LivePackageKey, Arc<LivePackageView>>,
    captured: Lru<LivePackageKey, Arc<CapturedPackageView>>,
    building: HashMap<LivePackageKey, BuildingPackageView>,
    unavailable: Lru<LivePackageKey, u64>,
    persistent_checked: Lru<LivePackageKey, u64>,
    paths: HashMap<PathBuf, Views>,
    directories: HashMap<PathBuf, Views>,
    contents: HashMap<u64, Views>,
}

impl Default for PackageViews {
    fn default() -> Self {
        Self {
            epoch: 0,
            cached: Lru::new(256, PACKAGE_INDEX_BYTES),
            captured: Lru::new(64, PACKAGE_INDEX_BYTES / 2),
            building: HashMap::new(),
            unavailable: Lru::new(256, 512 * 1024),
            persistent_checked: Lru::new(256, 512 * 1024),
            paths: HashMap::new(),
            directories: HashMap::new(),
            contents: HashMap::new(),
        }
    }
}

impl PackageViews {
    fn revoke(&mut self, views: Views) {
        for view in views.iter().filter_map(Weak::upgrade) {
            view.valid.store(false, Ordering::Release);
            if self
                .cached
                .peek(&view.key)
                .is_some_and(|current| Arc::ptr_eq(current, &view))
                && let Some(removed) = self.cached.remove(&view.key)
            {
                self.prune(&removed);
            }
        }
    }

    fn prune(&mut self, view: &Arc<LivePackageView>) {
        fn prune_key<K: Eq + Hash, Q: Eq + Hash + ?Sized>(
            map: &mut HashMap<K, Views>,
            key: &Q,
            target: &Weak<LivePackageView>,
            retained: bool,
        ) where
            K: std::borrow::Borrow<Q>,
        {
            if let Some(views) = map.get_mut(key) {
                views.retain(|view| view.strong_count() > 0 && (retained || !view.ptr_eq(target)));
                if views.is_empty() {
                    map.remove(key);
                }
            }
        }

        // An evicted view can still be a dependency of an outstanding query.
        // Keep its reverse links until that query releases it or it is revoked.
        let target = Arc::downgrade(view);
        let retained = Arc::strong_count(view) > 1 && view.valid.load(Ordering::Acquire);
        prune_key(&mut self.directories, &view.directory, &target, retained);
        for file in view.files.iter() {
            prune_key(&mut self.paths, &file.key, &target, retained);
            prune_key(&mut self.contents, &file.fingerprint, &target, retained);
        }
    }

    fn insert(&mut self, view: Arc<LivePackageView>, weight: usize) {
        let weak = Arc::downgrade(&view);
        self.directories
            .entry(view.directory.clone())
            .or_default()
            .push(weak.clone());
        for file in view.files.iter() {
            self.paths
                .entry(file.key.clone())
                .or_default()
                .push(weak.clone());
            self.contents
                .entry(file.fingerprint)
                .or_default()
                .push(weak.clone());
        }
        let retired = self.cached.insert(view.key.clone(), view, weight);
        for view in &retired.values {
            self.prune(view);
        }
        retired.report(CacheKind::LivePackageIndexes);
    }
}

impl SharedDiskCache {
    #[cfg(test)]
    pub(in crate::semantic) fn package_index_weights(
        &self,
        key: &LivePackageKey,
        index: &Arc<PackageDeclIndex>,
    ) -> (Option<usize>, Option<usize>) {
        let exact = self
            .package_indexes
            .lock()
            .unwrap()
            .entries
            .values()
            .find_map(|(_, bytes, entry)| Arc::ptr_eq(entry, index).then_some(*bytes));
        let live = self
            .package_views
            .lock()
            .unwrap()
            .cached
            .entries
            .get(key)
            .and_then(|(_, bytes, view)| Arc::ptr_eq(&view.index, index).then_some(*bytes));
        (exact, live)
    }

    pub(in crate::semantic) fn package_view_epoch(&self) -> Option<u64> {
        Some(self.package_views.try_lock().ok()?.epoch)
    }

    pub(in crate::semantic) fn validated_package_index(
        &self,
        key: &LivePackageKey,
        validate: impl FnOnce(&[PathBuf], &[PackageViewFile]) -> bool,
    ) -> Option<Arc<PackageDeclIndex>> {
        let view = self.package_views.lock().ok()?.cached.get(key)?.clone();
        if view.current(key.graph) && validate(&view.index.files, &view.files) {
            return view.index(None);
        }
        None
    }

    pub(in crate::semantic) fn validated_captured_package_index(
        &self,
        key: &LivePackageKey,
        validate: impl FnOnce(&[PathBuf], &[PackageViewFile]) -> bool,
    ) -> Option<Arc<PackageDeclIndex>> {
        // Captured views can describe earlier disk bytes still pinned by
        // postings. Only a reader with matching proofs may use them.
        let view = self.package_views.lock().ok()?.captured.get(key)?.clone();
        validate(&view.index.files, &view.files).then(|| view.index.clone())
    }

    pub(in crate::semantic) fn remember_captured_package_index(
        &self,
        epoch: u64,
        key: LivePackageKey,
        files: Vec<PackageViewFile>,
        index: Arc<PackageDeclIndex>,
    ) {
        let bytes = index.cache_weight()
            + size_of::<CapturedPackageView>()
            + key.id.capacity()
            + files.capacity() * size_of::<PackageViewFile>()
            + files.iter().map(|file| file.key.capacity()).sum::<usize>();
        if bytes > PACKAGE_INDEX_ITEM_BYTES {
            return;
        }
        let mut views = self.package_views.lock().unwrap();
        if epoch == views.epoch {
            views.captured.insert_untracked(
                key,
                Arc::new(CapturedPackageView { index, files }),
                bytes,
            );
        }
    }

    pub(in crate::semantic) fn has_fresh_package_type_locations(
        &self,
        key: &LivePackageKey,
        memo: &QueryReadMemo,
    ) -> bool {
        memo.pending_type_locations.borrow().contains(key)
            && memo
                .package_views
                .borrow()
                .get(key)
                .is_some_and(|view| view.loaded_from_record && view.current(key.graph))
    }

    pub(in crate::semantic) fn live_package_index(
        &self,
        key: &LivePackageKey,
        memo: Option<&QueryReadMemo>,
    ) -> Option<Arc<PackageDeclIndex>> {
        if let Some(memo) = memo {
            if let Some(view) = memo.package_views.borrow().get(key) {
                return view.index(None);
            }
        }
        let view = self.package_views.try_lock().ok()?.cached.get(key)?.clone();
        view.index(memo)
    }

    pub(in crate::semantic) fn package_view_start(&self, key: &LivePackageKey) -> PackageViewStart {
        let mut views = self.package_views.lock().unwrap();
        if let Some(view) = views.cached.get(key) {
            return PackageViewStart::Ready(view.index.clone());
        }
        if let Some(build) = views.building.get(key) {
            return PackageViewStart::Deferred(SharedLoadPending::new(
                build.flight.finished.clone(),
            ));
        }
        if views.unavailable.peek(key) == Some(&views.epoch) {
            return PackageViewStart::Unavailable;
        }
        PackageViewStart::Vacant(views.epoch)
    }

    pub(in crate::semantic) fn publish_package_view(
        &self,
        epoch: u64,
        key: LivePackageKey,
        directory: PathBuf,
        files: Arc<[PackageViewFile]>,
        index: Arc<PackageDeclIndex>,
        stub_key: Option<Digest>,
    ) -> Option<Arc<LivePackageView>> {
        let view =
            self.install_package_view(epoch, LivePackageView::new(key, directory, files, index))?;
        if let Some(locator) = stub_key {
            self.enqueue_package_stub(locator, &view, &view.index, &view.files);
        }
        Some(view)
    }

    fn install_package_view(
        &self,
        epoch: u64,
        view: LivePackageView,
    ) -> Option<Arc<LivePackageView>> {
        let index_bytes = view.index.cache_weight();
        let proof_bytes = size_of::<LivePackageView>()
            + 2 * view.key.id.capacity()
            + view.directory.capacity()
            + view.files.len() * size_of::<PackageViewFile>()
            + view
                .files
                .iter()
                .map(|file| file.key.capacity())
                .sum::<usize>();
        let mut views = self.package_views.lock().unwrap();
        if views.epoch != epoch || views.cached.peek(&view.key).is_some() {
            return None;
        }
        let weight = index_bytes + proof_bytes;
        if weight > PACKAGE_INDEX_ITEM_BYTES {
            let file_count = view.files.len();
            views.reject(view.key.clone(), epoch);
            drop(views);
            trace::oversized_package(
                CacheKind::LivePackageIndexes,
                &view.key.id,
                file_count,
                index_bytes,
                proof_bytes,
            );
            return None;
        }
        let view = Arc::new(view);
        views.insert(view.clone(), weight);
        Some(view)
    }

    pub(in crate::semantic) fn build_package_view(
        &self,
        epoch: u64,
        key: LivePackageKey,
        directory: PathBuf,
        files: Vec<PackageDeclFile>,
        revisions: Vec<PackageViewFile>,
        exact_key: PackageDeclKey,
        package_name: String,
        stub_key: Option<Digest>,
    ) -> Result<Option<Arc<PackageDeclIndex>>> {
        let revisions: Arc<[PackageViewFile]> = revisions.into();
        let (flight, slot) = {
            let mut views = self.package_views.lock().unwrap();
            if let Some(view) = views.cached.get(&key) {
                return Ok(Some(view.index.clone()));
            }
            if views.epoch != epoch {
                return Ok(None);
            }
            if let Some(build) = views.building.get(&key) {
                return Err(SharedLoadPending::new(build.flight.finished.clone()).into());
            }
            let slot = self.queue_wake.try_reserve()?;
            let flight = Arc::new(Flight::new(Some(self.wake.0.clone())));
            views.building.insert(
                key.clone(),
                BuildingPackageView {
                    flight: flight.clone(),
                    files: revisions.clone(),
                },
            );
            (flight, slot)
        };
        let pending = SharedLoadPending::new(flight.finished.clone());
        let cache = self.clone();
        let abort = AbortOnDrop(Some({
            let cache = self.clone();
            let key = key.clone();
            let flight = flight.clone();
            move || cache.finish_package_view(&key, &flight)
        }));
        slot.submit_traced(
            None,
            Box::new(move |_| {
                let mut abort = abort;
                if let Ok(Some(index)) =
                    cache.package_index(exact_key, &files, &package_name, true, &SHARED_LOAD)
                    && files.iter().zip(revisions.iter()).all(|(file, revision)| {
                        revision.disk.is_none_or(|(observation, _)| {
                            FileObservation::read(&file.path).ok() == Some(observation)
                        })
                    })
                {
                    let stub_key = stub_key.filter(|_| index.current_type_sites(&files));
                    cache.publish_package_view(
                        epoch,
                        key.clone(),
                        directory,
                        revisions,
                        index,
                        stub_key,
                    );
                } else {
                    cache
                        .package_views
                        .lock()
                        .unwrap()
                        .reject(key.clone(), epoch);
                }
                cache.finish_package_view(&key, &flight);
                abort.0.take();
            }),
        )?;
        Err(pending.into())
    }

    pub(in crate::semantic) fn try_persistent_package_view(
        &self,
        key: &LivePackageKey,
        locator: Digest,
        directory: &Path,
        paths: &[PathBuf],
        memo: &QueryReadMemo,
        lookup: Option<PackageLookup<&str>>,
        builtin: Option<PathBuf>,
    ) -> Result<Option<Arc<PackageDeclIndex>>> {
        if !self.stub_active() || paths.is_empty() {
            return Ok(None);
        }
        let (epoch, flight, slot) = {
            let mut views = self.package_views.lock().unwrap();
            if let Some(view) = views.cached.get(key).cloned() {
                drop(views);
                return Ok(view.index(Some(memo)));
            }
            if views.persistent_checked.peek(key) == Some(&views.epoch) {
                return Ok(None);
            }
            if let Some(build) = views.building.get(key) {
                return Err(SharedLoadPending::new(build.flight.finished.clone()).into());
            }
            let slot = self.queue_wake.try_reserve()?;
            let flight = Arc::new(Flight::new(Some(self.wake.0.clone())));
            views.building.insert(
                key.clone(),
                BuildingPackageView {
                    flight: flight.clone(),
                    files: Arc::from([]),
                },
            );
            (views.epoch, flight, slot)
        };
        let pending = SharedLoadPending::new(flight.finished.clone());
        let key = key.clone();
        let directory = directory.to_owned();
        let paths = paths.to_owned();
        let cache = self.clone();
        if matches!(lookup, Some(PackageLookup::TypeLocation(_))) {
            memo.pending_type_locations.borrow_mut().insert(key.clone());
        }
        let lookup = lookup.map(PackageLookup::into_owned);
        let context = telemetry::context();
        let enqueued = trace::verbose_now();
        let abort = AbortOnDrop(Some({
            let cache = cache.clone();
            let key = key.clone();
            let flight = flight.clone();
            move || cache.finish_package_view(&key, &flight)
        }));
        slot.submit_traced(
            None,
            Box::new(move |_| {
                telemetry::with_context(context, || {
                    let mut abort = abort;
                    let started = trace::verbose_now();
                    let record = read_package_stub(&cache, locator, &directory, &paths);
                    let prefetch = trace::verbose_now();
                    if let Some((_, index, _)) = &record
                        && let Some(lookup) = lookup
                    {
                        cache.prefetch_package_candidate(index, lookup, builtin.as_deref());
                    }
                    let publish = trace::verbose_now();
                    if let Some((files, index, revision)) = record {
                        let mut view = LivePackageView::new(key.clone(), directory, files, index);
                        view.persistent = OnceLock::from((locator, revision));
                        view.loaded_from_record = true;
                        view.load_timing =
                            telemetry::enabled().then(|| (publish, AtomicBool::new(false)));
                        cache.install_package_view(epoch, view);
                    }
                    {
                        let mut views = cache.package_views.lock().unwrap();
                        if views.epoch == epoch {
                            views
                                .persistent_checked
                                .insert(key.clone(), epoch, key.id.capacity());
                        }
                    }
                    if let Some(summary) = telemetry::cache_summary() {
                        summary.package(PackageOutcome::Ready);
                    } else if let Some((((enqueued, started), prefetch), publish)) =
                        enqueued.zip(started).zip(prefetch).zip(publish)
                    {
                        telemetry::event!("stub_cache_package_ready", {
                            "queue_ms": telemetry::millis(started.duration_since(enqueued)),
                            "prefetch_ms": telemetry::millis(publish.duration_since(prefetch)),
                            "publish_ms": telemetry::elapsed(publish),
                        });
                    }
                    cache.finish_package_view(&key, &flight);
                    abort.0.take();
                });
            }),
        )?;
        Err(pending.into())
    }

    fn prefetch_package_candidate(
        &self,
        index: &PackageDeclIndex,
        lookup: PackageLookup<String>,
        builtin: Option<&Path>,
    ) {
        let lookup = match &lookup {
            PackageLookup::Symbol(name, receiver) => {
                PackageLookup::Symbol(name.as_str(), receiver.as_deref())
            }
            PackageLookup::Type(name) => PackageLookup::Type(name.as_str()),
            PackageLookup::TypeLocation(name) => {
                if index.type_location(name).is_some() {
                    return;
                }
                PackageLookup::Symbol(name.as_str(), None)
            }
            PackageLookup::Receiver(name) => PackageLookup::Receiver(name.as_str()),
        };
        let candidate = index.candidates(lookup).first().copied();
        let loaded = candidate.and_then(|ordinal| {
            self.load_file_stub(&index.files[ordinal as usize], None)
                .ok()
                .flatten()
        });
        let (Some(builtin), PackageLookup::Symbol(name, receiver)) = (builtin, lookup) else {
            return;
        };
        let unshadowed = |name: &str| {
            is_predeclared_type(name)
                && index
                    .candidates(PackageLookup::Symbol(name, None))
                    .is_empty()
        };
        let is_builtin = |ty: &TypeRef| {
            matches!(&ty.kind, TypeRefKind::Named(named)
                if named.qualifier.is_none() && named.arguments.is_empty() && unshadowed(&named.name))
        };
        let needs_builtin = if let Some(loaded) = &loaded {
            let symbols = &loaded.declarations.index.symbols;
            let symbol = match receiver {
                Some(receiver) => symbols.member(receiver, name),
                None => symbols.declaration(name),
            };
            match symbol.map(|symbol| &symbol.kind) {
                Some(SymbolKind::Value(Some(ty))) => is_builtin(ty),
                Some(SymbolKind::Function(signature)) if signature.type_parameters.is_empty() => {
                    signature.results.iter().flatten().any(is_builtin)
                }
                _ => false,
            }
        } else {
            candidate.is_none() && receiver.is_none() && unshadowed(name)
        };
        if needs_builtin {
            // The resolver still checks shadowing and overlays before using this stub.
            let _ = self.load_file_stub(builtin, None);
        }
    }

    pub(super) fn revoke_persistent_package_content(&self, fingerprint: u64) {
        let mut views = self.package_views.lock().unwrap();
        if views.contents.contains_key(&fingerprint)
            || views.building.values().any(|build| build.files.is_empty())
        {
            views.epoch += 1;
        }
        if let Some(affected) = views.contents.get(&fingerprint).cloned() {
            for view in affected.iter().filter_map(Weak::upgrade) {
                view.valid.store(false, Ordering::Release);
                if let Some(&(key, revision)) = view.persistent.get() {
                    super::persistent::invalidate_package_stub(key, revision);
                }
            }
            views.revoke(affected);
        }
    }

    fn finish_package_view(&self, key: &LivePackageKey, flight: &Arc<Flight<()>>) {
        let mut views = self.package_views.lock().unwrap();
        if views
            .building
            .get(key)
            .is_some_and(|current| Arc::ptr_eq(&current.flight, flight))
        {
            views.building.remove(key);
        }
        flight.finish(Ok(()));
    }

    pub(in crate::semantic) fn clear_package_views(&self) {
        let mut views = self.package_views.lock().unwrap();
        for view in views
            .directories
            .values()
            .flatten()
            .filter_map(Weak::upgrade)
        {
            view.valid.store(false, Ordering::Release);
        }
        let epoch = views.epoch + 1;
        *views = PackageViews {
            epoch,
            ..PackageViews::default()
        };
    }

    pub(in crate::semantic) fn invalidate_package_path(&self, key: &Path, directory: bool) {
        let mut views = self.package_views.lock().unwrap();
        views.epoch += 1;
        if let Some(affected) = views.paths.remove(key) {
            views.revoke(affected);
        }
        if directory
            && let Some(dir) = key.parent()
            && let Some(affected) = views.directories.remove(dir)
        {
            views.revoke(affected);
        }
    }

    pub(super) fn observe_package_revision(
        &self,
        key: &Path,
        revision: Option<(FileObservation, u64)>,
    ) {
        let mut views = self.package_views.lock().unwrap();
        let different = |files: &[PackageViewFile]| {
            files
                .iter()
                .any(|file| file.key == key && file.overlay.is_none() && file.disk != revision)
        };
        let affected = views
            .paths
            .get(key)
            .into_iter()
            .flatten()
            .filter(|view| view.upgrade().is_some_and(|view| different(&view.files)))
            .cloned()
            .collect::<Vec<_>>();
        if !affected.is_empty() || views.building.values().any(|build| different(&build.files)) {
            views.epoch += 1;
            views.revoke(affected);
        }
    }

    pub(super) fn invalidate_package_content(&self, fingerprint: u64) {
        let mut views = self.package_views.lock().unwrap();
        views.epoch += 1;
        if let Some(affected) = views.contents.remove(&fingerprint) {
            views.revoke(affected);
        }
    }
}

impl PackageViews {
    fn reject(&mut self, key: LivePackageKey, epoch: u64) {
        if self.epoch == epoch {
            let bytes = size_of::<LivePackageKey>() + key.id.capacity();
            self.unavailable.insert(key, epoch, bytes);
        }
    }
}
