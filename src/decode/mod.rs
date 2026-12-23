//! TOON decoding through input-backed arenas or a line-buffered reader.
//!
//! Typed results are owned so arena capacity can return to the thread-local pool.
//! Direct `Value` conversion shares parser semantics but selects an explicit number
//! policy; streaming builds a `Value` before any typed deserialization.

mod parser;
mod pool;
mod scan;
mod serde;

use std::any::TypeId;
use std::cell::Cell;
use std::io::{BufRead, ErrorKind, Read};
use std::marker::PhantomData;
use std::mem::ManuallyDrop;

use ::serde::de::DeserializeOwned;
use memchr::{memchr, memchr2, memchr3, memchr_iter};
use serde_json::{Map, Value};
use smallvec::SmallVec;
use smol_str::SmolStr;

use crate::arena::{ArenaView, Node, NodeData, NodeKind, Pair, StringRef};
use crate::{DecodeOptions, Error, Indent, Location, Result};

#[cfg(feature = "parallel")]
use ::serde::Deserialize;
#[cfg(feature = "parallel")]
use rayon::prelude::*;

/// Below this many values, waking other threads costs more than they save.
#[cfg(feature = "parallel")]
const PARALLEL_MIN_VALUES: usize = 32 * 1024;
/// Target work per parallel chunk, estimated from array-child and object-pair counts.
#[cfg(feature = "parallel")]
const PARALLEL_CHUNK_VALUES: usize = 8 * 1024;

/// `from_reader` starts with room for this many bytes.
const READ_ROOM: usize = 2 * 1024;

/// Room is made for this many items before they are read, or fewer if the header says so.
const MAX_EXPECTED_ITEMS: usize = 64;

/// Objects this many levels apart share an entry in `Decoder::object_rooms`.
const OBJECT_LEVELS: usize = 16;

/// Shorter text is copied into a `Value` instead of moved, because shrinking it would cost
/// more.
const MIN_MOVED_TEXT: usize = 1024;

/// A shared map layout costs one extra map, so use it only for this many rows or more.
const MIN_LAYOUT_ROWS: usize = 3;

/// Layouts cost some extra maps, so use them only if at least this many keys are repeated.
const MIN_REPEATED_KEYS: usize = 32;

/// Every object is compared with up to this many layouts.
const MAX_LAYOUTS: usize = 16;

/// Decodes an owned result, reusing thread-local buffers on success or error.
/// `Value` uses direct conversion unless serde_json private keys require its visitor.
pub fn from_str<T: DeserializeOwned>(input: &str, options: &DecodeOptions) -> Result<T> {
    let mut arena = pool::take_arena(input);
    let result = (|| {
        let root = parser::parse_into(&mut arena, options)?;
        if is_value::<T>() && !has_private_key(&arena) {
            return into_value(&mut arena, root, Numbers::Typed).map(value_as);
        }
        let mut de = self::serde::ArenaDeserializer::new(&arena, root);
        T::deserialize(&mut de).map_err(deserialize_failed)
    })();
    pool::put_arena_parts(arena.into_parts());
    result
}

/// Builds a `Value` directly, normalizing the numeric token `-0` to positive `0.0`.
/// Unlike typed `Value` decoding, object keys are always treated as ordinary keys.
pub fn from_str_value(input: &str, options: &DecodeOptions) -> Result<Value> {
    decode_value(input, options, Numbers::Plain)
}

/// Integral floats become integers, so `1.0` and `1` give the same value.
pub(crate) fn from_str_canonical(input: &str, options: &DecodeOptions) -> Result<Value> {
    decode_value(input, options, Numbers::Canonical)
}

fn decode_value(input: &str, options: &DecodeOptions, numbers: Numbers) -> Result<Value> {
    let mut arena = pool::take_arena(input);
    let result = (|| {
        let root = parser::parse_into(&mut arena, options)?;
        into_value(&mut arena, root, numbers)
    })();
    pool::put_arena_parts(arena.into_parts());
    result
}

/// Parses once, then decodes top-level array elements in input order.
/// Small workloads stay serial; parallel workers share immutable arena storage
/// and copy escaped strings rather than taking ownership from the arena.
#[cfg(feature = "parallel")]
pub fn from_str_parallel<T: DeserializeOwned + Send>(
    input: &str,
    options: &DecodeOptions,
) -> Result<Vec<T>> {
    let mut arena = pool::take_arena(input);
    let result = (|| {
        let root = parser::parse_into(&mut arena, options)?;
        let node = &arena.nodes[root];
        if !matches!(node.kind, NodeKind::Array) {
            let mut de = self::serde::ArenaDeserializer::new(&arena, root);
            return Vec::<T>::deserialize(&mut de).map_err(deserialize_failed);
        }
        let children = arena.children(node);
        let to_values = is_value::<T>() && !has_private_key(&arena);
        let decode = |children: &[usize]| -> Result<Vec<T>> {
            if to_values {
                let values = array_to_values(
                    &arena,
                    &mut ValueParts::new(&arena, &mut [], Numbers::Typed),
                    children,
                )?;
                return Ok(values.into_iter().map(value_as).collect());
            }
            children
                .iter()
                .map(|&child| {
                    let mut de = self::serde::ArenaDeserializer::new(&arena, child);
                    T::deserialize(&mut de).map_err(deserialize_failed)
                })
                .collect()
        };
        let values = arena.children.len() + arena.pairs.len();
        // Ask for the number of threads last, because that starts them.
        if values < PARALLEL_MIN_VALUES || children.len() < 2 || rayon::current_num_threads() == 1 {
            return decode(children);
        }
        let chunks = (values / PARALLEL_CHUNK_VALUES).min(rayon::current_num_threads());
        let chunks: Vec<Result<Vec<T>>> = children
            .par_chunks(children.len().div_ceil(chunks))
            .map(decode)
            .collect();
        let mut items = Vec::with_capacity(children.len());
        for chunk in chunks {
            items.append(&mut chunk?);
        }
        Ok(items)
    })();
    pool::put_arena_parts(arena.into_parts());
    result
}

fn deserialize_failed(err: self::serde::ArenaDeError) -> Error {
    Error::deserialize_with_source(format!("deserialize failed: {err}"), err)
}

pub fn from_slice<T: DeserializeOwned>(input: &[u8], options: &DecodeOptions) -> Result<T> {
    let text = std::str::from_utf8(input)
        .map_err(|err| Error::decode_with_source(format!("invalid utf-8: {err}"), err))?;
    from_str(text, options)
}

/// Decode a value from a reader by buffering the entire input into memory.
///
/// This reads all bytes from `reader` into a `Vec<u8>` before decoding, so large or
/// untrusted inputs can exhaust memory. [`from_reader_streaming`] reads line by line and
/// keeps the decoded value in memory, but not the text. For alternate decoding behavior,
/// see [`DecodeOptions`].
pub fn from_reader<T: DeserializeOwned, R: Read>(
    mut reader: R,
    options: &DecodeOptions,
) -> Result<T> {
    // A reader that does not know its size would start with 32 bytes and one call for each
    // doubling. Growing such a small block can also wait for the thread that allocated it.
    let mut buffer = Vec::with_capacity(READ_ROOM);
    reader
        .read_to_end(&mut buffer)
        .map_err(|err| Error::decode_with_source(format!("read failed: {err}"), err))?;
    from_slice(&buffer, options)
}

/// Decodes using reusable line buffers instead of retaining the entire input text.
/// The complete intermediate `Value` remains in memory; this is not an iterator
/// over decoded records and does not bound the size of an individual line or value.
pub fn from_reader_streaming<T: DeserializeOwned, R: BufRead>(
    mut reader: R,
    options: &DecodeOptions,
) -> Result<T> {
    let mut decoder = Decoder::new(options);
    if !is_value::<T>() {
        // These maps are dropped soon, so even the first ones can have spare room.
        decoder.object_rooms = [7; OBJECT_LEVELS];
    }
    let value = decoder.decode_reader_streaming(&mut reader)?;
    if is_value::<T>() && !decoder.has_private_key.get() {
        // Deserializing a `Value` from a `Value` would rebuild every map.
        return Ok(value_as(value));
    }
    serde_json::from_value(value)
        .map_err(|err| Error::deserialize_with_source(format!("deserialize failed: {err}"), err))
}

/// Whether a key means something to `serde_json` alone, depending on its features. Then
/// only its own `Deserialize` can tell what the object is.
fn is_private_key(key: &str) -> bool {
    key.starts_with("$serde_json::private::")
}

fn has_private_key(arena: &ArenaView<'_>) -> bool {
    arena.keys.iter().any(|key| is_private_key(key))
}

/// Whether `T` is `Value`, which need not be deserialized from anything else.
fn is_value<T>() -> bool {
    /// `TypeId::of` needs `T: 'static`, which callers do not promise.
    trait Typed {
        fn id(&self) -> TypeId
        where
            Self: 'static;
    }
    impl<T> Typed for PhantomData<T> {
        fn id(&self) -> TypeId
        where
            Self: 'static,
        {
            TypeId::of::<T>()
        }
    }
    let typed: &dyn Typed = &PhantomData::<T>;
    // SAFETY: The lifetime extension is used only for the immediate `id` call;
    // neither the trait object nor its reference escapes. The implementation reads
    // no data. Lifetime-erased identity is sufficient here because `Value` has no
    // lifetime parameters; this is not a general test of lifetime compatibility.
    let typed = unsafe { std::mem::transmute::<&dyn Typed, &(dyn Typed + 'static)>(typed) };
    typed.id() == TypeId::of::<Value>()
}

fn value_as<T>(value: Value) -> T {
    assert!(is_value::<T>());
    // SAFETY: The assertion establishes that `T` is exactly `Value`, hence has
    // identical layout. `ManuallyDrop` suppresses the source destructor, leaving
    // the returned value as the sole owner of its allocations.
    unsafe { std::mem::transmute_copy::<ManuallyDrop<Value>, T>(&ManuallyDrop::new(value)) }
}

pub(crate) fn as_value<T>(value: &T) -> Option<&Value> {
    // SAFETY: The lazy branch runs only after exact `Value` identity is established.
    // The cast preserves the shared borrow and its lifetime; it transfers no ownership.
    is_value::<T>().then(|| unsafe { &*std::ptr::from_ref(value).cast() })
}

pub fn validate_str(input: &str, options: &DecodeOptions) -> Result<()> {
    let mut arena = pool::take_arena(input);
    let result = (|| {
        parser::parse_into_validate(&mut arena, options)?;
        Ok(())
    })();
    pool::put_arena_parts(arena.into_parts());
    result
}

/// What a number becomes in a `Value`.
#[derive(Clone, Copy, PartialEq)]
enum Numbers {
    /// What `Value::deserialize` makes of it, so `-0` is `-0.0`.
    Typed,
    /// The same, but `-0` is `0.0`.
    Plain,
    /// `1.0` and `1` are the same integer, and so are `-0` and `0`.
    Canonical,
}

fn into_value(arena: &mut ArenaView<'_>, root: usize, numbers: Numbers) -> Result<Value> {
    let mut strings = std::mem::take(&mut arena.strings);
    let mut parts = ValueParts::new(arena, &mut strings, numbers);
    let value = arena_to_value(arena, &mut parts, root);
    arena.strings = strings;
    value
}

/// What the parts of one `Value` are made from.
struct ValueParts<'a> {
    /// The arena's owned escaped strings, available to move into the result.
    /// The slice is empty when threads share the arena, so those strings are copied.
    strings: &'a mut [StringRef],
    numbers: Numbers,
    /// The layouts of the last objects with new keys. No room if the document hardly repeats
    /// its keys.
    layouts: Vec<Layout>,
    /// Which layout to replace when there is no room.
    oldest: usize,
}

/// The keys of an object that others may repeat.
struct Layout {
    first_pair: usize,
    len: usize,
    /// Whether a second object had these keys. Two objects would not pay for the map.
    repeated: bool,
    /// A map with these keys and null values, made for the third object.
    map: Option<Box<Map<String, Value>>>,
}

impl<'a> ValueParts<'a> {
    fn new(arena: &ArenaView<'_>, strings: &'a mut [StringRef], numbers: Numbers) -> Self {
        let repeats_keys = arena.pairs.len() >= arena.keys.len() + MIN_REPEATED_KEYS;
        Self {
            strings,
            numbers,
            layouts: Vec::with_capacity(if repeats_keys { MAX_LAYOUTS } else { 0 }),
            oldest: 0,
        }
    }

    /// Finds a map with the keys of this object and null values, if two earlier objects had
    /// the same keys in the same order.
    fn layout(
        &mut self,
        arena: &ArenaView<'_>,
        node: &Node,
    ) -> Result<Option<&Map<String, Value>>> {
        let pairs = arena.pairs(node);
        if self.layouts.capacity() == 0 || pairs.is_empty() {
            return Ok(None);
        }
        let known = self.layouts.iter().position(|layout| {
            let known = &arena.pairs[layout.first_pair..][..layout.len];
            known.len() == pairs.len() && known.iter().zip(pairs).all(|(a, b)| a.key == b.key)
        });
        let Some(known) = known else {
            let layout = Layout {
                first_pair: node.first_child,
                len: pairs.len(),
                repeated: false,
                map: None,
            };
            if self.layouts.len() < MAX_LAYOUTS {
                self.layouts.push(layout);
            } else {
                self.layouts[self.oldest] = layout;
                self.oldest = (self.oldest + 1) % MAX_LAYOUTS;
            }
            return Ok(None);
        };
        let layout = &mut self.layouts[known];
        if !std::mem::replace(&mut layout.repeated, true) {
            return Ok(None);
        }
        if layout.map.is_none() {
            let mut map = Map::with_capacity(pairs.len());
            for pair in pairs {
                map.insert(object_key(arena, pair)?.to_string(), Value::Null);
            }
            layout.map = Some(Box::new(map));
        }
        Ok(layout.map.as_deref())
    }
}

fn arena_to_value(
    arena: &ArenaView<'_>,
    parts: &mut ValueParts<'_>,
    node_index: usize,
) -> Result<Value> {
    let node = &arena.nodes[node_index];
    match node.kind {
        NodeKind::Null => Ok(Value::Null),
        NodeKind::Bool => match node.data {
            NodeData::Bool(value) => Ok(Value::Bool(value)),
            _ => Err(Error::decode("invalid bool payload")),
        },
        NodeKind::String => {
            if let NodeData::String(index) = node.data {
                if let Some(StringRef::Owned(value)) = parts.strings.get_mut(index) {
                    if value.len() < MIN_MOVED_TEXT {
                        return Ok(Value::String(value.clone()));
                    }
                    let mut value = std::mem::take(value);
                    value.shrink_to_fit();
                    return Ok(Value::String(value));
                }
            }
            arena
                .node_text(node)
                .map(|value| Value::String(value.to_string()))
                .ok_or_else(|| Error::decode("invalid string span"))
        }
        NodeKind::Number => {
            if let NodeData::Number(value) = node.data {
                return Ok(Value::Number(value.into()));
            }
            let token = arena.node_text(node);
            let number = match (token, parts.numbers) {
                (Some("-0"), Numbers::Plain) => serde_json::Number::from_f64(0.0),
                _ => token.and_then(number_value),
            };
            let mut number = number.ok_or_else(|| Error::decode("invalid number"))?;
            if parts.numbers == Numbers::Canonical {
                crate::canonicalize_number(&mut number);
            }
            Ok(Value::Number(number))
        }
        NodeKind::Array => array_to_values(arena, parts, arena.children(node)).map(Value::Array),
        NodeKind::Object => {
            if let Some(layout) = parts.layout(arena, node)? {
                let mut map = copy_layout(layout);
                for (value, pair) in map.values_mut().zip(arena.pairs(node)) {
                    fill(value, arena_to_value(arena, parts, pair.value)?);
                }
                return Ok(Value::Object(map));
            }
            let mut map = Map::with_capacity(node.child_len);
            for pair in arena.pairs(node) {
                let value = arena_to_value(arena, parts, pair.value)?;
                map.insert(object_key(arena, pair)?.to_string(), value);
            }
            Ok(Value::Object(map))
        }
    }
}

/// Copies a map with its index, so that equal rows hash their keys once. `clone` would
/// also give every row as many entries as its index has room for.
fn copy_layout(layout: &Map<String, Value>) -> Map<String, Value> {
    let mut row = Map::with_capacity(layout.len());
    row.clone_from(layout);
    row
}

/// Sets a value of a copied layout. Those are null, so the old one needs no destructor.
fn fill(slot: &mut Value, value: Value) {
    let empty = std::mem::replace(slot, value);
    debug_assert!(empty.is_null());
    std::mem::forget(empty);
}

/// Converts a token that the parser accepted as a number.
fn number_value(token: &str) -> Option<serde_json::Number> {
    // The parser keeps most integers itself, so most of these tokens are decimals.
    if token != "-0" && !token.bytes().any(|byte| byte == b'.') {
        if let Ok(value) = token.parse::<i64>() {
            return Some(value.into());
        }
        if let Ok(value) = token.parse::<u64>() {
            return Some(value.into());
        }
    }
    token
        .parse::<f64>()
        .ok()
        .and_then(serde_json::Number::from_f64)
}

fn array_to_values(
    arena: &ArenaView<'_>,
    parts: &mut ValueParts<'_>,
    children: &[usize],
) -> Result<Vec<Value>> {
    let mut items = Vec::with_capacity(children.len());
    let mut layout: Option<Map<String, Value>> = None;
    let mut previous: &[Pair] = &[];
    for (index, &child) in children.iter().enumerate() {
        let row = &arena.nodes[child];
        if row.kind != NodeKind::Object {
            items.push(arena_to_value(arena, parts, child)?);
            continue;
        }
        let pairs = arena.pairs(row);
        let same_keys = !pairs.is_empty()
            && pairs.len() == previous.len()
            && pairs.iter().zip(previous).all(|(a, b)| a.key == b.key);
        previous = pairs;
        if !same_keys {
            layout = None;
            items.push(arena_to_value(arena, parts, child)?);
            continue;
        }
        let mut map = match &layout {
            Some(layout) => copy_layout(layout),
            None if children.len() - index < MIN_LAYOUT_ROWS => {
                items.push(arena_to_value(arena, parts, child)?);
                continue;
            }
            None => {
                let mut map = Map::with_capacity(pairs.len());
                for pair in pairs {
                    map.insert(object_key(arena, pair)?.to_string(), Value::Null);
                }
                copy_layout(layout.insert(map))
            }
        };
        for (value, pair) in map.values_mut().zip(pairs) {
            fill(value, arena_to_value(arena, parts, pair.value)?);
        }
        items.push(Value::Object(map));
    }
    Ok(items)
}

fn object_key<'a>(arena: &'a ArenaView<'_>, pair: &Pair) -> Result<&'a str> {
    arena
        .get_key(pair.key)
        .ok_or_else(|| Error::decode("invalid object key"))
}

struct Decoder {
    indent_size: usize,
    strict: bool,
    header_depths: Vec<usize>,
    has_private_key: Cell<bool>,
    /// The room that the next object at each level starts with. Objects at one level are
    /// often alike, and growing a small block can wait for the thread that allocated it.
    object_rooms: [usize; OBJECT_LEVELS],
}

type TokenBuf<'a> = SmallVec<[&'a str; 16]>;

impl Decoder {
    fn new(options: &DecodeOptions) -> Self {
        let Indent::Spaces(indent_size) = options.indent;
        Self {
            indent_size,
            strict: options.strict,
            header_depths: Vec::new(),
            has_private_key: Cell::new(false),
            object_rooms: [0; OBJECT_LEVELS],
        }
    }

    fn decode_single_line(
        &mut self,
        line: &str,
        line_meta: &Line,
        line_idx: usize,
    ) -> Result<Value> {
        if let Some(array) = self
            .parse_array_line(line)
            .map_err(|err| self.attach_location_for_slice(line_meta, line_idx, line, err))?
        {
            return Ok(array);
        }
        if let Some(mut header) = self
            .parse_array_header(line)
            .map_err(|err| self.attach_location_for_slice(line_meta, line_idx, line, err))?
        {
            if let Some(key) = header.key.take() {
                let value = self.build_array_value(&header).map_err(|err| {
                    self.attach_location_for_slice(line_meta, line_idx, line, err)
                })?;
                let mut map = Map::new();
                self.insert_key_value(&mut map, key, value).map_err(|err| {
                    self.attach_location_for_slice(line_meta, line_idx, line, err)
                })?;
                return Ok(Value::Object(map));
            }
        }
        if let Some((key, value)) = split_key_value(line)
            .map_err(|err| self.attach_location_for_slice(line_meta, line_idx, line, err))?
        {
            let mut map = Map::new();
            let key = self
                .parse_key_token(trim_ascii(key))
                .map_err(|err| self.attach_location_for_slice(line_meta, line_idx, key, err))?;
            let value = if trim_ascii(value).is_empty() {
                Value::Object(Map::new())
            } else {
                let value_trimmed = trim_ascii(value);
                self.parse_value_token(value).map_err(|err| {
                    self.attach_location_for_slice(line_meta, line_idx, value_trimmed, err)
                })?
            };
            self.insert_key_value(&mut map, key, value)
                .map_err(|err| self.attach_location_for_slice(line_meta, line_idx, line, err))?;
            return Ok(Value::Object(map));
        }
        self.parse_value_token(line)
            .map_err(|err| self.attach_location_for_slice(line_meta, line_idx, line, err))
    }

    fn parse_array_line(&self, line: &str) -> Result<Option<Value>> {
        let trimmed = line.trim_start();
        if !trimmed.starts_with('[') {
            return Ok(None);
        }
        let header = match self.parse_array_header(trimmed)? {
            Some(header) => header,
            None => return Ok(None),
        };
        if header.key.is_some() {
            return Ok(None);
        }
        self.build_array_value(&header).map(Some)
    }

    fn build_array_value(&self, header: &HeaderLine<'_>) -> Result<Value> {
        if header.keyed {
            if self.strict && header.len != 0 {
                return Err(Error::decode("array length mismatch"));
            }
            return Ok(Value::Object(Map::new()));
        }
        let items = match header.inline {
            Some(inline) => self.parse_inline_array(inline, header.delimiter)?,
            None => Vec::new(),
        };
        if self.strict && header.inline.is_none() && header.len > 0 {
            return Err(Error::decode("array payload required"));
        }
        if self.strict && header.len != items.len() {
            return Err(Error::decode("array length mismatch"));
        }
        Ok(Value::Array(items))
    }

    fn parse_inline_array(&self, inline: &str, delimiter: char) -> Result<Vec<Value>> {
        let tokens = split_delimited(inline, delimiter)?;
        let mut values = Vec::with_capacity(tokens.len());
        for token in tokens {
            if token.is_empty() {
                values.push(Value::String(String::new()));
            } else if token == "[]" {
                values.push(Value::String("[]".into()));
            } else {
                values.push(self.parse_value_token(token)?);
            }
        }
        Ok(values)
    }

    fn parse_value_token(&self, token: &str) -> Result<Value> {
        let token = trim_ascii(token);
        if token.is_empty() {
            return Err(Error::decode("empty value"));
        }
        if token.starts_with('"') {
            return Ok(Value::String(self.parse_quoted(token)?));
        }
        if token == "[]" {
            return Ok(Value::Array(Vec::new()));
        }
        match token {
            "null" => return Ok(Value::Null),
            "true" => return Ok(Value::Bool(true)),
            "false" => return Ok(Value::Bool(false)),
            _ => {}
        }
        if let Some(number) = self.parse_number(token) {
            return Ok(Value::Number(number));
        }
        Ok(Value::String(token.to_string()))
    }

    fn parse_number(&self, token: &str) -> Option<serde_json::Number> {
        parse_number_token(token)
    }

    fn parse_key_token(&self, token: &str) -> Result<String> {
        let token = trim_ascii(token);
        let key = if token.starts_with('"') {
            self.parse_quoted(token)?
        } else {
            token.to_string()
        };
        if is_private_key(&key) {
            self.has_private_key.set(true);
        }
        Ok(key)
    }

    fn parse_quoted(&self, token: &str) -> Result<String> {
        let token = trim_ascii(token);
        if token.len() < 2 || !token.starts_with('"') || !token.ends_with('"') {
            return Err(Error::decode("unterminated string"));
        }
        let inner = &token[1..token.len() - 1];
        let bytes = inner.as_bytes();
        if memchr(b'\\', bytes).is_none() {
            if memchr(b'"', bytes).is_some() {
                return Err(Error::decode("characters after quoted token"));
            }
            if has_control_character(bytes) {
                return Err(Error::decode("unescaped control character"));
            }
            return Ok(inner.to_string());
        }
        let mut out = String::with_capacity(inner.len());
        let mut idx = 0;
        while let Some(offset) = memchr(b'\\', &bytes[idx..]) {
            let esc_pos = idx + offset;
            if memchr(b'"', &bytes[idx..esc_pos]).is_some() {
                return Err(Error::decode("characters after quoted token"));
            }
            if has_control_character(&bytes[idx..esc_pos]) {
                return Err(Error::decode("unescaped control character"));
            }
            out.push_str(&inner[idx..esc_pos]);
            let next_idx = esc_pos + 1;
            let next = bytes
                .get(next_idx)
                .ok_or_else(|| Error::decode("unterminated escape"))?;
            match next {
                b'n' => out.push('\n'),
                b'r' => out.push('\r'),
                b't' => out.push('\t'),
                b'"' => out.push('"'),
                b'\\' => out.push('\\'),
                b'u' => {
                    let hex_end = next_idx + 5;
                    let hex = inner
                        .get(next_idx + 1..hex_end)
                        .ok_or_else(|| Error::decode("unterminated unicode escape"))?;
                    if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                        return Err(Error::decode("invalid unicode escape"));
                    }
                    let code = u16::from_str_radix(hex, 16)
                        .map_err(|_| Error::decode("invalid unicode escape"))?;
                    if (0xd800..=0xdfff).contains(&code) {
                        return Err(Error::decode("unicode surrogate escapes not allowed"));
                    }
                    out.push(
                        char::from_u32(code as u32)
                            .ok_or_else(|| Error::decode("invalid unicode escape"))?,
                    );
                    idx = hex_end;
                    continue;
                }
                _ => return Err(Error::decode("invalid escape")),
            }
            idx = esc_pos + 2;
        }
        if memchr(b'"', &bytes[idx..]).is_some() {
            return Err(Error::decode("characters after quoted token"));
        }
        if has_control_character(&bytes[idx..]) {
            return Err(Error::decode("unescaped control character"));
        }
        out.push_str(&inner[idx..]);
        Ok(out)
    }

    fn parse_line<'a>(&self, line: &'a str) -> Result<LineContent<'a>> {
        let field = match Structure::of(line)? {
            Structure::Bracket(at) => match self.parse_array_header_at(line, at)? {
                Some(header) => return Ok(LineContent::Header(header)),
                None => split_key_value(line)?,
            },
            Structure::Colon(at) => Some((&line[..at], &line[at + 1..])),
            Structure::Plain => None,
        };
        Ok(field.map_or(LineContent::Other, |(key, value)| {
            LineContent::Field(key, value)
        }))
    }

    fn parse_array_header<'a>(&self, line: &'a str) -> Result<Option<HeaderLine<'a>>> {
        match Structure::of(line)? {
            Structure::Bracket(at) => self.parse_array_header_at(line, at),
            _ => Ok(None),
        }
    }

    fn parse_array_header_at<'a>(
        &self,
        line: &'a str,
        bracket_start: usize,
    ) -> Result<Option<HeaderLine<'a>>> {
        let bracket_end = match line[bracket_start + 1..].find(']') {
            Some(idx) => bracket_start + 1 + idx,
            None => return Err(Error::decode("unterminated array header")),
        };

        let raw_key_part = &line[..bracket_start];
        if raw_key_part.ends_with(' ') || raw_key_part.ends_with('\t') {
            if self.strict {
                return Err(Error::decode("whitespace before bracket segment"));
            }
            return Ok(None);
        }
        let key_part = trim_ascii(raw_key_part);
        let key = if key_part.is_empty() {
            None
        } else {
            Some(self.parse_key_token(key_part)?)
        };

        let inner = &line[bracket_start + 1..bracket_end];
        if inner.is_empty() {
            if !self.strict {
                return Ok(None);
            }
            return Err(Error::decode("array length missing"));
        }
        let mut digits_end = 0;
        for (idx, ch) in inner.char_indices() {
            if ch.is_ascii_digit() {
                digits_end = idx + ch.len_utf8();
            } else {
                break;
            }
        }
        if digits_end == 0 {
            if !self.strict {
                return Ok(None);
            }
            return Err(Error::decode("array length missing"));
        }
        let len: usize = inner[..digits_end]
            .parse()
            .map_err(|_| Error::decode("invalid array length"))?;
        if digits_end > 1 && inner.starts_with('0') {
            if !self.strict {
                return Ok(None);
            }
            return Err(Error::decode("invalid array length"));
        }
        let mut remainder = &inner[digits_end..];
        let keyed = remainder.starts_with(':');
        if keyed {
            remainder = &remainder[1..];
        }
        let delimiter = match remainder {
            "" => ',',
            "\t" => '\t',
            "|" => '|',
            _ if !self.strict => return Ok(None),
            _ => return Err(Error::decode("invalid array delimiter")),
        };

        let mut rest = &line[bracket_end + 1..];
        if rest.starts_with(char::is_whitespace) {
            if !self.strict {
                return Ok(None);
            }
            return Err(Error::decode("invalid array header suffix"));
        }
        let mut fields = None;
        if rest.starts_with('{') {
            let end =
                matching_brace(rest).ok_or_else(|| Error::decode("unterminated field list"))?;
            let field_segment = &rest[1..end];
            let has_mismatched_delimiter = match delimiter {
                '|' => {
                    first_unquoted(field_segment, b',').is_some()
                        || first_unquoted(field_segment, b'\t').is_some()
                }
                '\t' => {
                    first_unquoted(field_segment, b',').is_some()
                        || first_unquoted(field_segment, b'|').is_some()
                }
                ',' => {
                    first_unquoted(field_segment, b'|').is_some()
                        || first_unquoted(field_segment, b'\t').is_some()
                }
                _ => false,
            };
            if has_mismatched_delimiter {
                if !self.strict {
                    return Ok(None);
                }
                return Err(Error::decode("field delimiter mismatch"));
            }
            fields = Some(self.parse_fields(field_segment, delimiter)?);
            rest = &rest[end + 1..];
        }
        if keyed && fields.is_none() {
            return Err(Error::decode("keyed header requires fields"));
        }

        if !rest.starts_with(':') {
            if !self.strict && rest.contains(':') {
                return Ok(None);
            }
            return Err(Error::decode(if rest.contains(':') {
                "invalid array header suffix"
            } else {
                "array header missing ':'"
            }));
        }
        let inline = trim_ascii(&rest[1..]);
        let inline = (!inline.is_empty()).then_some(inline);
        if fields.is_some() && inline.is_some() {
            return Err(Error::decode(
                "fields-bearing header cannot contain inline data",
            ));
        }
        if keyed && inline.is_some() {
            return Err(Error::decode("keyed header cannot contain inline data"));
        }

        Ok(Some(HeaderLine {
            key,
            len,
            delimiter,
            keyed,
            fields,
            inline,
        }))
    }

    fn parse_fields(&self, input: &str, delimiter: char) -> Result<Box<Fields>> {
        let tokens = split_top_level(input, delimiter)?;
        let mut fields = Box::new(Fields {
            row: Map::with_capacity(tokens.len()),
            entries: Vec::with_capacity(tokens.len()),
            leaves: 0,
        });
        for token in tokens {
            let (name, nested) = split_field(token)?;
            let children = match nested {
                Some(nested) => Some(self.parse_fields(nested, delimiter)?),
                None => None,
            };
            self.add_field(&mut fields, name, children)?;
        }
        if fields.entries.is_empty() {
            return Err(Error::decode("empty field name"));
        }
        Ok(fields)
    }

    /// Not inlined, because field lists nest and every level would keep the stack for this.
    #[inline(never)]
    fn add_field(
        &self,
        fields: &mut Fields,
        name: &str,
        children: Option<Box<Fields>>,
    ) -> Result<()> {
        let name = self.parse_key_token(name)?;
        let key = SmolStr::new(&name);
        if fields.row.insert(name, Value::Null).is_some() && self.strict {
            return Err(Error::decode("duplicate field name"));
        }
        fields.leaves += children.as_ref().map_or(1, |children| children.leaves);
        fields.entries.push(FieldEntry { key, children });
        Ok(())
    }

    fn build_line_parts(&self, line: &str) -> Result<Option<(usize, usize, usize)>> {
        let bytes = line.as_bytes();
        let spaces = bytes.iter().take_while(|&&byte| byte == b' ').count();
        let mut indent_columns = spaces;
        let mut indent_chars = spaces;
        match bytes.get(spaces) {
            None => return Ok(None),
            // Leave possible empty TSV cells for the scope-aware parser.
            Some(b'\t') if spaces == 0 || !spaces.is_multiple_of(self.indent_size) => {
                if is_blank_line(line) {
                    return Ok(None);
                }
                if self.strict {
                    return Err(Error::decode("tabs not allowed in indentation"));
                }
                for &byte in &bytes[spaces..] {
                    indent_columns = match byte {
                        b' ' => indent_columns + 1,
                        b'\t' => indent_columns.saturating_add(self.indent_size),
                        _ => break,
                    };
                    indent_chars += 1;
                }
            }
            Some(_) => {}
        }
        if self.strict && !indent_columns.is_multiple_of(self.indent_size) {
            return Err(Error::decode("invalid indentation"));
        }
        let level = indent_columns / self.indent_size;
        Ok(Some((indent_columns, indent_chars, level)))
    }

    fn location_for_slice(&self, line: &Line, line_idx: usize, slice: &str) -> Option<Location> {
        let content = line.content();
        let base = content.as_ptr() as usize;
        let slice_ptr = slice.as_ptr() as usize;
        if slice_ptr < base || slice_ptr > base + content.len() {
            return None;
        }
        let offset = line.content_start + (slice_ptr - base);
        let column = offset.saturating_sub(line.raw_start) + 1;
        Some(Location {
            offset,
            line: line_idx + 1,
            column,
        })
    }

    fn attach_location_for_slice(
        &self,
        line: &Line,
        line_idx: usize,
        slice: &str,
        err: Error,
    ) -> Error {
        if err.location.is_some() {
            return err;
        }
        match self.location_for_slice(line, line_idx, slice) {
            Some(location) => err.with_location(location),
            None => {
                let offset = line.raw_start;
                err.with_location(Location {
                    offset,
                    line: line_idx + 1,
                    column: 1,
                })
            }
        }
    }

    fn insert_key_value(
        &self,
        map: &mut Map<String, Value>,
        key: String,
        value: Value,
    ) -> Result<()> {
        // The strict decoder stops here, so the map may already hold the new value.
        if map.insert(key, value).is_some() && self.strict {
            return Err(Error::decode("duplicate object key"));
        }
        Ok(())
    }

    fn decode_row(
        &self,
        fields: &mut Fields,
        tokens: &TokenBuf<'_>,
        line: &Line,
        line_idx: usize,
        is_last: bool,
    ) -> Result<Value> {
        let mut cells = tokens.iter().map(|token| {
            self.decode_cell(token)
                .map_err(|err| self.attach_location_for_slice(line, line_idx, token, err))
        });
        let row = Self::fill_row(fields, &mut cells, is_last)?;
        // Rows may be too long in non-strict mode, but every cell must be valid.
        cells.try_for_each(|cell| cell.map(drop))?;
        Ok(Value::Object(row))
    }

    fn decode_cell(&self, token: &str) -> Result<Value> {
        Ok(match token {
            "" => Value::String(String::new()),
            "[]" => Value::String("[]".into()),
            _ if token.starts_with('"') => {
                let text = self.parse_quoted(token)?;
                // visit_string can observe capacity; keep the old clone for shortened escapes.
                Value::String(if text.capacity() > text.len() {
                    text.clone()
                } else {
                    text
                })
            }
            _ => return self.parse_value_token(token),
        })
    }

    /// The last row takes the layout itself. More rows would be an error in strict mode.
    fn fill_row(
        fields: &mut Fields,
        cells: &mut impl ExactSizeIterator<Item = Result<Value>>,
        is_last: bool,
    ) -> Result<Map<String, Value>> {
        let unique = fields.row.len() == fields.entries.len();
        if unique && cells.len() >= fields.leaves {
            let mut row = if is_last {
                std::mem::take(&mut fields.row)
            } else {
                copy_layout(&fields.row)
            };
            for (value, field) in row.values_mut().zip(&mut fields.entries) {
                if let Some(children) = &mut field.children {
                    fill(
                        value,
                        Value::Object(Self::fill_row(children, cells, is_last)?),
                    );
                } else if let Some(cell) = cells.next() {
                    fill(value, cell?);
                }
            }
            return Ok(row);
        }
        // Non-strict: missing cells leave their field out, and the last duplicate wins.
        let mut row = Map::new();
        for field in &mut fields.entries {
            let value = if let Some(children) = &mut field.children {
                Value::Object(Self::fill_row(children, cells, is_last)?)
            } else if let Some(cell) = cells.next() {
                cell?
            } else {
                continue;
            };
            row.insert(field.key.to_string(), value);
        }
        Ok(row)
    }
}

struct HeaderLine<'a> {
    key: Option<String>,
    len: usize,
    delimiter: char,
    keyed: bool,
    fields: Option<Box<Fields>>,
    inline: Option<&'a str>,
}

enum LineContent<'a> {
    Header(HeaderLine<'a>),
    Field(&'a str, &'a str),
    Other,
}

/// The columns of a table. Boxed where it is stored: most headers and fields have none, and
/// they are kept on the stack at every level.
struct Fields {
    /// A row without values. Rows are copies of it, so the names are hashed once.
    row: Map<String, Value>,
    entries: Vec<FieldEntry>,
    /// Cells in a complete row.
    leaves: usize,
}

struct FieldEntry {
    key: SmolStr,
    children: Option<Box<Fields>>,
}

struct ParsedArray {
    value: Value,
}

struct Line {
    raw_start: usize,
    content_start: usize,
    indent: usize,
    level: usize,
    /// The line as it was read, up to its last character that is not a space.
    text: String,
    /// Where the content starts in `text`.
    start: usize,
    is_blank: bool,
    is_comment: bool,
}

impl Line {
    fn content(&self) -> &str {
        &self.text[self.start..]
    }

    fn skip(&mut self, bytes: usize) {
        self.start += bytes;
        self.content_start += bytes;
    }
}

struct StreamLine {
    idx: usize,
    line: Line,
}

/// Appends one UTF-8 line, including its newline, using buffered byte searches.
/// A true return means EOF was observed, possibly after a final unterminated line;
/// a newline-terminated final line requires another call to observe EOF.
fn read_line(reader: &mut dyn BufRead, line: &mut String) -> std::io::Result<bool> {
    let mut bytes = std::mem::take(line).into_bytes();
    let at_end = loop {
        let available = match reader.fill_buf() {
            Ok(available) => available,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        let end = memchr(b'\n', available);
        let used = end.map_or(available.len(), |at| at + 1);
        if bytes.is_empty() && bytes.capacity() < used {
            // Growing the old buffer could wait for the thread that allocated it.
            bytes = Vec::with_capacity(used.max(2 * bytes.capacity()));
        }
        bytes.extend_from_slice(&available[..used]);
        reader.consume(used);
        if end.is_some() || used == 0 {
            break used == 0;
        }
    };
    *line = String::from_utf8(bytes).map_err(|_| {
        std::io::Error::new(ErrorKind::InvalidData, "stream did not contain valid UTF-8")
    })?;
    Ok(at_end)
}

struct LineStream<'r> {
    /// Not generic, or every caller would compile the decoder again.
    reader: &'r mut dyn BufRead,
    /// The next line is read into this. Finished lines give their text back.
    buffer: String,
    /// Lines to return again, next one last. At most three wait at once.
    pending: SmallVec<[StreamLine; 3]>,
    line_idx: usize,
    offset: usize,
    /// The reader has ended. Asking again costs a system call, or waits at a terminal.
    at_end: bool,
}

impl<'r> LineStream<'r> {
    fn new(reader: &'r mut dyn BufRead) -> Self {
        Self {
            reader,
            buffer: String::new(),
            pending: SmallVec::new(),
            line_idx: 0,
            offset: 0,
            at_end: false,
        }
    }

    fn push_back(&mut self, line: StreamLine) {
        self.pending.push(line);
    }

    fn recycle(&mut self, line: StreamLine) {
        self.buffer = line.line.text;
    }

    fn next_line(&mut self, decoder: &Decoder) -> Result<Option<StreamLine>> {
        if let Some(line) = self.pending.pop() {
            return Ok(Some(line));
        }
        if self.at_end {
            return Ok(None);
        }
        let mut text = std::mem::take(&mut self.buffer);
        text.clear();
        self.at_end = read_line(self.reader, &mut text)
            .map_err(|err| Error::decode_with_source(format!("read failed: {err}"), err))?;
        if text.is_empty() {
            return Ok(None);
        }
        let raw_len = text.len();
        if text.ends_with('\n') {
            text.pop();
        }
        if text.ends_with('\r') {
            text.pop();
        }
        let raw_start = self.offset;
        let idx = self.line_idx;
        self.offset += raw_len;
        self.line_idx += 1;
        let bom = match text.strip_prefix('\u{feff}') {
            Some(rest) if idx == 0 => text.len() - rest.len(),
            _ => 0,
        };
        while text.as_bytes().last() == Some(&b' ') {
            text.pop();
        }
        let line = &text[bom..];
        let is_comment = line.bytes().find(|&byte| byte != b' ') == Some(b'#');
        let parts = if is_comment {
            None
        } else {
            decoder.build_line_parts(line).map_err(|err| {
                err.with_location(Location {
                    offset: raw_start,
                    line: idx + 1,
                    column: 1,
                })
            })?
        };
        let line = match parts {
            Some((indent, indent_chars, level)) => Line {
                raw_start,
                content_start: raw_start + indent_chars,
                indent,
                level,
                text,
                start: bom + indent_chars,
                is_blank: false,
                is_comment: false,
            },
            None => {
                self.buffer = text;
                Line {
                    raw_start,
                    content_start: raw_start,
                    indent: 0,
                    level: 0,
                    text: String::new(),
                    start: 0,
                    is_blank: true,
                    is_comment,
                }
            }
        };
        Ok(Some(StreamLine { idx, line }))
    }

    fn next_non_blank(&mut self, decoder: &Decoder) -> Result<Option<StreamLine>> {
        while let Some(line) = self.next_line(decoder)? {
            if line.line.is_blank {
                continue;
            }
            return Ok(Some(line));
        }
        Ok(None)
    }

    fn has_more_root_content(&mut self, decoder: &Decoder) -> Result<bool> {
        // No root field or header has started its payload yet. Only here may
        // intervening comments and blanks be discarded instead of replayed.
        let Some(line) = self.next_non_blank(decoder)? else {
            return Ok(false);
        };
        self.push_back(line);
        Ok(true)
    }

    fn drain_to_end(&mut self, decoder: &Decoder) -> Result<()> {
        while self.next_line(decoder)?.is_some() {}
        Ok(())
    }
}

impl Decoder {
    fn decode_reader_streaming(&mut self, reader: &mut dyn BufRead) -> Result<Value> {
        if self.indent_size == 0 {
            return Err(Error::decode("indent size must be greater than zero"));
        }
        let mut stream = LineStream::new(reader);
        let first_non_blank = stream.next_non_blank(self)?;
        let Some(first) = first_non_blank else {
            return Ok(Value::Object(Map::new()));
        };
        let first_content = trim_ascii(first.line.content());
        if first_content.starts_with('\t') {
            return Err(Error::decode("tabs not allowed in indentation"));
        }
        if first_content == "[]" {
            if self.strict && first.line.indent != 0 {
                return Err(Error::decode("unexpected indentation"));
            }
            if let Some(line) = stream.next_non_blank(self)? {
                return Err(self.attach_location_for_line_meta(
                    line.idx,
                    &line.line,
                    Error::decode("unexpected trailing content"),
                ));
            }
            return Ok(Value::Array(Vec::new()));
        }
        if first_content.starts_with('[') {
            let header = match self.parse_array_header(first_content) {
                Ok(header) => header,
                Err(err) => {
                    return Err(self.attach_location_for_slice(
                        &first.line,
                        first.idx,
                        first_content,
                        err,
                    ));
                }
            };
            if let Some(mut header) = header {
                if header.key.is_none() {
                    if first.line.indent != 0 {
                        return Err(self.attach_location_for_line_meta(
                            first.idx,
                            &first.line,
                            Error::decode("unexpected indentation"),
                        ));
                    }
                    let parsed = self
                        .parse_array_from_header_stream(&mut header, &mut stream, 0)
                        .map_err(|err| {
                            self.attach_location_for_slice(
                                &first.line,
                                first.idx,
                                first_content,
                                err,
                            )
                        })?;
                    while let Some(line) = stream.next_line(self)? {
                        if line.line.is_blank {
                            continue;
                        }
                        return Err(self.attach_location_for_line_meta(
                            line.idx,
                            &line.line,
                            Error::decode("unexpected trailing content"),
                        ));
                    }
                    return Ok(parsed.value);
                }
            }
        }

        if !stream.has_more_root_content(self)? {
            if self.strict && first.line.indent != 0 {
                return Err(self.attach_location_for_line_meta(
                    first.idx,
                    &first.line,
                    Error::decode("unexpected indentation"),
                ));
            }
            let value = self
                .decode_single_line(first_content, &first.line, first.idx)
                .map_err(|err| {
                    self.attach_location_for_slice(&first.line, first.idx, first_content, err)
                })?;
            stream.drain_to_end(self)?;
            return Ok(value);
        }

        stream.push_back(first);
        let map = self.parse_object_block_stream(&mut stream, 0, false)?;
        stream.drain_to_end(self)?;
        Ok(Value::Object(map))
    }

    fn attach_location_for_line_meta(&self, line_idx: usize, line: &Line, err: Error) -> Error {
        if err.location.is_some() {
            return err;
        }
        let offset = line.raw_start;
        err.with_location(Location {
            offset,
            line: line_idx + 1,
            column: 1,
        })
    }

    fn parse_object_block_stream(
        &mut self,
        stream: &mut LineStream<'_>,
        base_level: usize,
        reject_internal_blank: bool,
    ) -> Result<Map<String, Value>> {
        let level_slot = base_level % OBJECT_LEVELS;
        // Objects inside this one may share its entry. Only one of them may use a guess, or a
        // chain of small objects would repeat the room of a large one.
        let mut map = Map::with_capacity(std::mem::take(&mut self.object_rooms[level_slot]));
        while let Some(line) = stream.next_line(self)? {
            if line.line.is_comment {
                continue;
            }
            if line.line.is_blank {
                if self.strict && reject_internal_blank {
                    let next = stream.next_non_blank(self)?;
                    if let Some(next_line) = next {
                        let next_level = next_line.line.level;
                        stream.push_back(next_line);
                        if next_level >= base_level {
                            return Err(self.attach_location_for_line_meta(
                                line.idx,
                                &line.line,
                                Error::decode("blank line not allowed inside list item"),
                            ));
                        }
                        stream.push_back(line);
                    }
                    break;
                }
                continue;
            }
            let level = line.line.level;
            if level < base_level {
                stream.push_back(line);
                break;
            }
            if level > base_level {
                return Err(self.attach_location_for_line_meta(
                    line.idx,
                    &line.line,
                    Error::decode("unexpected indentation"),
                ));
            }
            let content = trim_ascii(line.line.content());
            if content.starts_with('\t') {
                return Err(Error::decode("tabs not allowed in indentation"));
            }
            let mut parsed_line = self.parse_line(content).map_err(|err| {
                self.attach_location_for_slice(&line.line, line.idx, content, err)
            })?;
            if let LineContent::Header(header) = &mut parsed_line {
                let key = header.key.take().ok_or_else(|| {
                    self.attach_location_for_slice(
                        &line.line,
                        line.idx,
                        content,
                        Error::decode("array header missing key in object context"),
                    )
                })?;
                let parsed = self
                    .parse_array_from_header_stream(header, stream, base_level)
                    .map_err(|err| {
                        self.attach_location_for_slice(&line.line, line.idx, content, err)
                    })?;
                self.insert_key_value(&mut map, key, parsed.value)
                    .map_err(|err| {
                        self.attach_location_for_slice(&line.line, line.idx, content, err)
                    })?;
                stream.recycle(line);
                continue;
            }

            if let LineContent::Field(key, value) = parsed_line {
                let key = self.parse_key_token(trim_ascii(key)).map_err(|err| {
                    self.attach_location_for_slice(&line.line, line.idx, key, err)
                })?;
                if trim_ascii(value).is_empty() {
                    let nested = self
                        .parse_object_block_stream(stream, base_level + 1, reject_internal_blank)
                        .map_err(|err| {
                            self.attach_location_for_slice(&line.line, line.idx, content, err)
                        })?;
                    self.insert_key_value(&mut map, key, Value::Object(nested))
                        .map_err(|err| {
                            self.attach_location_for_slice(&line.line, line.idx, content, err)
                        })?;
                } else {
                    let value_trimmed = trim_ascii(value);
                    let value = self.parse_value_token(value).map_err(|err| {
                        self.attach_location_for_slice(&line.line, line.idx, value_trimmed, err)
                    })?;
                    self.insert_key_value(&mut map, key, value).map_err(|err| {
                        self.attach_location_for_slice(&line.line, line.idx, content, err)
                    })?;
                }
                stream.recycle(line);
                continue;
            }

            return Err(self.attach_location_for_slice(
                &line.line,
                line.idx,
                content,
                Error::decode("scalar line not allowed in object scope"),
            ));
        }
        // Maps grow in these steps, so an object that is a little larger still fits.
        self.object_rooms[level_slot] = match map.len() {
            0 => 0,
            1..=3 => 3,
            4..=7 => 7,
            8..=14 => 14,
            len => len.min(MAX_EXPECTED_ITEMS),
        };
        Ok(map)
    }

    fn parse_array_from_header_stream(
        &mut self,
        header: &mut HeaderLine<'_>,
        stream: &mut LineStream<'_>,
        base_level: usize,
    ) -> Result<ParsedArray> {
        self.header_depths.push(base_level);
        let result = (|| {
            if header.keyed {
                let fields = header
                    .fields
                    .as_mut()
                    .ok_or_else(|| Error::decode("keyed header requires fields"))?;
                let map = self.parse_keyed_block_stream(
                    stream,
                    base_level,
                    fields,
                    header.delimiter,
                    header.len,
                )?;
                return Ok(ParsedArray {
                    value: Value::Object(map),
                });
            }
            if let Some(inline) = header.inline {
                let items = self.parse_inline_array(inline, header.delimiter)?;
                if self.strict && items.len() != header.len {
                    return Err(Error::decode("array length mismatch"));
                }
                return Ok(ParsedArray {
                    value: Value::Array(items),
                });
            }

            if let Some(fields) = header.fields.as_mut() {
                let rows = self.parse_tabular_block_stream(
                    stream,
                    base_level,
                    fields,
                    header.delimiter,
                    header.len,
                )?;
                if self.strict && rows.len() != header.len {
                    return Err(Error::decode("array length mismatch"));
                }
                return Ok(ParsedArray {
                    value: Value::Array(rows),
                });
            }

            if header.len == 0 && self.strict {
                return Ok(ParsedArray {
                    value: Value::Array(Vec::new()),
                });
            }

            let items = self.parse_list_block_stream(stream, base_level + 1, header.len)?;
            if self.strict && header.len > 0 && items.is_empty() {
                return Err(Error::decode("array payload required"));
            }
            if self.strict && items.len() != header.len {
                return Err(Error::decode("array length mismatch"));
            }
            Ok(ParsedArray {
                value: Value::Array(items),
            })
        })();
        self.header_depths.pop();
        result
    }

    /// How many items to make room for. Only strict mode rejects a document with fewer items
    /// than declared; otherwise every short array would keep the unused room.
    fn expected_items(&self, declared: usize) -> usize {
        if self.strict {
            declared.min(MAX_EXPECTED_ITEMS)
        } else {
            0
        }
    }

    fn check_leading_blank(&self, stream: &mut LineStream<'_>) -> Result<()> {
        // Entering a nested header already started every ancestor's payload.
        // Its leading blanks are therefore internal blanks in those spans.
        if self.strict && self.header_depths.len() > 1 {
            if let Some(next) = stream.next_non_blank(self)? {
                let inside_ancestor = self.header_depths[..self.header_depths.len() - 1]
                    .iter()
                    .any(|&depth| next.line.level > depth);
                stream.push_back(next);
                if inside_ancestor {
                    return Err(Error::decode("blank line not allowed in array"));
                }
            }
        }
        Ok(())
    }

    /// Not inlined, because arrays nest and every level would keep the stack for the cells.
    #[inline(never)]
    fn parse_keyed_block_stream(
        &self,
        stream: &mut LineStream<'_>,
        base_level: usize,
        fields: &mut Fields,
        delimiter: char,
        expected_len: usize,
    ) -> Result<Map<String, Value>> {
        let mut map = Map::with_capacity(self.expected_items(expected_len));
        let mut entries = 0;
        while let Some(line) = stream.next_line(self)? {
            if line.line.is_comment {
                continue;
            }
            if line.line.is_blank {
                if !self.strict || entries == 0 {
                    self.check_leading_blank(stream)?;
                    continue;
                }
                let next = stream.next_non_blank(self)?;
                if let Some(next_line) = next {
                    let next_level = next_line.line.level;
                    stream.push_back(next_line);
                    if next_level <= base_level {
                        stream.push_back(line);
                        break;
                    }
                    return Err(self.attach_location_for_line_meta(
                        line.idx,
                        &line.line,
                        Error::decode("blank line not allowed in array"),
                    ));
                }
                break;
            }
            if line.line.level <= base_level {
                stream.push_back(line);
                break;
            }
            if line.line.level != base_level + 1 {
                return Err(self.attach_location_for_line_meta(
                    line.idx,
                    &line.line,
                    Error::decode("unexpected indentation"),
                ));
            }
            let content = trim_ascii(line.line.content());
            if content.starts_with('\t') {
                return Err(Error::decode("tabs not allowed in indentation"));
            }
            let Some((key, cells)) = split_key_value(content)? else {
                if self.strict {
                    return Err(self.attach_location_for_slice(
                        &line.line,
                        line.idx,
                        content,
                        Error::decode("entry row missing ':'"),
                    ));
                }
                continue;
            };
            let key = self.parse_key_token(key)?;
            let cells = trim_ascii(cells);
            let tokens = if cells.is_empty() {
                TokenBuf::new()
            } else {
                split_delimited(cells, delimiter)?
            };
            if self.strict && tokens.len() != fields.leaves {
                return Err(self.attach_location_for_slice(
                    &line.line,
                    line.idx,
                    content,
                    Error::decode("tabular row field count mismatch"),
                ));
            }
            let is_last = self.strict && entries + 1 == expected_len;
            let value = self.decode_row(fields, &tokens, &line.line, line.idx, is_last)?;
            self.insert_key_value(&mut map, key, value)?;
            entries += 1;
            drop(tokens);
            stream.recycle(line);
        }
        if self.strict && entries != expected_len {
            return Err(Error::decode("array length mismatch"));
        }
        Ok(map)
    }

    fn parse_tabular_block_stream(
        &self,
        stream: &mut LineStream<'_>,
        base_level: usize,
        fields: &mut Fields,
        delimiter: char,
        expected_len: usize,
    ) -> Result<Vec<Value>> {
        let mut rows = Vec::with_capacity(self.expected_items(expected_len));
        let mut row_level: Option<usize> = None;
        while let Some(line) = stream.next_line(self)? {
            if line.line.is_comment {
                continue;
            }
            if line.line.is_blank {
                if !self.strict {
                    continue;
                }
                if rows.is_empty() {
                    self.check_leading_blank(stream)?;
                    continue;
                }
                let next = stream.next_non_blank(self)?;
                if let Some(next_line) = next {
                    let next_level = next_line.line.level;
                    stream.push_back(next_line);
                    if next_level <= base_level {
                        stream.push_back(line);
                        return Ok(rows);
                    }
                    return Err(self.attach_location_for_line_meta(
                        line.idx,
                        &line.line,
                        Error::decode("blank line not allowed in array"),
                    ));
                }
                return Ok(rows);
            }
            let level = line.line.level;
            if row_level.is_none() {
                if level <= base_level {
                    stream.push_back(line);
                    return Ok(rows);
                }
                if self.strict && level != base_level + 1 {
                    return Err(self.attach_location_for_line_meta(
                        line.idx,
                        &line.line,
                        Error::decode("unexpected indentation"),
                    ));
                }
                row_level = Some(level);
            }
            let row_level = row_level.unwrap();
            if level < row_level {
                stream.push_back(line);
                return Ok(rows);
            }
            if level > row_level {
                return Err(self.attach_location_for_line_meta(
                    line.idx,
                    &line.line,
                    Error::decode("unexpected indentation"),
                ));
            }
            let row_content = trim_ascii(line.line.content());
            if delimiter != '\t' && row_content.starts_with('\t') {
                return Err(Error::decode("tabs not allowed in indentation"));
            }
            let mut tokens = TokenBuf::new();
            if !split_row(row_content, delimiter, &mut tokens).map_err(|err| {
                self.attach_location_for_slice(&line.line, line.idx, row_content, err)
            })? {
                drop(tokens);
                stream.push_back(line);
                return Ok(rows);
            }
            if tokens.len() != fields.leaves && self.strict {
                return Err(self.attach_location_for_slice(
                    &line.line,
                    line.idx,
                    row_content,
                    Error::decode("tabular row field count mismatch"),
                ));
            }
            let is_last = self.strict && rows.len() + 1 == expected_len;
            rows.push(self.decode_row(fields, &tokens, &line.line, line.idx, is_last)?);
            drop(tokens);
            stream.recycle(line);
        }
        Ok(rows)
    }

    fn parse_list_block_stream(
        &mut self,
        stream: &mut LineStream<'_>,
        item_level: usize,
        expected_len: usize,
    ) -> Result<Vec<Value>> {
        let mut items = Vec::with_capacity(self.expected_items(expected_len));
        while let Some(mut line) = stream.next_line(self)? {
            if line.line.is_comment {
                continue;
            }
            if line.line.is_blank {
                if !self.strict {
                    continue;
                }
                if items.is_empty() {
                    self.check_leading_blank(stream)?;
                    continue;
                }
                let next = stream.next_non_blank(self)?;
                if let Some(next_line) = next {
                    let next_level = next_line.line.level;
                    stream.push_back(next_line);
                    if next_level < item_level {
                        stream.push_back(line);
                        return Ok(items);
                    }
                    return Err(self.attach_location_for_line_meta(
                        line.idx,
                        &line.line,
                        Error::decode("blank line not allowed in array"),
                    ));
                }
                return Ok(items);
            }
            let level = line.line.level;
            if level < item_level {
                stream.push_back(line);
                break;
            }
            if level > item_level {
                return Err(self.attach_location_for_line_meta(
                    line.idx,
                    &line.line,
                    Error::decode("unexpected indentation"),
                ));
            }
            let content = trim_ascii(line.line.content());
            if content != "-" && !content.starts_with("- ") {
                return Err(self.attach_location_for_slice(
                    &line.line,
                    line.idx,
                    content,
                    Error::decode("expected list item"),
                ));
            }
            let item_content = content.strip_prefix("- ").map_or("", trim_ascii);
            let marker = content.len() - item_content.len();
            line.line.skip(marker);
            items.push(self.parse_list_item_stream(line, stream, item_level)?);
        }
        Ok(items)
    }

    fn parse_list_item_stream(
        &mut self,
        mut line: StreamLine,
        stream: &mut LineStream<'_>,
        item_level: usize,
    ) -> Result<Value> {
        let (line_meta, line_idx) = (&line.line, line.idx);
        let item_content = trim_ascii(line_meta.content());
        if item_content.is_empty() {
            return Ok(Value::Object(Map::new()));
        }
        if item_content == "[]" {
            return Ok(Value::Array(Vec::new()));
        }

        let mut parsed_line = self.parse_line(item_content).map_err(|err| {
            self.attach_location_for_slice(line_meta, line_idx, item_content, err)
        })?;
        if let LineContent::Header(header) = &mut parsed_line {
            let Some(key) = header.key.take() else {
                if header.fields.is_some() {
                    return Err(self.attach_location_for_slice(
                        line_meta,
                        line_idx,
                        item_content,
                        Error::decode("keyless fields-bearing header not allowed as list item"),
                    ));
                }
                let parsed = self
                    .parse_array_from_header_stream(header, stream, item_level)
                    .map_err(|err| {
                        self.attach_location_for_slice(line_meta, line_idx, item_content, err)
                    })?;
                return Ok(parsed.value);
            };
            let array_base_level = item_level + 1;
            let parsed = self
                .parse_array_from_header_stream(header, stream, array_base_level)
                .map_err(|err| {
                    self.attach_location_for_slice(line_meta, line_idx, item_content, err)
                })?;
            let mut map = self
                .parse_object_block_stream(stream, item_level + 1, true)
                .map_err(|err| {
                    self.attach_location_for_slice(line_meta, line_idx, item_content, err)
                })?;
            // The first key comes first, but the last of two values counts.
            let later = map.shift_remove(&key);
            if later.is_some() && self.strict {
                let err = Error::decode("duplicate object key");
                return Err(self.attach_location_for_slice(line_meta, line_idx, item_content, err));
            }
            map.shift_insert(0, key, later.unwrap_or(parsed.value));
            return Ok(Value::Object(map));
        }

        if let LineContent::Field(..) = parsed_line {
            let location = self.location_for_slice(line_meta, line_idx, item_content);
            // The rest of the line is the first field of an object one level deeper.
            line.line.raw_start = line.line.content_start;
            line.line.level = item_level + 1;
            line.line.indent = line.line.level * self.indent_size;
            stream.push_back(line);
            return self
                .parse_object_block_stream(stream, item_level + 1, true)
                .map(Value::Object)
                .map_err(|err| match location {
                    Some(location) if err.location.is_none() => err.with_location(location),
                    _ => err,
                });
        }

        let value = self.parse_value_token(item_content).map_err(|err| {
            self.attach_location_for_slice(line_meta, line_idx, item_content, err)
        })?;
        stream.recycle(line);
        Ok(value)
    }
}

/// What the first structural character outside quotes makes of a line.
enum Structure {
    /// `[` may start an array header.
    Bracket(usize),
    /// `:` ends a key.
    Colon(usize),
    Plain,
}

impl Structure {
    fn of(line: &str) -> Result<Self> {
        Ok(match find_unquoted(line, b'[', b':')? {
            Some(at) if line.as_bytes()[at] == b'[' => Structure::Bracket(at),
            Some(at) => Structure::Colon(at),
            None => Structure::Plain,
        })
    }
}

/// Splits a line at its first colon outside quotes.
fn split_key_value(line: &str) -> Result<Option<(&str, &str)>> {
    let colon = find_unquoted(line, b':', b':')?;
    Ok(colon.map(|at| (&line[..at], &line[at + 1..])))
}

/// Splits the values of an inline array or keyed row at each delimiter outside quotes.
fn split_delimited(input: &str, delimiter: char) -> Result<TokenBuf<'_>> {
    let mut tokens = TokenBuf::new();
    split_cells(input, delimiter as u8, delimiter as u8, &mut tokens)?;
    Ok(tokens)
}

/// Splits a table row like `split_delimited`. Returns false if it is no row, because a
/// colon outside quotes comes before the first delimiter.
fn split_row<'a>(row: &'a str, delimiter: char, cells: &mut TokenBuf<'a>) -> Result<bool> {
    split_cells(row, delimiter as u8, b':', cells)
}

/// Returns false if `stop` is found outside quotes before the first delimiter.
fn split_cells<'a>(
    input: &'a str,
    delimiter: u8,
    mut stop: u8,
    cells: &mut TokenBuf<'a>,
) -> Result<bool> {
    cells.clear();
    let bytes = input.as_bytes();
    let mut accepted = true;
    let mut start = 0;
    if memchr(b'"', bytes).is_none() {
        if memchr2(delimiter, stop, bytes).is_some_and(|at| bytes[at] != delimiter) {
            return Ok(false);
        }
        for at in memchr_iter(delimiter, bytes) {
            cells.push(trim_ascii(&input[start..at]));
            start = at + 1;
        }
    } else {
        let mut at = 0;
        while let Some(&byte) = bytes.get(at) {
            // Quotes mostly start and end a cell, so look here before searching.
            if byte != b'"' && byte != delimiter {
                match memchr3(delimiter, stop, b'"', &bytes[at..]) {
                    Some(offset) => at += offset,
                    None => break,
                }
            }
            if bytes[at] == b'"' {
                at = skip_quoted(bytes, at + 1)
                    .ok_or_else(|| Error::decode("unterminated string"))?;
                continue;
            }
            if bytes[at] == delimiter {
                cells.push(trim_ascii(&input[start..at]));
                start = at + 1;
            } else {
                // Quotes after it must still be closed.
                accepted = false;
            }
            stop = delimiter;
            at += 1;
        }
    }
    if start < bytes.len() || bytes.last() == Some(&delimiter) {
        cells.push(trim_ascii(&input[start..]));
    }
    Ok(accepted)
}

/// Finds the first `a` or `b` outside quotes.
fn find_unquoted(line: &str, a: u8, b: u8) -> Result<Option<usize>> {
    /// Keys are short, so check this many bytes before starting a vector search.
    const SHORT: usize = 16;
    let bytes = line.as_bytes();
    let mut at = 0;
    loop {
        let short = bytes.len().min(at + SHORT);
        while at < short && bytes[at] != a && bytes[at] != b && bytes[at] != b'"' {
            at += 1;
        }
        if at == short {
            match memchr3(a, b, b'"', &bytes[at..]) {
                Some(offset) => at += offset,
                None => return Ok(None),
            }
        }
        if bytes[at] != b'"' {
            return Ok(Some(at));
        }
        at = skip_quoted(bytes, at + 1).ok_or_else(|| Error::decode("unterminated string"))?;
    }
}

/// Returns the position after the quote that ends the string `at` lies in.
pub(crate) fn skip_quoted(bytes: &[u8], mut at: usize) -> Option<usize> {
    loop {
        at += memchr2(b'"', b'\\', bytes.get(at..)?)?;
        if bytes[at] == b'"' {
            return Some(at + 1);
        }
        at += 2;
    }
}

fn first_unquoted(input: &str, needle: u8) -> Option<usize> {
    let first = memchr(needle, input.as_bytes())?;
    if memchr(b'"', &input.as_bytes()[..first]).is_none() {
        return Some(first);
    }
    let mut quoted = false;
    let mut escaped = false;
    for (idx, &byte) in input.as_bytes().iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if quoted && byte == b'\\' {
            escaped = true;
            continue;
        }
        if byte == b'"' {
            quoted = !quoted;
            continue;
        }
        if !quoted && byte == needle {
            return Some(idx);
        }
    }
    None
}

/// Where the brace that starts `input` is closed.
fn matching_brace(input: &str) -> Option<usize> {
    // Most field lists hold neither quotes nor other lists.
    let first = 1 + memchr3(b'"', b'{', b'}', &input.as_bytes()[1..])?;
    if input.as_bytes()[first] == b'}' {
        return Some(first);
    }
    let mut depth = 0usize;
    let mut quoted = false;
    let mut escaped = false;
    for (idx, &byte) in input.as_bytes().iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if quoted && byte == b'\\' {
            escaped = true;
            continue;
        }
        if byte == b'"' {
            quoted = !quoted;
            continue;
        }
        if quoted {
            continue;
        }
        match byte {
            b'{' => depth += 1,
            b'}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }
    None
}

/// Splits a field into its name and the list of its nested fields.
fn split_field(field: &str) -> Result<(&str, Option<&str>)> {
    let field = trim_ascii(field);
    if field.is_empty() {
        return Err(Error::decode("empty field name"));
    }
    let Some(start) = first_unquoted(field, b'{') else {
        return Ok((field, None));
    };
    let end =
        matching_brace(&field[start..]).ok_or_else(|| Error::decode("unterminated field list"))?;
    if start + end + 1 != field.len() {
        return Err(Error::decode("invalid field name"));
    }
    let nested = &field[start + 1..start + end];
    if nested.is_empty() {
        return Err(Error::decode("empty field name"));
    }
    Ok((trim_ascii(&field[..start]), Some(nested)))
}

/// Field lists nest, so what this returns must stay small on the stack.
fn split_top_level(input: &str, delimiter: char) -> Result<Vec<&str>> {
    if memchr3(b'"', b'{', b'}', input.as_bytes()).is_none() {
        let mut result = Vec::with_capacity(input.matches(delimiter).count() + 1);
        result.extend(input.split(delimiter));
        return Ok(result);
    }
    // Do not make room for every delimiter: those of nested fields belong to deeper calls,
    // and each level would count them again.
    let mut result = Vec::new();
    let mut start = 0;
    let mut depth = 0usize;
    let mut quoted = false;
    let mut escaped = false;
    for (idx, ch) in input.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if quoted && ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == '"' {
            quoted = !quoted;
            continue;
        }
        if quoted {
            continue;
        }
        match ch {
            '{' => depth += 1,
            '}' => {
                depth = depth
                    .checked_sub(1)
                    .ok_or_else(|| Error::decode("unmatched field brace"))?
            }
            _ if ch == delimiter && depth == 0 => {
                result.push(&input[start..idx]);
                start = idx + ch.len_utf8();
            }
            _ => {}
        }
    }
    if quoted {
        return Err(Error::decode("unterminated string"));
    }
    if depth != 0 {
        return Err(Error::decode("unterminated field list"));
    }
    result.push(&input[start..]);
    Ok(result)
}

pub(super) fn parse_number_token(token: &str) -> Option<serde_json::Number> {
    if let NumberSyntax::Integer = number_syntax(token)? {
        if token == "-0" {
            return serde_json::Number::from_f64(0.0);
        }
        if let Ok(value) = token.parse::<i64>() {
            return Some(serde_json::Number::from(value));
        }
        if let Ok(value) = token.parse::<u64>() {
            return Some(serde_json::Number::from(value));
        }
    }
    token
        .parse::<f64>()
        .ok()
        .and_then(serde_json::Number::from_f64)
}

enum NumberSyntax {
    Integer,
    /// Has a fraction and no exponent.
    Decimal,
    Scientific,
}

fn number_syntax(token: &str) -> Option<NumberSyntax> {
    let bytes = token.as_bytes();
    let mut index = usize::from(bytes.first() == Some(&b'-'));
    let integer_start = index;
    while bytes.get(index).is_some_and(u8::is_ascii_digit) {
        index += 1;
    }
    if index == integer_start {
        return None;
    }
    if index == bytes.len() {
        // Only integer-only spellings forbid a multi-digit magnitude starting with zero.
        return (index - integer_start == 1 || bytes[integer_start] != b'0')
            .then_some(NumberSyntax::Integer);
    }
    if bytes.get(index) == Some(&b'.') {
        index += 1;
        let fraction_start = index;
        while bytes.get(index).is_some_and(u8::is_ascii_digit) {
            index += 1;
        }
        if index == fraction_start {
            return None;
        }
        if index == bytes.len() {
            return Some(NumberSyntax::Decimal);
        }
    }
    if bytes
        .get(index)
        .is_some_and(|byte| matches!(byte, b'e' | b'E'))
    {
        index += 1;
        if bytes
            .get(index)
            .is_some_and(|byte| matches!(byte, b'+' | b'-'))
        {
            index += 1;
        }
        let exponent_start = index;
        while bytes.get(index).is_some_and(u8::is_ascii_digit) {
            index += 1;
        }
        if index == exponent_start {
            return None;
        }
    }
    (index == bytes.len()).then_some(NumberSyntax::Scientific)
}

#[inline]
pub(super) fn trim_ascii(input: &str) -> &str {
    match input.as_bytes() {
        [first, .., last] if *first != b' ' && *last != b' ' => input,
        _ => trim_spaces(input),
    }
}

fn trim_spaces(input: &str) -> &str {
    let bytes = input.as_bytes();
    let mut start = 0;
    let mut end = bytes.len();
    while start < end && bytes[start] == b' ' {
        start += 1;
    }
    while end > start && bytes[end - 1] == b' ' {
        end -= 1;
    }
    &input[start..end]
}

/// Tabs may appear in quoted strings. Other control characters must be escaped.
pub(super) fn has_control_character(bytes: &[u8]) -> bool {
    // A chunk without an early exit compiles to vector instructions.
    bytes.chunks(32).any(|chunk| {
        chunk
            .iter()
            .fold(false, |found, &byte| found | (byte < b' ' && byte != b'\t'))
    })
}

pub(super) fn is_blank_line(line: &str) -> bool {
    line.as_bytes()
        .iter()
        .all(|byte| matches!(byte, b' ' | b'\t'))
}
