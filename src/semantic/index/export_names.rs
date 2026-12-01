use std::sync::{Arc, atomic::AtomicBool};

use anyhow::Result;

use super::check_optional_cancelled;
use crate::semantic::resolver::is_exported;
use crate::symbols::{FileSymbols, SymbolKind};

#[derive(Debug, Eq, PartialEq)]
pub(in crate::semantic) struct ExportNames {
    pub(in crate::semantic) text: Box<str>,
    pub(in crate::semantic) rows: Box<[ExportName]>,
}

#[derive(Debug, Eq, PartialEq)]
pub(in crate::semantic) struct ExportName {
    pub(in crate::semantic) start: u32,
    pub(in crate::semantic) end: u32,
    pub(in crate::semantic) is_type: bool,
}

pub(in crate::semantic) enum ExportNamesRead {
    Verified(Arc<ExportNames>),
    Unknown,
}

impl ExportNames {
    pub(in crate::semantic) fn from_symbols(
        symbols: &FileSymbols,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Option<Self>> {
        let mut entries = Vec::new();
        for (name, symbol) in symbols.declarations() {
            check_optional_cancelled(cancelled)?;
            if is_exported(name) {
                entries.push((name, matches!(symbol.kind, SymbolKind::Type)));
            }
        }
        entries.sort_unstable_by_key(|&(name, _)| name);
        check_optional_cancelled(cancelled)?;
        Ok(Self::from_sorted(entries))
    }

    pub(in crate::semantic) fn from_sorted<'a>(
        entries: impl IntoIterator<Item = (&'a str, bool)>,
    ) -> Option<Self> {
        let entries = entries.into_iter();
        let mut rows = Vec::with_capacity(entries.size_hint().0);
        let mut text = String::new();
        for (name, is_type) in entries {
            let start = u32::try_from(text.len()).ok()?;
            text.push_str(name);
            let end = u32::try_from(text.len()).ok()?;
            rows.push(ExportName {
                start,
                end,
                is_type,
            });
        }
        Some(Self {
            text: text.into_boxed_str(),
            rows: rows.into_boxed_slice(),
        })
    }

    pub(in crate::semantic) fn len(&self) -> usize {
        self.rows.len()
    }

    pub(in crate::semantic) fn entry(&self, ordinal: usize) -> (&str, bool) {
        let row = &self.rows[ordinal];
        (
            &self.text[row.start as usize..row.end as usize],
            row.is_type,
        )
    }

    #[cfg(test)]
    pub(in crate::semantic) fn iter(&self) -> impl Iterator<Item = (&str, bool)> + '_ {
        (0..self.len()).map(|ordinal| self.entry(ordinal))
    }

    pub(in crate::semantic) fn heap_weight(&self) -> usize {
        size_of_val(self.rows.as_ref()) + self.text.len()
    }
}
