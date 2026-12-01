use std::borrow::Borrow;
use std::collections::{HashMap, HashSet, hash_map::Entry};
use std::ffi::OsStr;
use std::hash::{Hash, Hasher};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::slice;
use std::sync::Arc;

use anyhow::{Context, Result};

use super::{DiagnosticFileStamp, path_key};

macro_rules! graph_id {
    ($visibility:vis $id:ident) => {
        #[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
        $visibility struct $id(NonZeroU32);

        impl $id {
            pub(super) fn new(index: usize) -> Result<Self> {
                u32::try_from(index)
                    .ok()
                    .and_then(|index| index.checked_add(1))
                    .and_then(NonZeroU32::new)
                    .map(Self)
                    .context(concat!("workspace exceeded ", stringify!($id), " capacity"))
            }

            pub(super) fn index(self) -> usize {
                (self.0.get() - 1) as usize
            }
        }
    };
}

graph_id!(pub(crate) FileId);
graph_id!(pub(super) FileKeyId);
graph_id!(pub(super) PackageId);
graph_id!(pub(super) NameId);

#[derive(Default)]
pub(super) struct Names {
    pub(super) values: Vec<Name>,
    pub(super) ids: HashMap<Arc<str>, NameId>,
}

pub(super) struct Name {
    pub(super) value: Arc<str>,
    pub(super) package: Option<PackageId>,
}

impl Names {
    pub(super) fn intern(&mut self, value: &str) -> Result<NameId> {
        if let Some(&id) = self.ids.get(value) {
            return Ok(id);
        }
        let id = NameId::new(self.values.len())?;
        let value: Arc<str> = Arc::from(value);
        self.ids.insert(Arc::clone(&value), id);
        self.values.push(Name {
            value,
            package: None,
        });
        Ok(id)
    }

    pub(super) fn value(&self, id: NameId) -> &Arc<str> {
        &self.values[id.index()].value
    }

    pub(super) fn package(&self, id: NameId) -> Option<PackageId> {
        self.values[id.index()].package
    }

    pub(super) fn set_package(&mut self, name: NameId, package: PackageId) {
        self.values[name.index()].package = Some(package);
    }
}

#[derive(Default)]
pub(super) struct Files {
    pub(super) paths: Vec<File>,
    pub(super) keys: Vec<FileKey>,
    pub(super) by_key: HashMap<Arc<Path>, FileKeyId>,
}

pub(super) struct File {
    pub(super) path: Arc<Path>,
    pub(super) key: FileKeyId,
    next: Option<FileId>,
}

pub(super) struct FileKey {
    pub(super) path: Arc<Path>,
    pub(super) owner: Option<PackageId>,
    pub(super) stamp: Option<DiagnosticFileStamp>,
    first: FileId,
}

impl Files {
    pub(super) fn path(&self, id: FileId) -> &Arc<Path> {
        &self.paths[id.index()].path
    }

    pub(super) fn key_of_file(&self, id: FileId) -> &FileKey {
        &self.keys[self.paths[id.index()].key.index()]
    }

    pub(super) fn key(&self, path: &Path) -> Option<&FileKey> {
        Some(&self.keys[self.by_key.get(path)?.index()])
    }

    pub(super) fn original_id_at(&self, key: &Path, path: &Path) -> Option<FileId> {
        let mut id = self.key(key)?.first;
        loop {
            let file = &self.paths[id.index()];
            if file.path.as_os_str() == path.as_os_str() {
                return Some(id);
            }
            id = file.next?;
        }
    }
}

/// Path equality is appropriate for the normalized key table. Keep exact
/// native spelling in the other table for URIs and file revision evidence.
struct OriginalPath(Arc<Path>);

impl Eq for OriginalPath {}

impl PartialEq for OriginalPath {
    fn eq(&self, other: &Self) -> bool {
        self.0.as_os_str() == other.0.as_os_str()
    }
}

impl Hash for OriginalPath {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.as_os_str().hash(state);
    }
}

impl Borrow<OsStr> for OriginalPath {
    fn borrow(&self) -> &OsStr {
        self.0.as_os_str()
    }
}

#[derive(Default)]
pub(super) struct Directories(HashSet<OriginalPath>);

impl Directories {
    pub(super) fn intern(&mut self, path: PathBuf) -> Arc<Path> {
        if let Some(existing) = self.0.get(path.as_os_str()) {
            return Arc::clone(&existing.0);
        }
        let path: Arc<Path> = Arc::from(path);
        self.0.insert(OriginalPath(Arc::clone(&path)));
        path
    }

    pub(super) fn capacity(&self) -> usize {
        self.0.capacity()
    }
}

#[derive(Default)]
pub(super) struct FileBuilder {
    pub(super) files: Files,
    originals: HashMap<OriginalPath, FileId>,
}

impl FileBuilder {
    pub(super) fn original_index_capacity(&self) -> usize {
        self.originals.capacity()
    }

    pub(super) fn intern(&mut self, path: PathBuf) -> Result<FileId> {
        if let Some(&id) = self.originals.get(path.as_os_str()) {
            return Ok(id);
        }
        let id = FileId::new(self.files.paths.len())?;
        let key = path_key(&path);
        let path: Arc<Path> = Arc::from(path);
        self.originals.insert(OriginalPath(Arc::clone(&path)), id);
        let (key, next) = match self
            .files
            .by_key
            .entry(if key.as_os_str() == path.as_os_str() {
                Arc::clone(&path)
            } else {
                Arc::from(key)
            }) {
            Entry::Occupied(entry) => {
                let key = *entry.get();
                let existing = &mut self.files.keys[key.index()];
                let next = existing.first;
                existing.first = id;
                (key, Some(next))
            }
            Entry::Vacant(entry) => {
                let key = FileKeyId::new(self.files.keys.len())?;
                self.files.keys.push(FileKey {
                    path: Arc::clone(entry.key()),
                    owner: None,
                    stamp: None,
                    first: id,
                });
                entry.insert(key);
                (key, None)
            }
        };
        self.files.paths.push(File { path, key, next });
        Ok(id)
    }
}

#[derive(Clone)]
pub(crate) struct PackageFiles<'w> {
    ids: slice::Iter<'w, FileId>,
    files: &'w Files,
}

impl<'w> PackageFiles<'w> {
    pub(super) fn new(ids: &'w [FileId], files: &'w Files) -> Self {
        Self {
            ids: ids.iter(),
            files,
        }
    }
}

impl<'w> Iterator for PackageFiles<'w> {
    type Item = &'w Path;

    fn next(&mut self) -> Option<Self::Item> {
        Some(self.files.path(*self.ids.next()?))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.ids.size_hint()
    }

    fn nth(&mut self, n: usize) -> Option<Self::Item> {
        Some(self.files.path(*self.ids.nth(n)?))
    }
}

impl DoubleEndedIterator for PackageFiles<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        Some(self.files.path(*self.ids.next_back()?))
    }

    fn nth_back(&mut self, n: usize) -> Option<Self::Item> {
        Some(self.files.path(*self.ids.nth_back(n)?))
    }
}

impl ExactSizeIterator for PackageFiles<'_> {}
