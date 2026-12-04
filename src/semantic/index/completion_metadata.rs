use std::collections::HashMap;
use std::sync::atomic::AtomicBool;

use anyhow::Result;
use lsp_types::{CompletionItemKind, Position, Range};

use crate::semantic::completion::render::{Description, describe};
use crate::semantic::presentation::collect_member_names;
use crate::semantic::source::{Source, check_cancelled, node_text};
use crate::symbols::FileSymbols;

const CONSTANT: u8 = 1 << 0;
const DEPRECATED: u8 = 1 << 1;
const HAS_PARAMETERS: u8 = 1 << 2;
const VAR_DETAIL: u8 = 1 << 3;
const CONST_DETAIL: u8 = 2 << 3;
const FIELD_DETAIL: u8 = 3 << 3;
const DETAIL_STYLE: u8 = 3 << 3;

#[derive(Debug, Eq, PartialEq)]
#[repr(C)]
pub(in crate::semantic) struct CompletionRow {
    pub(in crate::semantic) range: Range,
    pub(in crate::semantic) detail_id: u32,
    pub(in crate::semantic) suffix_id: u32,
    pub(in crate::semantic) flags: u8,
}

impl CompletionRow {
    pub(in crate::semantic) const VALID_FLAGS: u8 =
        CONSTANT | DEPRECATED | HAS_PARAMETERS | DETAIL_STYLE;

    pub(in crate::semantic) fn key(&self) -> (Position, Position) {
        range_key(self.range)
    }
}

/// Declaration descriptions for one exact syntax revision. IDs are one-based
/// and index the consecutive UTF-8 slices in the text pool.
#[derive(Debug, Eq, PartialEq)]
pub(in crate::semantic) struct CompletionMetadata {
    pub(in crate::semantic) rows: Box<[CompletionRow]>,
    pub(in crate::semantic) offsets: Box<[u32]>,
    pub(in crate::semantic) text: Box<str>,
}

impl CompletionMetadata {
    pub(super) fn collect(
        source: &Source,
        symbols: &FileSymbols,
        cancelled: &AtomicBool,
    ) -> Result<Self> {
        let mut declarations = Vec::new();
        for (name, symbol) in symbols.declarations().chain(symbols.members()) {
            check_cancelled(cancelled)?;
            declarations.push((symbol.range, name));
        }
        collect_member_names(source.tree.root_node(), cancelled, |name| {
            declarations.push((source.range(name), node_text(name, &source.text)));
        })?;
        declarations.sort_by_key(|&(range, _)| range_key(range));
        declarations.dedup_by_key(|&mut (range, _)| range);

        let mut rows = Vec::with_capacity(declarations.len());
        let mut strings = StringPool::new();
        let detect_deprecation = source.text.contains("Deprecated:");
        for (range, name) in declarations {
            check_cancelled(cancelled)?;
            let description = describe(
                source,
                range,
                name,
                CompletionItemKind::TEXT,
                detect_deprecation,
            );
            let (style, detail) = detail_fragment(description.detail.as_deref(), name);
            let Some(detail_id) = strings.intern(detail) else {
                continue;
            };
            let Some(suffix_id) = strings.intern(description.label_suffix.as_deref()) else {
                continue;
            };
            let mut flags = style;
            if description.kind == CompletionItemKind::CONSTANT {
                flags |= CONSTANT;
            }
            if description.deprecated {
                flags |= DEPRECATED;
            }
            if description.has_parameters {
                flags |= HAS_PARAMETERS;
            }
            rows.push(CompletionRow {
                range,
                detail_id,
                suffix_id,
                flags,
            });
        }
        check_cancelled(cancelled)?;
        Ok(Self {
            rows: rows.into_boxed_slice(),
            offsets: strings.offsets.into_boxed_slice(),
            text: strings.text.into_boxed_str(),
        })
    }

    pub(super) fn description(
        &self,
        range: Range,
        name: &str,
        default_kind: CompletionItemKind,
        detect_deprecation: bool,
    ) -> Option<Description> {
        let index = self
            .rows
            .binary_search_by_key(&range_key(range), CompletionRow::key)
            .ok()?;
        let row = &self.rows[index];
        let text = self.string(row.detail_id);
        let keyword = match row.flags & DETAIL_STYLE {
            VAR_DETAIL => "var",
            CONST_DETAIL => "const",
            FIELD_DETAIL => "field",
            _ => "",
        };
        let detail = if keyword.is_empty() {
            text.map(str::to_owned)
        } else {
            Some(match text {
                Some(text) => format!("{keyword} {name} {text}"),
                None => format!("{keyword} {name}"),
            })
        };
        let kind = if row.flags & CONSTANT != 0 {
            CompletionItemKind::CONSTANT
        } else {
            default_kind
        };
        Some(Description {
            kind,
            detail,
            label_suffix: self.string(row.suffix_id).map(str::to_owned),
            deprecated: detect_deprecation && row.flags & DEPRECATED != 0,
            has_parameters: row.flags & HAS_PARAMETERS != 0,
        })
    }

    pub(in crate::semantic) fn heap_weight(&self) -> usize {
        size_of_val(self.rows.as_ref()) + size_of_val(self.offsets.as_ref()) + self.text.len()
    }

    fn string(&self, id: u32) -> Option<&str> {
        let end = id as usize;
        let start = end.checked_sub(1)?;
        self.text
            .get(*self.offsets.get(start)? as usize..*self.offsets.get(end)? as usize)
    }
}

fn range_key(range: Range) -> (Position, Position) {
    (range.start, range.end)
}

fn detail_fragment<'a>(detail: Option<&'a str>, name: &str) -> (u8, Option<&'a str>) {
    if let Some(detail) = detail {
        for (prefix, style) in [
            ("var ", VAR_DETAIL),
            ("const ", CONST_DETAIL),
            ("field ", FIELD_DETAIL),
        ] {
            if let Some(rest) = detail
                .strip_prefix(prefix)
                .and_then(|text| text.strip_prefix(name))
            {
                if rest.is_empty() {
                    return (style, None);
                }
                if let Some(ty) = rest.strip_prefix(' ') {
                    return (style, Some(ty));
                }
            }
        }
    }
    (0, detail)
}

struct StringPool {
    ids: HashMap<Box<str>, u32>,
    offsets: Vec<u32>,
    text: String,
}

impl StringPool {
    fn new() -> Self {
        Self {
            ids: HashMap::new(),
            offsets: vec![0],
            text: String::new(),
        }
    }

    fn intern(&mut self, text: Option<&str>) -> Option<u32> {
        let Some(text) = text else { return Some(0) };
        if let Some(&id) = self.ids.get(text) {
            return Some(id);
        }
        let id = u32::try_from(self.offsets.len()).ok()?;
        let end = u32::try_from(self.text.len().checked_add(text.len())?).ok()?;
        self.text.push_str(text);
        self.offsets.push(end);
        self.ids.insert(text.into(), id);
        Some(id)
    }
}
