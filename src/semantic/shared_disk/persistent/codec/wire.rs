use std::collections::{HashMap, HashSet};
use std::ops::Range as Bytes;
use std::path::PathBuf;
use std::sync::Arc;

use lsp_types::{Position, Range};

use super::MAX_RECORD_BYTES;
use crate::symbols::{FunctionSignature, InlineType};

const MAX_DEPTH: usize = 128;
const MAX_COLLECTION_ITEMS: usize = 256 * 1024;
const MAX_DECODED_BYTES: usize = 48 * 1024 * 1024;

pub(super) trait Wire: Sized {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Option<()>;
    fn read(input: &mut Reader<'_>) -> Option<Self>;

    fn write_arc<'a>(value: &'a Arc<Self>, out: &mut Writer<'a>) -> Option<()> {
        out.item(value.as_ref())
    }

    fn read_arc(input: &mut Reader<'_>) -> Option<Arc<Self>> {
        input.account(size_of::<Self>() + 2 * size_of::<usize>())?;
        Some(Arc::new(input.item()?))
    }
}

macro_rules! wire_fields {
    ($type:ty, { $($field:ident),+ $(,)? }) => {
        impl Wire for $type {
            fn write<'a>(&'a self, out: &mut Writer<'a>) -> Option<()> {
                $(out.item(&self.$field)?;)+
                Some(())
            }

            fn read(input: &mut Reader<'_>) -> Option<Self> {
                Some(Self { $($field: input.item()?,)+ })
            }
        }
    };
}

pub(super) use wire_fields;

pub(super) struct Writer<'a> {
    pub(super) signature_ids: HashMap<*const FunctionSignature, usize>,
    pub(super) inline_ids: HashMap<*const InlineType, usize>,
    bytes: Vec<u8>,
    strings: Vec<&'a str>,
    ids: HashMap<&'a str, usize>,
    string_bytes: usize,
    depth: usize,
}

pub(super) struct Reader<'a> {
    pub(super) signatures: Vec<(Arc<FunctionSignature>, usize)>,
    pub(super) inline_types: Vec<(Arc<InlineType>, usize)>,
    bytes: &'a [u8],
    strings: Vec<&'a str>,
    arcs: HashMap<usize, Arc<str>>,
    depth: usize,
    deepest: usize,
    budget: usize,
    source_len: Option<u64>,
}

pub(super) fn encode<T: Wire>(value: &T) -> Option<Vec<u8>> {
    let mut out = Writer::new();
    out.item(value)?;
    let mut table = Writer::new();
    table.count(out.strings.len())?;
    for string in out.strings {
        table.blob(string.as_bytes())?;
    }
    table.raw(&out.bytes)?;
    Some(table.bytes)
}

pub(super) fn decode<T: Wire>(bytes: &[u8], source_len: Option<u64>) -> Option<T> {
    if bytes.len() > MAX_RECORD_BYTES {
        return None;
    }
    let mut reader = Reader {
        signatures: Vec::new(),
        inline_types: Vec::new(),
        bytes,
        strings: Vec::new(),
        arcs: HashMap::new(),
        depth: 0,
        deepest: 0,
        budget: MAX_DECODED_BYTES,
        source_len,
    };
    let count = reader.count(3 * size_of::<&str>())?;
    let mut unique = HashSet::with_capacity(count);
    reader.strings.reserve(count);
    for _ in 0..count {
        let string = std::str::from_utf8(reader.blob()?).ok()?;
        if !unique.insert(string) {
            return None;
        }
        reader.strings.push(string);
    }
    drop(unique);
    let value = reader.item()?;
    reader.bytes.is_empty().then_some(value)
}

impl<'a> Writer<'a> {
    fn new() -> Self {
        Self {
            signature_ids: HashMap::new(),
            inline_ids: HashMap::new(),
            bytes: Vec::new(),
            strings: Vec::new(),
            ids: HashMap::new(),
            string_bytes: 0,
            depth: 0,
        }
    }

    pub(super) fn raw(&mut self, bytes: &[u8]) -> Option<()> {
        if bytes.len() > MAX_RECORD_BYTES - self.bytes.len() - self.string_bytes {
            return None;
        }
        self.bytes.extend(bytes);
        Some(())
    }

    pub(super) fn tag(&mut self, tag: u8) -> Option<()> {
        self.raw(&[tag])
    }

    pub(super) fn number(&mut self, mut number: usize) -> Option<()> {
        while number >= 0x80 {
            self.tag(number as u8 | 0x80)?;
            number >>= 7;
        }
        self.tag(number as u8)
    }

    pub(super) fn blob(&mut self, bytes: &[u8]) -> Option<()> {
        self.number(bytes.len())?;
        self.raw(bytes)
    }

    pub(super) fn count(&mut self, items: usize) -> Option<()> {
        if items > MAX_COLLECTION_ITEMS {
            return None;
        }
        self.number(items)
    }

    pub(super) fn string(&mut self, value: &'a str) -> Option<()> {
        let id = if let Some(&id) = self.ids.get(value) {
            id
        } else {
            if self.strings.len() == MAX_COLLECTION_ITEMS
                || value.len() > MAX_RECORD_BYTES - self.bytes.len() - self.string_bytes
            {
                return None;
            }
            self.string_bytes += value.len();
            self.strings.push(value);
            let id = self.strings.len();
            self.ids.insert(value, id);
            id
        };
        self.number(id)
    }

    pub(super) fn item<T: Wire>(&mut self, value: &'a T) -> Option<()> {
        if self.depth == MAX_DEPTH {
            return None;
        }
        self.depth += 1;
        let result = value.write(self);
        self.depth -= 1;
        result
    }
}

impl<'a> Reader<'a> {
    pub(super) fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    pub(super) fn raw(&mut self, length: usize) -> Option<&'a [u8]> {
        let (value, rest) = self.bytes.split_at_checked(length)?;
        self.bytes = rest;
        Some(value)
    }

    pub(super) fn tag(&mut self) -> Option<u8> {
        Some(self.raw(1)?[0])
    }

    pub(super) fn number(&mut self) -> Option<usize> {
        let first = self.tag()?;
        if first < 0x80 {
            return Some(first as usize);
        }
        let mut number = (first & 0x7f) as usize;
        for shift in (7..usize::BITS).step_by(7) {
            let byte = self.tag()?;
            let seven_bits = (byte & 0x7f) as usize;
            if seven_bits > usize::MAX >> shift {
                return None;
            }
            number |= seven_bits << shift;
            if byte < 0x80 {
                return (byte > 0).then_some(number);
            }
        }
        None
    }

    pub(super) fn blob(&mut self) -> Option<&'a [u8]> {
        let length = self.number()?;
        self.raw(length)
    }

    pub(super) fn count(&mut self, item_weight: usize) -> Option<usize> {
        let count = self.number()?;
        if count > self.bytes.len().min(MAX_COLLECTION_ITEMS) {
            return None;
        }
        self.account(count.checked_mul(item_weight)?)?;
        Some(count)
    }

    pub(super) fn account(&mut self, bytes: usize) -> Option<()> {
        self.budget = self.budget.checked_sub(bytes)?;
        Some(())
    }

    fn valid_position(&self, byte_bound: u64) -> bool {
        self.source_len.is_none_or(|length| byte_bound <= length)
    }

    fn string_id(&mut self) -> Option<(usize, &'a str)> {
        let id = self.number()?.checked_sub(1)?;
        Some((id, *self.strings.get(id)?))
    }

    pub(super) fn interned(&mut self) -> Option<&'a str> {
        let (_, text) = self.string_id()?;
        self.account(text.len())?;
        Some(text)
    }

    pub(super) fn item<T: Wire>(&mut self) -> Option<T> {
        if self.depth == MAX_DEPTH {
            return None;
        }
        self.depth += 1;
        self.deepest = self.deepest.max(self.depth);
        let result = T::read(self);
        self.depth -= 1;
        result
    }

    pub(super) fn shared<T: Wire>(&mut self) -> Option<(Arc<T>, usize)> {
        self.account(size_of::<T>() + 6 * size_of::<usize>())?;
        let outer_depth = self.deepest;
        self.deepest = self.depth;
        let item = self.item::<T>();
        let height = self.deepest - self.depth;
        self.deepest = outer_depth.max(self.deepest);
        Some((Arc::new(item?), height))
    }

    pub(super) fn reuse<T>(&mut self, value: Arc<T>, height: usize) -> Option<Arc<T>> {
        let depth = self.depth.checked_add(height)?;
        if depth > MAX_DEPTH {
            return None;
        }
        self.deepest = self.deepest.max(depth);
        Some(value)
    }
}

impl Wire for usize {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Option<()> {
        out.number(*self)
    }

    fn read(input: &mut Reader<'_>) -> Option<Self> {
        input.number()
    }
}

impl Wire for u32 {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Option<()> {
        out.number(*self as usize)
    }

    fn read(input: &mut Reader<'_>) -> Option<Self> {
        input.number()?.try_into().ok()
    }
}

impl Wire for u8 {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Option<()> {
        out.tag(*self)
    }

    fn read(input: &mut Reader<'_>) -> Option<Self> {
        input.tag()
    }
}

impl Wire for bool {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Option<()> {
        out.tag(u8::from(*self))
    }

    fn read(input: &mut Reader<'_>) -> Option<Self> {
        match input.tag()? {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }
}

impl Wire for String {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Option<()> {
        out.string(self)
    }

    fn read(input: &mut Reader<'_>) -> Option<Self> {
        let (_, text) = input.string_id()?;
        input.account(text.len())?;
        Some(text.to_owned())
    }
}

impl Wire for Box<str> {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Option<()> {
        out.string(self)
    }

    fn read(input: &mut Reader<'_>) -> Option<Self> {
        let (_, text) = input.string_id()?;
        input.account(text.len())?;
        Some(text.into())
    }
}

impl Wire for Arc<str> {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Option<()> {
        out.string(self)
    }

    fn read(input: &mut Reader<'_>) -> Option<Self> {
        let (id, text) = input.string_id()?;
        if let Some(existing) = input.arcs.get(&id) {
            return Some(existing.clone());
        }
        input.account(text.len() + 64)?;
        let text: Arc<str> = text.into();
        input.arcs.insert(id, text.clone());
        Some(text)
    }
}

impl<T: Wire> Wire for Arc<T> {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Option<()> {
        T::write_arc(self, out)
    }

    fn read(input: &mut Reader<'_>) -> Option<Self> {
        T::read_arc(input)
    }
}

impl<T: Wire> Wire for Arc<[T]> {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Option<()> {
        write_slice(self, out)
    }

    fn read(input: &mut Reader<'_>) -> Option<Self> {
        Some(Vec::<T>::read(input)?.into())
    }
}

impl<T: Wire> Wire for Box<[T]> {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Option<()> {
        write_slice(self, out)
    }

    fn read(input: &mut Reader<'_>) -> Option<Self> {
        Some(Vec::<T>::read(input)?.into_boxed_slice())
    }
}

impl<T: Wire> Wire for Vec<T> {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Option<()> {
        write_slice(self, out)
    }

    fn read(input: &mut Reader<'_>) -> Option<Self> {
        let count = input.count(size_of::<T>())?;
        let mut values = Self::with_capacity(count);
        for _ in 0..count {
            values.push(input.item()?);
        }
        Some(values)
    }
}

fn write_slice<'a, T: Wire>(values: &'a [T], out: &mut Writer<'a>) -> Option<()> {
    out.count(values.len())?;
    for value in values {
        out.item(value)?;
    }
    Some(())
}

impl<T: Wire> Wire for Option<T> {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Option<()> {
        match self {
            None => out.tag(0),
            Some(value) => {
                out.tag(1)?;
                out.item(value)
            }
        }
    }

    fn read(input: &mut Reader<'_>) -> Option<Self> {
        match input.tag()? {
            0 => Some(None),
            1 => Some(Some(input.item()?)),
            _ => None,
        }
    }
}

impl<T: Wire, U: Wire> Wire for (T, U) {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Option<()> {
        out.item(&self.0)?;
        out.item(&self.1)
    }

    fn read(input: &mut Reader<'_>) -> Option<Self> {
        Some((input.item()?, input.item()?))
    }
}

impl<T: Wire> Wire for HashMap<String, T> {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Option<()> {
        out.count(self.len())?;
        let mut entries: Vec<_> = self.iter().collect();
        entries.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
        for (key, value) in entries {
            out.item(key)?;
            out.item(value)?;
        }
        Some(())
    }

    fn read(input: &mut Reader<'_>) -> Option<Self> {
        let count = input.count(2 * (size_of::<(String, T)>() + 1))?;
        let mut entries = Self::with_capacity(count);
        for _ in 0..count {
            let key = input.item()?;
            let value = input.item()?;
            if entries.insert(key, value).is_some() {
                return None;
            }
        }
        Some(entries)
    }
}

impl Wire for HashSet<String> {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Option<()> {
        out.count(self.len())?;
        let mut entries: Vec<_> = self.iter().collect();
        entries.sort_unstable();
        for key in entries {
            out.item(key)?;
        }
        Some(())
    }

    fn read(input: &mut Reader<'_>) -> Option<Self> {
        let count = input.count(2 * (size_of::<String>() + 1))?;
        let mut entries = Self::with_capacity(count);
        for _ in 0..count {
            if !entries.insert(input.item()?) {
                return None;
            }
        }
        Some(entries)
    }
}

impl Wire for Bytes<usize> {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Option<()> {
        out.number(self.start)?;
        out.number(self.end.checked_sub(self.start)?)
    }

    fn read(input: &mut Reader<'_>) -> Option<Self> {
        let start = input.number()?;
        let end = start.checked_add(input.number()?)?;
        input.valid_position(end as u64).then_some(start..end)
    }
}

impl Wire for Range {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Option<()> {
        if self.start > self.end {
            return None;
        }
        out.item(&self.start.line)?;
        out.item(&self.start.character)?;
        out.number((self.end.line - self.start.line) as usize)?;
        out.item(&self.end.character)
    }

    fn read(input: &mut Reader<'_>) -> Option<Self> {
        let start = Position::new(input.item()?, input.item()?);
        let end = Position::new(start.line.checked_add(input.item()?)?, input.item()?);
        (start <= end
            && input.valid_position(u64::from(start.line) + u64::from(start.character))
            && input.valid_position(u64::from(end.line) + u64::from(end.character)))
        .then_some(Self::new(start, end))
    }
}

impl Wire for PathBuf {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Option<()> {
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;

            let bytes: Vec<_> = self
                .as_os_str()
                .encode_wide()
                .flat_map(u16::to_le_bytes)
                .collect();
            out.blob(&bytes)
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;

            out.blob(self.as_os_str().as_bytes())
        }
        #[cfg(not(any(windows, unix)))]
        out.blob(self.to_str()?.as_bytes())
    }

    fn read(input: &mut Reader<'_>) -> Option<Self> {
        let bytes = input.blob()?;
        input.account(bytes.len().checked_mul(2)?)?;
        #[cfg(windows)]
        {
            use std::ffi::OsString;
            use std::os::windows::ffi::OsStringExt;

            let (wide, tail) = bytes.as_chunks::<2>();
            if !tail.is_empty() {
                return None;
            }
            let wide: Vec<_> = wide.iter().copied().map(u16::from_le_bytes).collect();
            Some(OsString::from_wide(&wide).into())
        }
        #[cfg(unix)]
        {
            use std::ffi::OsStr;
            use std::os::unix::ffi::OsStrExt;

            Some(OsStr::from_bytes(bytes).into())
        }
        #[cfg(not(any(windows, unix)))]
        Some(std::str::from_utf8(bytes).ok()?.into())
    }
}
