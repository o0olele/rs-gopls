use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock, atomic::AtomicBool};

use super::*;
use crate::semantic::shared_disk::FileObservation;
use crate::semantic::shared_disk::persistent::package::{PackageJournal, count_syscall};
use crate::semantic::shared_disk::persistent::stamp::{SourceRevision, finish_stamp, stamp_hasher};
use crate::semantic::source::check_optional_cancelled;

const FILE_LIST_DIRECTORY: u32 = 0x1;
const FILE_READ_ATTRIBUTES: u32 = 0x80;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ID_EXTD_DIRECTORY_INFO: u32 = 19;
const FILE_ID_EXTD_DIRECTORY_RESTART_INFO: u32 = 20;
const MAX_ENTRIES: usize = 4096;
const FSCTL_READ_UNPRIVILEGED_USN_JOURNAL: u32 = 0x0009_03ab;
const MAX_JOURNAL_SPAN: u64 = 8 * 1024 * 1024;
const MAX_JOURNAL_PAGES: usize = 16;
const CONTENT_CHANGES: u32 = 0x0000_0007;
const NAMING_CHANGES: u32 = 0x0000_3300;
const LINK_CHANGES: u32 = 0x0011_0000;
const DIRECTORY_CHANGES: u32 = CONTENT_CHANGES | NAMING_CHANGES | LINK_CHANGES;
const SCAN_CHANGES: u32 = DIRECTORY_CHANGES | 0x0000_8000; // USN_REASON_BASIC_INFO_CHANGE

pub(in crate::semantic::shared_disk::persistent) struct DirectoryBatch {
    // Holding the directory keeps it from being replaced during validation.
    file: File,
    identity: IdInfo,
    journal: UsnJournal,
    entries: Arc<DirectoryEntries>,
}

pub(in crate::semantic::shared_disk::persistent) struct ScanDirectory {
    identity: IdInfo,
    entries: Arc<DirectoryEntries>,
    cursor: PackageJournal,
    verified_since: PackageJournal,
}

impl ScanDirectory {
    pub fn weight(&self) -> usize {
        self.entries.files.len() + 1
    }
}

#[derive(Default)]
struct DirectoryEntries {
    files: BTreeMap<OsString, DirectoryEntry>,
    ids: OnceLock<HashSet<[u8; 16]>>,
}

struct DirectoryEntry {
    created: i64,
    modified: i64,
    changed: i64,
    len: u64,
    attributes: u32,
    id: [u8; 16],
    scan_stamp: OnceLock<[u8; 32]>,
}

impl DirectoryBatch {
    pub fn open(path: &Path) -> Option<Self> {
        let file = open_directory(path)?;
        if !is_ntfs(&file) {
            return None;
        }
        let identity = file_identity(&file)?;
        let journal = query_journal(&file)?;
        let entries = directory_entries(&file)?;
        Some(Self {
            file,
            identity,
            journal,
            entries: Arc::new(entries),
        })
    }

    pub fn reopen_scan(path: &Path, previous: &ScanDirectory) -> Option<(Self, PackageJournal)> {
        let file = open_directory(path)?;
        let identity = file_identity(&file)?;
        if identity != previous.identity {
            return None;
        }
        let journal = query_journal(&file)?;
        let batch = Self {
            file,
            identity,
            journal,
            entries: previous.entries.clone(),
        };
        if !batch.contains(previous.cursor) {
            return None;
        }
        batch.scan_journal(
            &batch.file,
            previous.cursor,
            journal.next,
            previous.cursor.cursor,
            SCAN_CHANGES,
            None,
        )?;
        Some((batch, previous.verified_since))
    }

    pub fn finish_scan(
        &self,
        directory: &Path,
        verified_since: PackageJournal,
        cancelled: Option<&AtomicBool>,
    ) -> Option<ScanDirectory> {
        let cursor = self.verify_window(directory, self.cursor(), SCAN_CHANGES, cancelled)?;
        Some(ScanDirectory {
            identity: self.identity,
            entries: self.entries.clone(),
            cursor,
            verified_since,
        })
    }

    pub fn entry_count(&self) -> usize {
        self.entries.files.len()
    }

    pub fn cursor(&self) -> PackageJournal {
        PackageJournal {
            id: self.journal.id,
            cursor: self.journal.next,
        }
    }

    pub fn contains(&self, cursor: PackageJournal) -> bool {
        contains_cursor(self.journal, cursor)
    }

    pub fn digest(&self) -> [u8; 32] {
        let mut hash = Sha256::new();
        hash.update(b"rs-gopls directory stamp v1");
        hash.update(self.identity.volume_serial.to_le_bytes());
        hash.update(self.identity.file_id);
        for (name, entry) in &self.entries.files {
            let name = name.as_encoded_bytes();
            hash.update((name.len() as u64).to_le_bytes());
            hash.update(name);
            hash.update(entry.id);
            hash.update(entry.created.to_le_bytes());
            hash.update(entry.modified.to_le_bytes());
            hash.update(entry.changed.to_le_bytes());
            hash.update(entry.len.to_le_bytes());
            hash.update(entry.attributes.to_le_bytes());
        }
        hash.finalize().into()
    }

    pub fn observation(&self, path: &Path) -> Option<FileObservation> {
        let entry = self.entries.files.get(path.file_name()?)?;
        Some(FileObservation::from_windows_times(
            entry.len,
            entry.modified as u64,
            entry.created as u64,
        ))
    }

    pub fn source_stamp(&self, path: &Path, key: &Path) -> Option<[u8; 32]> {
        let entry = self.entries.files.get(path.file_name()?)?;
        Some(self.entry_stamp(entry, key))
    }

    fn entry_stamp(&self, entry: &DirectoryEntry, key: &Path) -> [u8; 32] {
        let mut hash = stamp_hasher(entry.len);
        let basic = BasicInfo {
            creation_time: entry.created,
            last_access_time: 0,
            last_write_time: entry.modified,
            change_time: entry.changed,
            attributes: entry.attributes,
        };
        let id = IdInfo {
            volume_serial: self.identity.volume_serial,
            file_id: entry.id,
        };
        add_stable_metadata(&mut hash, &basic, &id);
        finish_stamp(hash, key)
    }

    pub fn confirms_scan(
        &self,
        directory: &Path,
        path: &Path,
        key: &Path,
        proof: SourceRevision,
        verified_since: &mut Option<PackageJournal>,
    ) -> bool {
        let Some(journal) = proof.journal else {
            return false;
        };
        let saved = PackageJournal {
            id: journal.id,
            cursor: journal.cursor,
        };
        let Some(entry) = path
            .file_name()
            .and_then(|name| self.entries.files.get(name))
        else {
            return false;
        };
        if path.parent() != Some(directory) || !self.contains(saved) {
            return false;
        }
        let stamp = entry
            .scan_stamp
            .get_or_init(|| self.entry_stamp(entry, key));
        if *stamp != proof.stamp && self.entry_stamp(entry, key) != proof.stamp {
            return false;
        }
        // The journal scan covers every file in this directory snapshot. A
        // later cursor from the same journal needs only the per-file stamp.
        if verified_since
            .is_some_and(|verified| verified.id == saved.id && verified.cursor <= saved.cursor)
        {
            return true;
        }
        if self
            .scan_journal(
                &self.file,
                saved,
                self.journal.next,
                self.journal.next,
                SCAN_CHANGES,
                None,
            )
            .is_none()
        {
            return false;
        }
        *verified_since = Some(saved);
        true
    }

    pub fn guard_excluded(&self, directory: &Path, selected: &[PathBuf]) -> Option<Vec<File>> {
        let selected: HashSet<_> = selected
            .iter()
            .map(|path| path.file_name())
            .collect::<Option<_>>()?;
        // At publication an excluded file cannot have a writer that predates
        // the cursor. NTFS can merge subsequent writes into that USN record.
        self.entries
            .files
            .keys()
            .filter(|name| !selected.contains(&name.as_os_str()))
            .map(|name| open_source(&directory.join(name)).ok())
            .collect()
    }

    pub fn unchanged(&self, path: &Path, saved: PackageJournal) -> Option<()> {
        self.verify_window(path, saved, DIRECTORY_CHANGES, None)
            .map(|_| ())
    }

    fn verify_window(
        &self,
        path: &Path,
        saved: PackageJournal,
        reasons: u32,
        cancelled: Option<&AtomicBool>,
    ) -> Option<PackageJournal> {
        check_optional_cancelled(cancelled).ok()?;
        let current = open_directory(path)?;
        if file_identity(&current)? != self.identity {
            return None;
        }
        check_optional_cancelled(cancelled).ok()?;
        let journal = query_journal(&current)?;
        if !contains_cursor(journal, saved) || !contains_cursor(journal, self.cursor()) {
            return None;
        }
        self.scan_journal(
            &current,
            saved,
            journal.next,
            self.journal.next,
            reasons,
            cancelled,
        )?;
        Some(PackageJournal {
            id: journal.id,
            cursor: journal.next,
        })
    }

    fn scan_journal(
        &self,
        directory: &File,
        saved: PackageJournal,
        end: u64,
        naming_since: u64,
        reasons: u32,
        cancelled: Option<&AtomicBool>,
    ) -> Option<()> {
        check_optional_cancelled(cancelled).ok()?;
        let mut cursor = saved.cursor;
        if cursor == end {
            return Some(());
        }
        if end.checked_sub(cursor)? > MAX_JOURNAL_SPAN {
            return None;
        }
        let sources = self
            .entries
            .ids
            .get_or_init(|| self.entries.files.values().map(|entry| entry.id).collect());
        let mut input = ControlOutput([0; 48]);
        input.0[8..12].copy_from_slice(&reasons.to_le_bytes());
        input.0[32..40].copy_from_slice(&saved.id.to_le_bytes());
        // Unprivileged records omit names but preserve full 128-bit IDs in V3.
        input.0[40..44].copy_from_slice(&[3, 0, 3, 0]);
        let mut output = ControlOutput([0; 64 * 1024]);
        for _ in 0..MAX_JOURNAL_PAGES {
            check_optional_cancelled(cancelled).ok()?;
            count_syscall(|counts| counts.journal_reads += 1);
            input.0[..8].copy_from_slice(&cursor.to_le_bytes());
            let bytes = control(
                directory,
                FSCTL_READ_UNPRIVILEGED_USN_JOURNAL,
                &input.0,
                &mut output,
            )?;
            let next = read_usn(bytes, 0)?;
            if next <= cursor {
                return None;
            }
            let mut records = bytes.get(8..)?;
            while !records.is_empty() {
                let size = u32_at(records, 0)? as usize;
                let (entry, rest) = records.split_at_checked(size)?;
                if size < 76 || !size.is_multiple_of(8) || entry.get(4..8)? != [3, 0, 0, 0] {
                    return None;
                }
                let usn = read_usn(entry, 40)?;
                if usn >= end {
                    return Some(());
                }
                let id: [u8; 16] = entry.get(8..24)?.try_into().ok()?;
                let parent: [u8; 16] = entry.get(24..40)?.try_into().ok()?;
                let reason = u32_at(entry, 56)?;
                // A change through another hard link can leave the metadata
                // of the enumerated name untouched. Compare the file ID.
                // Also reject membership changes made during the batch, even
                // when the affected file never appeared in the directory data.
                if sources.contains(&id)
                    || (id == self.identity.file_id
                        && reason & (NAMING_CHANGES | LINK_CHANGES) != 0)
                    || (usn >= naming_since
                        && parent == self.identity.file_id
                        && reason & NAMING_CHANGES != 0)
                {
                    return None;
                }
                records = rest;
            }
            if next >= end {
                return Some(());
            }
            cursor = next;
        }
        None
    }
}

fn contains_cursor(journal: UsnJournal, saved: PackageJournal) -> bool {
    journal.id == saved.id && (journal.earliest..=journal.next).contains(&saved.cursor)
}

fn open_directory(path: &Path) -> Option<File> {
    count_syscall(|counts| counts.opens += 1);
    OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(path)
        .ok()
}

fn directory_entries(file: &File) -> Option<DirectoryEntries> {
    const ERROR_NO_MORE_FILES: i32 = 18;
    let mut entries = DirectoryEntries::default();
    let mut buffer = ControlOutput([0; 32 * 1024]);
    let mut remaining = MAX_ENTRIES;
    let mut class = FILE_ID_EXTD_DIRECTORY_RESTART_INFO;
    loop {
        count_syscall(|counts| counts.directory_queries += 1);
        // SAFETY: The output is 8-byte aligned and writable for the
        // declared size. Each record is bounds-checked before decoding.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                class,
                buffer.0.as_mut_ptr().cast(),
                buffer.0.len() as u32,
            )
        };
        if ok == 0 {
            return (io::Error::last_os_error().raw_os_error() == Some(ERROR_NO_MORE_FILES))
                .then_some(entries);
        }
        class = FILE_ID_EXTD_DIRECTORY_INFO;
        let mut buffer = buffer.0.as_slice();
        loop {
            remaining = remaining.checked_sub(1)?;
            let next = u32_at(buffer, 0)? as usize;
            let record = if next > 0 {
                if !next.is_multiple_of(8) {
                    return None;
                }
                buffer.get(..next)?
            } else {
                buffer
            };
            let attributes = u32_at(record, 56)?;
            let name_len = u32_at(record, 60)? as usize;
            if name_len == 0 || !name_len.is_multiple_of(2) {
                return None;
            }
            let name_bytes = record.get(88..)?.get(..name_len)?;
            if name_bytes.ends_with(&[b'.', 0, b'g', 0, b'o', 0]) {
                if attributes & REPARSE_OR_OFFLINE != 0 {
                    return None;
                }
                if attributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
                    let entry = DirectoryEntry {
                        created: i64_at(record, 8)?,
                        modified: i64_at(record, 24)?,
                        changed: i64_at(record, 32)?,
                        len: i64_at(record, 40)?.try_into().ok()?,
                        attributes,
                        id: record.get(72..88)?.try_into().ok()?,
                        scan_stamp: OnceLock::new(),
                    };
                    if entry.id == [0; 16]
                        || entry.created <= 0
                        || entry.modified <= 0
                        || entry.changed <= 0
                    {
                        return None;
                    }
                    let name: Vec<_> = name_bytes
                        .chunks_exact(2)
                        .map(|unit| u16::from_le_bytes([unit[0], unit[1]]))
                        .collect();
                    let name = OsString::from_wide(&name);
                    if Path::new(&name).extension().is_some_and(|ext| ext == "go")
                        && entries.files.insert(name, entry).is_some()
                    {
                        return None;
                    }
                }
            }
            if next == 0 {
                break;
            }
            buffer = buffer.get(next..)?;
        }
    }
}

fn u32_at(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

fn i64_at(bytes: &[u8], offset: usize) -> Option<i64> {
    Some(i64::from_le_bytes(
        bytes.get(offset..offset + 8)?.try_into().ok()?,
    ))
}

#[cfg(test)]
mod tests {
    use std::fs::{FileTimes, OpenOptions};
    use std::io::Write;

    use super::*;
    use crate::semantic::shared_disk::persistent::SourceProbe;
    use crate::test_support::TestProject;
    use crate::workspace::path_key;

    #[test]
    fn scan_batch_reuses_verified_cursor_and_rejects_rewritten_source() {
        let project = TestProject::new();
        let first = project.write("first.go", "package p\nvar Old = 123\n");
        let second = project.write("second.go", "package p\nvar Other = 1\n");
        let first_key = path_key(&first);
        let second_key = path_key(&second);
        let capture = |path: &Path, key: &Path| {
            let source = SourceProbe::open(path, key).unwrap();
            source.read().unwrap().1
        };
        let first_proof = capture(&first, &first_key);
        let second_proof = capture(&second, &second_key);
        let Some(batch) = DirectoryBatch::open(&project.root) else {
            return;
        };
        if first_proof.journal.is_none() || second_proof.journal.is_none() {
            return;
        }
        let mut verified = None;
        assert!(batch.confirms_scan(
            &project.root,
            &first,
            &first_key,
            first_proof,
            &mut verified
        ));
        let cursor = verified.unwrap();
        assert!(batch.confirms_scan(
            &project.root,
            &second,
            &second_key,
            second_proof,
            &mut verified
        ));
        let reused = verified.unwrap();
        assert_eq!((reused.id, reused.cursor), (cursor.id, cursor.cursor));
        let snapshot = batch.finish_scan(&project.root, reused, None).unwrap();
        let (_, since) = DirectoryBatch::reopen_scan(&project.root, &snapshot).unwrap();
        assert_eq!((since.id, since.cursor), (cursor.id, cursor.cursor));

        let modified = first.metadata().unwrap().modified().unwrap();
        let mut writer = OpenOptions::new().write(true).open(&first).unwrap();
        writer.write_all(b"package p\nvar New = 456\n").unwrap();
        writer.set_modified(modified).unwrap();
        drop(writer);

        assert!(DirectoryBatch::reopen_scan(&project.root, &snapshot).is_none());
        let batch = DirectoryBatch::open(&project.root).unwrap();
        let mut verified = None;
        assert!(!batch.confirms_scan(
            &project.root,
            &first,
            &first_key,
            first_proof,
            &mut verified
        ));
        assert!(verified.is_none());
    }

    #[test]
    fn batch_detects_same_length_rewrite_and_restored_mtime() {
        let original = "package p\nvar Old = 123\n";
        let replacement = "package p\nvar New = 456\n";
        assert_eq!(original.len(), replacement.len());
        let project = TestProject::new();
        let path = project.write("value.go", original);
        let Some(batch) = DirectoryBatch::open(&project.root) else {
            return;
        };
        let saved = batch.cursor();
        assert_eq!(batch.observation(&path), FileObservation::read(&path).ok());
        assert!(batch.unchanged(&project.root, saved).is_some());
        let modified = path.metadata().unwrap().modified().unwrap();
        let mut writer = OpenOptions::new().write(true).open(&path).unwrap();
        writer.write_all(replacement.as_bytes()).unwrap();
        writer
            .set_times(FileTimes::new().set_modified(modified))
            .unwrap();
        drop(writer);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), replacement);
        assert_eq!(path.metadata().unwrap().modified().unwrap(), modified);
        assert!(batch.unchanged(&project.root, saved).is_none());
        // Directory metadata can stay identical across the rewrite. A newly
        // opened batch must still reject the saved cursor using the journal.
        let reopened = DirectoryBatch::open(&project.root).unwrap();
        assert!(reopened.unchanged(&project.root, saved).is_none());
    }

    #[test]
    fn batch_detects_replacement_and_directory_membership_changes() {
        let project = TestProject::new();
        let path = project.write("value.go", "package p\nvar Value = 123\n");
        let Some(batch) = DirectoryBatch::open(&project.root) else {
            return;
        };
        let replacement = project.write("replacement.tmp", "package p\nvar Value = 123\n");
        let modified = path.metadata().unwrap().modified().unwrap();
        OpenOptions::new()
            .write(true)
            .open(&replacement)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        std::fs::rename(replacement, &path).unwrap();
        assert!(batch.unchanged(&project.root, batch.cursor()).is_none());

        let batch = DirectoryBatch::open(&project.root).unwrap();
        let additional = project.write("excluded.go", "//go:build ignore\n\npackage p\n");
        assert!(batch.unchanged(&project.root, batch.cursor()).is_none());
        let batch = DirectoryBatch::open(&project.root).unwrap();
        let renamed = project.root.join("renamed.go");
        std::fs::rename(additional, &renamed).unwrap();
        assert!(batch.unchanged(&project.root, batch.cursor()).is_none());
        let batch = DirectoryBatch::open(&project.root).unwrap();
        std::fs::remove_file(renamed).unwrap();
        assert!(batch.unchanged(&project.root, batch.cursor()).is_none());
    }

    #[test]
    fn batch_usn_detects_active_writer_and_closed_hard_link_rewrite() {
        let project = TestProject::new();
        let path = project.write("pkg/value.go", "package p\nvar Old = 123\n");
        let parent = path.parent().unwrap();
        let link = project.root.join("alias.go");
        std::fs::hard_link(&path, &link).unwrap();
        let Some(batch) = DirectoryBatch::open(parent) else {
            return;
        };
        let modified = path.metadata().unwrap().modified().unwrap();
        let mut writer = OpenOptions::new().write(true).open(&link).unwrap();
        assert!(batch.unchanged(parent, batch.cursor()).is_some());
        writer.write_all(b"package p\nvar New = 456\n").unwrap();
        assert!(batch.unchanged(parent, batch.cursor()).is_none());
        writer.set_modified(modified).unwrap();
        drop(writer);
        assert_eq!(path.metadata().unwrap().modified().unwrap(), modified);
        let restarted = DirectoryBatch::open(parent).unwrap();
        assert!(restarted.unchanged(parent, batch.cursor()).is_none());
    }
}
