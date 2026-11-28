use std::fs::{self, FileTimes, OpenOptions};

use super::*;
use crate::test_support::TestProject;
use crate::workspace::path_key;

const ORIGINAL: &str = "package sample\nconst First = 11\n";
const REPLACEMENT: &str = "package sample\nconst Other = 22\n";

#[test]
fn source_fingerprint_verifies_existing_text_and_same_content() {
    let project = TestProject::new();
    let path = project.write("source.go", ORIGINAL);
    let key = path_key(&path);
    let (bytes, saved) = SourceProbe::open(&path, &key).unwrap().read().unwrap();
    assert_eq!(bytes, ORIGINAL.as_bytes());

    let probe = SourceProbe::open(&path, &key).unwrap();
    assert_eq!(probe.stamp, saved.stamp);
    assert_eq!(
        probe.verify(saved, false).unwrap(),
        if saved.journal.is_some() {
            Verification::StrongHit
        } else {
            Verification::WeakHit
        }
    );
    assert_eq!(probe.verify(saved, true).unwrap(), Verification::WeakHit);
    assert_eq!(
        probe
            .verify_bytes(ORIGINAL.as_bytes())
            .unwrap()
            .unwrap()
            .source_sha256,
        saved.source_sha256
    );
    assert!(
        probe
            .verify_bytes(REPLACEMENT.as_bytes())
            .unwrap()
            .is_none()
    );
}

#[test]
fn stamp_rejects_same_length_edit_with_restored_mtime() {
    let project = TestProject::new();
    let path = project.write("source.go", ORIGINAL);
    let key = path_key(&path);
    let original_mtime = fs::metadata(&path).unwrap().modified().unwrap();
    let (_, saved) = SourceProbe::open(&path, &key).unwrap().read().unwrap();

    assert_eq!(ORIGINAL.len(), REPLACEMENT.len());
    fs::write(&path, REPLACEMENT).unwrap();
    OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_times(FileTimes::new().set_modified(original_mtime))
        .unwrap();
    assert_eq!(
        fs::metadata(&path).unwrap().modified().unwrap(),
        original_mtime
    );

    let probe = SourceProbe::open(&path, &key).unwrap();
    assert!(matches!(
        probe.verify(saved, false).unwrap(),
        Verification::Changed { .. }
    ));
    // Even if a filesystem reports unchanged metadata, fingerprint checking
    // rejects the old revision when the journal cannot prove it.
    let unverifiable = SourceRevision {
        stamp: probe.stamp,
        journal: None,
        ..saved
    };
    assert_eq!(
        probe.verify(unverifiable, false).unwrap(),
        Verification::Changed { content_read: true }
    );
}

#[test]
fn stamp_tracks_replaced_file_identity() {
    let project = TestProject::new();
    let path = project.write("source.go", ORIGINAL);
    let key = path_key(&path);
    let mtime = fs::metadata(&path).unwrap().modified().unwrap();
    let (_, saved) = SourceProbe::open(&path, &key).unwrap().read().unwrap();
    let replacement = project.write("replacement.go", REPLACEMENT);
    OpenOptions::new()
        .write(true)
        .open(&replacement)
        .unwrap()
        .set_times(FileTimes::new().set_modified(mtime))
        .unwrap();
    fs::rename(replacement, &path).unwrap();

    let probe = SourceProbe::open(&path, &key).unwrap();
    #[cfg(any(windows, unix))]
    assert_ne!(probe.stamp, saved.stamp);
    assert!(matches!(
        probe.verify(saved, false).unwrap(),
        Verification::Changed { .. }
    ));
}

#[test]
fn journal_proof_expires_after_a_gap_or_reset() {
    let before = JournalWindow {
        id: 21,
        file_usn: 9,
        earliest: 11,
        next: 14,
    };
    let saved = before.stamp();
    let advancing = JournalWindow {
        earliest: 14,
        next: 20,
        ..before
    };
    assert!(advancing.confirms(saved));
    assert!(
        !JournalWindow {
            earliest: 15,
            ..advancing
        }
        .confirms(saved)
    );
    assert!(
        !JournalWindow {
            id: 22,
            ..advancing
        }
        .confirms(saved)
    );
    assert!(
        !JournalWindow {
            file_usn: 19,
            ..advancing
        }
        .confirms(saved)
    );
    assert!(!JournalWindow { next: 13, ..before }.confirms(saved));
}

#[cfg(windows)]
#[test]
fn windows_source_guard_rejects_simultaneous_write_handle() {
    let project = TestProject::new();
    let path = project.write("source.go", ORIGINAL);
    let key = path_key(&path);
    let writer = OpenOptions::new().write(true).open(&path).unwrap();
    let Err(error) = SourceProbe::open(&path, &key) else {
        panic!("a file opened for writing must not admit a stamp guard");
    };
    assert_eq!(error.raw_os_error(), Some(32));
    drop(writer);
    assert!(SourceProbe::open(&path, &key).is_ok());
}
