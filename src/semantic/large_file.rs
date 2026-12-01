use std::ffi::OsString;
use std::ops::Range;
use std::sync::atomic::AtomicBool;

use anyhow::Result;
use sha2::{Digest, Sha256};
use tree_sitter::{Node, Tree};

use super::completion::sdk_names::{Token, Tokens};
use super::source::{LineIndex, check_optional_cancelled};

pub(super) const FILE_BYTES: usize = 524_288;
const LITERAL_BYTES: usize = 262_144;

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct LargeFileMemoryOpt(Option<Thresholds>);

#[derive(Clone, Copy, Debug)]
struct Thresholds {
    file: usize,
    literal: usize,
}

impl LargeFileMemoryOpt {
    pub(super) fn from_env() -> Self {
        Self::from_value(std::env::var_os("RS_GOPLS_LARGE_FILE_MEMORY_OPT"))
    }

    fn from_value(value: Option<OsString>) -> Self {
        if value.is_some_and(|value| value == "1") {
            Self::enabled()
        } else {
            Self::default()
        }
    }

    pub(super) fn enabled() -> Self {
        Self(Some(Thresholds {
            file: FILE_BYTES,
            literal: LITERAL_BYTES,
        }))
    }

    #[cfg(test)]
    pub(super) fn with_thresholds(file_bytes: usize, literal_bytes: usize) -> Self {
        Self(Some(Thresholds {
            file: file_bytes,
            literal: literal_bytes,
        }))
    }

    pub(super) fn applies_to(self, len: usize) -> bool {
        self.0.is_some_and(|thresholds| len >= thresholds.file)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct LiteralHole {
    pub(super) range: Range<usize>,
    pub(super) nonempty: bool,
    pub(super) digest: [u8; 32],
    typ: Range<usize>,
    array: bool,
    comments: Vec<Range<usize>>,
}

pub(super) fn scan(
    text: &str,
    config: LargeFileMemoryOpt,
    skipped_bodies: &[Range<usize>],
    cancelled: Option<&AtomicBool>,
) -> Result<Vec<LiteralHole>> {
    let Some(thresholds) = config.0.filter(|_| config.applies_to(text.len())) else {
        return Ok(Vec::new());
    };
    let mut tokens = Tokens::cancellable(text, cancelled);
    let mut bodies = skipped_bodies.iter().peekable();
    let mut holes = Vec::new();
    loop {
        while let Some(body) = bodies.peek()
            && tokens.offset() >= body.start
        {
            tokens.advance_to(tokens.offset().max(body.end));
            bodies.next();
        }
        let start = match tokens.next() {
            Some(Token::Punct(b'[', start)) => start,
            Some(Token::Invalid) => {
                check_optional_cancelled(cancelled)?;
                return Ok(Vec::new());
            }
            Some(_) => continue,
            None => break,
        };
        let limit = bodies.peek().map_or(text.len(), |body| body.start);
        let Some(mut scanner) = ScalarScanner::new(text, start, limit, cancelled) else {
            continue;
        };
        let Some(header) = scanner.header() else {
            check_optional_cancelled(cancelled)?;
            continue;
        };
        if limit - scanner.offset < thresholds.literal {
            continue;
        }
        let Some(mut hole) = scanner.literal(header) else {
            // Do not trim a nested literal inside a list rejected by the
            // scalar proof. Follow its braces with the coarse lexer.
            tokens.advance_to(header.start);
            if !skip_literal_body(&mut tokens, limit, cancelled)? {
                return Ok(Vec::new());
            }
            continue;
        };
        tokens.advance_to(hole.range.end + 1);
        if !hole.nonempty || hole.range.len() < thresholds.literal {
            continue;
        }
        let mut digest = Sha256::new();
        for chunk in text.as_bytes()[hole.range.clone()].chunks(64 * 1024) {
            check_optional_cancelled(cancelled)?;
            digest.update(chunk);
        }
        hole.digest = digest.finalize().into();
        holes.push(hole);
    }
    check_optional_cancelled(cancelled)?;
    Ok(holes)
}

fn skip_literal_body(
    tokens: &mut Tokens<'_>,
    limit: usize,
    cancelled: Option<&AtomicBool>,
) -> Result<bool> {
    let mut depth = 1usize;
    while tokens.offset() < limit {
        match tokens.next() {
            Some(Token::Punct(b'{', _)) => depth += 1,
            Some(Token::Punct(b'}', _)) => {
                depth -= 1;
                if depth == 0 {
                    return Ok(true);
                }
            }
            Some(Token::Invalid) | None => break,
            _ => {}
        }
    }
    check_optional_cancelled(cancelled)?;
    Ok(false)
}

/// Keep braces, original source positions, and the newlines terminating
/// retained line comments. Both kinds of omitted interiors must be ordered.
pub(super) fn included_ranges(
    text_len: usize,
    lines: &LineIndex,
    skipped_bodies: &[Range<usize>],
    holes: &[LiteralHole],
) -> Option<Vec<tree_sitter::Range>> {
    let mut bodies = skipped_bodies.iter().cloned().peekable();
    let mut literals = holes
        .iter()
        .flat_map(|hole| {
            let starts = std::iter::once(hole.range.start)
                .chain(hole.comments.iter().map(|comment| comment.end + 1));
            let ends = hole
                .comments
                .iter()
                .map(|comment| comment.start)
                .chain(std::iter::once(hole.range.end));
            starts.zip(ends).map(|(start, end)| start..end)
        })
        .peekable();
    let mut included = Vec::with_capacity(skipped_bodies.len() + holes.len() + 1);
    let mut start = 0;
    while let Some(gap) = match (bodies.peek(), literals.peek()) {
        (Some(body), Some(literal)) if body.start <= literal.start => bodies.next(),
        (_, Some(_)) => literals.next(),
        (Some(_), None) => bodies.next(),
        (None, None) => None,
    } {
        if gap.start < start || gap.end < gap.start || gap.end > text_len {
            return None;
        }
        if gap.is_empty() {
            continue;
        }
        if start < gap.start {
            included.push(input_range(lines, start, gap.start));
        }
        start = gap.end;
    }
    if start < text_len {
        included.push(input_range(lines, start, text_len));
    }
    (!included.is_empty()).then_some(included)
}

fn input_range(lines: &LineIndex, start: usize, end: usize) -> tree_sitter::Range {
    tree_sitter::Range {
        start_byte: start,
        end_byte: end,
        start_point: lines.point(start),
        end_point: lines.point(end),
    }
}

pub(super) fn validate(
    tree: &Tree,
    holes: &[LiteralHole],
    cancelled: Option<&AtomicBool>,
) -> Result<bool> {
    check_optional_cancelled(cancelled)?;
    let root = tree.root_node();
    if root.has_error() {
        return Ok(false);
    }
    for hole in holes {
        check_optional_cancelled(cancelled)?;
        let body_range = hole.range.start - 1..hole.range.end + 1;
        let Some(body) = root.named_descendant_for_byte_range(body_range.start, body_range.end)
        else {
            return Ok(false);
        };
        let Some(literal) = body.parent() else {
            return Ok(false);
        };
        let expected_type = if hole.array {
            "array_type"
        } else {
            "slice_type"
        };
        if body.kind() != "literal_value"
            || body.byte_range() != body_range
            || literal.kind() != "composite_literal"
            || literal.child_by_field_name("body") != Some(body)
            || !literal
                .child_by_field_name("type")
                .is_some_and(|typ| typ.kind() == expected_type && typ.byte_range() == hole.typ)
            || !brace_at(body.child(0), "{", body_range.start)
            || !brace_at(body.child(body.child_count() - 1), "}", hole.range.end)
            || body.named_child_count() != hole.comments.len()
        {
            return Ok(false);
        }
        for (comment, expected) in body.named_children(&mut body.walk()).zip(&hole.comments) {
            check_optional_cancelled(cancelled)?;
            if comment.kind() != "comment" || comment.byte_range() != *expected {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

fn brace_at(node: Option<Node<'_>>, kind: &str, start: usize) -> bool {
    node.is_some_and(|node| {
        !node.is_missing() && node.kind() == kind && node.byte_range() == (start..start + 1)
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scalar {
    Integer,
    OtherNumber,
    String,
}

#[derive(Clone, Copy)]
enum ArraySize {
    Slice,
    Fixed(usize),
    Constant,
}

#[derive(Clone, Copy)]
struct LiteralHeader {
    type_start: usize,
    type_end: usize,
    start: usize,
    size: ArraySize,
}

struct ScalarScanner<'a> {
    text: &'a str,
    bytes: &'a [u8],
    offset: usize,
    cancelled: Option<&'a AtomicBool>,
    checkpoint: usize,
}

impl<'a> ScalarScanner<'a> {
    fn new(
        text: &'a str,
        start: usize,
        limit: usize,
        cancelled: Option<&'a AtomicBool>,
    ) -> Option<Self> {
        let text = text.get(..limit)?;
        Some(Self {
            text,
            bytes: text.as_bytes(),
            offset: start,
            cancelled,
            checkpoint: start,
        })
    }

    fn header(&mut self) -> Option<LiteralHeader> {
        let type_start = self.offset;
        self.advance(1)?;
        self.whitespace(false)?;
        let size = match self.peek()? {
            b']' => ArraySize::Slice,
            b'0'..=b'9' => ArraySize::Fixed(self.array_length()?),
            _ => {
                self.identifier()?;
                ArraySize::Constant
            }
        };
        self.whitespace(false)?;
        if !self.take(b']')? {
            return None;
        }
        self.whitespace(false)?;
        self.identifier()?;
        let mut type_end = self.offset;
        self.whitespace(false)?;
        if self.take(b'.')? {
            self.whitespace(false)?;
            self.identifier()?;
            type_end = self.offset;
            self.whitespace(false)?;
        }
        if !self.take(b'{')? {
            return None;
        }
        Some(LiteralHeader {
            type_start,
            type_end,
            start: self.offset,
            size,
        })
    }

    fn literal(&mut self, header: LiteralHeader) -> Option<LiteralHole> {
        let mut comments = Vec::new();
        let mut count = 0;
        loop {
            self.list_trivia(&mut comments)?;
            if self.peek() == Some(b'}') {
                break;
            }
            self.element()?;
            count += 1;
            if matches!(header.size, ArraySize::Fixed(len) if count > len) {
                return None;
            }
            self.whitespace(false)?;
            match self.peek()? {
                b'}' => break,
                b',' => self.advance(1)?,
                _ => return None,
            }
        }
        Some(LiteralHole {
            range: header.start..self.offset,
            nonempty: count != 0,
            digest: [0; 32],
            typ: header.type_start..header.type_end,
            array: !matches!(header.size, ArraySize::Slice),
            comments,
        })
    }

    fn array_length(&mut self) -> Option<usize> {
        let start = self.offset;
        if self.number()? != Scalar::Integer {
            return None;
        }
        let (digits, radix) = match &self.bytes[start..self.offset] {
            [b'0', b'x' | b'X', rest @ ..] => (rest, 16),
            [b'0', b'o' | b'O', rest @ ..] => (rest, 8),
            [b'0', b'b' | b'B', rest @ ..] => (rest, 2),
            digits @ [b'0', ..] => (digits, 8),
            digits => (digits, 10),
        };
        let mut len = 0usize;
        for chunk in digits.chunks(4096) {
            check_optional_cancelled(self.cancelled).ok()?;
            for byte in chunk.iter().copied().filter(|byte| *byte != b'_') {
                len = len
                    .checked_mul(radix as usize)?
                    .checked_add(digit(byte, radix)? as usize)?;
            }
        }
        (len <= isize::MAX as usize).then_some(len)
    }

    fn list_trivia(&mut self, comments: &mut Vec<Range<usize>>) -> Option<()> {
        loop {
            self.whitespace(true)?;
            if !self.bytes[self.offset..].starts_with(b"//") {
                return Some(());
            }
            let start = self.offset;
            self.advance(2)?;
            self.advance_while(|byte| !matches!(byte, 0 | b'\n'))?;
            if self.peek() != Some(b'\n') {
                return None;
            }
            let end = self.offset;
            let comment = &self.text[start + 2..end];
            if !ordinary_comment(comment, self.cancelled)? {
                return None;
            }
            comments.push(start..end);
            self.advance(1)?;
        }
    }

    fn element(&mut self) -> Option<()> {
        let mut unary = false;
        let mut complement = false;
        while let Some(operator @ (b'+' | b'-' | b'^')) = self.peek() {
            unary = true;
            complement |= operator == b'^';
            self.advance(1)?;
            // ++ and -- are distinct tokens in Go.
            if operator != b'^' && self.peek() == Some(operator) {
                return None;
            }
            self.whitespace(true)?;
        }
        let scalar = match self.peek()? {
            b'\'' => {
                self.advance(1)?;
                self.quoted_unit(b'\'')?;
                if !self.take(b'\'')? {
                    return None;
                }
                Scalar::Integer
            }
            b'"' | b'`' => {
                self.string()?;
                Scalar::String
            }
            _ => self.number()?,
        };
        ((!unary || scalar != Scalar::String) && (!complement || scalar == Scalar::Integer))
            .then_some(())
    }

    fn number(&mut self) -> Option<Scalar> {
        let leading_zero = self.peek() == Some(b'0');
        let prefix = if leading_zero {
            match self.bytes.get(self.offset + 1).map(u8::to_ascii_lowercase) {
                Some(prefix @ (b'x' | b'b' | b'o')) => {
                    self.advance(2)?;
                    Some(prefix)
                }
                _ => None,
            }
        } else {
            None
        };
        let radix = match prefix {
            Some(b'x') => 16,
            Some(b'o') => 8,
            Some(b'b') => 2,
            _ => 10,
        };
        let prefix_separator = prefix.is_some() && self.take(b'_')?;
        let (whole, non_octal) = self.digits(radix)?;
        if prefix_separator && !whole {
            return None;
        }
        let dot = self.take(b'.')?;
        let mut fractional = false;
        if dot {
            if !matches!(radix, 10 | 16) {
                return None;
            }
            (fractional, _) = self.digits(radix)?;
        }
        if !whole && !fractional {
            return None;
        }
        let exponent = match self.peek() {
            Some(b'e' | b'E') if radix == 10 => true,
            Some(b'p' | b'P') if radix == 16 => true,
            _ => false,
        };
        if exponent {
            self.advance(1)?;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.advance(1)?;
            }
            if !self.digits(10)?.0 {
                return None;
            }
        } else if radix == 16 && dot {
            return None;
        }
        if self.take(b'i')? || dot || exponent {
            Some(Scalar::OtherNumber)
        } else {
            // Digit-only imaginary literals and decimal floats may start
            // with 08 or 09, while an integer with this prefix is octal.
            (!(prefix.is_none() && leading_zero && non_octal)).then_some(Scalar::Integer)
        }
    }

    fn digits(&mut self, radix: u8) -> Option<(bool, bool)> {
        let mut any = false;
        let mut non_octal = false;
        while let Some(value) = self.peek().and_then(|byte| digit(byte, radix)) {
            any = true;
            non_octal |= value >= 8;
            self.advance(1)?;
            if self.take(b'_')? && self.peek().and_then(|byte| digit(byte, radix)).is_none() {
                return None;
            }
        }
        Some((any, non_octal))
    }

    fn string(&mut self) -> Option<()> {
        let quote = self.peek()?;
        self.advance(1)?;
        loop {
            self.advance_while(|byte| {
                byte != quote
                    && !matches!(byte, 0 | b'\n' | 0xef)
                    && (quote == b'`' || byte != b'\\')
            })?;
            if self.take(quote)? {
                return Some(());
            }
            if quote == b'`' {
                self.source_char(quote)?;
            } else {
                self.quoted_unit(quote)?;
            }
        }
    }

    fn quoted_unit(&mut self, quote: u8) -> Option<()> {
        if !self.take(b'\\')? {
            return self.source_char(quote);
        }
        let byte = self.peek()?;
        if byte == quote || matches!(byte, b'a' | b'b' | b'f' | b'n' | b'r' | b't' | b'v' | b'\\') {
            return self.advance(1);
        }
        let (radix, width, unicode) = match byte {
            b'0'..=b'7' => (8, 3, false),
            b'x' => (16, 2, false),
            b'u' => (16, 4, true),
            b'U' => (16, 8, true),
            _ => return None,
        };
        if radix == 16 {
            self.advance(1)?;
        }
        let mut value = 0;
        for _ in 0..width {
            value = value * u32::from(radix) + u32::from(digit(self.peek()?, radix)?);
            self.advance(1)?;
        }
        if unicode {
            char::from_u32(value).map(|_| ())
        } else {
            (value <= 255).then_some(())
        }
    }

    fn source_char(&mut self, quote: u8) -> Option<()> {
        let ch = self.text.get(self.offset..)?.chars().next()?;
        if matches!(ch, '\0' | '\n' | '\u{feff}') || ch == char::from(quote) {
            return None;
        }
        self.advance(ch.len_utf8())
    }

    fn identifier(&mut self) -> Option<()> {
        if !matches!(self.peek()?, b'a'..=b'z' | b'A'..=b'Z' | b'_') {
            return None;
        }
        self.advance_while(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    }

    fn whitespace(&mut self, multiline: bool) -> Option<()> {
        self.advance_while(|byte| {
            matches!(byte, b' ' | b'\t' | b'\r') || multiline && byte == b'\n'
        })
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.offset).copied()
    }

    fn take(&mut self, byte: u8) -> Option<bool> {
        if self.peek() == Some(byte) {
            self.advance(1)?;
            Some(true)
        } else {
            Some(false)
        }
    }

    fn advance(&mut self, length: usize) -> Option<()> {
        self.offset += length;
        if self.offset >= self.checkpoint {
            check_optional_cancelled(self.cancelled).ok()?;
            self.checkpoint = self.offset + 4096;
        }
        Some(())
    }

    fn advance_while(&mut self, accepts: impl Fn(u8) -> bool) -> Option<()> {
        while self.peek().is_some_and(&accepts) {
            self.advance(1)?;
        }
        Some(())
    }
}

fn digit(byte: u8, radix: u8) -> Option<u8> {
    let value = match byte {
        b'0'..=b'9' => byte - b'0',
        b'a'..=b'f' => byte - b'a' + 10,
        b'A'..=b'F' => byte - b'A' + 10,
        _ => return None,
    };
    (value < radix).then_some(value)
}

fn ordinary_comment(comment: &str, cancelled: Option<&AtomicBool>) -> Option<bool> {
    let mut start = 0;
    let mut checkpoint = 0;
    for (offset, ch) in comment.char_indices() {
        if offset >= checkpoint {
            check_optional_cancelled(cancelled).ok()?;
            checkpoint = offset + 4096;
        }
        if !(ch.is_whitespace() || matches!(ch, '/' | '*' | '#' | '-')) {
            break;
        }
        start = offset + ch.len_utf8();
    }
    let body = &comment[start..];
    if [
        "region",
        "endregion",
        "line ",
        "extern ",
        "export ",
        "+build",
        "go:",
    ]
    .iter()
    .any(|prefix| body.starts_with(prefix))
    {
        return Some(false);
    }
    if comment_directive(body, cancelled)? {
        return Some(false);
    }
    let mut remaining = body;
    while !remaining.is_empty() {
        check_optional_cancelled(cancelled).ok()?;
        let end = remaining.floor_char_boundary(remaining.len().min(4096));
        // Include enough overlap to detect markers straddling a checkpoint.
        let window_end = remaining.ceil_char_boundary(remaining.len().min(end + 14));
        if ["<editor-fold", "</editor-fold", "\u{feff}"]
            .iter()
            .any(|pattern| remaining[..window_end].contains(pattern))
        {
            return Some(false);
        }
        remaining = &remaining[end..];
    }
    Some(true)
}

fn comment_directive(body: &str, cancelled: Option<&AtomicBool>) -> Option<bool> {
    let is_word = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    for (offset, byte) in body.bytes().enumerate() {
        if offset & 4095 == 0 {
            check_optional_cancelled(cancelled).ok()?;
        }
        if !is_word(byte) {
            return Some(
                byte == b':'
                    && offset != 0
                    && body
                        .as_bytes()
                        .get(offset + 1)
                        .copied()
                        .is_some_and(is_word),
            );
        }
    }
    Some(false)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use tree_sitter::Parser;

    use super::*;

    fn scan_all(text: &str) -> Vec<LiteralHole> {
        scan(text, LargeFileMemoryOpt::with_thresholds(0, 0), &[], None).unwrap()
    }

    fn parser() -> Parser {
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_go::LANGUAGE.into())
            .unwrap();
        parser
    }

    fn elide(text: &str, bodies: &[Range<usize>], holes: &[LiteralHole]) -> Tree {
        let mut parser = parser();
        let ranges = included_ranges(text.len(), &LineIndex::new(text), bodies, holes).unwrap();
        parser.set_included_ranges(&ranges).unwrap();
        parser.parse(text, None).unwrap()
    }

    #[test]
    fn optional_environment_value_matches_only_one() {
        assert!(!LargeFileMemoryOpt::from_value(None).applies_to(usize::MAX));
        for value in ["0", "", "true", " 1", "1 ", "01", "1\t"] {
            assert!(!LargeFileMemoryOpt::from_value(Some(value.into())).applies_to(usize::MAX));
        }
        #[cfg(windows)]
        let non_unicode = {
            use std::os::windows::ffi::OsStringExt;
            OsString::from_wide(&[b'1' as u16, 0xd800])
        };
        #[cfg(unix)]
        let non_unicode = {
            use std::os::unix::ffi::OsStringExt;
            OsString::from_vec(vec![b'1', 0xff])
        };
        #[cfg(any(windows, unix))]
        assert!(!LargeFileMemoryOpt::from_value(Some(non_unicode)).applies_to(usize::MAX));
        let enabled = LargeFileMemoryOpt::from_value(Some("1".into()));
        assert!(enabled.applies_to(FILE_BYTES));
        assert!(!enabled.applies_to(FILE_BYTES - 1));
        assert!(
            scan("package p\nvar data = []byte{1}", enabled, &[], None)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn thresholds_count_utf8_bytes_and_include_the_exact_boundary() {
        for file_bytes in [FILE_BYTES - 1, FILE_BYTES, FILE_BYTES + 1] {
            for inner_bytes in [LITERAL_BYTES - 1, LITERAL_BYTES, LITERAL_BYTES + 1] {
                let mut text = "package p\n// 🚀\nvar data = []byte{0,".to_owned();
                text.push_str(&" ".repeat(inner_bytes - 2));
                text.push_str("}\n// ");
                text.push_str(&" ".repeat(file_bytes - text.len()));
                let holes = scan(&text, LargeFileMemoryOpt::enabled(), &[], None).unwrap();
                if file_bytes >= FILE_BYTES && inner_bytes >= LITERAL_BYTES {
                    let [hole] = holes.as_slice() else {
                        panic!("expected exactly one hole");
                    };
                    assert_eq!(hole.range.len(), inner_bytes);
                    let digest: [u8; 32] =
                        Sha256::digest(&text.as_bytes()[hole.range.clone()]).into();
                    assert_eq!(hole.digest, digest);
                } else {
                    assert!(holes.is_empty(), "{file_bytes} {inner_bytes}");
                }
            }
        }
    }

    #[test]
    fn valid_scalar_spellings_keep_literal_braces_types_comments_and_coordinates() {
        let text = concat!(
            "package p\r\n",
            "var (\n",
            "data = []values.Number{ // opening 🚀\r\n",
            "  0, 11, 1_000, 0x_ef, 0b_01, 0o_7, 0_77, // NOTE: numbers\n",
            "  .1, 1., 089e-01, 0x.1p0, 0x_1.fP+2, 089i, 0b11i, 0X3p-1i,\n",
            "  +1, - -1, ^ + 'a', +\n1, '🚀', '\\123', '\\U0001F680',\n",
            "  \"text }, //\", \"\\u263a\\xff\\a\\t\\\"\\\\\", `{🚀`,\n",
            "  // before closing\n",
            "}\r\n",
            "fixed = [0x03]int{1,2,3}\n",
            "named = [N]byte{4,5}\n",
            ")\n",
            "func local() { _ = []byte{ 3, 4 } }\n",
        );
        let full = parser().parse(text, None).unwrap();
        assert!(
            !full.root_node().has_error(),
            "{}",
            full.root_node().to_sexp()
        );
        let holes = scan_all(text);
        assert_eq!(holes.len(), 4);
        assert_eq!(holes[0].comments.len(), 3);
        let trimmed = elide(text, &[], &holes);
        assert!(
            validate(&trimmed, &holes, None).unwrap(),
            "{}",
            trimmed.root_node().to_sexp()
        );
        let first = &holes[0];
        let body_start = first.range.start - 1;
        let body_end = first.range.end + 1;
        let full_body = full
            .root_node()
            .named_descendant_for_byte_range(body_start, body_end)
            .unwrap();
        let trimmed_body = trimmed
            .root_node()
            .named_descendant_for_byte_range(body_start, body_end)
            .unwrap();
        assert_eq!(full_body.start_position(), trimmed_body.start_position());
        assert_eq!(full_body.end_position(), trimmed_body.end_position());
        let comments = |body: Node<'_>| {
            body.named_children(&mut body.walk())
                .filter(|child| child.kind() == "comment")
                .map(|child| child.byte_range())
                .collect::<Vec<_>>()
        };
        assert_eq!(comments(full_body), comments(trimmed_body));
        assert!(holes.iter().all(|hole| hole.nonempty));
        assert!(!validate(&full, &holes, None).unwrap());
    }

    #[test]
    fn refuses_unproven_literals_without_abandoning_independent_candidates() {
        for body in [
            "nil",
            "true",
            "false",
            "iota",
            "K",
            "pkg.K",
            "(*MyMsg)(nil)",
            "int(1)",
            "0: 1",
            "[]byte{1}",
            "1 2",
            "1\n, 2",
            "1\n",
            ",",
            "1,,",
            "1;2",
            "1\u{b},",
            "0b2",
            "0o8",
            "08",
            "0x",
            "1__0",
            "1_",
            "0x1.0",
            "0x._0p1",
            "1e+",
            "2._1",
            "++1",
            "--1",
            "^1.0",
            "^1i",
            "-\"str\"",
            "'ab'",
            "'\\400'",
            "'\\xFG'",
            "'\\uD800'",
            "'\\U00110000'",
            "\"\\q\"",
            "\"bad",
            "\"\\uFEF\"",
            "\"\0\"",
            "\"\u{feff}\"",
            "`\nraw`",
            "/* ordinary block */ 1",
            "//go:generate cmd\n1",
            "// +build tag\n1",
            "//line test.go:1\n1",
            "// region example\n1",
            "// <editor-fold>\n1",
            "+ // comment inside unary\n1",
        ] {
            let text = format!("package p\nvar bad = []int{{{body}}}\n");
            assert!(scan_all(&text).is_empty(), "{body:?}");
        }
        for candidate in ["[...]byte{1}", "[N+1]byte{1}", "[1]byte{1,2}", "[]byte{ }"] {
            let text = format!("package p\nvar bad = {candidate}\nvar good = []byte{{3}}\n");
            let holes = scan_all(&text);
            let [hole] = holes.as_slice() else {
                panic!("expected one hole for {candidate:?}, got {holes:?}");
            };
            assert_eq!(&text[hole.range.clone()], "3");
        }
    }

    #[test]
    fn merges_body_ranges_and_aborts_on_cancellation_or_bad_tree_boundaries() {
        let text = "package p\nvar outer = []byte{1,2}\nfunc f() { _ = []byte{3,4} }\nvar end = []byte{5,6}\n";
        let body_start = text.find("{ _").unwrap() + 1;
        let body_end = text.find(" }\n").unwrap() + 1;
        let bodies = [body_start..body_end];
        let config = LargeFileMemoryOpt::with_thresholds(0, 0);
        let holes = scan(text, config, &bodies, None).unwrap();
        assert_eq!(holes.len(), 2);
        let tree = elide(text, &bodies, &holes);
        assert!(validate(&tree, &holes, None).unwrap());

        let bad = text.replacen("func f()", "func f(,", 1);
        let bad_tree = elide(&bad, &bodies, &holes);
        assert!(!validate(&bad_tree, &holes, None).unwrap());

        let cancelled = AtomicBool::new(true);
        assert!(scan(text, config, &bodies, Some(&cancelled)).is_err());
        assert!(validate(&tree, &holes, Some(&cancelled)).is_err());
    }
}
