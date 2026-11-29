use sha2::{Digest as _, Sha256};

use crate::semantic::implementation::interface_probe::{
    InterfaceSpellings, ReceiverMethod, TypeReference,
};
use crate::semantic::package_index::PackageDeclIndex;
use crate::semantic::shared_disk::SharedDeclarations;

mod declarations;
mod package;
mod symbols;
mod wire;

use wire::{Reader, Wire, Writer};

pub(in crate::semantic) type Digest = [u8; 32];
pub(in crate::semantic) const SCHEMA_VERSION: u16 = 3;
pub(in crate::semantic) const MAX_RECORD_BYTES: usize = 8 * 1024 * 1024;
const MAGIC: &[u8; 8] = b"RSGOSTUB";
const PREFIX_SIZE: usize = 16;
const HEADER_SIZE: usize = PREFIX_SIZE + 32;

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

pub(in crate::semantic) fn encode_record(
    kind: RecordKind,
    key: &Digest,
    revision: &Digest,
    metadata: &[u8],
    body: &[u8],
) -> Option<Vec<u8>> {
    let payload_size = 68usize
        .checked_add(metadata.len())?
        .checked_add(body.len())?;
    let size = HEADER_SIZE.checked_add(payload_size)?;
    if size > MAX_RECORD_BYTES {
        return None;
    }
    let mut bytes = Vec::with_capacity(size);
    bytes.extend(MAGIC);
    bytes.extend(SCHEMA_VERSION.to_le_bytes());
    bytes.extend([kind as u8, 0]);
    bytes.extend(u32::try_from(payload_size).ok()?.to_le_bytes());
    bytes.resize(HEADER_SIZE, 0);
    bytes.extend(key);
    bytes.extend(revision);
    bytes.extend(u32::try_from(metadata.len()).ok()?.to_le_bytes());
    bytes.extend(metadata);
    bytes.extend(body);
    let hash = checksum(&bytes[..PREFIX_SIZE], &bytes[HEADER_SIZE..]);
    bytes[PREFIX_SIZE..HEADER_SIZE].copy_from_slice(&hash);
    Some(bytes)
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

pub(in crate::semantic) fn encode_file(value: &SharedDeclarations) -> Option<Vec<u8>> {
    wire::encode(value)
}

pub(in crate::semantic) fn decode_file(
    bytes: &[u8],
    source_len: u64,
) -> Option<SharedDeclarations> {
    wire::decode(bytes, Some(source_len))
}

pub(in crate::semantic) fn encode_package(value: &PackageDeclIndex) -> Option<Vec<u8>> {
    wire::encode(value)
}

pub(in crate::semantic) fn decode_package(bytes: &[u8]) -> Option<PackageDeclIndex> {
    wire::decode(bytes, None)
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

pub(super) fn encode_spellings(value: &Option<InterfaceSpellings>) -> Option<Vec<u8>> {
    wire::encode(value)
}

pub(super) fn decode_spellings(bytes: &[u8]) -> Option<Option<InterfaceSpellings>> {
    wire::decode(bytes, None)
}

#[cfg(test)]
mod tests;
