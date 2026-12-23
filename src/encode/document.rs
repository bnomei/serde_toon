//! The tree the encoder walks: every value in one preorder list, all text in one buffer.
//!
//! TOON picks a layout after looking at all rows of an array, so values must be
//! collected before the first byte is written. `Document` follows the semantics of
//! `serde_json::to_value` (key conversion, last duplicate wins, error values) without
//! allocating per key and per string.

use std::cell::Cell;
use std::collections::HashMap;
use std::fmt::{self, Display, Write as _};
use std::mem::take;

use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::ser::{self, Impossible, Serialize, SerializeMap as _, Serializer as _};
use serde_json::{Error, Number, Value};
use smallvec::SmallVec;

use crate::text::string::{is_canonical_unquoted_key, key_tag};

type Result<T> = std::result::Result<T, Error>;

/// Up to this many keys, comparing the tags of all pairs is cheaper than hashing them.
const TAGGED_KEYS: usize = 32;

#[derive(Clone, Copy, Debug)]
pub(super) enum Node {
    Null,
    Bool(bool),
    Int(i64),
    Uint(u64),
    Float(f64),
    /// A range of `Document::text`.
    String {
        start: usize,
        len: usize,
    },
    /// Like `String`, for the key of an object. Repeated keys share one range.
    Key {
        start: usize,
        len: usize,
        needs_quotes: bool,
    },
    /// `size` counts this node and everything below it.
    Array {
        len: usize,
        size: usize,
    },
    /// Followed by `len` pairs of a key node and a value subtree.
    Object {
        /// Every value is a scalar.
        flat: bool,
        /// Equal shapes have equal keys in equal order. The reverse need not hold.
        /// Zero is no shape and equals nothing.
        shape: u32,
        len: usize,
        size: usize,
    },
}

impl Node {
    pub(super) fn size(self) -> usize {
        match self {
            Node::Array { size, .. } | Node::Object { size, .. } => size,
            _ => 1,
        }
    }

    pub(super) fn is_scalar(self) -> bool {
        !matches!(self, Node::Array { .. } | Node::Object { .. })
    }
}

pub(super) struct Document {
    pub(super) nodes: Vec<Node>,
    pub(super) text: String,
    shapes: u32,
    /// A finished node that the next value probably resembles: the previous element,
    /// or the same field of the previous row.
    twin: Option<usize>,
    /// Parsing stopped at a key that means something to `serde_json::Value` alone.
    has_private_key: bool,
}

/// Prefix of the names that `serde_json` gives to numbers (with `arbitrary_precision`)
/// and raw values. Only its own types know whether they are special in this build.
const PRIVATE_NAME: &str = "$serde_json::private::";

/// Lists with more room than this in bytes are freed instead of kept for the next document.
const MAX_SPARE: usize = 1024 * 1024;

thread_local! {
    /// The empty lists of the last document. Growing new ones for every document would cost
    /// more than time: glibc may start them in a small block that another thread allocated,
    /// and `realloc` stays there, so threads that encode at once would wait for each other.
    static SPARE: Cell<(Vec<Node>, String)> = const { Cell::new((Vec::new(), String::new())) };
}

impl Drop for Document {
    fn drop(&mut self) {
        let (mut nodes, mut text) = (take(&mut self.nodes), take(&mut self.text));
        if nodes.capacity() * size_of::<Node>() + text.capacity() > MAX_SPARE {
            return;
        }
        nodes.clear();
        text.clear();
        // This fails only while the thread ends.
        let _ = SPARE.try_with(|spare| spare.set((nodes, text)));
    }
}

impl Document {
    fn new() -> Self {
        let (mut nodes, mut text) = SPARE.try_with(Cell::take).unwrap_or_default();
        // New lists start above the size of the blocks that glibc shares, 1032 bytes.
        nodes.reserve(64);
        text.reserve(1536);
        Self {
            nodes,
            text,
            shapes: 0,
            twin: None,
            has_private_key: false,
        }
    }

    pub(super) fn from_serialize<T: Serialize + ?Sized>(value: &T) -> Result<Self> {
        let mut document = Self::new();
        value.serialize(&mut document)?;
        Ok(document)
    }

    pub(super) fn from_json(input: &str) -> Result<Self> {
        let mut document = Self::new();
        let mut json = serde_json::Deserializer::from_str(input);
        match document.deserialize(&mut json).and_then(|()| json.end()) {
            Err(_) if document.has_private_key => {
                serde_json::from_str(input).map(|value| Self::from_value(&value))
            }
            result => result.map(|()| document),
        }
    }

    pub(super) fn from_value(value: &Value) -> Self {
        let mut document = Self::new();
        document.push_value(value);
        document
    }

    pub(super) fn string(&self, at: usize) -> &str {
        match self.nodes[at] {
            Node::String { start, len } | Node::Key { start, len, .. } => {
                &self.text[start..start + len]
            }
            _ => unreachable!("node {at} is not a string"),
        }
    }

    /// Compares bytes, which spares `string`'s character boundary checks.
    fn is_key(&self, at: usize, text: &str) -> bool {
        matches!(self.nodes[at], Node::Key { start, len, .. }
            if self.text.as_bytes()[start..start + len] == *text.as_bytes())
    }

    fn push_value(&mut self, value: &Value) {
        match value {
            Value::Null => self.nodes.push(Node::Null),
            Value::Bool(value) => self.nodes.push(Node::Bool(*value)),
            Value::Number(number) => self.push_number(number),
            Value::String(value) => self.push_str(value),
            Value::Array(items) => {
                let mut open = self.open_array();
                for item in items {
                    self.start_item(&open);
                    self.push_value(item);
                    self.finish_item(&mut open);
                }
                self.close_array(open);
            }
            Value::Object(map) => {
                let mut open = self.open_object();
                for (key, value) in map {
                    self.push_key(&mut open, key);
                    self.push_value(value);
                    self.finish_entry(&mut open);
                }
                self.close_object(open);
            }
        }
    }

    /// Numbers arrive through `serde_json::Number` when its `arbitrary_precision`
    /// feature could change what they convert to.
    fn push_number(&mut self, number: &Number) {
        self.nodes.push(if let Some(value) = number.as_i64() {
            Node::Int(value)
        } else if let Some(value) = number.as_u64() {
            Node::Uint(value)
        } else if let Some(value) = number.as_f64() {
            Node::Float(value)
        } else {
            Node::Null
        });
    }

    fn push_f64(&mut self, value: f64) {
        self.nodes.push(if value.is_finite() {
            Node::Float(value)
        } else {
            Node::Null
        });
    }

    fn push_str(&mut self, value: &str) {
        let start = self.text.len();
        self.text.push_str(value);
        self.nodes.push(Node::String {
            start,
            len: value.len(),
        });
    }

    fn open_array(&mut self) -> OpenArray {
        let twin = match self.twin.take().map(|at| (at, self.nodes[at])) {
            Some((at, Node::Array { len, .. })) if len > 0 => Some(at + 1),
            _ => None,
        };
        let start = self.nodes.len();
        self.nodes.push(Node::Null);
        OpenArray {
            start,
            len: 0,
            item: start + 1,
            twin,
        }
    }

    fn start_item(&mut self, open: &OpenArray) {
        self.twin = open.twin;
    }

    fn finish_item(&mut self, open: &mut OpenArray) {
        open.len += 1;
        open.twin = Some(open.item);
        open.item = self.nodes.len();
    }

    fn close_array(&mut self, open: OpenArray) {
        self.nodes[open.start] = Node::Array {
            len: open.len,
            size: self.nodes.len() - open.start,
        };
    }

    fn open_object(&mut self) -> OpenObject {
        let twin = self
            .twin
            .take()
            .filter(|&at| matches!(self.nodes[at], Node::Object { .. }));
        let start = self.nodes.len();
        self.nodes.push(Node::Null);
        OpenObject {
            start,
            len: 0,
            flat: true,
            key: None,
            last_value: None,
            twin,
            twin_key: twin.map(|at| at + 1),
        }
    }

    /// Starts an entry. A key that repeats the twin's shares its text.
    fn push_key(&mut self, open: &mut OpenObject, key: &str) {
        if let Some(unused) = open.key.replace(self.nodes.len()) {
            // `SerializeMap::serialize_key` was called twice: the later key counts.
            self.nodes.truncate(unused);
            open.key = Some(unused);
        }
        if let (Some(twin), Some(at)) = (open.twin, open.twin_key) {
            if at < twin + self.nodes[twin].size() && self.is_key(at, key) {
                self.nodes.push(self.nodes[at]);
                self.twin = Some(at + 1);
                return;
            }
            open.twin_key = None;
        }
        let start = self.text.len();
        self.text.push_str(key);
        self.nodes.push(Node::Key {
            start,
            len: key.len(),
            needs_quotes: !is_canonical_unquoted_key(key),
        });
        self.twin = open.last_value;
    }

    fn finish_entry(&mut self, open: &mut OpenObject) {
        let key = open.key.take();
        // Panic because this is a bug in the `Serialize` impl, as `serde_json` does.
        let value = key.expect("serialize_value called before serialize_key") + 1;
        open.len += 1;
        open.flat &= self.nodes[value].is_scalar();
        open.last_value = Some(value);
        open.twin_key = open.twin_key.map(|at| at + 1 + self.nodes[at + 1].size());
    }

    fn close_object(&mut self, open: OpenObject) {
        if let Some(unused) = open.key {
            self.nodes.truncate(unused);
        }
        let OpenObject {
            start,
            mut len,
            flat,
            ..
        } = open;
        let twin = open.twin.map(|at| (at, self.nodes[at]));
        let shape = match twin {
            Some((at, Node::Object { shape, size, .. })) if open.twin_key == Some(at + size) => {
                shape
            }
            _ => {
                len = self.drop_duplicate_keys(start, len);
                self.shapes = self.shapes.saturating_add(1);
                self.shapes.checked_add(1).unwrap_or(0)
            }
        };
        self.nodes[start] = Node::Object {
            flat,
            shape,
            len,
            size: self.nodes.len() - start,
        };
    }

    /// Whether a key of the open object at `start` repeats.
    fn has_repeated_key(&self, start: usize) -> bool {
        let mut keys = SmallVec::<[(u64, usize); TAGGED_KEYS]>::new();
        let mut at = start + 1;
        while at < self.nodes.len() {
            let text = self.string(at);
            let tag = key_tag(text);
            if keys
                .iter()
                .any(|&(other, key)| other == tag && self.string(key) == text)
            {
                return true;
            }
            keys.push((tag, at));
            at += 1 + self.nodes[at + 1].size();
        }
        false
    }

    /// Keeps the first position and the last value of a repeated key, like
    /// `serde_json::Map`. Returns the number of entries left.
    fn drop_duplicate_keys(&mut self, start: usize, len: usize) -> usize {
        if len <= TAGGED_KEYS && !self.has_repeated_key(start) {
            return len;
        }
        let mut keys = Vec::with_capacity(len);
        let mut at = start + 1;
        while at < self.nodes.len() {
            keys.push(at);
            at += 1 + self.nodes[at + 1].size();
        }

        let mut entries: Vec<(usize, usize)> = Vec::with_capacity(len);
        let mut positions = HashMap::with_capacity(len);
        for &key in &keys {
            let position = *positions.entry(self.string(key)).or_insert(entries.len());
            match entries.get_mut(position) {
                Some(entry) => entry.1 = key + 1,
                None => entries.push((key, key + 1)),
            }
        }
        if entries.len() == len {
            return len;
        }
        let old = self.nodes.split_off(start + 1);
        for &(key, value) in &entries {
            let (key, value) = (key - start - 1, value - start - 1);
            self.nodes.push(old[key]);
            self.nodes
                .extend_from_slice(&old[value..value + old[value].size()]);
        }
        entries.len()
    }
}

struct OpenArray {
    start: usize,
    len: usize,
    /// Where the current item starts.
    item: usize,
    twin: Option<usize>,
}

struct OpenObject {
    start: usize,
    len: usize,
    flat: bool,
    /// The key whose value has not been written yet.
    key: Option<usize>,
    last_value: Option<usize>,
    twin: Option<usize>,
    /// The twin's next key, as long as all keys so far were equal.
    twin_key: Option<usize>,
}

/// Collects a sequence, or the payload of a tuple variant inside `variant`.
pub(super) struct Items<'a> {
    document: &'a mut Document,
    open: OpenArray,
    variant: Option<OpenObject>,
}

impl Items<'_> {
    fn push<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<()> {
        self.document.start_item(&self.open);
        value.serialize(&mut *self.document)?;
        self.document.finish_item(&mut self.open);
        Ok(())
    }

    fn finish(self) -> Result<()> {
        self.document.close_array(self.open);
        if let Some(mut variant) = self.variant {
            self.document.finish_entry(&mut variant);
            self.document.close_object(variant);
        }
        Ok(())
    }
}

/// Collects a map or struct, or the payload of a struct variant inside `variant`.
pub(super) struct Entries<'a> {
    document: &'a mut Document,
    open: OpenObject,
    variant: Option<OpenObject>,
}

impl Entries<'_> {
    fn push<T: Serialize + ?Sized>(&mut self, key: &str, value: &T) -> Result<()> {
        self.document.push_key(&mut self.open, key);
        value.serialize(&mut *self.document)?;
        self.document.finish_entry(&mut self.open);
        Ok(())
    }

    fn finish(self) -> Result<()> {
        self.document.close_object(self.open);
        if let Some(mut variant) = self.variant {
            self.document.finish_entry(&mut variant);
            self.document.close_object(variant);
        }
        Ok(())
    }
}

type JsonStruct = <serde_json::value::Serializer as ser::Serializer>::SerializeStruct;

pub(super) enum Fields<'a> {
    Entries(Entries<'a>),
    /// A struct with a `PRIVATE_NAME`.
    Private(&'a mut Document, JsonStruct),
}

impl<'a> ser::Serializer for &'a mut Document {
    type Ok = ();
    type Error = Error;
    type SerializeSeq = Items<'a>;
    type SerializeTuple = Items<'a>;
    type SerializeTupleStruct = Items<'a>;
    type SerializeTupleVariant = Items<'a>;
    type SerializeMap = Entries<'a>;
    type SerializeStruct = Fields<'a>;
    type SerializeStructVariant = Entries<'a>;

    fn serialize_bool(self, value: bool) -> Result<()> {
        self.nodes.push(Node::Bool(value));
        Ok(())
    }

    fn serialize_i8(self, value: i8) -> Result<()> {
        self.serialize_i64(value.into())
    }

    fn serialize_i16(self, value: i16) -> Result<()> {
        self.serialize_i64(value.into())
    }

    fn serialize_i32(self, value: i32) -> Result<()> {
        self.serialize_i64(value.into())
    }

    fn serialize_i64(self, value: i64) -> Result<()> {
        self.nodes.push(Node::Int(value));
        Ok(())
    }

    fn serialize_i128(self, value: i128) -> Result<()> {
        self.push_value(&serde_json::value::Serializer.serialize_i128(value)?);
        Ok(())
    }

    fn serialize_u8(self, value: u8) -> Result<()> {
        self.serialize_u64(value.into())
    }

    fn serialize_u16(self, value: u16) -> Result<()> {
        self.serialize_u64(value.into())
    }

    fn serialize_u32(self, value: u32) -> Result<()> {
        self.serialize_u64(value.into())
    }

    fn serialize_u64(self, value: u64) -> Result<()> {
        self.nodes.push(Node::Uint(value));
        Ok(())
    }

    fn serialize_u128(self, value: u128) -> Result<()> {
        self.push_value(&serde_json::value::Serializer.serialize_u128(value)?);
        Ok(())
    }

    fn serialize_f32(self, value: f32) -> Result<()> {
        self.push_value(&Value::from(value));
        Ok(())
    }

    fn serialize_f64(self, value: f64) -> Result<()> {
        self.push_f64(value);
        Ok(())
    }

    fn serialize_char(self, value: char) -> Result<()> {
        self.push_str(value.encode_utf8(&mut [0; 4]));
        Ok(())
    }

    fn serialize_str(self, value: &str) -> Result<()> {
        self.push_str(value);
        Ok(())
    }

    fn serialize_bytes(self, value: &[u8]) -> Result<()> {
        let mut open = self.open_array();
        for &byte in value {
            self.nodes.push(Node::Uint(byte.into()));
            self.finish_item(&mut open);
        }
        self.close_array(open);
        Ok(())
    }

    fn serialize_none(self) -> Result<()> {
        self.serialize_unit()
    }

    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Result<()> {
        value.serialize(self)
    }

    fn serialize_unit(self) -> Result<()> {
        self.nodes.push(Node::Null);
        Ok(())
    }

    fn serialize_unit_struct(self, _name: &'static str) -> Result<()> {
        self.serialize_unit()
    }

    fn serialize_unit_variant(
        self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
    ) -> Result<()> {
        self.serialize_str(variant)
    }

    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        _name: &'static str,
        value: &T,
    ) -> Result<()> {
        value.serialize(self)
    }

    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<()> {
        let open = self.open_object();
        let mut entries = Entries {
            document: self,
            open,
            variant: None,
        };
        entries.push(variant, value)?;
        entries.finish()
    }

    fn serialize_seq(self, _len: Option<usize>) -> Result<Items<'a>> {
        let open = self.open_array();
        Ok(Items {
            document: self,
            open,
            variant: None,
        })
    }

    fn serialize_tuple(self, len: usize) -> Result<Items<'a>> {
        self.serialize_seq(Some(len))
    }

    fn serialize_tuple_struct(self, _name: &'static str, len: usize) -> Result<Items<'a>> {
        self.serialize_seq(Some(len))
    }

    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
        _len: usize,
    ) -> Result<Items<'a>> {
        let mut outer = self.open_object();
        self.push_key(&mut outer, variant);
        let open = self.open_array();
        Ok(Items {
            document: self,
            open,
            variant: Some(outer),
        })
    }

    fn serialize_map(self, _len: Option<usize>) -> Result<Entries<'a>> {
        let open = self.open_object();
        Ok(Entries {
            document: self,
            open,
            variant: None,
        })
    }

    fn serialize_struct(self, name: &'static str, len: usize) -> Result<Fields<'a>> {
        if name.starts_with(PRIVATE_NAME) {
            let fields = serde_json::value::Serializer.serialize_struct(name, len)?;
            return Ok(Fields::Private(self, fields));
        }
        self.serialize_map(Some(len)).map(Fields::Entries)
    }

    fn serialize_struct_variant(
        self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
        _len: usize,
    ) -> Result<Entries<'a>> {
        let mut outer = self.open_object();
        self.push_key(&mut outer, variant);
        let open = self.open_object();
        Ok(Entries {
            document: self,
            open,
            variant: Some(outer),
        })
    }

    fn collect_str<T: Display + ?Sized>(self, value: &T) -> Result<()> {
        let start = self.text.len();
        // `to_string` panics on a failing `Display`, and so did the `Value` tree.
        write!(self.text, "{value}")
            .expect("a Display implementation returned an error unexpectedly");
        self.nodes.push(Node::String {
            start,
            len: self.text.len() - start,
        });
        Ok(())
    }
}

impl ser::SerializeSeq for Items<'_> {
    type Ok = ();
    type Error = Error;

    fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<()> {
        self.push(value)
    }

    fn end(self) -> Result<()> {
        self.finish()
    }
}

impl ser::SerializeTuple for Items<'_> {
    type Ok = ();
    type Error = Error;

    fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<()> {
        self.push(value)
    }

    fn end(self) -> Result<()> {
        self.finish()
    }
}

impl ser::SerializeTupleStruct for Items<'_> {
    type Ok = ();
    type Error = Error;

    fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<()> {
        self.push(value)
    }

    fn end(self) -> Result<()> {
        self.finish()
    }
}

impl ser::SerializeTupleVariant for Items<'_> {
    type Ok = ();
    type Error = Error;

    fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<()> {
        self.push(value)
    }

    fn end(self) -> Result<()> {
        self.finish()
    }
}

impl ser::SerializeMap for Entries<'_> {
    type Ok = ();
    type Error = Error;

    fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> Result<()> {
        key.serialize(KeySerializer {
            document: self.document,
            open: &mut self.open,
        })
    }

    fn serialize_value<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<()> {
        value.serialize(&mut *self.document)?;
        self.document.finish_entry(&mut self.open);
        Ok(())
    }

    fn end(self) -> Result<()> {
        self.finish()
    }
}

impl ser::SerializeStruct for Fields<'_> {
    type Ok = ();
    type Error = Error;

    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<()> {
        match self {
            Fields::Entries(entries) => entries.push(key, value),
            Fields::Private(_, fields) => fields.serialize_field(key, value),
        }
    }

    fn end(self) -> Result<()> {
        match self {
            Fields::Entries(entries) => entries.finish(),
            Fields::Private(document, fields) => {
                document.push_value(&ser::SerializeStruct::end(fields)?);
                Ok(())
            }
        }
    }
}

impl ser::SerializeStructVariant for Entries<'_> {
    type Ok = ();
    type Error = Error;

    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<()> {
        self.push(key, value)
    }

    fn end(self) -> Result<()> {
        self.finish()
    }
}

/// Writes string keys directly and lets `serde_json` convert or reject the rest.
struct KeySerializer<'a> {
    document: &'a mut Document,
    open: &'a mut OpenObject,
}

impl KeySerializer<'_> {
    fn convert<T: Serialize + ?Sized>(self, key: &T) -> Result<()> {
        let mut map = serde_json::value::Serializer.serialize_map(Some(1))?;
        map.serialize_entry(key, &())?;
        if let Value::Object(map) = map.end()? {
            for key in map.keys() {
                self.document.push_key(self.open, key);
            }
        }
        Ok(())
    }

    fn reject<T>() -> Result<T> {
        serde_json::value::Serializer
            .serialize_map(None)?
            .serialize_key(&())
            .and_then(|()| Err(ser::Error::custom("key must be a string")))
    }
}

macro_rules! convert_keys {
    ($($method:ident: $type:ty),*) => {
        $(fn $method(self, key: $type) -> Result<()> {
            self.convert(&key)
        })*
    };
}

impl ser::Serializer for KeySerializer<'_> {
    type Ok = ();
    type Error = Error;
    type SerializeSeq = Impossible<(), Error>;
    type SerializeTuple = Impossible<(), Error>;
    type SerializeTupleStruct = Impossible<(), Error>;
    type SerializeTupleVariant = Impossible<(), Error>;
    type SerializeMap = Impossible<(), Error>;
    type SerializeStruct = Impossible<(), Error>;
    type SerializeStructVariant = Impossible<(), Error>;

    convert_keys! {
        serialize_bool: bool, serialize_char: char,
        serialize_i8: i8, serialize_i16: i16, serialize_i32: i32, serialize_i64: i64,
        serialize_i128: i128,
        serialize_u8: u8, serialize_u16: u16, serialize_u32: u32, serialize_u64: u64,
        serialize_u128: u128,
        serialize_f32: f32, serialize_f64: f64
    }

    fn serialize_str(self, key: &str) -> Result<()> {
        self.document.push_key(self.open, key);
        Ok(())
    }

    fn serialize_unit_variant(
        self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
    ) -> Result<()> {
        self.serialize_str(variant)
    }

    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        _name: &'static str,
        value: &T,
    ) -> Result<()> {
        value.serialize(self)
    }

    fn serialize_bytes(self, _key: &[u8]) -> Result<()> {
        Self::reject()
    }

    fn serialize_none(self) -> Result<()> {
        Self::reject()
    }

    fn serialize_some<T: Serialize + ?Sized>(self, _key: &T) -> Result<()> {
        Self::reject()
    }

    fn serialize_unit(self) -> Result<()> {
        Self::reject()
    }

    fn serialize_unit_struct(self, _name: &'static str) -> Result<()> {
        Self::reject()
    }

    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _name: &'static str,
        _index: u32,
        _variant: &'static str,
        _value: &T,
    ) -> Result<()> {
        Self::reject()
    }

    fn serialize_seq(self, _len: Option<usize>) -> Result<Self::SerializeSeq> {
        Self::reject()
    }

    fn serialize_tuple(self, _len: usize) -> Result<Self::SerializeTuple> {
        Self::reject()
    }

    fn serialize_tuple_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleStruct> {
        Self::reject()
    }

    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleVariant> {
        Self::reject()
    }

    fn serialize_map(self, _len: Option<usize>) -> Result<Self::SerializeMap> {
        Self::reject()
    }

    fn serialize_struct(self, _name: &'static str, _len: usize) -> Result<Self::SerializeStruct> {
        Self::reject()
    }

    fn serialize_struct_variant(
        self,
        _name: &'static str,
        _index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStructVariant> {
        Self::reject()
    }

    fn collect_str<T: Display + ?Sized>(self, key: &T) -> Result<()> {
        self.serialize_str(&key.to_string())
    }
}

/// Collects any self-describing value, such as JSON text.
impl<'de> DeserializeSeed<'de> for &mut Document {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<(), D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for &mut Document {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any valid JSON value")
    }

    fn visit_unit<E>(self) -> std::result::Result<(), E> {
        self.nodes.push(Node::Null);
        Ok(())
    }

    fn visit_bool<E>(self, value: bool) -> std::result::Result<(), E> {
        self.nodes.push(Node::Bool(value));
        Ok(())
    }

    fn visit_i64<E>(self, value: i64) -> std::result::Result<(), E> {
        self.nodes.push(Node::Int(value));
        Ok(())
    }

    fn visit_u64<E>(self, value: u64) -> std::result::Result<(), E> {
        self.nodes.push(Node::Uint(value));
        Ok(())
    }

    fn visit_f64<E>(self, value: f64) -> std::result::Result<(), E> {
        self.push_f64(value);
        Ok(())
    }

    fn visit_str<E>(self, value: &str) -> std::result::Result<(), E> {
        self.push_str(value);
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> std::result::Result<(), A::Error> {
        let mut open = self.open_array();
        loop {
            self.start_item(&open);
            if items.next_element_seed(&mut *self)?.is_none() {
                break;
            }
            self.finish_item(&mut open);
        }
        self.close_array(open);
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut entries: A) -> std::result::Result<(), A::Error> {
        let mut open = self.open_object();
        while entries
            .next_key_seed(KeySeed {
                document: self,
                open: &mut open,
            })?
            .is_some()
        {
            entries.next_value_seed(&mut *self)?;
            self.finish_entry(&mut open);
        }
        self.close_object(open);
        Ok(())
    }
}

struct KeySeed<'a> {
    document: &'a mut Document,
    open: &'a mut OpenObject,
}

impl<'de> DeserializeSeed<'de> for KeySeed<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<(), D::Error> {
        deserializer.deserialize_str(self)
    }
}

impl<'de> Visitor<'de> for KeySeed<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a string key")
    }

    fn visit_str<E: de::Error>(self, key: &str) -> std::result::Result<(), E> {
        if self.open.len == 0 && key.starts_with(PRIVATE_NAME) {
            self.document.has_private_key = true;
            return Err(E::custom("private key"));
        }
        self.document.push_key(self.open, key);
        Ok(())
    }
}
