use std::collections::HashMap;
use std::path::PathBuf;

use lsp_types::Range;

use crate::semantic::diagnostics::DiagnosticPackageNames;
use crate::semantic::package_index::{
    FileCandidates, FileOrdinals, PackageDeclIndex, ReceiverCandidates,
};
use crate::workspace::path_key;

use super::wire::{Reader, Wire, Writer};

pub(in crate::semantic::shared_disk) struct PackageRecord {
    pub(in crate::semantic::shared_disk) index: PackageDeclIndex,
    pub(in crate::semantic::shared_disk) diagnostics: Option<DiagnosticPackageNames>,
}

pub(super) enum PackageWire<'a> {
    Borrowed(&'a PackageDeclIndex, Option<&'a DiagnosticPackageNames>),
    Decoded(PackageRecord),
}

fn write_package<'a>(
    index: &'a PackageDeclIndex,
    diagnostics: Option<&'a DiagnosticPackageNames>,
    out: &mut Writer<'a>,
) -> Option<()> {
    if !index.persistent_eligible {
        return None;
    }
    out.item(&index.files)?;
    write_candidates(&index.declarations, out)?;
    write_candidates(&index.types, out)?;
    out.count(index.members.len())?;
    let mut receivers: Vec<_> = index.members.iter().collect();
    receivers.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
    for (name, receiver) in receivers {
        out.item(name)?;
        write_postings(&receiver.files, out)?;
        write_candidates(&receiver.names, out)?;
    }
    if let Some(diagnostics) = diagnostics {
        out.item(diagnostics)?;
    } else {
        // The v4 slot accepts incomplete names. An empty slot can be decoded
        // without keeping an empty auxiliary projection in memory.
        out.count(0)?; // paths
        out.item(&true)?;
        for _ in 0..4 {
            out.count(0)?;
        }
    }
    out.item(&index.type_sites)
}

impl Wire for PackageWire<'_> {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Option<()> {
        match self {
            Self::Borrowed(index, diagnostics) => write_package(index, *diagnostics, out),
            Self::Decoded(record) => write_package(&record.index, record.diagnostics.as_ref(), out),
        }
    }

    fn read(input: &mut Reader<'_>) -> Option<Self> {
        let files: Vec<_> = input.item()?;
        let declarations = read_candidates(files.len(), input)?;
        let types = read_candidates(files.len(), input)?;
        let count = input.count(2 * (size_of::<(String, ReceiverCandidates)>() + 1))?;
        let mut members = HashMap::with_capacity(count);
        for _ in 0..count {
            let name = input.item()?;
            let receiver = ReceiverCandidates {
                files: read_postings(files.len(), input)?,
                names: read_candidates(files.len(), input)?,
            };
            if receiver
                .names
                .values()
                .flat_map(FileOrdinals::as_slice)
                .any(|ordinal| receiver.files.binary_search(ordinal).is_err())
                || members.insert(name, receiver).is_some()
            {
                return None;
            }
        }
        let diagnostics: DiagnosticPackageNames = input.item()?;
        if (!diagnostics.incomplete && diagnostics.paths.len() != files.len())
            || !diagnostic_paths_match(&files, &diagnostics.paths)
        {
            return None;
        }
        let type_sites: Option<HashMap<String, Range>> = if input.is_empty() {
            None
        } else {
            input.item()?
        };
        if type_sites.as_ref().is_some_and(|sites| {
            sites.keys().any(|name| {
                let first = declarations
                    .get(name.as_str())
                    .and_then(|files| files.as_slice().first());
                first.is_none()
                    || first
                        != types
                            .get(name.as_str())
                            .and_then(|files| files.as_slice().first())
            })
        }) {
            return None;
        }
        let diagnostics =
            (!diagnostics.incomplete || !diagnostics.paths.is_empty()).then_some(diagnostics);
        let index = PackageDeclIndex {
            files,
            persistent_eligible: true,
            declarations,
            types,
            type_sites,
            members,
        };
        Some(Self::Decoded(PackageRecord { index, diagnostics }))
    }
}

fn diagnostic_paths_match(files: &[PathBuf], diagnostics: &[PathBuf]) -> bool {
    let mut keys: Vec<_> = files.iter().map(|path| path_key(path)).collect();
    keys.sort_unstable();
    let mut keys = keys.iter();
    diagnostics.iter().all(|path| keys.any(|key| key == path))
}

impl Wire for DiagnosticPackageNames {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Option<()> {
        out.item(&self.paths)?;
        out.item(&self.incomplete)?;
        out.item(&self.globals)?;
        out.item(&self.first_globals)?;
        out.item(&self.first_methods)?;
        out.item(&self.direct_fields)
    }

    fn read(input: &mut Reader<'_>) -> Option<Self> {
        let paths: Vec<_> = input.item()?;
        let incomplete = input.item()?;
        let globals = input.item()?;
        let first_globals: HashMap<String, usize> = input.item()?;
        let first_methods: HashMap<String, HashMap<String, usize>> = input.item()?;
        let direct_fields = input.item()?;
        if !paths.is_sorted()
            || first_globals
                .values()
                .chain(first_methods.values().flat_map(HashMap::values))
                .any(|&ordinal| ordinal >= paths.len())
        {
            return None;
        }
        Some(Self {
            globals,
            first_globals,
            first_methods,
            direct_fields,
            paths,
            incomplete,
        })
    }
}

fn write_candidates<'a>(candidates: &'a FileCandidates, out: &mut Writer<'a>) -> Option<()> {
    out.count(candidates.len())?;
    let mut entries: Vec<_> = candidates.iter().collect();
    entries.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
    for (name, ordinals) in entries {
        out.string(name)?;
        write_postings(ordinals.as_slice(), out)?;
    }
    Some(())
}

fn read_candidates(file_count: usize, input: &mut Reader<'_>) -> Option<FileCandidates> {
    let count = input.count(2 * (size_of::<(Box<str>, FileOrdinals)>() + 1))?;
    let mut candidates = HashMap::with_capacity(count);
    for _ in 0..count {
        let name = input.string()?.into();
        let count = posting_count(file_count, input)?;
        let mut base = 0;
        let postings = if count == 1 {
            FileOrdinals::One(read_ordinal(file_count, &mut base, input)?)
        } else {
            FileOrdinals::Many(read_ordinals(count, file_count, input)?)
        };
        if candidates.insert(name, postings).is_some() {
            return None;
        }
    }
    Some(candidates)
}

fn write_postings(ordinals: &[u32], out: &mut Writer<'_>) -> Option<()> {
    out.count(ordinals.len())?;
    let mut base = 0;
    for &ordinal in ordinals {
        let ordinal = ordinal as usize;
        out.number(ordinal.checked_sub(base)?)?;
        base = ordinal.checked_add(1)?;
    }
    Some(())
}

fn read_postings(file_count: usize, input: &mut Reader<'_>) -> Option<Vec<u32>> {
    let count = posting_count(file_count, input)?;
    read_ordinals(count, file_count, input)
}

fn posting_count(file_count: usize, input: &mut Reader<'_>) -> Option<usize> {
    let count = input.count(size_of::<u32>())?;
    (count > 0 && count <= file_count).then_some(count)
}

fn read_ordinals(count: usize, file_count: usize, input: &mut Reader<'_>) -> Option<Vec<u32>> {
    let mut ordinals = Vec::with_capacity(count);
    let mut base = 0usize;
    for _ in 0..count {
        ordinals.push(read_ordinal(file_count, &mut base, input)?);
    }
    Some(ordinals)
}

fn read_ordinal(file_count: usize, base: &mut usize, input: &mut Reader<'_>) -> Option<u32> {
    let ordinal = base.checked_add(input.number()?)?;
    if ordinal >= file_count {
        return None;
    }
    *base = ordinal.checked_add(1)?;
    ordinal.try_into().ok()
}
