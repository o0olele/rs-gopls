use super::diagnostic_outlines::DiagnosticProjectionCache;
use super::persistent::{Digest, read_package_stub};
use super::*;
use crate::semantic::diagnostics::DiagnosticPackageNames;
use crate::semantic::package_index::{PackageDeclOrigin, PackageLookup};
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
    name: String,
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
        name: String,
        files: Arc<[PackageViewFile]>,
        index: Arc<PackageDeclIndex>,
    ) -> Self {
        Self {
            key,
            directory,
            name,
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

    pub(super) fn name(&self) -> &str {
        &self.name
    }

    pub(super) fn current(&self, graph: u64) -> bool {
        self.key.graph == graph && self.valid.load(Ordering::Acquire)
    }

    pub(super) fn contains(&self, key: &Path) -> bool {
        self.files.iter().any(|file| file.key == key)
    }

    pub(super) fn disk_observations(&self) -> impl Iterator<Item = (&Path, FileObservation)> {
        self.files.iter().filter_map(|file| {
            file.disk
                .map(|(observation, _)| (file.key.as_path(), observation))
        })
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
    directory: PathBuf,
    name: String,
    overlay: bool,
}

#[derive(Clone, Copy)]
pub(in crate::semantic) struct PackageInputObservation {
    pub(in crate::semantic) disk: Option<(FileObservation, u64)>,
    pub(in crate::semantic) fingerprint: u64,
}

pub(in crate::semantic) struct PackageIndexProof {
    pub(in crate::semantic) epoch: Option<u64>,
    pub(in crate::semantic) observations: Vec<PackageInputObservation>,
    pub(in crate::semantic) verify_for_live_view: bool,
}

impl PackageIndexProof {
    fn disk_is_current(&self, files: &[PackageDeclFile]) -> bool {
        files.len() == self.observations.len()
            && files.iter().zip(&self.observations).all(|(file, proof)| {
                proof.disk.is_none_or(|(observation, _)| {
                    FileObservation::read(&file.path).ok() == Some(observation)
                })
            })
    }
}

pub(in crate::semantic) struct PreparedPackageIndex {
    pub(in crate::semantic) index: Arc<PackageDeclIndex>,
    pub(in crate::semantic) current: bool,
}

struct ExactPackageIndex {
    index: Arc<PackageDeclIndex>,
    observations: Vec<PackageInputObservation>,
}

type ExactKey = Arc<PackageDeclKey>;
type ExactEntries = Vec<(ExactKey, ExactPackageIndex)>;
type ExactLinks = HashMap<PathBuf, Vec<Weak<PackageDeclKey>>>;

#[derive(Default)]
pub(super) struct RetiredPackageViews {
    _live: Vec<Arc<LivePackageView>>,
    _exact: ExactEntries,
    _captured: Vec<(LivePackageKey, Arc<CapturedPackageView>)>,
}

struct ExactPackageIndexes {
    cached: Lru<ExactKey, ExactPackageIndex>,
    paths: ExactLinks,
    directories: ExactLinks,
    active: HashMap<PathBuf, Option<(u64, u64)>>,
    changes: VecDeque<(u64, PackageChange)>,
    history_floor: u64,
}

impl Default for ExactPackageIndexes {
    fn default() -> Self {
        Self {
            cached: Lru::new(256, PACKAGE_INDEX_BYTES),
            paths: HashMap::new(),
            directories: HashMap::new(),
            active: HashMap::new(),
            changes: VecDeque::new(),
            history_floor: 0,
        }
    }
}

enum SelectionChange {
    None,
    Directory,
    Drafts([Option<Box<str>>; 2]),
}

struct PackageChange {
    path: PathBuf,
    selection: SelectionChange,
}

impl PackageChange {
    fn changes_selection(&self, directory: &Path, name: &str) -> bool {
        self.path.parent() == Some(directory)
            && match &self.selection {
                SelectionChange::None => false,
                SelectionChange::Directory => true,
                SelectionChange::Drafts(names) => names
                    .iter()
                    .flatten()
                    .any(|changed| changed.as_ref() == name),
            }
    }

    fn affects(&self, key: &PackageDeclKey) -> bool {
        self.changes_selection(&key.directory, &key.name)
            || key.files.iter().any(|(path, _)| *path == self.path)
    }
}

impl ExactPackageIndexes {
    fn current(&self, key: &PackageDeclKey, epoch: Option<u64>) -> bool {
        if key.origin == PackageDeclOrigin::Disk {
            return true;
        }
        epoch.is_some_and(|epoch| {
            epoch >= self.history_floor
                && !self
                    .changes
                    .iter()
                    .rev()
                    .take_while(|(changed, _)| *changed > epoch)
                    .any(|(_, change)| change.affects(key))
                && key
                    .files
                    .iter()
                    .all(|(path, proof)| self.active.get(path).copied() == proof.overlay.map(Some))
        })
    }

    fn note_change(&mut self, epoch: u64, change: PackageChange) {
        if self.changes.len() == INVALIDATION_HISTORY
            && let Some((forgotten, _)) = self.changes.pop_front()
        {
            self.history_floor = forgotten;
        }
        self.changes.push_back((epoch, change));
    }

    fn affected(&self, change: &PackageChange) -> Vec<ExactKey> {
        let mut keys = self
            .paths
            .get(&change.path)
            .into_iter()
            .flatten()
            .filter_map(Weak::upgrade)
            .collect::<Vec<_>>();
        if !matches!(change.selection, SelectionChange::None)
            && let Some(directory) = change.path.parent()
            && let Some(entries) = self.directories.get(directory)
        {
            keys.extend(
                entries
                    .iter()
                    .filter_map(Weak::upgrade)
                    .filter(|key| change.changes_selection(&key.directory, &key.name)),
            );
        }
        keys
    }

    fn remove(&mut self, keys: Vec<ExactKey>) -> ExactEntries {
        let mut removed = Vec::with_capacity(keys.len());
        for key in keys {
            if let Some(entry) = self.cached.remove_entry(key.as_ref()) {
                self.forget(&entry.0);
                removed.push(entry);
            }
        }
        removed
    }

    fn forget(&mut self, key: &ExactKey) {
        fn unlink(links: &mut ExactLinks, path: &Path, key: &Weak<PackageDeclKey>) {
            if let Some(keys) = links.get_mut(path) {
                keys.retain(|link| !link.ptr_eq(key));
                if keys.is_empty() {
                    links.remove(path);
                }
            }
        }
        if key.origin != PackageDeclOrigin::Disk {
            let target = Arc::downgrade(key);
            unlink(&mut self.directories, &key.directory, &target);
            for (path, _) in &key.files {
                unlink(&mut self.paths, path, &target);
            }
        }
    }

    fn insert(
        &mut self,
        key: ExactKey,
        value: ExactPackageIndex,
        weight: usize,
    ) -> Retired<ExactKey, ExactPackageIndex> {
        if key.origin != PackageDeclOrigin::Disk {
            let weak = Arc::downgrade(&key);
            self.directories
                .entry(key.directory.clone())
                .or_default()
                .push(weak.clone());
            for (path, _) in &key.files {
                self.paths
                    .entry(path.clone())
                    .or_default()
                    .push(weak.clone());
            }
        }
        let retired = self.cached.insert(key, value, weight);
        for (key, _) in &retired.entries {
            self.forget(key);
        }
        retired
    }
}

pub(super) struct PackageViews {
    epoch: u64,
    exact: ExactPackageIndexes,
    cached: Lru<LivePackageKey, Arc<LivePackageView>>,
    captured: Lru<LivePackageKey, Arc<CapturedPackageView>>,
    diagnostics: DiagnosticProjectionCache<PackageDeclIndex, DiagnosticPackageNames>,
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
            exact: ExactPackageIndexes::default(),
            cached: Lru::new(256, PACKAGE_INDEX_BYTES),
            captured: Lru::new(64, PACKAGE_INDEX_BYTES / 2),
            diagnostics: DiagnosticProjectionCache::new(64, PACKAGE_INDEX_BYTES / 4),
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
    fn invalidate(&mut self, change: PackageChange) -> RetiredPackageViews {
        self.epoch += 1;
        let mut affected = self.paths.remove(&change.path).unwrap_or_default();
        if !matches!(change.selection, SelectionChange::None)
            && let Some(directory) = change.path.parent()
            && let Some(views) = self.directories.get(directory)
        {
            affected.extend(views.iter().filter_map(|weak| {
                let view = weak.upgrade()?;
                change
                    .changes_selection(&view.directory, &view.name)
                    .then(|| weak.clone())
            }));
        }
        let live = self.revoke(affected);
        let exact = self.exact.remove(self.exact.affected(&change));
        let captured = self.captured.retain(|_, view| {
            !view.overlay
                || (!change.changes_selection(&view.directory, &view.name)
                    && !view.files.iter().any(|file| file.key == change.path))
        });
        self.exact.note_change(self.epoch, change);
        RetiredPackageViews {
            _live: live,
            _exact: exact,
            _captured: captured,
        }
    }

    fn revoke(&mut self, views: Views) -> Vec<Arc<LivePackageView>> {
        let mut retired = Vec::with_capacity(views.len());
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
            retired.push(view);
        }
        retired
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

    fn insert(
        &mut self,
        view: Arc<LivePackageView>,
        weight: usize,
    ) -> Retired<LivePackageKey, Arc<LivePackageView>> {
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
        for (_, view) in &retired.entries {
            self.prune(view);
        }
        retired
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::semantic::package_index::{DeclarationIdentity, PackageFileRevision};
    use crate::test_support::TestProject;

    #[test]
    fn invalidated_overlay_exact_indexes_cannot_publish_after_collection() {
        for background in [false, true] {
            for change in [
                "overlay declaration",
                "selection",
                "unwatched disk declaration",
                "unwatched disk equivalent to overlay",
            ] {
                let equivalent_disk = change == "unwatched disk equivalent to overlay";
                if equivalent_disk && !background {
                    continue;
                }
                let project = TestProject::new();
                let path = project.write("a.go", "package sample\nvar Old int\n");
                let disk = project.write("b.go", "package sample\nvar Disk int\n");
                let key = path_key(&path);
                let disk_key = path_key(&disk);
                let draft = path_key(&project.root.join("draft.go"));
                let workspace = project.workspace(&["a.go", "b.go"], false);
                let package = workspace.package_of_file(&path).unwrap();
                let cache = SharedDiskCache::default();
                let mut parser = Parser::new();
                parser
                    .set_language(&tree_sitter_go::LANGUAGE.into())
                    .unwrap();
                let parser_source = cache.load(&mut parser, &path, None, None).unwrap();
                let source = parser_source.into_indexed();
                let declarations =
                    Arc::new(SharedDeclarations::collect(&source, &SHARED_LOAD).unwrap());
                let fingerprint = source.fingerprint();
                let equivalent_proof =
                    equivalent_disk.then(|| (FileObservation::read(&path).unwrap(), fingerprint));
                let disk_source = cache
                    .load(&mut parser, &disk, None, None)
                    .unwrap()
                    .into_indexed();
                let disk_declarations =
                    Arc::new(SharedDeclarations::collect(&disk_source, &SHARED_LOAD).unwrap());
                let disk_fingerprint = disk_source.fingerprint();
                let disk_proof = Some((FileObservation::read(&disk).unwrap(), disk_fingerprint));
                let files = vec![
                    PackageDeclFile {
                        path,
                        key: key.clone(),
                        declarations,
                    },
                    PackageDeclFile {
                        path: disk,
                        key: disk_key.clone(),
                        declarations: disk_declarations,
                    },
                ];
                cache.overlay_package_changed(&key, Some(Some((1, 1))), None, None, false);
                let epoch = cache.package_view_epoch().unwrap();
                let exact = PackageDeclKey::new(
                    &workspace,
                    package,
                    &files,
                    [
                        (key.clone(), (!equivalent_disk).then_some((1, 1))),
                        (disk_key.clone(), None),
                    ]
                    .into_iter()
                    .map(|(key, overlay)| {
                        (
                            key,
                            PackageFileRevision {
                                overlay,
                                scalar_elided: false,
                                reliable_declarations: true,
                                reliable_package_scope: true,
                                content: DeclarationIdentity::Source([1; 32]),
                            },
                        )
                    })
                    .collect(),
                    if equivalent_disk {
                        PackageDeclOrigin::Disk
                    } else {
                        PackageDeclOrigin::Overlay(Some(1))
                    },
                );
                let proof = PackageIndexProof {
                    epoch: Some(epoch),
                    verify_for_live_view: false,
                    observations: vec![
                        PackageInputObservation {
                            disk: equivalent_proof,
                            fingerprint,
                        },
                        PackageInputObservation {
                            disk: disk_proof,
                            fingerprint: disk_fingerprint,
                        },
                    ],
                };
                let live = LivePackageKey {
                    graph: 1,
                    id: package.id().to_owned(),
                };
                let (entered, blocked) = bounded(1);
                let (resume, released) = bounded(1);
                let timeout = Duration::from_secs(5);
                cache.set_hook(Some(Arc::new(move |_, event| {
                    if event == CacheEvent::PackageIndexCollected {
                        entered.send(()).unwrap();
                        released.recv_timeout(timeout).unwrap();
                    }
                })));
                let mutate = || {
                    blocked.recv_timeout(timeout).unwrap();
                    match change {
                        "selection" => cache.overlay_package_changed(
                            &draft,
                            Some(Some((2, 1))),
                            None,
                            Some("sample"),
                            false,
                        ),
                        "overlay declaration" => cache.overlay_package_changed(
                            &key,
                            Some(Some((1, 2))),
                            None,
                            None,
                            false,
                        ),
                        "unwatched disk equivalent to overlay" => {
                            project.write("a.go", "package sample\nvar ChangedOnDisk string\n");
                        }
                        _ => {
                            project.write("b.go", "package sample\nvar ChangedOnDisk string\n");
                        }
                    }
                    resume.send(()).unwrap();
                };

                if background {
                    let revisions = vec![
                        PackageViewFile {
                            key: key.clone(),
                            overlay: Some((1, 1)),
                            disk: None,
                            fingerprint,
                        },
                        PackageViewFile {
                            key: disk_key,
                            overlay: None,
                            disk: disk_proof,
                            fingerprint: disk_fingerprint,
                        },
                    ];
                    let err = cache
                        .build_package_view(
                            epoch,
                            live.clone(),
                            package.directory_and_name().0.to_owned(),
                            files,
                            revisions,
                            exact,
                            proof,
                            None,
                        )
                        .err()
                        .expect("background build should be deferred");
                    let pending = err.downcast::<SharedLoadPending>().unwrap();
                    mutate();
                    let deadline = Instant::now() + timeout;
                    while !pending.ready() && Instant::now() < deadline {
                        let _ = cache.wake().recv_timeout(Duration::from_millis(10));
                    }
                    assert!(pending.ready());
                } else {
                    thread::scope(|scope| {
                        let cache = &cache;
                        let worker = scope.spawn(move || {
                            cache
                                .package_index(exact, &files, proof, true, &SHARED_LOAD)
                                .unwrap()
                                .unwrap()
                        });
                        mutate();
                        let result = worker.join().unwrap();
                        assert!(!result.current, "{change}");
                        assert_eq!(
                            result.index.candidates(PackageLookup::Symbol("Old", None)),
                            [0]
                        );
                        let weak = Arc::downgrade(&result.index);
                        drop(result);
                        assert!(weak.upgrade().is_none());
                    });
                }
                assert_eq!(cache.overlay_package_index_count(), 0);
                if equivalent_disk {
                    assert_eq!(cache.package_views.lock().unwrap().exact.cached.len(), 0);
                }
                assert!(cache.live_package_index(&live, None).is_none());
            }
        }
    }
}

impl SharedDiskCache {
    pub(in crate::semantic) fn cached_package_diagnostics(
        &self,
        index: &Arc<PackageDeclIndex>,
    ) -> Option<Arc<DiagnosticPackageNames>> {
        self.package_views.lock().unwrap().diagnostics.get(index)
    }

    pub(in crate::semantic) fn remember_package_diagnostics(
        &self,
        index: &Arc<PackageDeclIndex>,
        names: DiagnosticPackageNames,
    ) -> Arc<DiagnosticPackageNames> {
        let names = Arc::new(names);
        if !names.incomplete {
            let weight = names.cache_weight();
            let retired = self.package_views.lock().unwrap().diagnostics.insert(
                index,
                Arc::clone(&names),
                weight,
            );
            drop(retired);
        }
        names
    }

    pub(in crate::semantic) fn has_package_index(&self, package_id: &str) -> bool {
        self.package_views.try_lock().is_ok_and(|views| {
            views
                .exact
                .cached
                .iter()
                .any(|(key, _, _)| key.id == package_id)
        })
    }

    pub(in crate::semantic) fn package_index(
        &self,
        key: PackageDeclKey,
        files: &[PackageDeclFile],
        proof: PackageIndexProof,
        populate: bool,
        cancelled: &AtomicBool,
    ) -> Result<Option<PreparedPackageIndex>> {
        {
            let mut views = if populate {
                self.package_views.lock().unwrap()
            } else if let Ok(views) = self.package_views.try_lock() {
                views
            } else {
                return Ok(None);
            };
            check_cancelled(cancelled)?;
            if views.exact.current(&key, proof.epoch)
                && let Some(entry) = views.exact.cached.get(&key)
            {
                let index = entry.index.clone();
                drop(views);
                return Ok(Some(PreparedPackageIndex {
                    index,
                    current: !proof.verify_for_live_view || proof.disk_is_current(files),
                }));
            }
            if !populate {
                return Ok(None);
            }
        }

        let index = Arc::new(PackageDeclIndex::collect(files, cancelled)?);
        check_cancelled(cancelled)?;
        #[cfg(test)]
        if let Some((path, _)) = key.files.first() {
            self.test_event(path, CacheEvent::PackageIndexCollected);
        }
        let overlay = key.origin != PackageDeclOrigin::Disk;
        if (overlay || proof.verify_for_live_view) && !proof.disk_is_current(files) {
            return Ok(Some(PreparedPackageIndex {
                index,
                current: false,
            }));
        }
        let mut key_bytes = key.cache_weight();
        if overlay {
            // Charge reverse-map paths and weak links to their dependents.
            let link_weight = |path: &PathBuf| {
                size_of::<(PathBuf, Vec<Weak<PackageDeclKey>>)>()
                    + path.capacity()
                    + size_of::<Weak<PackageDeclKey>>()
            };
            key_bytes += size_of::<ExactPackageIndex>()
                + proof.observations.capacity() * size_of::<PackageInputObservation>()
                + key
                    .files
                    .iter()
                    .map(|(path, _)| link_weight(path))
                    .sum::<usize>()
                + link_weight(&key.directory);
        }
        let index_bytes = index.cache_weight();
        let weight = key_bytes + index_bytes;
        let mut views = self.package_views.lock().unwrap();
        if !views.exact.current(&key, proof.epoch) {
            return Ok(Some(PreparedPackageIndex {
                index,
                current: false,
            }));
        }
        if let Some(entry) = views.exact.cached.get(&key) {
            return Ok(Some(PreparedPackageIndex {
                index: entry.index.clone(),
                current: true,
            }));
        }
        if weight <= PACKAGE_INDEX_ITEM_BYTES {
            let observations = if overlay {
                proof.observations
            } else {
                Vec::new()
            };
            let retired = views.exact.insert(
                Arc::new(key),
                ExactPackageIndex {
                    index: index.clone(),
                    observations,
                },
                weight,
            );
            drop(views);
            retired.report(CacheKind::PackageIndexes);
        } else {
            drop(views);
            trace::oversized_package(
                CacheKind::PackageIndexes,
                &key.id,
                files.len(),
                index_bytes,
                key_bytes,
            );
        }
        Ok(Some(PreparedPackageIndex {
            index,
            current: true,
        }))
    }

    #[cfg(test)]
    pub(in crate::semantic) fn overlay_package_index_count(&self) -> usize {
        self.package_views
            .lock()
            .unwrap()
            .exact
            .cached
            .iter()
            .filter(|(key, _, _)| key.origin != PackageDeclOrigin::Disk)
            .count()
    }

    #[cfg(test)]
    pub(in crate::semantic) fn package_index_weights(
        &self,
        key: &LivePackageKey,
        index: &Arc<PackageDeclIndex>,
    ) -> (Option<usize>, Option<usize>) {
        let views = self.package_views.lock().unwrap();
        let exact = views
            .exact
            .cached
            .iter()
            .find_map(|(_, bytes, entry)| Arc::ptr_eq(&entry.index, index).then_some(bytes));
        let live = views
            .cached
            .peek(key)
            .filter(|view| Arc::ptr_eq(&view.index, index))
            .and_then(|_| views.cached.weight(key));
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
        directory: PathBuf,
        name: String,
        overlay: bool,
        files: Vec<PackageViewFile>,
        index: Arc<PackageDeclIndex>,
    ) {
        let bytes = index.cache_weight()
            + size_of::<CapturedPackageView>()
            + key.id.capacity()
            + directory.capacity()
            + name.capacity()
            + files.capacity() * size_of::<PackageViewFile>()
            + files.iter().map(|file| file.key.capacity()).sum::<usize>();
        if bytes > PACKAGE_INDEX_ITEM_BYTES {
            return;
        }
        let retired = {
            let mut views = self.package_views.lock().unwrap();
            (epoch == views.epoch).then(|| {
                views.captured.insert_untracked(
                    key,
                    Arc::new(CapturedPackageView {
                        index,
                        files,
                        directory,
                        name,
                        overlay,
                    }),
                    bytes,
                )
            })
        };
        drop(retired);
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
        name: String,
        files: Arc<[PackageViewFile]>,
        index: Arc<PackageDeclIndex>,
        stub_key: Option<Digest>,
    ) -> Option<Arc<LivePackageView>> {
        let view = self.install_package_view(
            epoch,
            LivePackageView::new(key, directory, name, files, index),
        )?;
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
            + view.name.capacity()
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
        let retired = views.insert(view.clone(), weight);
        drop(views);
        retired.report(CacheKind::LivePackageIndexes);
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
        mut exact_proof: PackageIndexProof,
        stub_key: Option<Digest>,
    ) -> Result<Option<Arc<PackageDeclIndex>>> {
        let revisions: Arc<[PackageViewFile]> = revisions.into();
        let name = exact_key.name.clone();
        exact_proof.verify_for_live_view = true;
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
                if let Ok(Some(prepared)) =
                    cache.package_index(exact_key, &files, exact_proof, true, &SHARED_LOAD)
                    && prepared.current
                {
                    let index = prepared.index;
                    let stub_key = stub_key.filter(|_| index.current_type_sites(&files));
                    cache.publish_package_view(
                        epoch,
                        key.clone(),
                        directory,
                        name,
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
        name: &str,
        paths: crate::workspace::PackageFiles<'_>,
        memo: &QueryReadMemo,
        lookup: Option<PackageLookup<&str>>,
        builtin: Option<PathBuf>,
    ) -> Result<Option<Arc<PackageDeclIndex>>> {
        if !self.stub_active() || paths.len() == 0 {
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
        let name = name.to_owned();
        let paths: Vec<_> = paths.map(Path::to_owned).collect();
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
                        let mut view =
                            LivePackageView::new(key.clone(), directory, name, files, index);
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
        let retired = if let Some(affected) = views.contents.get(&fingerprint).cloned() {
            for view in affected.iter().filter_map(Weak::upgrade) {
                view.valid.store(false, Ordering::Release);
                if let Some(&(key, revision)) = view.persistent.get() {
                    super::persistent::invalidate_package_stub(key, revision);
                }
            }
            views.revoke(affected)
        } else {
            Vec::new()
        };
        drop(views);
        drop(retired);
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
        let live = views
            .directories
            .values()
            .flatten()
            .filter_map(Weak::upgrade)
            .collect::<Vec<_>>();
        for view in &live {
            view.valid.store(false, Ordering::Release);
        }
        let epoch = views.epoch + 1;
        let mut exact = std::mem::take(&mut views.exact);
        let retired = exact
            .cached
            .retain(|key, _| key.origin == PackageDeclOrigin::Disk);
        exact.paths.clear();
        exact.directories.clear();
        exact.changes.clear();
        exact.history_floor = epoch;
        let previous = std::mem::replace(
            &mut *views,
            PackageViews {
                epoch,
                exact,
                ..PackageViews::default()
            },
        );
        drop(views);
        drop((previous, live, retired));
    }

    pub(in crate::semantic) fn invalidate_package_path(&self, key: &Path, directory: bool) {
        drop(self.take_package_path(key, directory));
    }

    pub(super) fn take_package_path(&self, key: &Path, directory: bool) -> RetiredPackageViews {
        self.package_views
            .lock()
            .unwrap()
            .invalidate(PackageChange {
                path: key.to_owned(),
                selection: if directory {
                    SelectionChange::Directory
                } else {
                    SelectionChange::None
                },
            })
    }

    pub(in crate::semantic) fn overlay_package_changed(
        &self,
        key: &Path,
        revision: Option<Option<(u64, u64)>>,
        old_draft: Option<&str>,
        new_draft: Option<&str>,
        pending_selection: bool,
    ) {
        let mut views = self.package_views.lock().unwrap();
        if let Some(revision) = revision {
            if let Some(active) = views.exact.active.get_mut(key) {
                *active = revision;
            } else {
                views.exact.active.insert(key.to_owned(), revision);
            }
        } else {
            views.exact.active.remove(key);
        }
        let selection = if pending_selection {
            SelectionChange::Directory
        } else if old_draft != new_draft {
            SelectionChange::Drafts([old_draft.map(Into::into), new_draft.map(Into::into)])
        } else {
            SelectionChange::None
        };
        let retired = views.invalidate(PackageChange {
            path: key.to_owned(),
            selection,
        });
        drop(views);
        if !retired._exact.is_empty() || !retired._live.is_empty() || !retired._captured.is_empty()
        {
            self.overlay_reclaimer
                .retire(RetiredOverlay::Packages { _views: retired });
        }
    }

    pub(super) fn observe_package_revision(
        &self,
        key: &Path,
        revision: Option<(FileObservation, u64)>,
        known_change: bool,
    ) -> RetiredPackageViews {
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
        let exact = views
            .exact
            .paths
            .get(key)
            .into_iter()
            .flatten()
            .filter_map(Weak::upgrade)
            .filter(|exact| {
                views
                    .exact
                    .cached
                    .peek(exact.as_ref())
                    .is_some_and(|entry| {
                        exact.files.iter().zip(&entry.observations).any(
                            |((path, proof), observed)| {
                                path == key && proof.overlay.is_none() && observed.disk != revision
                            },
                        )
                    })
            })
            .collect::<Vec<_>>();
        if known_change
            || !exact.is_empty()
            || !affected.is_empty()
            || views.building.values().any(|build| different(&build.files))
        {
            views.epoch += 1;
            let epoch = views.epoch;
            views.exact.note_change(
                epoch,
                PackageChange {
                    path: key.to_owned(),
                    selection: SelectionChange::None,
                },
            );
        }
        RetiredPackageViews {
            _exact: views.exact.remove(exact),
            _live: views.revoke(affected),
            _captured: views
                .captured
                .retain(|_, view| !view.overlay || !different(&view.files)),
        }
    }

    pub(super) fn invalidate_package_content(&self, fingerprint: u64) -> RetiredPackageViews {
        let mut views = self.package_views.lock().unwrap();
        views.epoch += 1;
        views.exact.history_floor = views.epoch;
        let keys = views
            .exact
            .cached
            .iter()
            .filter(|(_, _, entry)| {
                entry
                    .observations
                    .iter()
                    .any(|proof| proof.fingerprint == fingerprint)
            })
            .map(|(key, _, _)| key.clone())
            .collect();
        let exact = views.exact.remove(keys);
        let affected = views.contents.remove(&fingerprint).unwrap_or_default();
        RetiredPackageViews {
            _exact: exact,
            _live: views.revoke(affected),
            _captured: views.captured.retain(|_, view| {
                !view.overlay
                    || !view
                        .files
                        .iter()
                        .any(|file| file.fingerprint == fingerprint)
            }),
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
