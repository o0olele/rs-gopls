use std::collections::HashSet;

use crate::semantic::disk_selection::{BuildConstraints, PackageSelection};
use crate::semantic::index::{CompletionMetadata, CompletionRow, DeclarationSummary, FileIndex};
use crate::semantic::shared_disk::SharedDeclarations;
use crate::semantic::shared_disk::declarations::InitStub;
use crate::semantic::source::{DiagnosticImport, EditorNames, FileName, Import};
use crate::symbols::DiagnosticOutline;

use super::wire::{Reader, Wire, Writer, wire_fields};

impl Wire for FileIndex {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Option<()> {
        out.item(&self.package_name)?;
        out.item(&self.package_selection)?;
        out.item(&self.imports)?;
        out.item(&self.symbols)?;
        out.item(&self.completion)
    }

    fn read(input: &mut Reader<'_>) -> Option<Self> {
        Some(Self {
            package_name: input.item()?,
            package_selection: input.item()?,
            imports: input.item()?,
            symbols: input.item()?,
            completion: input.item()?,
            export_names: None,
        })
    }
}
wire_fields!(PackageSelection, { package, imports, build, cgo_preamble, embed_directives });
wire_fields!(BuildConstraints, { modern, legacy, binary_only });
wire_fields!(Import, { alias, path, binding });
wire_fields!(DiagnosticImport, { alias, path, decoded_path, spec, literal, binding });
wire_fields!(EditorNames, { raw_imports, imports, files, methods });

impl Wire for CompletionMetadata {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Option<()> {
        out.count(self.offsets.len().checked_sub(1)?)?;
        out.blob(self.text.as_bytes())?;
        for offsets in self.offsets.windows(2) {
            out.number(offsets[1].checked_sub(offsets[0])? as usize)?;
        }
        out.count(self.rows.len())?;
        for row in &self.rows {
            out.item(&row.range)?;
            out.item(&row.detail_id)?;
            out.item(&row.suffix_id)?;
            out.tag(row.flags)?;
        }
        Some(())
    }

    fn read(input: &mut Reader<'_>) -> Option<Self> {
        let count = input.count(size_of::<u32>() + 3 * size_of::<&str>())?;
        let text = std::str::from_utf8(input.blob()?).ok()?;
        input.account(size_of::<u32>() + text.len())?;
        let mut offsets = Vec::with_capacity(count + 1);
        let mut unique = HashSet::with_capacity(count);
        offsets.push(0);
        let mut offset = 0_usize;
        for _ in 0..count {
            let end = offset.checked_add(input.number()?)?;
            if !unique.insert(text.get(offset..end)?) {
                return None;
            }
            offsets.push(u32::try_from(end).ok()?);
            offset = end;
        }
        if offset != text.len() {
            return None;
        }
        drop(unique);

        let row_count = input.count(size_of::<CompletionRow>())?;
        let mut rows = Vec::<CompletionRow>::with_capacity(row_count);
        for _ in 0..row_count {
            let row = CompletionRow {
                range: input.item()?,
                detail_id: input.item()?,
                suffix_id: input.item()?,
                flags: input.tag()?,
            };
            if row.flags & !CompletionRow::VALID_FLAGS != 0
                || row.detail_id as usize > count
                || row.suffix_id as usize > count
                || rows
                    .last()
                    .is_some_and(|previous| previous.key() >= row.key())
            {
                return None;
            }
            rows.push(row);
        }
        Some(Self {
            rows: rows.into_boxed_slice(),
            offsets: offsets.into_boxed_slice(),
            text: text.into(),
        })
    }
}

pub(super) enum FileDeclarations<'a> {
    Borrowed(&'a SharedDeclarations, &'a DiagnosticOutline),
    Decoded(SharedDeclarations, DiagnosticOutline),
}

impl Wire for FileDeclarations<'_> {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Option<()> {
        let (core, outline) = match self {
            Self::Borrowed(core, outline) => (*core, *outline),
            Self::Decoded(core, outline) => (core, outline),
        };
        if core.scalar_elided {
            return None;
        }
        out.item(&core.reliable_declarations)?;
        out.item(&core.reliable_package_scope)?;
        out.item(&core.index)?;
        out.item(&core.summary)?;
        out.item(&core.editor_names)?;
        out.item(&core.diagnostic_imports)?;
        out.item(outline)?;
        out.item(&core.initializers)
    }

    fn read(input: &mut Reader<'_>) -> Option<Self> {
        let reliable_declarations: bool = input.item()?;
        let reliable_package_scope: bool = input.item()?;
        if reliable_package_scope && !reliable_declarations {
            return None;
        }
        let index = input.item()?;
        let summary = input.item()?;
        let editor_names = input.item()?;
        let diagnostic_imports = input.item()?;
        let outline = input.item()?;
        let initializers: Box<[InitStub]> = input.item()?;
        if !initializers.is_sorted_by_key(|stub| stub.expression.start) {
            return None;
        }
        let mut declarations = SharedDeclarations {
            index,
            summary,
            scalar_elided: false,
            reliable_declarations,
            reliable_package_scope,
            editor_names,
            diagnostic_imports,
            workspace_symbols: None,
            source_digest: Default::default(),
            initializers,
            cache_weight: 0,
        };
        declarations.cache_weight = declarations.measure();
        Some(Self::Decoded(declarations, outline))
    }
}

impl Wire for FileName {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Option<()> {
        match self {
            Self::Declaration(range) => {
                out.tag(0)?;
                out.item(range)
            }
            Self::Incomplete => out.tag(1),
            Self::Ambiguous => out.tag(2),
        }
    }

    fn read(input: &mut Reader<'_>) -> Option<Self> {
        match input.tag()? {
            0 => Some(Self::Declaration(input.item()?)),
            1 => Some(Self::Incomplete),
            2 => Some(Self::Ambiguous),
            _ => None,
        }
    }
}

impl Wire for DeclarationSummary {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Option<()> {
        out.blob(self.records())
    }

    fn read(input: &mut Reader<'_>) -> Option<Self> {
        let bytes = input.blob()?;
        input.account(bytes.len())?;
        Self::from_records(bytes.into())
    }
}

impl Wire for InitStub {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Option<()> {
        out.item(&self.expression)?;
        out.tag(match self.untyped_default {
            None => 0,
            Some("int") => 1,
            Some("rune") => 2,
            Some("float64") => 3,
            Some("complex128") => 4,
            Some("string") => 5,
            Some("bool") => 6,
            _ => return None,
        })
    }

    fn read(input: &mut Reader<'_>) -> Option<Self> {
        let expression = input.item()?;
        let untyped_default = match input.tag()? {
            0 => None,
            1 => Some("int"),
            2 => Some("rune"),
            3 => Some("float64"),
            4 => Some("complex128"),
            5 => Some("string"),
            6 => Some("bool"),
            _ => return None,
        };
        Some(Self {
            expression,
            untyped_default,
        })
    }
}
