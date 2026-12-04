use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::workspace::{Package, Workspace, path_key};

const MAX_SCOPES: usize = 4_096;
const MAX_PATH_BYTES: usize = 512 * 1024;

/// Overlay paths and namespaces that could change the candidates, including
/// files or drafts that did not match in the captured snapshot.
#[derive(Default)]
pub(crate) struct CompletionDependencies {
    paths: HashSet<PathBuf>,
    directories: HashSet<PathBuf>,
    trees: HashSet<PathBuf>,
    examined_packages: HashSet<Arc<str>>,
    path_bytes: usize,
    incomplete: bool,
}

pub(crate) enum CompletionDependencyProof {
    Tracked(CompletionDependencies),
    Conservative,
}

impl CompletionDependencyProof {
    pub(super) fn unaffected_by(&self, key: &Path) -> bool {
        matches!(self, Self::Tracked(dependencies) if !dependencies.affects(key))
    }
}

impl CompletionDependencies {
    pub(in crate::semantic) fn path(&mut self, key: &Path) {
        if !self.affects(key) && self.reserve(key) {
            self.paths.insert(key.to_owned());
        }
    }

    pub(in crate::semantic) fn directory(&mut self, key: &Path) {
        if !self.directories.contains(key) && !self.in_tree(key) && self.reserve(key) {
            self.directories.insert(key.to_owned());
        }
    }

    pub(in crate::semantic) fn tree(&mut self, key: &Path) {
        if !self.in_tree(key) && self.reserve(key) {
            self.trees.insert(key.to_owned());
        }
    }

    pub(in crate::semantic) fn package(&mut self, workspace: &Workspace, package: &Package) {
        if self.incomplete || self.examined_packages.contains(package.id()) {
            return;
        }
        if self.examined_packages.len() >= MAX_SCOPES {
            self.mark_incomplete();
            return;
        }
        self.examined_packages
            .insert(Arc::clone(package.shared_id()));
        let directory = path_key(package.directory_and_name().0);
        self.directory(&directory);
        // Go's selected file list normally stays in the package directory.
        // A file outside it still participates in absence/shadowing checks.
        for &file in package.file_ids() {
            let key = workspace.file_key_arc(file);
            if key.parent() != Some(directory.as_path()) {
                self.path(key);
            }
        }
    }

    pub(in crate::semantic) fn mark_incomplete(&mut self) {
        self.incomplete = true;
    }

    pub(in crate::semantic) fn finish(mut self) -> CompletionDependencyProof {
        if self.incomplete {
            return CompletionDependencyProof::Conservative;
        }
        self.examined_packages = HashSet::new();
        CompletionDependencyProof::Tracked(self)
    }

    fn affects(&self, key: &Path) -> bool {
        self.paths.contains(key)
            || key
                .parent()
                .is_some_and(|parent| self.directories.contains(parent))
            || self.in_tree(key)
    }

    fn in_tree(&self, key: &Path) -> bool {
        self.trees.iter().any(|root| key.starts_with(root))
    }

    fn reserve(&mut self, key: &Path) -> bool {
        if self.incomplete {
            return false;
        }
        self.path_bytes += key.as_os_str().len();
        if self.paths.len() + self.directories.len() + self.trees.len() >= MAX_SCOPES
            || self.path_bytes > MAX_PATH_BYTES
        {
            self.mark_incomplete();
        }
        !self.incomplete
    }
}
