use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::telemetry;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(super) use windows::directory::{DirectoryBatch, ScanDirectory};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::semantic) struct SourceRevision {
    pub stamp: [u8; 32],
    pub source_sha256: [u8; 32],
    pub journal: Option<JournalStamp>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::semantic) struct JournalStamp {
    pub id: u64,
    pub file_usn: u64,
    pub cursor: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::semantic) enum Verification {
    StrongHit,
    WeakHit,
    Changed { content_read: bool },
}

#[derive(Debug)]
pub(in crate::semantic) struct VerificationError {
    pub error: io::Error,
    pub content_read: bool,
}

#[derive(Clone, Copy)]
struct JournalWindow {
    id: u64,
    file_usn: u64,
    earliest: u64,
    next: u64,
}

impl JournalWindow {
    fn stamp(self) -> JournalStamp {
        JournalStamp {
            id: self.id,
            file_usn: self.file_usn,
            cursor: self.next,
        }
    }

    fn confirms(self, saved: JournalStamp) -> bool {
        self.id == saved.id
            && self.file_usn == saved.file_usn
            && (self.earliest..=self.next).contains(&saved.cursor)
    }
}

pub(in crate::semantic) struct SourceProbe<'a> {
    path: &'a Path,
    key: &'a Path,
    file: File,
    stamp: [u8; 32],
    journal: Option<JournalWindow>,
}

impl<'a> SourceProbe<'a> {
    pub fn open(path: &'a Path, key: &'a Path) -> io::Result<Self> {
        Self::open_with_journal(path, key, true)
    }

    pub fn open_for_content(path: &'a Path, key: &'a Path) -> io::Result<Self> {
        Self::open_with_journal(path, key, false)
    }

    fn open_with_journal(path: &'a Path, key: &'a Path, use_journal: bool) -> io::Result<Self> {
        let file = open_source(path)?;
        let metadata = telemetry::metadata_handle_probe(|| file.metadata())?;
        if !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
        let (stamp, stable_identity) = metadata_stamp(&file, key, &metadata);
        #[cfg(windows)]
        let journal = (use_journal && stable_identity)
            .then(|| windows::journal(&file))
            .flatten();
        #[cfg(not(windows))]
        let journal = {
            let _ = (stable_identity, use_journal);
            None
        };
        Ok(Self {
            path,
            key,
            file,
            stamp,
            journal,
        })
    }

    pub fn into_guard(self) -> File {
        self.file
    }

    pub fn metadata(&self) -> io::Result<fs::Metadata> {
        telemetry::metadata_handle_probe(|| self.file.metadata())
    }

    pub fn loaded_file(&self) -> &File {
        &self.file
    }

    pub fn loaded_revision(&self, bytes: &[u8]) -> io::Result<SourceRevision> {
        self.check_unchanged()?;
        Ok(self.revision(Sha256::digest(bytes).into()))
    }

    pub(in crate::semantic) fn confirms_strong(&self, saved: SourceRevision) -> bool {
        self.stamp == saved.stamp
            && self
                .journal
                .zip(saved.journal)
                .is_some_and(|(current, previous)| current.confirms(previous))
            && self.check_unchanged().is_ok()
    }

    pub fn verify(
        &self,
        saved: SourceRevision,
        force_content: bool,
    ) -> Result<Verification, VerificationError> {
        if self.stamp != saved.stamp {
            return Ok(Verification::Changed {
                content_read: false,
            });
        }
        if !force_content && let Some((current, previous)) = self.journal.zip(saved.journal) {
            if current.confirms(previous) {
                self.check_unchanged().map_err(|error| VerificationError {
                    error,
                    content_read: false,
                })?;
                return Ok(Verification::StrongHit);
            }
            if current.id == previous.id && current.file_usn != previous.file_usn {
                return Ok(Verification::Changed {
                    content_read: false,
                });
            }
        }

        let changed = self.content_fingerprint()? != saved.source_sha256;
        Ok(if changed {
            Verification::Changed { content_read: true }
        } else {
            Verification::WeakHit
        })
    }

    pub(super) fn accepts_fingerprint(&self, saved: SourceRevision, fingerprint: [u8; 32]) -> bool {
        self.stamp == saved.stamp
            && saved.source_sha256 == fingerprint
            && self.check_unchanged().is_ok()
    }

    #[cfg(test)]
    pub fn read(&self) -> io::Result<(Vec<u8>, SourceRevision)> {
        let mut bytes = Vec::new();
        let mut file = &self.file;
        file.seek(SeekFrom::Start(0))?;
        file.read_to_end(&mut bytes)?;
        self.check_unchanged()?;
        let revision = self.revision(Sha256::digest(&bytes).into());
        Ok((bytes, revision))
    }

    /// Existing text may have come from an earlier handle. Only publish a
    /// revision after comparing it with the contents on this handle.
    pub fn verify_bytes(&self, bytes: &[u8]) -> Result<Option<SourceRevision>, VerificationError> {
        let fingerprint = Sha256::digest(bytes).into();
        Ok((self.content_fingerprint()? == fingerprint).then(|| self.revision(fingerprint)))
    }

    fn revision(&self, source_sha256: [u8; 32]) -> SourceRevision {
        SourceRevision {
            stamp: self.stamp,
            source_sha256,
            journal: self.journal.map(JournalWindow::stamp),
        }
    }

    pub fn content_fingerprint(&self) -> Result<[u8; 32], VerificationError> {
        let mut file = &self.file;
        file.seek(SeekFrom::Start(0))
            .map_err(|error| VerificationError {
                error,
                content_read: false,
            })?;
        let mut hash = Sha256::new();
        let mut buf = [0; 16 * 1024];
        loop {
            let bytes = match file.read(&mut buf) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    return Err(VerificationError {
                        error,
                        content_read: true,
                    });
                }
            };
            if bytes == 0 {
                break;
            }
            hash.update(&buf[..bytes]);
        }
        self.check_unchanged().map_err(|error| VerificationError {
            error,
            content_read: true,
        })?;
        Ok(hash.finalize().into())
    }

    fn check_unchanged(&self) -> io::Result<()> {
        let current = open_source(self.path)?;
        let metadata = telemetry::metadata_handle_probe(|| current.metadata())?;
        if metadata.is_file() && metadata_stamp(&current, self.key, &metadata).0 == self.stamp {
            return Ok(());
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "source changed while verifying a persistent declaration",
        ))
    }
}

fn open_source(path: &Path) -> io::Result<File> {
    #[cfg(windows)]
    return windows::open_source(path);

    #[cfg(not(windows))]
    {
        if !telemetry::metadata_path_stat(|| fs::metadata(path))?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
        File::open(path)
    }
}

fn metadata_stamp(file: &File, key: &Path, metadata: &fs::Metadata) -> ([u8; 32], bool) {
    let mut hash = stamp_hasher(metadata.len());
    #[cfg(windows)]
    let stable_identity = windows::add_metadata(&mut hash, file, metadata);
    #[cfg(not(windows))]
    {
        let _ = file;
        add_time(&mut hash, metadata.modified());
        add_time(&mut hash, metadata.created());
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            hash.update(metadata.dev().to_le_bytes());
            hash.update(metadata.ino().to_le_bytes());
            hash.update(metadata.ctime().to_le_bytes());
            hash.update(metadata.ctime_nsec().to_le_bytes());
        }
    }
    #[cfg(not(windows))]
    let stable_identity = false;
    (finish_stamp(hash, key), stable_identity)
}

fn stamp_hasher(len: u64) -> Sha256 {
    let mut hash = Sha256::new();
    hash.update(b"rs-gopls source stamp v1");
    hash.update(len.to_le_bytes());
    hash
}

fn finish_stamp(mut hash: Sha256, key: &Path) -> [u8; 32] {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let mut bytes = [0; 512];
        let mut len = 0;
        for unit in key.as_os_str().encode_wide() {
            bytes[len..len + 2].copy_from_slice(&unit.to_le_bytes());
            len += 2;
            if len == bytes.len() {
                hash.update(bytes);
                len = 0;
            }
        }
        hash.update(&bytes[..len]);
    }
    #[cfg(not(windows))]
    hash.update(key.as_os_str().as_encoded_bytes());
    hash.finalize().into()
}

#[cfg(not(windows))]
fn add_time(hash: &mut Sha256, time: io::Result<std::time::SystemTime>) {
    use std::time::UNIX_EPOCH;
    match time.map(|time| time.duration_since(UNIX_EPOCH)) {
        Ok(Ok(since)) => {
            hash.update([1]);
            hash.update(since.as_nanos().to_le_bytes());
        }
        Ok(Err(before)) => {
            hash.update([2]);
            hash.update(before.duration().as_nanos().to_le_bytes());
        }
        Err(_) => hash.update([0]),
    }
}

#[cfg(test)]
mod tests;
