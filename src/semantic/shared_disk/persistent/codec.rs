use sha2::{Digest as _, Sha256};

use crate::semantic::diagnostics::DiagnosticPackageNames;
use crate::semantic::implementation::interface_probe::{
    InterfaceSpellings, ReceiverMethod, TypeReference,
};
use crate::semantic::index::{ExportName, ExportNames};
use crate::semantic::package_index::PackageDeclIndex;
use crate::semantic::resolver::is_exported;
use crate::semantic::shared_disk::SharedDeclarations;
use crate::symbols::DiagnosticOutline;
use std::sync::Arc;

mod declarations;
mod package;
mod symbols;
mod wire;

use declarations::FileDeclarations;
use wire::{Reader, Wire, Writer};

pub(in crate::semantic) type Digest = [u8; 32];
pub(in crate::semantic) const SCHEMA_VERSION: u16 = 5;
pub(in crate::semantic) const MAX_RECORD_BYTES: usize = 8 * 1024 * 1024;
const MAGIC: &[u8; 8] = b"RSGOSTUB";
const PREFIX_SIZE: usize = 16;
const HEADER_SIZE: usize = PREFIX_SIZE + 32;
const METADATA_LENGTH: usize = HEADER_SIZE + 2 * size_of::<Digest>();
const METADATA_START: usize = METADATA_LENGTH + size_of::<u32>();
const RETAINED_BUFFER_BYTES: usize = 512 * 1024;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(in crate::semantic) enum RecordKind {
    File = 1,
    Package = 2,
}

pub(in crate::semantic) struct DecodedRecord<'a> {
    pub(in crate::semantic) revision: &'a Digest,
    pub(in crate::semantic) metadata: &'a [u8],
    pub(in crate::semantic) body: &'a [u8],
}

pub(in crate::semantic) fn sha256(bytes: &[u8]) -> Digest {
    Sha256::digest(bytes).into()
}

fn checksum(prefix: &[u8], payload: &[u8]) -> Digest {
    let mut hash = Sha256::new();
    hash.update(prefix);
    hash.update(payload);
    hash.finalize().into()
}

#[derive(Default)]
pub(super) struct RecordBuffers {
    record: Vec<u8>,
    scratch: Vec<u8>,
}

impl RecordBuffers {
    pub(super) fn bytes(&self) -> &[u8] {
        &self.record
    }

    pub(super) fn capacities(&self) -> (usize, usize) {
        (self.record.capacity(), self.scratch.capacity())
    }

    pub(super) fn reset(&mut self) {
        reset_buffer(&mut self.record);
        self.reset_scratch();
    }

    pub(super) fn reset_scratch(&mut self) {
        reset_buffer(&mut self.scratch);
    }

    fn begin(&mut self, kind: RecordKind, key: &Digest, revision: &Digest) {
        self.record.clear();
        self.record.extend(MAGIC);
        self.record.extend(SCHEMA_VERSION.to_le_bytes());
        self.record.extend([kind as u8, 0]);
        self.record.resize(HEADER_SIZE, 0);
        self.record.extend(key);
        self.record.extend(revision);
        self.record.resize(METADATA_START, 0);
    }

    fn finish(&mut self, metadata_len: usize) {
        let payload_len = (self.record.len() - HEADER_SIZE) as u32;
        self.record[12..PREFIX_SIZE].copy_from_slice(&payload_len.to_le_bytes());
        self.record[METADATA_LENGTH..METADATA_START]
            .copy_from_slice(&(metadata_len as u32).to_le_bytes());
        let hash = checksum(&self.record[..PREFIX_SIZE], &self.record[HEADER_SIZE..]);
        self.record[PREFIX_SIZE..HEADER_SIZE].copy_from_slice(&hash);
    }

    pub(super) fn file(
        &mut self,
        key: &Digest,
        revision: &Digest,
        source: super::SourceRevision,
        fingerprint: u64,
        spellings: &Option<InterfaceSpellings>,
        declarations: &SharedDeclarations,
        outline: &DiagnosticOutline,
    ) -> Option<()> {
        self.begin(RecordKind::File, key, revision);
        super::encode_revision(&mut self.record, source, fingerprint);
        let size_offset = self.record.len();
        self.record.extend(0_u32.to_le_bytes());
        wire::append(
            &declarations.index.export_names,
            &mut self.record,
            &mut self.scratch,
        )?;
        let export_size = u32::try_from(self.record.len() - size_offset - size_of::<u32>()).ok()?;
        self.record[size_offset..size_offset + size_of::<u32>()]
            .copy_from_slice(&export_size.to_le_bytes());
        wire::append(spellings, &mut self.record, &mut self.scratch)?;
        let metadata_len = self.record.len() - METADATA_START;
        wire::append(
            &FileDeclarations::Borrowed(declarations, outline),
            &mut self.record,
            &mut self.scratch,
        )?;
        self.finish(metadata_len);
        Some(())
    }

    pub(super) fn package(
        &mut self,
        key: &Digest,
        revision: &Digest,
        metadata: impl FnOnce(&mut Vec<u8>) -> Option<()>,
        index: &PackageDeclIndex,
        diagnostics: &DiagnosticPackageNames,
    ) -> Option<()> {
        self.begin(RecordKind::Package, key, revision);
        metadata(&mut self.record)?;
        let metadata_len = self.record.len() - METADATA_START;
        wire::append(
            &package::PackageWire::Borrowed(index, Some(diagnostics)),
            &mut self.record,
            &mut self.scratch,
        )?;
        self.finish(metadata_len);
        Some(())
    }

    #[cfg(test)]
    pub(super) fn raw(
        &mut self,
        kind: RecordKind,
        key: &Digest,
        revision: &Digest,
        metadata: &[u8],
        body: &[u8],
    ) -> Option<()> {
        if metadata.len().checked_add(body.len())? > MAX_RECORD_BYTES - METADATA_START {
            return None;
        }
        self.begin(kind, key, revision);
        self.record.extend_from_slice(metadata);
        self.record.extend_from_slice(body);
        self.finish(metadata.len());
        Some(())
    }
}

pub(super) fn split_file_metadata(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let (size, payload) = bytes.split_at_checked(size_of::<u32>())?;
    let size = u32::from_le_bytes(size.try_into().ok()?) as usize;
    payload.split_at_checked(size)
}

pub(super) fn decode_export_names(bytes: &[u8]) -> Option<Option<Arc<ExportNames>>> {
    wire::decode(bytes, None)
}

impl Wire for ExportNames {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Option<()> {
        out.blob(self.text.as_bytes())?;
        out.count(self.len())?;
        for row in &self.rows {
            out.number(row.end.checked_sub(row.start)? as usize)?;
            out.tag(u8::from(row.is_type))?;
        }
        Some(())
    }

    fn read(input: &mut Reader<'_>) -> Option<Self> {
        let text = std::str::from_utf8(input.blob()?).ok()?;
        input.account(text.len())?;
        let count = input.count(size_of::<ExportName>())?;
        let mut rows = Vec::with_capacity(count);
        let mut start = 0_usize;
        let mut previous = "";
        for _ in 0..count {
            let end = start.checked_add(input.number()?)?;
            let name = text.get(start..end)?;
            if name <= previous || !is_exported(name) {
                return None;
            }
            rows.push(ExportName {
                start: start.try_into().ok()?,
                end: end.try_into().ok()?,
                is_type: match input.tag()? {
                    0 => false,
                    1 => true,
                    _ => return None,
                },
            });
            previous = name;
            start = end;
        }
        (start == text.len()).then(|| Self {
            text: text.into(),
            rows: rows.into_boxed_slice(),
        })
    }
}

fn reset_buffer(buffer: &mut Vec<u8>) {
    buffer.clear();
    if buffer.capacity() > RETAINED_BUFFER_BYTES {
        *buffer = Vec::new();
    }
}

#[cfg(test)]
pub(super) fn encode_record(
    kind: RecordKind,
    key: &Digest,
    revision: &Digest,
    metadata: &[u8],
    body: &[u8],
) -> Option<Vec<u8>> {
    let mut buffers = RecordBuffers::default();
    buffers.raw(kind, key, revision, metadata, body)?;
    Some(buffers.record)
}

pub(in crate::semantic) fn decode_record<'a>(
    bytes: &'a [u8],
    kind: RecordKind,
    key: &Digest,
) -> Option<DecodedRecord<'a>> {
    if bytes.len() > MAX_RECORD_BYTES {
        return None;
    }
    let (header, payload) = bytes.split_at_checked(HEADER_SIZE)?;
    let (stored_key, payload) = payload.split_at_checked(32)?;
    let (revision, payload) = payload.split_at_checked(32)?;
    if &header[..8] != MAGIC
        || u16::from_le_bytes(header[8..10].try_into().ok()?) != SCHEMA_VERSION
        || header[10..12] != [kind as u8, 0]
        || u32::from_le_bytes(header[12..16].try_into().ok()?) as usize != bytes.len() - HEADER_SIZE
        || stored_key != key
        || checksum(&header[..PREFIX_SIZE], &bytes[HEADER_SIZE..]) != header[PREFIX_SIZE..]
    {
        return None;
    }
    let (length, payload) = payload.split_at_checked(4)?;
    let (metadata, body) =
        payload.split_at_checked(u32::from_le_bytes(length.try_into().ok()?) as usize)?;
    Some(DecodedRecord {
        revision: revision.try_into().ok()?,
        metadata,
        body,
    })
}

pub(in crate::semantic) fn encode_file(
    core: &SharedDeclarations,
    outline: &DiagnosticOutline,
) -> Option<Vec<u8>> {
    wire::encode(&FileDeclarations::Borrowed(core, outline))
}

pub(in crate::semantic) fn decode_file(
    bytes: &[u8],
    source_len: u64,
) -> Option<(SharedDeclarations, DiagnosticOutline)> {
    let FileDeclarations::Decoded(core, outline) = wire::decode(bytes, Some(source_len))? else {
        return None;
    };
    Some((core, outline))
}

#[cfg(test)]
fn encode_package(value: &PackageDeclIndex) -> Option<Vec<u8>> {
    wire::encode(&package::PackageWire::Borrowed(value, None))
}

pub(super) fn decode_package(bytes: &[u8]) -> Option<package::PackageRecord> {
    match wire::decode(bytes, None)? {
        package::PackageWire::Decoded(record) => Some(record),
        package::PackageWire::Borrowed(..) => None,
    }
}

wire::wire_fields!(InterfaceSpellings, {
    receiver_methods, interface_methods, type_names, uncertain_types, type_references,
    has_local_types, default_imports, alias_imports, dot_imports, local_declarations
});
wire::wire_fields!(ReceiverMethod, { receiver, name, arity });
wire::wire_fields!(TypeReference, { owner, qualifier, target, alias });

impl Wire for (usize, usize, bool) {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Option<()> {
        out.item(&self.0)?;
        out.item(&self.1)?;
        out.item(&self.2)
    }

    fn read(input: &mut Reader<'_>) -> Option<Self> {
        Some((input.item()?, input.item()?, input.item()?))
    }
}

#[cfg(test)]
fn encode_spellings(value: &Option<InterfaceSpellings>) -> Option<Vec<u8>> {
    wire::encode(value)
}

pub(super) fn decode_spellings(bytes: &[u8]) -> Option<Option<InterfaceSpellings>> {
    wire::decode(bytes, None)
}

#[cfg(test)]
mod tests;
