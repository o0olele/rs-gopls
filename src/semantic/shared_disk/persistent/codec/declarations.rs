use crate::semantic::disk_selection::{BuildConstraints, PackageSelection};
use crate::semantic::index::{DeclarationSummary, FileIndex};
use crate::semantic::shared_disk::SharedDeclarations;
use crate::semantic::shared_disk::declarations::InitStub;
use crate::semantic::source::{DiagnosticImport, EditorNames, FileName, Import};

use super::wire::{Reader, Wire, Writer, wire_fields};

wire_fields!(FileIndex, { package_name, package_selection, imports, symbols });
wire_fields!(PackageSelection, { package, imports, build, cgo_preamble, embed_directives });
wire_fields!(BuildConstraints, { modern, legacy, binary_only });
wire_fields!(Import, { alias, path, binding });
wire_fields!(DiagnosticImport, { alias, path, decoded_path, spec, literal, binding });
wire_fields!(EditorNames, { raw_imports, imports, files, methods });

impl Wire for SharedDeclarations {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Option<()> {
        if self.scalar_elided {
            return None;
        }
        out.item(&self.reliable_declarations)?;
        out.item(&self.reliable_package_scope)?;
        out.item(&self.index)?;
        out.item(&self.summary)?;
        out.item(&self.editor_names)?;
        out.item(&self.diagnostic_imports)?;
        out.item(&self.outline)?;
        out.item(&self.initializers)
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
        let initializers: Vec<InitStub> = input.item()?;
        if !initializers.is_sorted_by_key(|stub| stub.expression.start) {
            return None;
        }
        let mut declarations = Self {
            index,
            summary,
            scalar_elided: false,
            reliable_declarations,
            reliable_package_scope,
            editor_names,
            diagnostic_imports,
            outline,
            workspace_symbols: None,
            source_digest: Default::default(),
            initializers,
            cache_weight: 0,
        };
        declarations.cache_weight = declarations.measure();
        Some(declarations)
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
