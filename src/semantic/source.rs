use std::borrow::Cow;
use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::hash::{DefaultHasher, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context, Result, bail};
use lsp_types::{Position, Range, TextDocumentContentChangeEvent};
use tree_sitter::{InputEdit, Node, Parser, Point, Tree};

use crate::scope::is_interface_method_name;
use crate::symbols::{self, FileOutline};

use super::editor::HighlightCache;
use super::large_file::{self, LargeFileMemoryOpt, LiteralHole};

pub(super) const LARGE_OPEN_BYTES: usize = 512 * 1024;
static NEXT_SYNTAX_REVISION: AtomicU64 = AtomicU64::new(1);

#[derive(Clone)]
pub(super) struct OpenText {
    pub(super) text: Arc<String>,
    lines: LineIndex,
    large_file_memory: LargeFileMemoryOpt,
}

impl OpenText {
    pub(super) fn new(text: String, large_file_memory: LargeFileMemoryOpt) -> Self {
        let lines = LineIndex::new(&text);
        Self {
            text: Arc::new(text),
            lines,
            large_file_memory,
        }
    }

    pub(super) fn edit(&mut self, changes: &[TextDocumentContentChangeEvent]) -> Result<()> {
        if changes.is_empty() {
            return Ok(());
        }
        let mut text = Cow::Borrowed(self.text.as_str());
        let mut lines = self.lines.clone();
        for change in changes {
            let (start, end) = edit_offsets(&text, &lines, change)?;
            lines.edit(start, end, &change.text);
            replace_edit(&mut text, start, end, &change.text);
        }
        self.text = Arc::new(text.into_owned());
        self.lines = lines;
        Ok(())
    }

    pub(super) fn parse(
        self,
        parser: &mut Parser,
        path: PathBuf,
        cancelled: &AtomicBool,
    ) -> Result<Source> {
        self.parse_with_cancellation(parser, path, Some(cancelled))
    }

    fn parse_with_cancellation(
        self,
        parser: &mut Parser,
        path: PathBuf,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Source> {
        Source::parse_open_text(
            parser,
            path,
            self.text,
            self.lines,
            self.large_file_memory,
            None,
            cancelled,
        )
    }
}

// 首次编辑直接构造目标文本，避免复制旧文档后再扩容和搬移尾部。
fn replace_edit(text: &mut Cow<'_, str>, start: usize, end: usize, inserted: &str) {
    if let Cow::Owned(buffer) = text {
        buffer.replace_range(start..end, inserted);
        return;
    }
    let mut next = String::with_capacity(text.len() - (end - start) + inserted.len());
    next.push_str(&text[..start]);
    next.push_str(inserted);
    next.push_str(&text[end..]);
    *text = Cow::Owned(next);
}

fn edit_offsets(
    text: &str,
    lines: &LineIndex,
    change: &TextDocumentContentChangeEvent,
) -> Result<(usize, usize)> {
    let Some(range) = change.range else {
        return Ok((0, text.len()));
    };
    let start = lines
        .offset(text, range.start)
        .context("invalid edit start")?;
    let end = lines.offset(text, range.end).context("invalid edit end")?;
    if start > end {
        bail!("edit ends before it begins");
    }
    Ok((start, end))
}

pub(super) fn text_change_ranges(
    previous: &str,
    current: &str,
) -> (std::ops::Range<usize>, std::ops::Range<usize>) {
    let start = previous.floor_char_boundary(
        previous
            .bytes()
            .zip(current.bytes())
            .take_while(|(a, b)| a == b)
            .count(),
    );
    let shared_tail = previous[start..]
        .bytes()
        .rev()
        .zip(current[start..].bytes().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let previous_end = previous.ceil_char_boundary(previous.len() - shared_tail);
    let current_end = current.len() - (previous.len() - previous_end);
    (start..previous_end, start..current_end)
}

fn edited_end_point(start: Point, inserted: &str) -> Point {
    match inserted.rfind('\n') {
        Some(last_break) => Point::new(
            start.row + inserted.bytes().filter(|byte| *byte == b'\n').count(),
            inserted.len() - last_break - 1,
        ),
        None => Point::new(start.row, start.column + inserted.len()),
    }
}

#[derive(Clone, Copy)]
pub(super) enum ReferenceQuery<'tree> {
    Name(Node<'tree>),
    Member {
        receiver: Node<'tree>,
        name: Node<'tree>,
    },
    LiteralKey {
        value: Node<'tree>,
        name: Node<'tree>,
    },
}

impl<'tree> ReferenceQuery<'tree> {
    pub(super) fn name(self) -> Node<'tree> {
        match self {
            Self::Name(name) | Self::Member { name, .. } | Self::LiteralKey { name, .. } => name,
        }
    }
}

pub(super) fn is_test_source(path: &Path) -> bool {
    path.file_name()
        .and_then(|filename| filename.to_str())
        .is_some_and(|filename| filename.ends_with("_test.go"))
}

#[derive(Clone)]
pub(super) struct Import {
    pub(super) alias: Option<String>,
    pub(super) path: String,
    pub(super) binding: Range,
}

#[derive(Default)]
pub(super) struct EditorNames {
    pub(super) raw_imports: Vec<Import>,
    pub(super) imports: HashMap<String, Option<std::ops::Range<usize>>>,
    pub(super) files: HashMap<String, FileName>,
    pub(super) methods: HashSet<String>,
}

pub(super) enum FileName {
    Declaration(std::ops::Range<usize>),
    Incomplete,
    Ambiguous,
}

impl EditorNames {
    pub(super) fn file_declarations(&self) -> impl Iterator<Item = &str> {
        self.files.keys().map(String::as_str)
    }

    pub(super) fn cache_weight(&self) -> usize {
        fn buckets<T>(capacity: usize) -> usize {
            (capacity * 8).div_ceil(7) * (size_of::<T>() + 1)
        }

        size_of::<Self>()
            + buckets::<(String, FileName)>(self.files.capacity())
            + self.files.keys().map(String::capacity).sum::<usize>()
            + buckets::<String>(self.methods.capacity())
            + self.methods.iter().map(String::capacity).sum::<usize>()
            + buckets::<(String, Option<std::ops::Range<usize>>)>(self.imports.capacity())
            + self.imports.keys().map(String::capacity).sum::<usize>()
            + self.raw_imports.capacity() * size_of::<Import>()
            + self
                .raw_imports
                .iter()
                .map(|import| {
                    import.path.capacity() + import.alias.as_ref().map_or(0, String::capacity)
                })
                .sum::<usize>()
    }

    pub(super) fn ambiguous(&self, name: &str) -> bool {
        matches!(self.files.get(name), Some(FileName::Ambiguous))
    }

    pub(super) fn declaration(&self, name: &str) -> Option<std::ops::Range<usize>> {
        match self.files.get(name)? {
            FileName::Declaration(bytes) => Some(bytes.clone()),
            FileName::Incomplete | FileName::Ambiguous => None,
        }
    }

    fn collect_declaration(
        &mut self,
        declaration: Node<'_>,
        text: &str,
        cancelled: Option<&AtomicBool>,
    ) -> Result<()> {
        if let Some(cancelled) = cancelled {
            check_cancelled(cancelled)?;
        }
        if declaration.is_extra() || declaration.is_missing() {
            return Ok(());
        }
        let mut cursor = declaration.walk();
        match declaration.kind() {
            "method_declaration" => {
                if let Some(name) = declaration.child_by_field_name("name") {
                    self.methods.insert(node_text(name, text).to_owned());
                }
            }
            "var_declaration" | "var_spec_list" | "const_declaration" | "type_declaration" => {
                for child in declaration.named_children(&mut cursor) {
                    self.collect_declaration(child, text, cancelled)?;
                }
            }
            "function_declaration" | "type_spec" | "type_alias" | "var_spec" | "const_spec" => {
                let complete = !is_type_declaration(declaration)
                    || declaration.child_by_field_name("type").is_some();
                for (index, name) in declaration
                    .children_by_field_name("name", &mut cursor)
                    .filter(Node::is_named)
                    .enumerate()
                {
                    if index & 255 == 0
                        && let Some(cancelled) = cancelled
                    {
                        check_cancelled(cancelled)?;
                    }
                    let spelling = node_text(name, text);
                    let is_value = matches!(declaration.kind(), "var_spec" | "const_spec");
                    let file_name = if complete
                        && !spelling.is_empty()
                        && spelling != "_"
                        && (if is_value {
                            name.kind() == "identifier"
                        } else {
                            declaration.child_by_field_name("name") == Some(name)
                        }) {
                        FileName::Declaration(name.byte_range())
                    } else {
                        FileName::Incomplete
                    };
                    self.files
                        .entry(spelling.to_owned())
                        .and_modify(|entry| *entry = FileName::Ambiguous)
                        .or_insert(file_name);
                }
            }
            _ => {}
        }
        Ok(())
    }
}

pub(super) struct DiagnosticImport {
    pub(super) alias: Option<String>,
    pub(super) path: Option<String>,
    pub(super) decoded_path: Option<String>,
    pub(super) spec: std::ops::Range<usize>,
    pub(super) literal: std::ops::Range<usize>,
    pub(super) binding: std::ops::Range<usize>,
}

pub(super) struct TextEditDelta<'a> {
    pub(super) range: Option<Range>,
    pub(super) bytes: std::ops::Range<usize>,
    pub(super) inserted: &'a str,
    pub(super) new_end_line: usize,
    pub(super) text: &'a str,
    pub(super) tree: &'a Tree,
}

#[derive(Default)]
struct HighlightNames(Mutex<HashMap<String, Arc<[usize]>>>);

struct EditedTree<'a> {
    tree: &'a Tree,
    cropped: bool,
}

pub(super) struct Source {
    pub(super) path: PathBuf,
    pub(super) text: Arc<String>,
    pub(super) lines: LineIndex,
    pub(super) tree: Tree,
    scalar_holes: Option<Arc<[LiteralHole]>>,
    large_file_memory: LargeFileMemoryOpt,
    pub(super) syntax_revision: u64,
    pub(super) imports: std::sync::Arc<[Import]>,
    pub(super) diagnostic_imports: std::sync::Arc<[DiagnosticImport]>,
    pub(super) editor_names: Arc<EditorNames>,
    pub(super) highlights: Arc<HighlightCache>,
    pub(super) outline: OnceCell<FileOutline>,
    reference_names: Arc<OnceLock<HashMap<String, Vec<usize>>>>,
    highlight_names: Arc<HighlightNames>,
    fingerprint: Arc<OnceLock<u64>>,
}

#[derive(Clone)]
pub(super) struct SourceRevision {
    path: PathBuf,
    text: Arc<String>,
    lines: LineIndex,
    tree: Tree,
    scalar_holes: Option<Arc<[LiteralHole]>>,
    large_file_memory: LargeFileMemoryOpt,
    syntax_revision: u64,
    imports: Arc<[Import]>,
    diagnostic_imports: Arc<[DiagnosticImport]>,
    editor_names: Arc<EditorNames>,
    highlights: Arc<HighlightCache>,
    reference_names: Arc<OnceLock<HashMap<String, Vec<usize>>>>,
    highlight_names: Arc<HighlightNames>,
    fingerprint: Arc<OnceLock<u64>>,
}

impl SourceRevision {
    pub(super) fn into_source(self) -> Source {
        Source {
            path: self.path,
            text: self.text,
            lines: self.lines,
            tree: self.tree,
            scalar_holes: self.scalar_holes,
            large_file_memory: self.large_file_memory,
            syntax_revision: self.syntax_revision,
            imports: self.imports,
            diagnostic_imports: self.diagnostic_imports,
            editor_names: self.editor_names,
            highlights: self.highlights,
            outline: OnceCell::new(),
            reference_names: self.reference_names,
            highlight_names: self.highlight_names,
            fingerprint: self.fingerprint,
        }
    }
}

impl Source {
    pub(super) fn parse_open(
        parser: &mut Parser,
        path: PathBuf,
        text: String,
        large_file_memory: LargeFileMemoryOpt,
    ) -> Result<Self> {
        check_source_len(text.len())?;
        OpenText::new(text, large_file_memory).parse_with_cancellation(parser, path, None)
    }

    fn parse_open_text(
        parser: &mut Parser,
        path: PathBuf,
        text: Arc<String>,
        lines: LineIndex,
        config: LargeFileMemoryOpt,
        previous: Option<EditedTree<'_>>,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Self> {
        check_optional_cancelled(cancelled)?;
        check_source_len(text.len())?;
        let holes = large_file::scan(&text, config, &[], cancelled)?;
        let (previous_full, previous_cropped) = match previous {
            Some(EditedTree {
                tree,
                cropped: true,
            }) => (None, Some(tree)),
            Some(EditedTree {
                tree,
                cropped: false,
            }) => (Some(tree), None),
            None => (None, None),
        };
        if !holes.is_empty()
            && let Some(tree) = Self::parse_with_holes(
                parser,
                &text,
                &lines,
                &[],
                &holes,
                previous_cropped,
                cancelled,
            )?
        {
            let mut source = Self::from_tree(path, text, lines, tree, cancelled)?;
            source.scalar_holes = Some(holes.into());
            source.large_file_memory = config;
            return Ok(source);
        }
        let tree = parse_tree(parser, &text, previous_full, cancelled)?;
        let mut source = Self::from_tree(path, text, lines, tree, cancelled)?;
        source.large_file_memory = config;
        Ok(source)
    }

    pub(super) fn scalar_holes(&self) -> &[LiteralHole] {
        self.scalar_holes.as_deref().unwrap_or_default()
    }

    pub(super) fn set_large_file_memory(&mut self, config: LargeFileMemoryOpt) {
        self.large_file_memory = config;
    }

    pub(super) fn scalar_hole_at(&self, position: Position) -> bool {
        let Some(holes) = &self.scalar_holes else {
            return false;
        };
        let Some(offset) = self.lines.offset(&self.text, position) else {
            return false;
        };
        let next = holes.partition_point(|hole| hole.range.end <= offset);
        holes
            .get(next)
            .is_some_and(|hole| hole.range.contains(&offset))
    }

    pub(super) fn reparse_full(
        &self,
        parser: &mut Parser,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Self> {
        check_optional_cancelled(cancelled)?;
        let tree = parse_tree(parser, &self.text, None, cancelled)?;
        let mut source = Self::from_tree(
            self.path.clone(),
            self.text.clone(),
            self.lines.clone(),
            tree,
            cancelled,
        )?;
        source.syntax_revision = self.syntax_revision;
        source.large_file_memory = self.large_file_memory;
        Ok(source)
    }

    pub(super) fn parse(
        parser: &mut Parser,
        path: PathBuf,
        text: String,
        previous: Option<&Tree>,
    ) -> Result<Self> {
        check_source_len(text.len())?;
        let lines = LineIndex::new(&text);
        Self::parse_with_lines(parser, path, Arc::new(text), lines, previous)
    }

    fn parse_with_lines(
        parser: &mut Parser,
        path: PathBuf,
        text: Arc<String>,
        lines: LineIndex,
        previous: Option<&Tree>,
    ) -> Result<Self> {
        let tree = parse_tree(parser, &text, previous, None)?;
        Self::from_tree(path, text, lines, tree, None)
    }

    #[cfg(test)]
    pub(super) fn parse_declarations(
        parser: &mut Parser,
        path: PathBuf,
        text: String,
        bodies: &[std::ops::Range<usize>],
    ) -> Result<(Self, bool)> {
        let lines = LineIndex::new(&text);
        if let Some(tree) = Self::parse_without_bodies(parser, &text, &lines, bodies, None)? {
            return Ok((
                Self::from_tree(path, Arc::new(text), lines, tree, None)?,
                true,
            ));
        }
        Self::parse_with_lines(parser, path, Arc::new(text), lines, None)
            .map(|source| (source, false))
    }

    pub(super) fn try_parse_dependency_declarations(
        parser: &mut Parser,
        path: &Path,
        text: Arc<String>,
        bodies: &[std::ops::Range<usize>],
        cancelled: &AtomicBool,
        config: LargeFileMemoryOpt,
    ) -> Result<Option<Self>> {
        check_source_len(text.len())?;
        let lines = LineIndex::new_cancellable(&text, cancelled)?;
        let holes = large_file::scan(&text, config, bodies, Some(cancelled))?;
        let tree = if !holes.is_empty() {
            Self::parse_with_holes(parser, &text, &lines, bodies, &holes, None, Some(cancelled))?
        } else if bodies.is_empty() {
            Some(parse_cancellable_tree(
                parser,
                &text,
                None,
                cancelled,
                || {},
            )?)
        } else {
            Self::parse_without_bodies(parser, &text, &lines, bodies, Some(cancelled))?
        };
        let Some(tree) = tree else {
            return Ok(None);
        };
        let root = tree.root_node();
        if root.has_error() {
            return Ok(None);
        }
        // Confirm the lexer skipped exactly the interiors of top-level blocks.
        // Anonymous result types and package initializers must stay intact.
        let mut bodies = bodies.iter().peekable();
        for decl in root.named_children(&mut root.walk()) {
            check_cancelled(cancelled)?;
            if !matches!(decl.kind(), "function_declaration" | "method_declaration") {
                continue;
            }
            let Some(block) = decl.child_by_field_name("body") else {
                continue;
            };
            if bodies
                .peek()
                .is_some_and(|range| range.start == block.start_byte() + 1)
            {
                let range = bodies.next().unwrap();
                if range.end + 1 != block.end_byte() || block.named_child_count() != 0 {
                    return Ok(None);
                }
            }
        }
        if bodies.next().is_some() {
            return Ok(None);
        }
        let mut source = Self::from_tree(path.to_owned(), text, lines, tree, Some(cancelled))?;
        source.scalar_holes = (!holes.is_empty()).then(|| holes.into());
        Ok(Some(source))
    }

    fn parse_with_holes(
        parser: &mut Parser,
        text: &str,
        lines: &LineIndex,
        bodies: &[std::ops::Range<usize>],
        holes: &[LiteralHole],
        previous: Option<&Tree>,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Option<Tree>> {
        let Some(included) = large_file::included_ranges(text.len(), lines, bodies, holes) else {
            return Ok(None);
        };
        let previous = previous.filter(|tree| tree.included_ranges() == included);
        let tree = parse_included(parser, text, &included, previous, cancelled)?;
        let Some(tree) = tree else {
            return Ok(None);
        };
        Ok(large_file::validate(&tree, holes, cancelled)?.then_some(tree))
    }

    fn parse_without_bodies(
        parser: &mut Parser,
        text: &str,
        lines: &LineIndex,
        bodies: &[std::ops::Range<usize>],
        cancelled: Option<&AtomicBool>,
    ) -> Result<Option<Tree>> {
        if bodies.is_empty() {
            return Ok(None);
        }
        // Keep both braces and all original byte/UTF-16 offsets. The
        // declaration grammar and source text are otherwise unchanged.
        let mut start = 0;
        let mut included = Vec::with_capacity(bodies.len() + 1);
        for body in bodies {
            included.push(tree_sitter::Range {
                start_byte: start,
                end_byte: body.start,
                start_point: lines.point(start),
                end_point: lines.point(body.start),
            });
            start = body.end;
        }
        included.push(tree_sitter::Range {
            start_byte: start,
            end_byte: text.len(),
            start_point: lines.point(start),
            end_point: lines.point(text.len()),
        });
        Ok(parse_included(parser, text, &included, None, cancelled)?
            .filter(|tree| !tree.root_node().has_error()))
    }

    pub(super) fn from_tree(
        path: PathBuf,
        text: Arc<String>,
        lines: LineIndex,
        tree: Tree,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Self> {
        let (imports, diagnostic_imports, editor_names) =
            source_names(tree.root_node(), &text, &lines, None, cancelled)?;
        Ok(Self {
            path,
            text,
            lines,
            tree,
            scalar_holes: None,
            large_file_memory: LargeFileMemoryOpt::default(),
            syntax_revision: NEXT_SYNTAX_REVISION.fetch_add(1, Ordering::Relaxed),
            imports: imports.into(),
            diagnostic_imports: diagnostic_imports.into(),
            editor_names: Arc::new(editor_names),
            highlights: Arc::default(),
            outline: OnceCell::new(),
            reference_names: Arc::default(),
            highlight_names: Arc::default(),
            fingerprint: Arc::default(),
        })
    }

    pub(super) fn fingerprint(&self) -> u64 {
        if let Some(&fingerprint) = self.fingerprint.get() {
            return fingerprint;
        }
        let fingerprint = super::index::text_fingerprint(&self.text);
        let _ = self.fingerprint.set(fingerprint);
        fingerprint
    }

    pub(super) fn fingerprint_cancellable(&self, cancelled: Option<&AtomicBool>) -> Result<u64> {
        let Some(cancelled) = cancelled else {
            return Ok(self.fingerprint());
        };
        check_cancelled(cancelled)?;
        if let Some(&fingerprint) = self.fingerprint.get() {
            return Ok(fingerprint);
        }
        let mut hasher = DefaultHasher::new();
        for bytes in self.text.as_bytes().chunks(64 * 1024) {
            check_cancelled(cancelled)?;
            hasher.write(bytes);
        }
        // Hash for str feeds its UTF-8 bytes followed by this terminator.
        hasher.write_u8(0xff);
        let fingerprint = hasher.finish();
        let _ = self.fingerprint.set(fingerprint);
        Ok(fingerprint)
    }

    pub(super) fn rebind_path(&mut self, path: PathBuf) {
        if self.path != path {
            self.path = path;
            self.syntax_revision = NEXT_SYNTAX_REVISION.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(super) fn revision(&self) -> SourceRevision {
        SourceRevision {
            path: self.path.clone(),
            text: Arc::clone(&self.text),
            lines: self.lines.clone(),
            tree: self.tree.clone(),
            scalar_holes: self.scalar_holes.clone(),
            large_file_memory: self.large_file_memory,
            syntax_revision: self.syntax_revision,
            imports: self.imports.clone(),
            diagnostic_imports: self.diagnostic_imports.clone(),
            editor_names: self.editor_names.clone(),
            highlights: self.highlights.clone(),
            reference_names: self.reference_names.clone(),
            highlight_names: self.highlight_names.clone(),
            fingerprint: self.fingerprint.clone(),
        }
    }

    pub(super) fn read_cancellable(
        parser: &mut Parser,
        path: &Path,
        cancelled: &AtomicBool,
    ) -> Result<Self> {
        check_cancelled(cancelled)?;
        let text =
            fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        Self::parse_cancellable(parser, path, Arc::new(text), cancelled)
    }

    pub(super) fn parse_cancellable(
        parser: &mut Parser,
        path: &Path,
        text: Arc<String>,
        cancelled: &AtomicBool,
    ) -> Result<Self> {
        Self::parse_incremental_cancellable(parser, path, text, None, cancelled)
    }

    pub(super) fn parse_incremental_cancellable(
        parser: &mut Parser,
        path: &Path,
        text: Arc<String>,
        previous: Option<&Tree>,
        cancelled: &AtomicBool,
    ) -> Result<Self> {
        check_cancelled(cancelled)?;
        let tree = parse_cancellable_tree(parser, &text, previous, cancelled, || {})?;
        check_cancelled(cancelled)?;
        let lines = LineIndex::new_cancellable(&text, cancelled)?;
        let source = Self::from_tree(path.to_owned(), text, lines, tree, Some(cancelled))?;
        check_cancelled(cancelled)?;
        Ok(source)
    }

    // The observer sees each validated change against the current working copy.
    // Its decisions should be applied only after the entire batch succeeds.
    pub(super) fn edit(
        &mut self,
        parser: &mut Parser,
        changes: &[TextDocumentContentChangeEvent],
        mut observe: Option<&mut dyn FnMut(TextEditDelta<'_>) -> bool>,
    ) -> Result<()> {
        if changes.is_empty() {
            return Ok(());
        }
        let mut text = Cow::Borrowed(self.text.as_str());
        let mut tree = self.tree.clone();
        let mut lines = self.lines.clone();
        for change in changes {
            let (start, end, inserted) = if change.range.is_none() {
                let (old, new) = text_change_ranges(&text, &change.text);
                (old.start, old.end, &change.text[new])
            } else {
                let (start, end) = edit_offsets(&text, &lines, change)?;
                (start, end, change.text.as_str())
            };
            check_source_len((text.len() - (end - start)).saturating_add(inserted.len()))?;
            let start_position = lines.point(start);
            let new_end_position = edited_end_point(start_position, inserted);
            if let Some(observer) = &mut observe
                && !observer(if change.range.is_none() {
                    TextEditDelta {
                        range: None,
                        bytes: 0..text.len(),
                        inserted: &change.text,
                        new_end_line: edited_end_point(Point::new(0, 0), &change.text).row,
                        text: &text,
                        tree: &tree,
                    }
                } else {
                    TextEditDelta {
                        range: change.range,
                        bytes: start..end,
                        inserted,
                        new_end_line: new_end_position.row,
                        text: &text,
                        tree: &tree,
                    }
                })
            {
                observe = None;
            }
            if start == end && inserted.is_empty() {
                continue;
            }
            tree.edit(&InputEdit {
                start_byte: start,
                old_end_byte: end,
                new_end_byte: start + inserted.len(),
                start_position,
                old_end_position: lines.point(end),
                new_end_position,
            });
            lines.edit(start, end, inserted);
            replace_edit(&mut text, start, end, inserted);
        }

        // Reuse requires compatible parsing modes and, for a cropped tree,
        // identical ranges after the edits have been applied to the old tree.
        *self = Self::parse_open_text(
            parser,
            self.path.clone(),
            Arc::new(text.into_owned()),
            lines,
            self.large_file_memory,
            Some(EditedTree {
                tree: &tree,
                cropped: self.scalar_holes.is_some(),
            }),
            None,
        )?;
        Ok(())
    }

    pub(super) fn reference_at(&self, position: Position) -> Option<ReferenceQuery<'_>> {
        let offset = self.lines.offset(&self.text, position)?;
        self.reference_at_offset(offset)
    }

    pub(super) fn reference_at_offset(&self, offset: usize) -> Option<ReferenceQuery<'_>> {
        let root = self.tree.root_node();
        let leaf = root.named_descendant_for_byte_range(offset, offset)?;
        self.reference_from_leaf(leaf, offset).or_else(|| {
            // At the opening parenthesis, the point query lands in the
            // parameter list. Only recover immediately adjacent method names.
            if self.text.as_bytes().get(offset) != Some(&b'(') {
                return None;
            }
            let name = root.named_descendant_for_byte_range(offset.checked_sub(1)?, offset)?;
            (name.end_byte() == offset && is_interface_method_name(name))
                .then_some(ReferenceQuery::Name(name))
        })
    }

    pub(super) fn reference_at_spelling(
        &self,
        offset: usize,
        spelling: &str,
    ) -> Option<ReferenceQuery<'_>> {
        let end = offset.checked_add(spelling.len())?;
        let root = self.tree.root_node();
        let ascii_letters = |byte: u8| byte.is_ascii_alphabetic() || byte == b'_';
        if spelling.bytes().all(ascii_letters)
            && !root.has_error()
            && let Some(leaf) = root.named_descendant_for_byte_range(offset, offset)
            && is_offset_identifier(leaf)
            && leaf.child_count() == 0
            && leaf.start_byte() <= offset
            && end <= leaf.end_byte()
            && node_text(leaf, &self.text).bytes().all(ascii_letters)
        {
            // A parser-confirmed identifier token has no nested identifiers.
            // Reject its ASCII substrings without making assumptions about
            // token boundaries in a recovery node or around a number.
            return (leaf.start_byte() == offset
                && leaf.end_byte() == end
                && node_text(leaf, &self.text) == spelling)
                .then(|| self.reference_from_leaf(leaf, offset))
                .flatten();
        }
        let node = root.named_descendant_for_byte_range(offset, end)?;
        // Match the same node kinds and spelling as the full offsets table.
        // Looking up the full range rejects substrings and matches in strings
        // before entering the existing point-based binding lookup.
        if node.start_byte() == offset
            && node.end_byte() == end
            && is_offset_identifier(node)
            && node_text(node, &self.text) == spelling
        {
            return self.reference_at_offset(offset);
        }
        None
    }

    pub(super) fn for_each_name<'tree>(
        &self,
        root: Node<'tree>,
        spelling: &str,
        visit: impl FnMut(Node<'tree>),
    ) {
        self.for_each_name_cancellable(root, spelling, None, visit);
    }

    pub(super) fn for_each_name_cancellable<'tree>(
        &self,
        root: Node<'tree>,
        spelling: &str,
        cancelled: Option<&AtomicBool>,
        mut visit: impl FnMut(Node<'tree>),
    ) {
        Self::for_each_identifier(root, cancelled, |node| {
            if node_text(node, &self.text) == spelling {
                visit(node);
            }
        });
    }

    pub(super) fn name_offsets(&self, spelling: &str) -> &[usize] {
        self.navigation_name_offsets(spelling, None)
    }

    pub(super) fn navigation_name_offsets(
        &self,
        spelling: &str,
        probe: Option<&super::navigation_trace::NavigationProbe>,
    ) -> &[usize] {
        self.reference_names
            .get_or_init(|| {
                super::navigation_trace::record(probe, |counts| counts.offset_tables += 1);
                let mut names = HashMap::<String, Vec<usize>>::new();
                Self::for_each_identifier(self.tree.root_node(), None, |node| {
                    let name = node_text(node, &self.text);
                    if let Some(offsets) = names.get_mut(name) {
                        offsets.push(node.start_byte());
                    } else {
                        names.insert(name.to_owned(), vec![node.start_byte()]);
                    }
                });
                names
            })
            .get(spelling)
            .map_or(&[], Vec::as_slice)
    }

    pub(super) fn ready_name_offsets(&self, spelling: &str) -> Option<&[usize]> {
        let names = self.reference_names.get()?;
        Some(names.get(spelling).map_or(&[], Vec::as_slice))
    }

    pub(super) fn highlight_name_offsets(
        &self,
        spelling: &str,
        cancelled: Option<&AtomicBool>,
    ) -> Option<Arc<[usize]>> {
        if let Some(offsets) = self
            .highlight_names
            .0
            .lock()
            .unwrap()
            .get(spelling)
            .cloned()
        {
            return Some(offsets);
        }
        // Seed just the requested spelling on a cold revision. The caller
        // verifies each slice against the syntax tree and canonical binding.
        const CHUNK_BYTES: usize = 64 * 1024;
        let text = self.text.as_str();
        let Some(first) = spelling.chars().next() else {
            return Some(Arc::default());
        };
        let next_boundary = |mut byte| {
            while !text.is_char_boundary(byte) {
                byte += 1;
            }
            byte
        };
        let mut offsets = Vec::new();
        let check_cancelled = || !cancelled.is_some_and(|flag| flag.load(Ordering::Relaxed));
        for start in (0..text.len()).step_by(CHUNK_BYTES) {
            if !check_cancelled() {
                return None;
            }
            let end = (start + CHUNK_BYTES).min(text.len());
            // Include matches that straddle a cancellation checkpoint once.
            let overlap = next_boundary(
                end.saturating_add(spelling.len().saturating_sub(1))
                    .min(text.len()),
            );
            let mut next = next_boundary(start);
            while let Some(found) = text[next..overlap].find(spelling) {
                let offset = next + found;
                if offset >= end {
                    break;
                }
                if !check_cancelled() {
                    return None;
                }
                offsets.push(offset);
                next = offset + first.len_utf8();
            }
        }
        let offsets: Arc<[usize]> = offsets.into();
        const MAX_OFFSETS: usize = 131_072;
        if check_cancelled() && offsets.len() <= MAX_OFFSETS {
            let mut cache = self.highlight_names.0.lock().unwrap();
            let cached: usize = cache.values().map(|offsets| offsets.len()).sum();
            if cache.len() >= 32 || cached + offsets.len() > MAX_OFFSETS {
                cache.clear();
            }
            cache.insert(spelling.to_owned(), offsets.clone());
        }
        Some(offsets)
    }

    fn for_each_identifier<'tree>(
        root: Node<'tree>,
        cancelled: Option<&AtomicBool>,
        mut visit: impl FnMut(Node<'tree>),
    ) {
        let mut cursor = root.walk();
        loop {
            if cancelled.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                return;
            }
            let node = cursor.node();
            if is_offset_identifier(node) {
                visit(node);
            }
            if cursor.goto_first_child() {
                continue;
            }
            while !cursor.goto_next_sibling() {
                if !cursor.goto_parent() {
                    return;
                }
            }
        }
    }

    pub(super) fn reference_from_leaf<'tree>(
        &self,
        leaf: Node<'tree>,
        offset: usize,
    ) -> Option<ReferenceQuery<'tree>> {
        let mut current = Some(leaf);
        while let Some(node) = current {
            let fields = match node.kind() {
                "selector_expression" => Some(("operand", "field")),
                "qualified_type" => Some(("package", "name")),
                _ => None,
            };
            if let Some((receiver_field, name_field)) = fields
                && let Some(name) = node.child_by_field_name(name_field)
                && name.start_byte() <= offset
                && offset <= name.end_byte()
            {
                let receiver = node.child_by_field_name(receiver_field)?;
                return Some(ReferenceQuery::Member { receiver, name });
            }
            if node.kind() == "import_spec" {
                if let Some(path) = node.child_by_field_name("path")
                    && path.start_byte() <= offset
                    && offset < path.end_byte()
                {
                    return Some(ReferenceQuery::Name(path));
                }
                break;
            }
            if node.kind() == "comment" {
                return None;
            }
            current = node.parent();
        }
        let parent = leaf.parent()?;
        let named = matches!(
            leaf.kind(),
            "identifier" | "type_identifier" | "package_identifier"
        );
        let field_key = parent.kind() == "literal_element"
            && parent.parent().is_some_and(|node| {
                node.kind() == "keyed_element" && node.child_by_field_name("key") == Some(parent)
            });
        if named && field_key {
            let value = parent.parent()?.parent()?;
            if value.kind() == "literal_value" {
                return Some(ReferenceQuery::LiteralKey { value, name: leaf });
            }
        }
        let predeclared_literal = matches!(leaf.kind(), "nil" | "true" | "false" | "iota");
        (named || predeclared_literal || is_declaration_name(leaf))
            .then_some(ReferenceQuery::Name(leaf))
    }
    pub(super) fn range(&self, node: Node<'_>) -> Range {
        Range::new(
            position_on_line(&self.text, node.start_position(), node.start_byte()),
            position_on_line(&self.text, node.end_position(), node.end_byte()),
        )
    }

    pub(super) fn byte_range(&self, range: std::ops::Range<usize>) -> Range {
        Range::new(
            self.lines.position(&self.text, range.start),
            self.lines.position(&self.text, range.end),
        )
    }

    pub(super) fn outline(&self) -> &FileOutline {
        self.outline.get_or_init(|| {
            symbols::collect_outline(
                &self.tree,
                &self.text,
                self.large_file_memory.applies_to(self.text.len()),
            )
        })
    }
}

fn is_offset_identifier(node: Node<'_>) -> bool {
    matches!(
        node.kind(),
        "identifier" | "type_identifier" | "field_identifier" | "package_identifier"
    )
}

pub(super) fn import_path(literal: &str) -> Option<String> {
    if let Some(raw) = literal.strip_prefix('`').and_then(|s| s.strip_suffix('`')) {
        Some(raw.replace('\r', ""))
    } else {
        serde_json::from_str(literal).ok()
    }
}

// String escapes in Go include byte escapes, which can encode one piece of a
// UTF-8 character at a time. Decode before comparing import paths.
pub(super) fn decoded_import_path(literal: &str) -> Option<String> {
    if let Some(raw) = literal.strip_prefix('`').and_then(|s| s.strip_suffix('`')) {
        return Some(raw.replace('\r', ""));
    }
    let mut contents = literal.strip_prefix('"')?.strip_suffix('"')?;
    let mut decoded = Vec::with_capacity(contents.len());
    while let Some((prefix, escape)) = contents.split_once('\\') {
        decoded.extend_from_slice(prefix.as_bytes());
        let (kind, rest) = escape.split_at_checked(1)?;
        let (digits, unicode) = match kind.as_bytes()[0] {
            b'x' => (2, false),
            b'u' => (4, true),
            b'U' => (8, true),
            b'0'..=b'7' => {
                let (digits, rest) = escape.split_at_checked(3)?;
                decoded.push(u8::from_str_radix(digits, 8).ok()?);
                contents = rest;
                continue;
            }
            _ => {
                decoded.push(match kind {
                    "a" => 7,
                    "b" => 8,
                    "f" => 12,
                    "n" => b'\n',
                    "r" => b'\r',
                    "t" => b'\t',
                    "v" => 11,
                    "\\" => b'\\',
                    "\"" => b'"',
                    _ => return None,
                });
                contents = rest;
                continue;
            }
        };
        let (digits, rest) = rest.split_at_checked(digits)?;
        if !digits.bytes().all(|digit| digit.is_ascii_hexdigit()) {
            return None;
        }
        let value = u32::from_str_radix(digits, 16).ok()?;
        if unicode {
            decoded.extend_from_slice(char::from_u32(value)?.encode_utf8(&mut [0; 4]).as_bytes());
        } else {
            decoded.push(u8::try_from(value).ok()?);
        }
        contents = rest;
    }
    decoded.extend_from_slice(contents.as_bytes());
    String::from_utf8(decoded).ok()
}

pub(super) fn source_names(
    root: Node<'_>,
    text: &str,
    lines: &LineIndex,
    header_end: Option<usize>,
    cancelled: Option<&AtomicBool>,
) -> Result<(Vec<Import>, Vec<DiagnosticImport>, EditorNames)> {
    let mut navigation = Vec::new();
    let mut diagnostics = Vec::new();
    let mut editor = EditorNames::default();
    let mut cursor = root.walk();
    for declaration in root.named_children(&mut cursor) {
        if header_end.is_some_and(|end| declaration.start_byte() >= end) {
            break;
        }
        if declaration.kind() != "import_declaration" {
            editor.collect_declaration(declaration, text, cancelled)?;
            continue;
        }
        if let Some(cancelled) = cancelled {
            check_cancelled(cancelled)?;
        }
        let mut cursor = declaration.walk();
        let container = declaration
            .named_children(&mut cursor)
            .find(|node| node.kind() == "import_spec_list")
            .unwrap_or(declaration);
        let mut cursor = container.walk();
        for spec in container
            .named_children(&mut cursor)
            .filter(|node| node.kind() == "import_spec")
        {
            if let Some(cancelled) = cancelled {
                check_cancelled(cancelled)?;
            }
            let Some(literal) = spec.child_by_field_name("path") else {
                continue;
            };
            let alias = spec.child_by_field_name("name");
            let binding = alias.unwrap_or(literal);
            let alias = alias.map(|node| node_text(node, text).to_owned());
            let spelling = node_text(literal, text);
            let path = import_path(spelling);
            let range = Range::new(
                lines.position(text, binding.start_byte()),
                lines.position(text, binding.end_byte()),
            );
            // Raw imports recognize Go's byte and octal escapes, including for
            // blank and dot imports. Navigation uses its existing path rules.
            let decoded_path = decoded_import_path(spelling);
            if let Some(decoded) = decoded_path.as_ref().filter(|_| !spec.has_error()) {
                let name = match alias.as_deref() {
                    Some("." | "_") => None,
                    Some(name) => Some(name),
                    None => implicit_import_name(decoded),
                };
                if let Some(name) = name {
                    editor
                        .imports
                        .entry(name.to_owned())
                        .and_modify(|entry| *entry = None)
                        .or_insert_with(|| Some(binding.byte_range()));
                }
                editor.raw_imports.push(Import {
                    alias: alias.clone(),
                    path: decoded.clone(),
                    binding: range,
                });
            }
            if let Some(path) = path.as_ref().filter(|_| alias.as_deref() != Some("_")) {
                navigation.push(Import {
                    alias: alias.clone(),
                    path: path.clone(),
                    binding: range,
                });
            }
            diagnostics.push(DiagnosticImport {
                alias,
                decoded_path: decoded_path.filter(|_| path.is_none()),
                path,
                spec: spec.byte_range(),
                literal: literal.byte_range(),
                binding: binding.byte_range(),
            });
        }
    }
    Ok((navigation, diagnostics, editor))
}

pub(super) fn implicit_import_name(path: &str) -> Option<&str> {
    let mut parts = path.rsplit('/');
    let mut name = parts.next()?;
    if name.strip_prefix('v').is_some_and(|digits| {
        !digits.is_empty() && digits.bytes().all(|digit| digit.is_ascii_digit())
    }) {
        name = parts.next()?;
    }
    let mut chars = name.chars();
    if !chars
        .next()
        .is_some_and(|ch| ch == '_' || ch.is_alphabetic())
        || !chars.all(|ch| ch == '_' || ch.is_alphanumeric())
        || name == "_"
    {
        return None;
    }
    Some(name)
}

pub(super) fn is_type_declaration(node: Node<'_>) -> bool {
    matches!(node.kind(), "type_spec" | "type_alias")
}

pub(super) fn is_declaration_name(node: Node<'_>) -> bool {
    let Some(parent) = node.parent() else {
        return false;
    };
    is_declaration_name_in(node, parent)
}

pub(super) fn is_declaration_name_in(node: Node<'_>, parent: Node<'_>) -> bool {
    if parent.kind() == "import_spec" {
        return parent.child_by_field_name("path") == Some(node);
    }
    if !matches!(
        parent.kind(),
        "field_declaration"
            | "function_declaration"
            | "method_declaration"
            | "method_elem"
            | "parameter_declaration"
            | "variadic_parameter_declaration"
            | "type_parameter_declaration"
            | "type_alias"
            | "type_spec"
            | "const_spec"
            | "var_spec"
    ) {
        return false;
    }
    let mut cursor = parent.walk();
    parent
        .children_by_field_name("name", &mut cursor)
        .any(|name| name == node)
}

pub(super) fn node_text<'text>(node: Node<'_>, text: &'text str) -> &'text str {
    &text[node.byte_range()]
}

pub(super) fn check_cancelled(cancelled: &AtomicBool) -> Result<()> {
    anyhow::ensure!(
        !cancelled.load(Ordering::Relaxed),
        "Go source processing cancelled"
    );
    Ok(())
}

pub(crate) fn check_optional_cancelled(cancelled: Option<&AtomicBool>) -> Result<()> {
    cancelled.map_or(Ok(()), check_cancelled)
}

fn check_source_len(len: usize) -> Result<()> {
    anyhow::ensure!(
        u32::try_from(len).is_ok(),
        "Go source exceeds Tree-sitter's 32-bit byte limit"
    );
    Ok(())
}

fn parse_cancellable_tree(
    parser: &mut Parser,
    text: &str,
    previous: Option<&Tree>,
    cancelled: &AtomicBool,
    mut on_progress: impl FnMut(),
) -> Result<Tree> {
    check_source_len(text.len())?;
    let mut progress = |_: &tree_sitter::ParseState| {
        on_progress();
        cancelled.load(Ordering::Relaxed)
    };
    let options = tree_sitter::ParseOptions::new().progress_callback(&mut progress);
    let tree = parser.parse_with_options(
        &mut |offset, _| &text.as_bytes()[offset.min(text.len())..],
        previous,
        Some(options),
    );
    if tree.is_none() {
        parser.reset();
    }
    tree.context("parsing Go source")
}

fn parse_tree(
    parser: &mut Parser,
    text: &str,
    previous: Option<&Tree>,
    cancelled: Option<&AtomicBool>,
) -> Result<Tree> {
    check_source_len(text.len())?;
    match cancelled {
        Some(cancelled) => parse_cancellable_tree(parser, text, previous, cancelled, || {}),
        None => parser.parse(text, previous).context("parsing Go source"),
    }
}

// Tree-sitter's lexer can seek linearly from range zero on each lookup.
// Callers must coalesce the ranges or use their unabridged parse fallback.
pub(super) const MAX_INCLUDED_RANGES: usize = 2048;

pub(super) fn parse_included(
    parser: &mut Parser,
    text: &str,
    ranges: &[tree_sitter::Range],
    previous: Option<&Tree>,
    cancelled: Option<&AtomicBool>,
) -> Result<Option<Tree>> {
    check_source_len(text.len())?;
    if ranges.len() > MAX_INCLUDED_RANGES {
        return Ok(None);
    }
    let result = if parser.set_included_ranges(ranges).is_ok() {
        match cancelled {
            Some(cancelled) => check_cancelled(cancelled)
                .and_then(|()| parse_cancellable_tree(parser, text, previous, cancelled, || {}))
                .map(Some),
            None => Ok(parser.parse(text, previous)),
        }
    } else {
        Ok(None)
    };
    parser
        .set_included_ranges(&[])
        .expect("resetting Tree-sitter input ranges");
    result
}

#[cfg(test)]
#[test]
fn review_source_len_matches_tree_sitter_byte_domain() {
    let max = u32::MAX as usize;
    assert!(check_source_len(max).is_ok());
    #[cfg(target_pointer_width = "64")]
    for n in [max + 1, usize::MAX] {
        assert!(check_source_len(n).is_err());
    }
}

#[cfg(test)]
#[test]
fn private_parse_cancellation_stops_at_the_progress_callback_and_resets_parser() {
    use std::time::{Duration, Instant};

    let text = format!(
        "package sample\n{}",
        "var identifier = 1 + 2\n".repeat(100_000)
    );
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_go::LANGUAGE.into())
        .unwrap();
    let cancelled = AtomicBool::new(false);
    let mut signalled = None;
    let result = parse_cancellable_tree(&mut parser, &text, None, &cancelled, || {
        signalled = Some(Instant::now());
        cancelled.store(true, Ordering::Relaxed);
    });
    assert!(result.is_err());
    assert!(signalled.unwrap().elapsed() <= Duration::from_millis(50));
    let tree = parser.parse("package after\n", None).unwrap();
    assert!(!tree.root_node().has_error());
    assert_eq!(tree.root_node().end_byte(), "package after\n".len());
}

#[derive(Clone)]
pub(super) struct LineIndex {
    starts: Arc<LineStarts>,
}

#[derive(Clone, Debug, PartialEq)]
enum LineStarts {
    Editable(Vec<usize>),
    Locator(Box<[u32]>),
}

impl LineIndex {
    pub(super) fn new(text: &str) -> Self {
        let starts = std::iter::once(0)
            .chain(text.match_indices('\n').map(|(index, _)| index + 1))
            .collect();
        Self {
            starts: Arc::new(LineStarts::Editable(starts)),
        }
    }

    pub(super) fn new_cancellable(text: &str, cancelled: &AtomicBool) -> Result<Self> {
        let mut starts = vec![0];
        let mut start = 0;
        while start < text.len() {
            check_cancelled(cancelled)?;
            let end = text.floor_char_boundary((start + 64 * 1024).min(text.len()));
            starts.extend(
                text[start..end]
                    .match_indices('\n')
                    .map(|(index, _)| start + index + 1),
            );
            start = end;
        }
        Ok(Self {
            starts: Arc::new(LineStarts::Editable(starts)),
        })
    }

    // Only used by closed-file slices. Their source and all positions fit
    // in u32, and all slices of a revision share this exact allocation.
    pub(super) fn for_locator(text: &str, cancelled: Option<&AtomicBool>) -> Result<Option<Self>> {
        check_optional_cancelled(cancelled)?;
        check_source_len(text.len())?;
        let mut starts = vec![0u32];
        let mut start = 0;
        while start < text.len() {
            check_optional_cancelled(cancelled)?;
            let end = text.floor_char_boundary((start + 64 * 1024).min(text.len()));
            starts.extend(
                text[start..end]
                    .match_indices('\n')
                    .map(|(i, _)| (start + i + 1) as u32),
            );
            start = end;
        }
        Ok(Some(Self {
            starts: Arc::new(LineStarts::Locator(starts.into_boxed_slice())),
        }))
    }

    pub(super) fn offset(&self, text: &str, position: Position) -> Option<usize> {
        let line = position.line as usize;
        let at = |i: usize| match self.starts.as_ref() {
            LineStarts::Editable(starts) => starts.get(i).copied(),
            LineStarts::Locator(starts) => starts.get(i).map(|&v| v as usize),
        };
        let start = at(line)?;
        let end = at(line + 1).map_or(text.len(), |next| next - 1);
        let content = &text[start..end];
        let content = content.strip_suffix('\r').unwrap_or(content);
        let character = position.character as usize;
        if content.as_bytes()[..character.min(content.len())].is_ascii() {
            return Some(start + character.min(content.len()));
        }
        let mut units = 0;
        for (index, ch) in content.char_indices() {
            if units == character {
                return Some(start + index);
            }
            units += ch.len_utf16();
            if units > character {
                return None;
            }
        }
        Some(start + content.len())
    }

    pub(super) fn point(&self, offset: usize) -> Point {
        match self.starts.as_ref() {
            LineStarts::Editable(starts) => {
                let line = starts.partition_point(|start| *start <= offset) - 1;
                Point::new(line, offset - starts[line])
            }
            LineStarts::Locator(starts) => {
                let line = starts.partition_point(|start| *start as usize <= offset) - 1;
                Point::new(line, offset - starts[line] as usize)
            }
        }
    }

    pub(super) fn position(&self, text: &str, offset: usize) -> Position {
        position_on_line(text, self.point(offset), offset)
    }

    pub(super) fn edit(&mut self, start: usize, end: usize, inserted: &str) {
        if let LineStarts::Locator(starts) = self.starts.as_ref() {
            self.starts = Arc::new(LineStarts::Editable(
                starts.iter().map(|&offset| offset as usize).collect(),
            ));
        }
        let LineStarts::Editable(starts) = self.starts.as_ref() else {
            unreachable!()
        };
        let first = starts.partition_point(|offset| *offset <= start);
        let last = starts.partition_point(|offset| *offset <= end);
        // 不改变行首偏移时，共享已有的行索引。
        if first == last
            && (end - start == inserted.len() || last == starts.len())
            && !inserted.contains('\n')
        {
            return;
        }
        let LineStarts::Editable(starts) = Arc::make_mut(&mut self.starts) else {
            unreachable!()
        };
        for offset in &mut starts[last..] {
            *offset = *offset - (end - start) + inserted.len();
        }
        starts.splice(
            first..last,
            inserted
                .match_indices('\n')
                .map(|(index, _)| start + index + 1),
        );
    }
}

fn position_on_line(text: &str, point: Point, offset: usize) -> Position {
    let prefix = &text[offset - point.column..offset];
    let prefix = if text.as_bytes().get(offset) == Some(&b'\n') {
        prefix.strip_suffix('\r').unwrap_or(prefix)
    } else {
        prefix
    };
    let column = if prefix.is_ascii() {
        prefix.len()
    } else {
        prefix.encode_utf16().count()
    };
    Position::new(point.row as u32, column as u32)
}

pub(super) fn function_at(source: &Source, origin: Range) -> Option<Node<'_>> {
    let node = node_at_range(source, origin)?.parent()?;
    matches!(
        node.kind(),
        "function_declaration"
            | "method_declaration"
            | "method_elem"
            | "function_type"
            | "func_literal"
    )
    .then_some(node)
}

pub(super) fn node_at_range(source: &Source, range: Range) -> Option<Node<'_>> {
    source
        .lines
        .node_at_range(&source.tree, &source.text, range)
}

impl LineIndex {
    pub(super) fn heap_weight(&self) -> usize {
        match self.starts.as_ref() {
            LineStarts::Editable(starts) => starts.capacity() * size_of::<usize>(),
            LineStarts::Locator(starts) => {
                size_of_val(starts.as_ref()) + size_of::<LineStarts>() + 2 * size_of::<usize>()
            }
        }
    }

    pub(super) fn node_at_range<'a>(
        &self,
        tree: &'a Tree,
        text: &str,
        range: Range,
    ) -> Option<Node<'a>> {
        let start = self.offset(text, range.start)?;
        let end = self.offset(text, range.end)?;
        let node = tree.root_node().descendant_for_byte_range(start, end)?;
        (node.byte_range() == (start..end)).then_some(node)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scope::lexical_binding;

    fn parser() -> Parser {
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_go::LANGUAGE.into())
            .unwrap();
        parser
    }

    #[test]
    fn cancelled_included_parse_restores_parser_input() {
        let mut parser = parser();
        let range = tree_sitter::Range {
            start_byte: 0,
            end_byte: 7,
            start_point: Point::new(0, 0),
            end_point: Point::new(0, 7),
        };
        let cancelled = AtomicBool::new(true);
        assert!(
            parse_included(
                &mut parser,
                "package old\n",
                &[range],
                None,
                Some(&cancelled)
            )
            .is_err()
        );

        let text = "package current\nvar value = []int{1, 2}\n";
        let next = Source::parse(&mut parser, PathBuf::from("next.go"), text.into(), None).unwrap();
        let root = next.tree.root_node();
        assert!(!root.has_error());
        assert_eq!(root.end_byte(), text.len());
        assert!(root.to_sexp().contains("(int_literal)"));
    }

    #[test]
    fn interface_method_right_edge_only_recovers_the_adjacent_name() {
        let text = concat!(
            "package sample\n",
            "/* 😀 */ type I interface { Close(value Item) Result; Finé(); Gap () /* note */ }\n",
            "func Concrete(value Item) Result { return value }\n",
            "type T struct{}\nfunc (T) Method() {}\n",
        );
        let source =
            Source::parse(&mut parser(), PathBuf::from("sample.go"), text.into(), None).unwrap();
        assert!(!source.tree.root_node().has_error());

        let start = text.find("Close").unwrap();
        let expected = Range::new(Position::new(1, 28), Position::new(1, 33));
        for offset in [start, start + 4, start + 5] {
            let Some(ReferenceQuery::Name(name)) = source.reference_at_offset(offset) else {
                panic!("missing interface method at offset {offset}");
            };
            assert_eq!(node_text(name, text), "Close");
            assert_eq!(source.range(name), expected);
        }

        let offset = text.find("Finé(").unwrap() + "Finé".len();
        let name = source.reference_at_offset(offset).unwrap().name();
        assert_eq!(node_text(name, text), "Finé");

        for spelling in ["value", "Item", "Result"] {
            let offset = text.find(spelling).unwrap();
            let name = source.reference_at_offset(offset).unwrap().name();
            assert_eq!(node_text(name, text), spelling);
        }
        for offset in [
            text.find("Gap ()").unwrap() + "Gap ".len(),
            text.find("note").unwrap(),
            text.find("Concrete(").unwrap() + "Concrete".len(),
            text.find("Method(").unwrap() + "Method".len(),
        ] {
            assert!(
                source.reference_at_offset(offset).is_none(),
                "byte {offset}"
            );
        }
    }

    #[test]
    fn cancellable_fingerprint_matches_existing_fingerprint_across_chunks() {
        let mut parser = parser();
        let text = format!("package sample\n// {}\n", "😀abc".repeat(30_000));
        let source = Source::parse(&mut parser, PathBuf::from("sample.go"), text, None).unwrap();
        let cancelled = AtomicBool::new(false);
        let fingerprint = source.fingerprint_cancellable(Some(&cancelled)).unwrap();
        assert_eq!(
            fingerprint,
            crate::semantic::index::text_fingerprint(&source.text)
        );
        let captured = source.revision().into_source();
        assert_eq!(captured.fingerprint.get(), Some(&fingerprint));
    }

    fn change(range: Option<Range>, text: &str) -> TextDocumentContentChangeEvent {
        TextDocumentContentChangeEvent {
            range,
            range_length: None,
            text: text.into(),
        }
    }

    #[test]
    fn import_qualifier_respects_shadowing_and_utf16() {
        let text = concat!(
            "package test\n",
            "import alias \"example.test/lib\"\n",
            "func a() { _ = \"😀\"; alias.Foo() }\n",
            "func b(alias T) { alias.Foo() }\n",
            "func c() { alias := T{}; alias.Foo() }\n",
            "func d() { if alias := T{}; true { alias.Foo() }; alias.Foo() }\n",
        );
        let source = Source::parse(&mut parser(), PathBuf::new(), text.into(), None).unwrap();
        let queries: Vec<_> = text
            .match_indices("Foo")
            .map(|(offset, _)| {
                let query = source.reference_at(source.lines.position(text, offset))?;
                let ReferenceQuery::Member { receiver, name } = query else {
                    return None;
                };
                let qualifier = node_text(receiver, text);
                lexical_binding(receiver, qualifier, text)
                    .is_none()
                    .then_some((qualifier, node_text(name, text)))
            })
            .collect();
        assert_eq!(
            queries,
            [
                Some(("alias", "Foo")),
                None,
                None,
                None,
                Some(("alias", "Foo"))
            ],
        );
        assert!(source.lines.offset(text, Position::new(2, 17)).is_none());
    }

    #[test]
    fn batched_edits_keep_utf16_offsets_and_the_original_snapshot() {
        let original = OpenText::new("abc😀尾\r\nend".into(), LargeFileMemoryOpt::default());
        let mut edited = original.clone();
        let range = |start, end| Some(Range::new(Position::new(0, start), Position::new(0, end)));
        edited
            .edit(&[
                change(range(1, 2), "z"),
                change(range(3, 5), "😀!"),
                change(range(6, 7), "x\ny"),
            ])
            .unwrap();
        assert_eq!(edited.text.as_str(), "azc😀!x\ny\r\nend");
        assert_eq!(edited.lines.starts, LineIndex::new(&edited.text).starts);
        assert_eq!(original.text.as_str(), "abc😀尾\r\nend");
        assert_eq!(original.lines.starts, LineIndex::new(&original.text).starts);
        assert!(edited.edit(&[change(range(4, 4), "!")]).is_err());
    }

    #[test]
    fn empty_edits_reuse_text_and_tree() {
        let mut parser = parser();
        let mut open = OpenText::new("package p\n".into(), LargeFileMemoryOpt::default());
        let text = open.text.clone();
        open.edit(&[]).unwrap();
        assert!(Arc::ptr_eq(&open.text, &text));
        let mut source = open
            .parse_with_cancellation(&mut parser, PathBuf::new(), None)
            .unwrap();
        let root = source.tree.root_node().id();
        source
            .edit(&mut parser, &[], Some(&mut |_| panic!("unexpected edit")))
            .unwrap();
        assert!(Arc::ptr_eq(&source.text, &text));
        assert_eq!(source.tree.root_node().id(), root);
    }

    #[test]
    fn replacement_then_ranged_edit_matches_fresh_parse_when_literal_ranges_change() {
        let mut parser = parser();
        let config = LargeFileMemoryOpt::with_thresholds(1, 8);
        let initial = "package p\nvar A = []byte{1,2,3,4,5,6}\n";
        let replacement = "package p\r\nvar A = []byte{1,2,3,4,5,6}\r\nvar B = []byte{7,8,9,0,1,2}\r\nvar S = \"😀x\"\r\n";
        let changes = [
            change(None, replacement),
            change(
                Some(Range::new(Position::new(3, 11), Position::new(3, 12))),
                "尾",
            ),
        ];
        let mut open = OpenText::new(initial.into(), config);
        let mut source = open
            .clone()
            .parse_with_cancellation(&mut parser, PathBuf::new(), None)
            .unwrap();
        assert_eq!(source.scalar_holes().len(), 1);
        open.edit(&changes).unwrap();
        source.edit(&mut parser, &changes, None).unwrap();
        let fresh = OpenText::new(replacement.replace("😀x", "😀尾"), config)
            .parse_with_cancellation(&mut parser, PathBuf::new(), None)
            .unwrap();
        assert_eq!(source.scalar_holes().len(), 2);
        assert_eq!(source.scalar_holes(), fresh.scalar_holes());
        assert_eq!(source.tree.included_ranges(), fresh.tree.included_ranges());
        assert_eq!(
            source.tree.root_node().to_sexp(),
            fresh.tree.root_node().to_sexp()
        );
        for (text, lines) in [(&open.text, &open.lines), (&source.text, &source.lines)] {
            assert_eq!(text, &fresh.text);
            assert_eq!(lines.starts, fresh.lines.starts);
            for (byte, _) in text.char_indices() {
                let position = fresh.lines.position(&fresh.text, byte);
                assert_eq!(lines.position(text, byte), position);
                assert_eq!(
                    lines.offset(text, position),
                    fresh.lines.offset(&fresh.text, position)
                );
            }
        }
    }

    #[test]
    fn edits_share_unchanged_line_offsets() {
        let original = LineIndex::new("abc\ndef");
        let mut lines = original.clone();
        lines.edit(0, 1, "x");
        lines.edit(7, 7, "😀");
        assert!(Arc::ptr_eq(&lines.starts, &original.starts));
        lines.edit(0, 1, "\n");
        assert_eq!(*lines.starts, LineStarts::Editable(vec![0, 1, 4]));
        assert_eq!(*original.starts, LineStarts::Editable(vec![0, 4]));
    }

    #[test]
    fn line_index_tracks_multiline_insertions_and_deletions() {
        for (text, start, end, insert) in [
            ("abc\ndef\n", 2, 6, "\n\n"),
            ("abc\ndef\n", 4, 4, "new\n"),
            ("abc\ndef\n", 0, 4, ""),
            ("abc\ndef\n", 0, 8, "single"),
            ("", 0, 0, "\r\n"),
        ] {
            let mut lines = LineIndex::new(text);
            lines.edit(start, end, insert);
            let mut edited = text.to_owned();
            edited.replace_range(start..end, insert);
            assert_eq!(lines.starts, LineIndex::new(&edited).starts);
        }
    }

    #[test]
    fn observes_batch_coordinates_in_utf16_and_preserves_crlf() {
        let mut parser = parser();
        let original = "package p\r\nvar S = \"😀\"\r\nvar Tail int\r\n";
        let mut source = Source::parse(&mut parser, PathBuf::new(), original.into(), None).unwrap();
        let after_insertion = "package p\r\n// top 😀\r\nvar S = \"😀\"\r\nvar Tail int\r\n";
        let after_emoji = "package p\r\n// top 😀\r\nvar S = \"x\"\r\nvar Tail int\r\n";
        let range = |line, from, to| {
            Some(Range::new(
                Position::new(line, from),
                Position::new(line, to),
            ))
        };
        let changes = [
            change(range(1, 0, 0), "// top 😀\r\n"),
            change(range(2, 9, 11), "x"),
            change(range(2, 99, 99), " // tail"),
        ];
        let expected = [
            (original, original.find("var S").unwrap(), "", 2),
            (
                after_insertion,
                after_insertion.find("\"😀").unwrap() + 1,
                "😀",
                2,
            ),
            (after_emoji, after_emoji.find("\"\r\n").unwrap() + 1, "", 2),
        ];
        let mut observed = 0;
        source
            .edit(
                &mut parser,
                &changes,
                Some(&mut |delta| {
                    let (before, start, replaced, end_line) = expected[observed];
                    assert_eq!(delta.range, changes[observed].range);
                    assert_eq!(delta.inserted, changes[observed].text);
                    assert_eq!(delta.text, before);
                    assert_eq!(delta.bytes, start..start + replaced.len());
                    assert_eq!(&delta.text[delta.bytes], replaced);
                    assert_eq!(delta.new_end_line, end_line);
                    assert_eq!(delta.tree.root_node().end_byte(), before.len());
                    observed += 1;
                    true
                }),
            )
            .unwrap();
        assert_eq!(observed, changes.len());
        assert_eq!(
            source.text.as_str(),
            "package p\r\n// top 😀\r\nvar S = \"x\" // tail\r\nvar Tail int\r\n"
        );
        assert!(!source.tree.root_node().has_error());
        assert_eq!(source.lines.starts, LineIndex::new(&source.text).starts);
    }

    #[test]
    fn full_text_change_keeps_unchanged_syntax_and_matches_a_fresh_parse() {
        let mut parser = parser();
        let original = "package p\r\nfunc Keep() int { return 1 }\r\nvar Value = \"😀\"\r\n";
        let updated = "package p\r\nfunc Keep() int { return 1 }\r\nvar Value = \"😁\"\r\n";
        let mut source = Source::parse(&mut parser, PathBuf::new(), original.into(), None).unwrap();
        let unchanged = source.tree.root_node().named_child(1).unwrap().id();
        source
            .edit(
                &mut parser,
                &[change(None, updated)],
                Some(&mut |delta| {
                    assert_eq!(delta.range, None);
                    assert_eq!(delta.bytes, 0..original.len());
                    assert_eq!(delta.inserted, updated);
                    false
                }),
            )
            .unwrap();
        let fresh = Source::parse(&mut parser, PathBuf::new(), updated.into(), None).unwrap();
        assert_eq!(source.text, fresh.text);
        assert_eq!(source.lines.starts, fresh.lines.starts);
        assert_eq!(
            source.tree.root_node().to_sexp(),
            fresh.tree.root_node().to_sexp()
        );
        assert_eq!(
            source.tree.root_node().named_child(1).unwrap().id(),
            unchanged
        );
    }

    #[test]
    fn rejects_a_surrogate_boundary_without_committing_earlier_edits() {
        let mut parser = parser();
        let original = "package p\nvar S = \"😀\"\n";
        let mut source = Source::parse(&mut parser, PathBuf::new(), original.into(), None).unwrap();
        let original_root = source.tree.root_node().id();
        let original_outline = std::ptr::from_ref(source.outline());
        let range = |line, character| {
            let position = Position::new(line, character);
            Some(Range::new(position, position))
        };
        let mut observed = 0;
        let error = source
            .edit(
                &mut parser,
                &[change(range(1, 0), "\n"), change(range(2, 10), "invalid")],
                Some(&mut |_| {
                    observed += 1;
                    true
                }),
            )
            .unwrap_err();
        assert_eq!(error.to_string(), "invalid edit start");
        assert_eq!(observed, 1);
        assert_eq!(source.text.as_str(), original);
        assert_eq!(source.tree.root_node().id(), original_root);
        assert_eq!(std::ptr::from_ref(source.outline()), original_outline);
        assert_eq!(source.lines.starts, LineIndex::new(original).starts);
    }

    #[test]
    fn reports_full_replacement_and_honors_the_observers_stop() {
        let mut parser = parser();
        let original = "package p\nvar Original int\n";
        let mut source = Source::parse(&mut parser, PathBuf::new(), original.into(), None).unwrap();
        let full_text = "package p\nvar Updated int\n";
        let changes = [
            change(None, full_text),
            change(
                Some(Range::new(Position::new(1, 4), Position::new(1, 11))),
                "Final",
            ),
        ];
        let mut observed = 0;
        source
            .edit(
                &mut parser,
                &changes,
                Some(&mut |delta| {
                    assert_eq!(delta.range, None);
                    assert_eq!(delta.bytes, 0..original.len());
                    assert_eq!(delta.inserted, full_text);
                    assert_eq!(delta.new_end_line, 2);
                    observed += 1;
                    false
                }),
            )
            .unwrap();
        assert_eq!(observed, 1);
        assert_eq!(source.text.as_str(), "package p\nvar Final int\n");
        assert!(!source.tree.root_node().has_error());
    }
}
