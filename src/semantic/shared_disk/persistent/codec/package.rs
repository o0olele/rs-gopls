use std::collections::HashMap;
use std::path::PathBuf;

use lsp_types::Range;

use crate::semantic::diagnostics::DiagnosticPackageNames;
use crate::semantic::package_index::{FileCandidates, PackageDeclIndex, ReceiverCandidates};
use crate::workspace::path_key;

use super::wire::{Reader, Wire, Writer};

impl Wire for PackageDeclIndex {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Option<()> {
        out.item(&self.files)?;
        write_candidates(&self.declarations, out)?;
        write_candidates(&self.types, out)?;
        out.count(self.members.len())?;
        let mut receivers: Vec<_> = self.members.iter().collect();
        receivers.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
        for (name, receiver) in receivers {
            out.item(name)?;
            write_postings(&receiver.files, out)?;
            write_candidates(&receiver.names, out)?;
        }
        out.item(&self.diagnostics)?;
        out.item(&self.type_sites)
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
                .flatten()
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
                let first = declarations.get(name).and_then(|files| files.first());
                first.is_none() || first != types.get(name).and_then(|files| files.first())
            })
        }) {
            return None;
        }
        Some(Self {
            files,
            declarations,
            types,
            type_sites,
            members,
            diagnostics,
        })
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
        out.item(name)?;
        write_postings(ordinals, out)?;
    }
    Some(())
}

fn read_candidates(file_count: usize, input: &mut Reader<'_>) -> Option<FileCandidates> {
    let count = input.count(2 * (size_of::<(String, Vec<usize>)>() + 1))?;
    let mut candidates = HashMap::with_capacity(count);
    for _ in 0..count {
        let name = input.item()?;
        let postings = read_postings(file_count, input)?;
        if candidates.insert(name, postings).is_some() {
            return None;
        }
    }
    Some(candidates)
}

fn write_postings(ordinals: &[usize], out: &mut Writer<'_>) -> Option<()> {
    out.count(ordinals.len())?;
    let mut base = 0;
    for ordinal in ordinals {
        out.number(ordinal.checked_sub(base)?)?;
        base = ordinal.checked_add(1)?;
    }
    Some(())
}

fn read_postings(file_count: usize, input: &mut Reader<'_>) -> Option<Vec<usize>> {
    let count = input.count(size_of::<usize>())?;
    if count == 0 || count > file_count {
        return None;
    }
    let mut ordinals = Vec::with_capacity(count);
    let mut base = 0usize;
    for _ in 0..count {
        let ordinal = base.checked_add(input.number()?)?;
        if ordinal >= file_count {
            return None;
        }
        ordinals.push(ordinal);
        base = ordinal.checked_add(1)?;
    }
    Some(ordinals)
}
