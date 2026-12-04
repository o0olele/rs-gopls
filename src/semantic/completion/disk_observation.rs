use std::path::Path;

use crate::semantic::shared_disk::FileObservation;

/// Observations from a single request. Windows directory enumeration provides
/// the same timestamps and length as metadata for regular files in one read.
#[derive(Default)]
pub(in crate::semantic) struct DirectoryObservations {
    #[cfg(windows)]
    directories: std::collections::HashMap<std::path::PathBuf, Option<DirectoryEntries>>,
}

#[cfg(windows)]
type DirectoryEntries = std::collections::HashMap<std::ffi::OsString, FileObservation>;

impl DirectoryObservations {
    #[cfg(test)]
    pub(in crate::semantic) fn enumerated_directories(&self) -> usize {
        #[cfg(windows)]
        return self.directories.values().flatten().count();
        #[cfg(not(windows))]
        0
    }

    pub(in crate::semantic) fn observe(&mut self, path: &Path) -> Option<FileObservation> {
        self.listed(path)
            .or_else(|| FileObservation::read(path).ok())
    }

    #[cfg(windows)]
    pub(in crate::semantic) fn listed(&mut self, path: &Path) -> Option<FileObservation> {
        let (parent, name) = path.parent().zip(path.file_name())?;
        if let Some(entries) = self.directories.get(parent) {
            return entries.as_ref()?.get(name).copied();
        }

        // Large or unusual directories fall back to observing the file.
        if self.directories.len() == 8 {
            self.directories.clear();
        }
        let entries = directory_entries(parent);
        let observation = entries
            .as_ref()
            .and_then(|entries| entries.get(name))
            .copied();
        self.directories.insert(parent.to_owned(), entries);
        observation
    }

    #[cfg(not(windows))]
    pub(in crate::semantic) fn listed(&mut self, _: &Path) -> Option<FileObservation> {
        None
    }
}

#[cfg(windows)]
fn directory_entries(path: &Path) -> Option<DirectoryEntries> {
    use std::os::windows::fs::MetadataExt;

    const MAX_ENTRIES: usize = 4096;
    const REPARSE_POINT: u32 = 0x400;
    let mut entries = DirectoryEntries::new();
    for (index, entry) in path.read_dir().ok()?.enumerate() {
        if index == MAX_ENTRIES {
            return None;
        }
        let entry = entry.ok()?;
        let name = entry.file_name();
        if Path::new(&name)
            .extension()
            .is_some_and(|extension| extension == "go")
            && let Ok(metadata) = entry.metadata()
            && metadata.is_file()
            && metadata.file_attributes() & REPARSE_POINT == 0
        {
            entries.insert(name, FileObservation::from_metadata(metadata));
        }
    }
    Some(entries)
}

#[cfg(windows)]
mod change_watch {
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::sync::mpsc::{self, Sender, SyncSender};
    use std::thread;
    use std::time::SystemTime;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn FindFirstChangeNotificationW(path: *const u16, subtree: i32, filter: u32) -> isize;
        fn FindNextChangeNotification(handle: isize) -> i32;
        fn FindCloseChangeNotification(handle: isize) -> i32;
        fn WaitForSingleObject(handle: isize, timeout_ms: u32) -> u32;
    }

    const WAIT_OBJECT_0: u32 = 0;
    const WAIT_TIMEOUT: u32 = 258;
    // File name, directory name, size, last write, creation.
    const CONTENT_CHANGES: u32 = 0x5b;

    pub(in crate::semantic) struct DirectoryWatch {
        poll: Sender<SyncSender<Option<u64>>>,
    }

    impl DirectoryWatch {
        pub(in crate::semantic) fn new(path: &Path) -> Option<Self> {
            let path = path.to_owned();
            let (poll, requests) = mpsc::channel::<SyncSender<Option<u64>>>();
            let (ready, started) = mpsc::sync_channel(0);
            thread::Builder::new()
                .name("go-sdk-watch".into())
                .spawn(move || {
                    // Windows signals the pending notification if the thread
                    // that armed it exits. Inventory's thread is short-lived;
                    // keep both arming and polling on this watch's own thread.
                    let Some(mut watch) = NativeWatch::new(path) else {
                        let _ = ready.send(false);
                        return;
                    };
                    if ready.send(true).is_ok() {
                        for reply in requests {
                            let _ = reply.send(watch.generation());
                        }
                    }
                })
                .ok()?;
            started.recv().ok()?.then_some(Self { poll })
        }

        pub(in crate::semantic) fn generation(&self) -> Option<u64> {
            let (reply, received) = mpsc::sync_channel(1);
            self.poll.send(reply).ok()?;
            received.recv().ok().flatten()
        }
    }

    struct NativeWatch {
        handle: isize,
        path: PathBuf,
        created: SystemTime,
        generation: Option<u64>,
    }

    impl NativeWatch {
        fn new(path: PathBuf) -> Option<Self> {
            let created = path.symlink_metadata().ok()?.created().ok()?;
            let wide_path: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
            // SAFETY: The nul-terminated buffer lives for the call.
            let handle =
                unsafe { FindFirstChangeNotificationW(wide_path.as_ptr(), 1, CONTENT_CHANGES) };
            (handle != -1).then(|| Self {
                handle,
                path,
                created,
                generation: Some(0),
            })
        }

        fn generation(&mut self) -> Option<u64> {
            let current = self.generation?;
            if self.path.symlink_metadata().ok().and_then(|metadata| {
                let direct_directory = metadata.is_dir() && !metadata.is_symlink();
                direct_directory.then(|| metadata.created().ok()).flatten()
            }) != Some(self.created)
            {
                self.generation = None;
                return None;
            }
            // SAFETY: The handle remains open for the lifetime of self.
            match unsafe { WaitForSingleObject(self.handle, 0) } {
                WAIT_TIMEOUT => Some(current),
                WAIT_OBJECT_0 => {
                    self.generation = if unsafe { FindNextChangeNotification(self.handle) } != 0 {
                        current.checked_add(1)
                    } else {
                        None
                    };
                    self.generation
                }
                _ => {
                    self.generation = None;
                    None
                }
            }
        }
    }

    impl Drop for NativeWatch {
        fn drop(&mut self) {
            // SAFETY: This instance owns the change notification handle.
            unsafe { FindCloseChangeNotification(self.handle) };
        }
    }
}

#[cfg(windows)]
pub(in crate::semantic) use change_watch::DirectoryWatch;

#[cfg(not(windows))]
pub(in crate::semantic) struct DirectoryWatch;

#[cfg(not(windows))]
impl DirectoryWatch {
    pub(in crate::semantic) fn new(_path: &Path) -> Option<Self> {
        None
    }

    pub(in crate::semantic) fn generation(&self) -> Option<u64> {
        None
    }
}

#[cfg(all(test, windows))]
mod tests {
    use std::time::{Duration, Instant};

    use crate::test_support::TestProject;

    use super::*;

    #[test]
    fn sdk_watch_remains_current_after_inventory_thread_exits() {
        let project = TestProject::new();
        let root = project.root.clone();
        let watch = std::thread::spawn(move || DirectoryWatch::new(&root).unwrap())
            .join()
            .unwrap();
        assert_eq!(watch.generation(), Some(0));
    }

    #[test]
    fn native_subtree_watch_reports_changes_and_rearms() {
        let project = TestProject::new();
        let path = project.write("src/lib/value.go", "package lib\n");
        let watch = DirectoryWatch::new(&project.root).unwrap();
        assert_eq!(watch.generation(), Some(0));
        for (expected, contents) in [
            (1, "package lib\nvar First int\n"),
            (2, "package lib\nvar Second string\n"),
        ] {
            std::fs::write(&path, contents).unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                let generation = watch.generation().unwrap();
                if generation == expected {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "watcher missed generation {expected}"
                );
                std::thread::yield_now();
            }
        }
    }
}
