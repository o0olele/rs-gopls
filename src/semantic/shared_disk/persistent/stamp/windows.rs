use std::ffi::c_void;
use std::fs::{File, Metadata, OpenOptions};
use std::io;
use std::mem::{MaybeUninit, size_of, size_of_val};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, RawHandle};
use std::path::Path;
use std::ptr::{null, null_mut};

use sha2::{Digest, Sha256};

use super::JournalWindow;

pub(in crate::semantic::shared_disk::persistent) mod directory;

const FILE_SHARE_READ: u32 = 0x1;
const FILE_SHARE_WRITE: u32 = 0x2;
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
const FILE_BASIC_INFO: u32 = 0;
const FILE_ID_INFO: u32 = 18;
const FSCTL_READ_FILE_USN_DATA: u32 = 0x0009_00eb;
const FSCTL_QUERY_USN_JOURNAL: u32 = 0x0009_00f4;

#[repr(C)]
struct BasicInfo {
    creation_time: i64,
    last_access_time: i64,
    last_write_time: i64,
    change_time: i64,
    attributes: u32,
}

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
struct IdInfo {
    volume_serial: u64,
    file_id: [u8; 16],
}

#[repr(align(8))]
struct ControlOutput<const N: usize>([u8; N]);

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetFileInformationByHandleEx(
        file: RawHandle,
        class: u32,
        info: *mut c_void,
        size: u32,
    ) -> i32;

    fn GetVolumeInformationByHandleW(
        file: RawHandle,
        name: *mut u16,
        name_len: u32,
        serial: *mut u32,
        max_component_len: *mut u32,
        fs_flags: *mut u32,
        fs_name: *mut u16,
        fs_name_len: u32,
    ) -> i32;

    fn DeviceIoControl(
        file: RawHandle,
        control: u32,
        input: *const c_void,
        input_len: u32,
        output: *mut c_void,
        output_len: u32,
        returned: *mut u32,
        overlapped: *mut c_void,
    ) -> i32;
}

pub(super) fn open_source(path: &Path) -> io::Result<File> {
    // A metadata proof cannot be used in the presence of a write handle,
    // writable mapping, or delete handle. Use the ordinary loader if opening
    // this short-lived read handle fails with a sharing violation.
    super::super::package::count_syscall(|counts| counts.opens += 1);
    OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(path)
}

pub(super) fn add_metadata(hash: &mut Sha256, file: &File, metadata: &Metadata) -> bool {
    let mut basic = MaybeUninit::<BasicInfo>::uninit();
    // SAFETY: The writable buffer matches the structure and size of the
    // requested information class. The handle lives throughout the call.
    let basic = unsafe {
        let has_basic = GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FILE_BASIC_INFO,
            basic.as_mut_ptr().cast(),
            size_of::<BasicInfo>() as u32,
        ) != 0;
        has_basic.then(|| basic.assume_init())
    };

    if let (Some(basic), Some(id)) = (basic, file_identity(file)) {
        add_stable_metadata(hash, &basic, &id);
        return basic.creation_time > 0
            && basic.last_write_time > 0
            && basic.change_time > 0
            && basic.attributes & REPARSE_OR_OFFLINE == 0
            && id.file_id != [0; 16];
    }

    hash.update([0]);
    hash.update(metadata.creation_time().to_le_bytes());
    hash.update(metadata.last_write_time().to_le_bytes());
    hash.update(metadata.file_attributes().to_le_bytes());
    false
}

fn add_stable_metadata(hash: &mut Sha256, basic: &BasicInfo, id: &IdInfo) {
    hash.update([1]);
    hash.update(basic.creation_time.to_le_bytes());
    hash.update(basic.last_write_time.to_le_bytes());
    hash.update(basic.change_time.to_le_bytes());
    hash.update(basic.attributes.to_le_bytes());
    hash.update(id.volume_serial.to_le_bytes());
    hash.update(id.file_id);
}

const REPARSE_OR_OFFLINE: u32 = 0x400 | 0x1000 | 0x40000 | 0x400000;

fn file_identity(file: &File) -> Option<IdInfo> {
    let mut id = MaybeUninit::<IdInfo>::uninit();
    // SAFETY: The output buffer matches FILE_ID_INFO and remains writable
    // throughout the synchronous call.
    unsafe {
        let has_id = GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FILE_ID_INFO,
            id.as_mut_ptr().cast(),
            size_of::<IdInfo>() as u32,
        ) != 0;
        has_id.then(|| id.assume_init())
    }
}

pub(super) fn journal(file: &File) -> Option<JournalWindow> {
    if !is_ntfs(file) {
        return None;
    }
    let before = query_journal(file)?;
    let file_usn = read_file_usn(file)?;
    let after = query_journal(file)?;
    if before.id != after.id || before.next > after.next || file_usn >= after.next {
        return None;
    }
    Some(JournalWindow {
        id: after.id,
        file_usn,
        earliest: after.earliest,
        next: after.next,
    })
}

fn is_ntfs(file: &File) -> bool {
    let mut fs_name = [0; 16];
    // SAFETY: The writable filesystem name buffer has the supplied number
    // of UTF-16 units. The other outputs are optional and unused.
    let ok = unsafe {
        GetVolumeInformationByHandleW(
            file.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            null_mut(),
            null_mut(),
            fs_name.as_mut_ptr(),
            fs_name.len() as u32,
        )
    };
    ok != 0 && fs_name[..5] == [b'N' as u16, b'T' as u16, b'F' as u16, b'S' as u16, 0]
}

#[derive(Clone, Copy)]
struct UsnJournal {
    id: u64,
    earliest: u64,
    next: u64,
}

fn query_journal(file: &File) -> Option<UsnJournal> {
    super::super::package::count_syscall(|counts| counts.journal_queries += 1);
    let mut output = ControlOutput([0; 128]);
    let bytes = control(file, FSCTL_QUERY_USN_JOURNAL, &[], &mut output)?;
    let id = u64::from_le_bytes(bytes.get(0..8)?.try_into().ok()?);
    let first = read_usn(bytes, 8)?;
    let next = read_usn(bytes, 16)?;
    let earliest = first.max(read_usn(bytes, 24)?);
    (id != 0 && next >= earliest && next != 0).then_some(UsnJournal { id, earliest, next })
}

fn read_file_usn(file: &File) -> Option<u64> {
    super::super::package::count_syscall(|counts| counts.file_usn_queries += 1);
    let versions = ControlOutput([2, 0, 3, 0]);
    let mut output = ControlOutput([0; 4096]);
    let bytes = control(file, FSCTL_READ_FILE_USN_DATA, &versions.0, &mut output)?;
    let len = u32::from_le_bytes(bytes.get(0..4)?.try_into().ok()?) as usize;
    let record = bytes.get(..len)?;
    match u16::from_le_bytes(record.get(4..6)?.try_into().ok()?) {
        2 => read_usn(record, 24),
        3 => read_usn(record, 40),
        _ => None,
    }
}

fn read_usn(bytes: &[u8], offset: usize) -> Option<u64> {
    i64::from_le_bytes(bytes.get(offset..offset + 8)?.try_into().ok()?)
        .try_into()
        .ok()
}

fn control<'a, const N: usize>(
    file: &File,
    code: u32,
    input: &[u8],
    output: &'a mut ControlOutput<N>,
) -> Option<&'a [u8]> {
    let mut returned = 0;
    let input_ptr = if input.is_empty() {
        null()
    } else {
        input.as_ptr().cast()
    };
    // SAFETY: The input and output remain valid for the synchronous call.
    // The output is aligned for the USN records and initialized to zero.
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            code,
            input_ptr,
            size_of_val(input) as u32,
            output.0.as_mut_ptr().cast(),
            N as u32,
            &mut returned,
            null_mut(),
        )
    };
    (ok != 0)
        .then(|| output.0.get(..returned as usize))
        .flatten()
}
