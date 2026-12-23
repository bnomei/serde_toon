//! The tree the encoder walks: every value in one preorder list, all text in one buffer.
//!
//! TOON picks a layout after looking at all rows of an array, so values must be
//! collected before the first byte is written. `Document` follows the semantics of
//! `serde_json::to_value` (key conversion, last duplicate wins, error values) without
//! allocating per key and per string.
//!
//! Input text is copied, not borrowed. Node and key indices remain document-local;
//! completed containers delimit their subtrees by size and their key lists by length.

use std::cell::Cell;
use std::collections::HashMap;
use std::fmt::{self, Display};
use std::io::Write as _;
use std::mem::take;

use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::ser::{self, Impossible, Serialize, SerializeMap as _, Serializer as _};
use serde_json::{Error, Number, Value};
use smallvec::SmallVec;

use crate::num::number::{append_f64, append_json_number};
use crate::text::string::{
    analyze_string, escape_string_into_bytes, is_canonical_unquoted_key, key_tag,
};

type Result<T> = std::result::Result<T, Error>;

/// Up to this many keys, comparing the tags of all pairs is cheaper than hashing them.
const TAGGED_KEYS: usize = 64;

#[derive(Clone, Copy, Debug)]
pub(super) enum Node {
    /// A range of `Document::text`.
    Scalar { start: usize, len: usize },
    /// `size` counts this node and everything below it.
    Array {
        /// Every item is a scalar.
        flat: bool,
        /// The text from the first to the last item is what the array shows.
        dense: bool,
        len: usize,
        size: usize,
    },
    /// Followed by `len` value subtrees.
    Object {
        /// Every value is a scalar.
        flat: bool,
        /// Scalar text is contiguous, with no newly copied keys, arrays, or failed values
        /// interrupting it. Table recognition separately checks that this is a valid row.
        dense: bool,
        /// The first key in `Document::keys`. Objects with the same first key and length
        /// have equal keys in equal order. The reverse need not hold.
        keys: u32,
        len: usize,
        size: usize,
    },
    /// Takes the place of a container until its end is known. Holds the counters of the
    /// `Document` from when it was opened, which would take stack at every level elsewhere.
    Open {
        containers: usize,
        interruptions: usize,
    },
}

/// One key of a linked list that all objects with the same first keys share.
#[derive(Clone, Copy, Debug)]
pub(super) struct Key {
    /// A range of `Document::text`.
    pub(super) start: usize,
    pub(super) len: usize,
    pub(super) needs_quotes: bool,
    /// Address of a static field name, or zero for dynamically supplied keys.
    /// Used only with length as an equality shortcut, never dereferenced. Static
    /// storage prevents address reuse from making unequal names appear identical.
    address: usize,
    /// The key that follows in `Document::keys`, or `NO_KEY`.
    pub(super) next: u32,
}

const NO_KEY: u32 = u32::MAX;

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

/// Owns collected nodes and UTF-8 text independently of the serialized or parsed input.
/// Successful collection replaces all `Open` placeholders before layout begins.
pub(super) struct Document {
    pub(super) nodes: Vec<Node>,
    pub(super) keys: Vec<Key>,
    /// Raw keys and preformatted scalars. Only scalars have an appended delimiter;
    /// their recorded lengths exclude it. Dead text can remain after error recovery
    /// or duplicate-key removal, so only node and key ranges identify live bytes.
    pub(super) text: Vec<u8>,
    delimiter: char,
    /// How many arrays and objects were opened.
    containers: usize,
    /// How many arrays were opened, keys were added to the text and values failed.
    interruptions: usize,
    /// A finished node that the next value probably resembles: the previous element,
    /// or the same field of the previous row.
    twin: Option<usize>,
    /// Parsing stopped at a key that means something to `serde_json::Value` alone.
    has_private_key: bool,
    /// A `Serialize` impl ignored an error. Objects that never closed may have left
    /// repeated keys in lists that others share.
    ignored_error: bool,
    /// The keys come from maps, so none repeats in an object.
    has_unique_keys: bool,
}

/// Prefix of the names that `serde_json` gives to numbers (with `arbitrary_precision`)
/// and raw values. Only its own types know whether they are special in this build.
const PRIVATE_NAME: &str = "$serde_json::private::";

/// Combined allocation limit for the three vectors retained by a thread after drop.
/// Larger documents release their buffers rather than raising the thread's retained capacity.
const MAX_SPARE: usize = 8 * 1024 * 1024;

thread_local! {
    /// One set of empty vectors per thread, taken out during collection, not borrowed.
    /// Reentrant serialization can therefore collect another document without a borrow
    /// conflict. Clearing lengths retains allocation contents; this is not secure erasure.
    static SPARE: Cell<(Vec<Node>, Vec<Key>, Vec<u8>)> =
        const { Cell::new((Vec::new(), Vec::new(), Vec::new())) };
}

impl Drop for Document {
    fn drop(&mut self) {
        let (mut nodes, mut keys) = (take(&mut self.nodes), take(&mut self.keys));
        let mut text = take(&mut self.text);
        let lists = nodes.capacity() * size_of::<Node>() + keys.capacity() * size_of::<Key>();
        if lists + text.capacity() > MAX_SPARE {
            return;
        }
        nodes.clear();
        keys.clear();
        text.clear();
        // This fails only while the thread ends.
        let _ = SPARE.try_with(|spare| spare.set((nodes, keys, text)));
    }
}

impl Document {
    fn new(delimiter: char) -> Self {
        let (mut nodes, mut keys, mut text) = SPARE.try_with(Cell::take).unwrap_or_default();
        // New lists start above the size of the blocks that glibc shares, 1032 bytes.
        nodes.reserve(64);
        keys.reserve(64);
        text.reserve(1536);
        Self {
            nodes,
            keys,
            text,
            delimiter,
            containers: 0,
            interruptions: 0,
            twin: None,
            has_private_key: false,
            ignored_error: false,
            has_unique_keys: false,
        }
    }

    pub(super) fn from_serialize<T: Serialize + ?Sized>(
        value: &T,
        delimiter: char,
    ) -> Result<Self> {
        let mut document = Self::new(delimiter);
        value.serialize(&mut document)?;
        Ok(document)
    }

    /// Collects exactly one JSON value, including duplicate-key normalization.
    /// A reserved first key falls back to `Value` parsing so serde_json's enabled
    /// private number/raw-value protocols, rather than this visitor, interpret it.
    pub(super) fn from_json(input: &str, delimiter: char) -> Result<Self> {
        let mut document = Self::new(delimiter);
        let mut json = serde_json::Deserializer::from_str(input);
        match document.deserialize(&mut json).and_then(|()| json.end()) {
            Err(_) if document.has_private_key => {
                serde_json::from_str(input).map(|value| Self::from_value(&value, delimiter))
            }
            result => result.map(|()| document),
        }
    }

    pub(super) fn from_value(value: &Value, delimiter: char) -> Self {
        let mut document = Self::new(delimiter);
        document.has_unique_keys = true;
        document.push_value(value);
        document
    }

    pub(super) fn key(&self, at: usize) -> &[u8] {
        let Key { start, len, .. } = self.keys[at];
        &self.text[start..start + len]
    }

    fn push_value(&mut self, value: &Value) {
        match value {
            Value::Null => self.push_plain(b"null"),
            Value::Bool(value) => self.push_bool(*value),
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
        let start = self.text.len();
        append_json_number(&mut self.text, number);
        self.push_scalar(start);
    }

    fn push_integer(&mut self, value: impl itoa::Integer) {
        self.push_plain(itoa::Buffer::new().format(value).as_bytes());
    }

    fn push_f64(&mut self, value: f64) {
        let start = self.text.len();
        append_f64(&mut self.text, value);
        self.push_scalar(start);
    }

    fn push_bool(&mut self, value: bool) {
        self.push_plain(if value { b"true" } else { b"false" });
    }

    fn push_plain(&mut self, value: &[u8]) {
        let start = self.text.len();
        self.text.extend_from_slice(value);
        self.push_scalar(start);
    }

    fn push_str(&mut self, value: &str) {
        let start = self.text.len();
        let (needs_quote, needs_escape) = analyze_string(value, self.delimiter);
        if needs_quote {
            self.text.push(b'"');
        }
        if needs_escape {
            escape_string_into_bytes(&mut self.text, value);
        } else {
            self.text.extend_from_slice(value.as_bytes());
        }
        if needs_quote {
            self.text.push(b'"');
        }
        self.push_scalar(start);
    }

    /// Ends the scalar whose text begins at `start`.
    fn push_scalar(&mut self, start: usize) {
        let len = self.text.len() - start;
        self.text.push(self.delimiter as u8);
        self.nodes.push(Node::Scalar { start, len });
    }

    fn push_open(&mut self) -> usize {
        self.containers += 1;
        self.nodes.push(Node::Open {
            containers: self.containers,
            interruptions: self.interruptions,
        });
        self.nodes.len() - 1
    }

    /// Whether the container at `start`, which is still open, has no containers in it, and
    /// whether nothing interrupts the text of its scalars.
    fn unchanged_since(&self, start: usize) -> (bool, bool) {
        match self.nodes[start] {
            Node::Open {
                containers,
                interruptions,
            } => (
                self.containers == containers,
                self.interruptions == interruptions,
            ),
            _ => unreachable!("node {start} is not open"),
        }
    }

    fn open_array(&mut self) -> OpenArray {
        let twin = match self.twin.take().map(|at| (at, self.nodes[at])) {
            Some((at, Node::Array { len, .. })) if len > 0 => Some(at + 1),
            _ => None,
        };
        self.interruptions += 1;
        let start = self.push_open();
        OpenArray {
            start,
            len: 0,
            item: start + 1,
            twin,
        }
    }

    /// Serializes the value of an item or entry, whose node will be at `start`.
    ///
    /// A `Serialize` impl may ignore that this fails and go on. Then nothing of the value
    /// may show, but its keys and text stay, because other objects may share the keys.
    fn push_serialize<T: Serialize + ?Sized>(&mut self, start: usize, value: &T) -> Result<()> {
        let containers = self.containers;
        let result = value.serialize(&mut *self);
        if result.is_err() {
            self.nodes.truncate(start);
            self.containers = containers;
            self.interruptions += 1;
            self.ignored_error = true;
        }
        result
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
        let (flat, dense) = self.unchanged_since(open.start);
        self.nodes[open.start] = Node::Array {
            flat,
            dense,
            len: open.len,
            size: self.nodes.len() - open.start,
        };
    }

    fn open_object(&mut self) -> OpenObject {
        let start = self.push_open();
        let mut open = OpenObject {
            start,
            len: 0,
            shared: usize::MAX,
            first: NO_KEY,
            last: NO_KEY,
            next: NO_KEY,
            key: NO_KEY,
            value: 0,
            last_value: None,
            twin_value: 0,
            twin_left: 0,
        };
        if let Some(twin) = self.twin.take() {
            if let Node::Object {
                flat, keys, len, ..
            } = self.nodes[twin]
            {
                open.next = keys;
                // The values of a flat object are no twins for containers.
                if !flat {
                    open.twin_value = twin + 1;
                    open.twin_left = len;
                }
            }
        }
        open
    }

    /// Starts an entry of a struct.
    #[inline]
    fn push_field(&mut self, open: &mut OpenObject, key: &'static str) {
        let address = key.as_ptr() as usize;
        // `NO_KEY` is out of range.
        match self.keys.get(open.next as usize) {
            // Only static field names record nonzero addresses; pointer and length
            // equality suffice here even if the document's copied text buffer moves.
            Some(next) if next.address == address && next.len == key.len() => {
                self.repeat_key(open);
            }
            _ => self.push_any_key(open, key, address),
        }
    }

    /// Starts an entry. `SerializeMap::serialize_key` may be called twice: the later key counts.
    fn push_key(&mut self, open: &mut OpenObject, key: &str) {
        self.push_any_key(open, key, 0);
    }

    #[inline]
    fn repeat_key(&mut self, open: &mut OpenObject) {
        open.value = self.nodes.len();
        open.key = open.next;
        self.twin = if open.twin_left > 0 {
            Some(open.twin_value)
        } else {
            open.last_value
        };
    }

    fn push_any_key(&mut self, open: &mut OpenObject, key: &str, address: usize) {
        if let Some(&Key { start, len, .. }) = self.keys.get(open.next as usize) {
            if len == key.len() && self.text[start..start + len] == *key.as_bytes() {
                return self.repeat_key(open);
            }
        }
        self.push_other_key(open, key, address);
    }

    /// Starts an entry with another key than the twin's.
    #[inline(never)]
    fn push_other_key(&mut self, open: &mut OpenObject, key: &str, address: usize) {
        open.value = self.nodes.len();
        if open.next != NO_KEY {
            self.leave_twin(open);
        }
        open.shared = open.shared.min(open.len);
        self.interruptions += 1;
        let start = self.text.len();
        self.text.extend_from_slice(key.as_bytes());
        open.key = self.push_new_key(Key {
            start,
            len: key.len(),
            needs_quotes: !is_canonical_unquoted_key(key),
            address,
            next: NO_KEY,
        });
        self.twin = open.last_value;
    }

    fn push_new_key(&mut self, key: Key) -> u32 {
        let at = u32::try_from(self.keys.len())
            .ok()
            .filter(|&at| at < NO_KEY);
        self.keys.push(key);
        at.expect("capacity overflow")
    }

    /// Copies a shared key-list prefix before linking a divergent suffix.
    /// Existing objects must keep their key order when this object stops matching its twin.
    fn leave_twin(&mut self, open: &mut OpenObject) {
        open.next = NO_KEY;
        open.twin_left = 0;
        open.shared = 0;
        let mut from = open.first;
        for index in 0..open.len {
            let key = self.keys[from as usize];
            from = key.next;
            let at = self.push_new_key(Key {
                next: NO_KEY,
                ..key
            });
            if index == 0 {
                open.first = at;
            } else {
                self.keys[open.last as usize].next = at;
            }
            open.last = at;
        }
    }

    #[inline]
    fn finish_entry(&mut self, open: &mut OpenObject) {
        let key = open.key;
        open.key = NO_KEY;
        if open.len == 0 {
            open.first = key;
        } else if open.shared <= open.len {
            self.keys[open.last as usize].next = key;
        }
        open.len += 1;
        open.last = key;
        open.next = self.keys[key as usize].next;
        open.last_value = Some(open.value);
        if open.twin_left > 0 {
            open.twin_left -= 1;
            open.twin_value += self.nodes[open.twin_value].size();
        }
    }

    fn close_object(&mut self, mut open: OpenObject) {
        if !self.has_unique_keys && (open.shared < open.len || self.ignored_error) {
            self.drop_duplicate_keys(&mut open);
        }
        let (flat, dense) = self.unchanged_since(open.start);
        self.nodes[open.start] = Node::Object {
            flat,
            dense,
            keys: open.first,
            len: open.len,
            size: self.nodes.len() - open.start,
        };
    }

    /// Whether one of the `len` keys from `first` on repeats.
    fn has_repeated_key(&self, first: u32, len: usize) -> bool {
        let mut keys = SmallVec::<[(u64, u32); TAGGED_KEYS]>::new();
        let mut at = first;
        for _ in 0..len {
            let text = self.key(at as usize);
            let tag = key_tag(text);
            let same = |&(other, key): &(u64, u32)| other == tag && self.key(key as usize) == text;
            if keys.iter().any(same) {
                return true;
            }
            keys.push((tag, at));
            at = self.keys[at as usize].next;
        }
        false
    }

    /// Keeps the first position and the last value of a repeated key, like
    /// `serde_json::Map`.
    fn drop_duplicate_keys(&mut self, open: &mut OpenObject) {
        if open.len <= TAGGED_KEYS && !self.has_repeated_key(open.first, open.len) {
            return;
        }
        let mut entries: Vec<(u32, usize)> = Vec::with_capacity(open.len);
        let mut positions = HashMap::with_capacity(open.len);
        let (mut key, mut value) = (open.first, open.start + 1);
        let mut last_shared = None;
        for index in 0..open.len {
            let position = *positions
                .entry(self.key(key as usize))
                .or_insert(entries.len());
            match entries.get_mut(position) {
                Some(entry) => entry.1 = value,
                None => entries.push((key, value)),
            }
            value += self.nodes[value].size();
            if index < open.shared {
                last_shared = Some(key as usize);
            }
            key = self.keys[key as usize].next;
        }
        if entries.len() == open.len {
            return;
        }
        if let Some(key) = last_shared {
            // Other objects share the list up to here and must not find repeated keys in it.
            self.keys[key].next = NO_KEY;
        }
        let first_value = open.start + 1;
        let old = self.nodes.split_off(first_value);
        open.len = entries.len();
        for (index, &(key, value)) in entries.iter().enumerate() {
            let value = value - first_value;
            self.nodes
                .extend_from_slice(&old[value..value + old[value].size()]);
            let at = self.push_new_key(Key {
                next: NO_KEY,
                ..self.keys[key as usize]
            });
            if index == 0 {
                open.first = at;
            } else {
                self.keys[open.last as usize].next = at;
            }
            open.last = at;
        }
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
    /// How many of the first keys are from a list that other objects share.
    shared: usize,
    /// The keys so far are a list in `Document::keys`, from `first` to `last`.
    first: u32,
    last: u32,
    /// The key that follows in the twin's list, as long as all keys so far were equal.
    next: u32,
    /// The key whose value has not been written yet, and the place of that value.
    key: u32,
    value: usize,
    last_value: Option<usize>,
    /// The value that the twin has for the next key, and how many values follow it.
    twin_value: usize,
    twin_left: usize,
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
        self.document.push_serialize(self.open.item, value)?;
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
    fn push<T: Serialize + ?Sized>(&mut self, key: &'static str, value: &T) -> Result<()> {
        self.document.push_field(&mut self.open, key);
        self.document.push_serialize(self.open.value, value)?;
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
        self.push_bool(value);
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
        self.push_integer(value);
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
        self.push_integer(value);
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
            self.push_integer(byte);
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
        self.push_plain(b"null");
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
        self.push_field(&mut outer, variant);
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
        self.push_field(&mut outer, variant);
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
            .map_err(|_| fmt::Error)
            .expect("a Display implementation returned an error unexpectedly");
        let value = std::str::from_utf8(&self.text[start..]).expect("a Display writes text");
        let (needs_quote, needs_escape) = analyze_string(value, self.delimiter);
        if needs_escape {
            let value = value.to_owned();
            self.text.truncate(start);
            self.push_str(&value);
            return Ok(());
        }
        if needs_quote {
            self.text.insert(start, b'"');
            self.text.push(b'"');
        }
        self.push_scalar(start);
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
        // Panic because this is a bug in the `Serialize` impl, as `serde_json` does.
        assert!(
            self.open.key != NO_KEY,
            "serialize_value called before serialize_key"
        );
        let result = self.document.push_serialize(self.open.value, value);
        if result.is_ok() {
            self.document.finish_entry(&mut self.open);
        } else {
            self.open.key = NO_KEY;
        }
        result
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

macro_rules! integer_keys {
    ($($method:ident: $type:ty),*) => {
        $(fn $method(self, key: $type) -> Result<()> {
            self.serialize_str(itoa::Buffer::new().format(key))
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
        serialize_bool: bool, serialize_char: char, serialize_f32: f32, serialize_f64: f64
    }
    integer_keys! {
        serialize_i8: i8, serialize_i16: i16, serialize_i32: i32, serialize_i64: i64,
        serialize_i128: i128,
        serialize_u8: u8, serialize_u16: u16, serialize_u32: u32, serialize_u64: u64,
        serialize_u128: u128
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

/// Collects self-describing input by copying strings into document-owned storage.
/// No reference with the deserializer's `'de` lifetime escapes into the document.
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
        self.push_plain(b"null");
        Ok(())
    }

    fn visit_bool<E>(self, value: bool) -> std::result::Result<(), E> {
        self.push_bool(value);
        Ok(())
    }

    fn visit_i64<E>(self, value: i64) -> std::result::Result<(), E> {
        self.push_integer(value);
        Ok(())
    }

    fn visit_u64<E>(self, value: u64) -> std::result::Result<(), E> {
        self.push_integer(value);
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
