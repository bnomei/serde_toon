//! Serde visitor adapter over parser-produced arena nodes.
//!
//! Strings and bytes are offered as transient borrows, not `visit_borrowed_*`:
//! escaped strings belong to the temporary arena rather than to the input alone.

use std::fmt;

use serde::de::value::MapAccessDeserializer;
use serde::de::{self, Error as _, IntoDeserializer, MapAccess, SeqAccess, Visitor};

use crate::arena::{ArenaView, NodeData, NodeKind};

/// Reads one valid arena node without consuming its storage. The arena borrow
/// covers both input spans and arena-owned strings for the visitor's duration.
pub struct ArenaDeserializer<'a> {
    arena: &'a ArenaView<'a>,
    node_index: usize,
}

impl<'a> ArenaDeserializer<'a> {
    /// Selects a parser-produced node. Its index and all descendant node indices
    /// must be valid; malformed arenas can panic when nodes are accessed.
    pub fn new(arena: &'a ArenaView<'a>, node_index: usize) -> Self {
        Self { arena, node_index }
    }

    fn node(&self) -> &crate::arena::Node {
        &self.arena.nodes[self.node_index]
    }
}

#[derive(Debug)]
pub struct ArenaDeError {
    message: String,
}

impl fmt::Display for ArenaDeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for ArenaDeError {}

impl de::Error for ArenaDeError {
    fn custom<T: fmt::Display>(msg: T) -> Self {
        ArenaDeError {
            message: msg.to_string(),
        }
    }
}

impl<'de> de::Deserializer<'de> for &mut ArenaDeserializer<'de> {
    type Error = ArenaDeError;

    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let node = self.node();
        match node.kind {
            NodeKind::Null => visitor.visit_unit(),
            NodeKind::Bool => match node.data {
                NodeData::Bool(value) => visitor.visit_bool(value),
                _ => Err(Self::Error::custom("invalid bool payload")),
            },
            NodeKind::String => self
                .arena
                .node_text(node)
                .map(|s| visitor.visit_str(s))
                .unwrap_or_else(|| Err(Self::Error::custom("invalid string span"))),
            NodeKind::Number => {
                if let NodeData::Number(value) = node.data {
                    return match i64::try_from(value) {
                        Ok(value) => visitor.visit_i64(value),
                        Err(_) => visitor.visit_u64(value as u64),
                    };
                }
                let s = parse_number_str(self.arena, node)?;
                if s == "-0" {
                    let value = s
                        .parse::<f64>()
                        .map_err(|_| Self::Error::custom("invalid f64"))?;
                    return visitor.visit_f64(value);
                }
                if let Ok(value) = s.parse::<i64>() {
                    return visitor.visit_i64(value);
                }
                if let Ok(value) = s.parse::<u64>() {
                    return visitor.visit_u64(value);
                }
                let value = s
                    .parse::<f64>()
                    .map_err(|_| Self::Error::custom("invalid f64"))?;
                visitor.visit_f64(value)
            }
            NodeKind::Array => {
                let iter = ArrayAccess::new(self.arena, node.first_child, node.child_len);
                visitor.visit_seq(iter)
            }
            NodeKind::Object => {
                let iter = ObjectAccess::new(self.arena, node.first_child, node.child_len);
                visitor.visit_map(iter)
            }
        }
    }

    fn deserialize_bool<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let node = self.node();
        if node.kind != NodeKind::Bool {
            return Err(Self::Error::custom("expected bool"));
        }
        match node.data {
            NodeData::Bool(value) => visitor.visit_bool(value),
            _ => Err(Self::Error::custom("invalid bool payload")),
        }
    }

    fn deserialize_i64<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let node = self.node();
        if node.kind != NodeKind::Number {
            return Err(Self::Error::custom("expected number"));
        }
        let value = parse_i64(self.arena, node)?;
        visitor.visit_i64(value)
    }

    fn deserialize_u64<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let node = self.node();
        if node.kind != NodeKind::Number {
            return Err(Self::Error::custom("expected number"));
        }
        let value = parse_u64(self.arena, node)?;
        visitor.visit_u64(value)
    }

    fn deserialize_f64<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let node = self.node();
        if node.kind != NodeKind::Number {
            return Err(Self::Error::custom("expected number"));
        }
        let value = parse_f64(self.arena, node)?;
        visitor.visit_f64(value)
    }

    fn deserialize_i8<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = parse_i64_checked::<i8>(self.arena, self.node())?;
        visitor.visit_i8(value)
    }

    fn deserialize_i16<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = parse_i64_checked::<i16>(self.arena, self.node())?;
        visitor.visit_i16(value)
    }

    fn deserialize_i32<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = parse_i64_checked::<i32>(self.arena, self.node())?;
        visitor.visit_i32(value)
    }

    fn deserialize_i128<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = parse_i128(self.arena, self.node())?;
        visitor.visit_i128(value)
    }

    fn deserialize_u8<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = parse_u64_checked::<u8>(self.arena, self.node())?;
        visitor.visit_u8(value)
    }

    fn deserialize_u16<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = parse_u64_checked::<u16>(self.arena, self.node())?;
        visitor.visit_u16(value)
    }

    fn deserialize_u32<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = parse_u64_checked::<u32>(self.arena, self.node())?;
        visitor.visit_u32(value)
    }

    fn deserialize_u128<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = parse_u128(self.arena, self.node())?;
        visitor.visit_u128(value)
    }

    fn deserialize_f32<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = parse_f64(self.arena, self.node())? as f32;
        visitor.visit_f32(value)
    }

    fn deserialize_str<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let node = self.node();
        if node.kind != NodeKind::String {
            return Err(Self::Error::custom("expected string"));
        }
        self.arena
            .node_text(node)
            .map(|s| visitor.visit_str(s))
            .unwrap_or_else(|| Err(Self::Error::custom("invalid string span")))
    }

    fn deserialize_string<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let node = self.node();
        if node.kind != NodeKind::String {
            return Err(Self::Error::custom("expected string"));
        }
        self.arena
            .node_text(node)
            .map(|s| visitor.visit_string(s.to_string()))
            .unwrap_or_else(|| Err(Self::Error::custom("invalid string span")))
    }

    fn deserialize_bytes<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let node = self.node();
        if node.kind != NodeKind::String {
            return Err(Self::Error::custom("expected string"));
        }
        self.arena
            .node_text(node)
            .map(|s| visitor.visit_bytes(s.as_bytes()))
            .unwrap_or_else(|| Err(Self::Error::custom("invalid string span")))
    }

    fn deserialize_byte_buf<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let node = self.node();
        if node.kind != NodeKind::String {
            return Err(Self::Error::custom("expected string"));
        }
        self.arena
            .node_text(node)
            .map(|s| visitor.visit_byte_buf(s.as_bytes().to_vec()))
            .unwrap_or_else(|| Err(Self::Error::custom("invalid string span")))
    }

    fn deserialize_option<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let node = self.node();
        if node.kind == NodeKind::Null {
            return visitor.visit_none();
        }
        visitor.visit_some(self)
    }

    fn deserialize_unit<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let node = self.node();
        if node.kind != NodeKind::Null {
            return Err(Self::Error::custom("expected null"));
        }
        visitor.visit_unit()
    }

    fn deserialize_unit_struct<V>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_unit(visitor)
    }

    fn deserialize_seq<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let node = self.node();
        if node.kind != NodeKind::Array {
            return Err(Self::Error::custom("expected array"));
        }
        let iter = ArrayAccess::new(self.arena, node.first_child, node.child_len);
        visitor.visit_seq(iter)
    }

    fn deserialize_map<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let node = self.node();
        if node.kind != NodeKind::Object {
            return Err(Self::Error::custom("expected object"));
        }
        let iter = ObjectAccess::new(self.arena, node.first_child, node.child_len);
        visitor.visit_map(iter)
    }

    fn deserialize_tuple<V>(self, len: usize, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let node = self.node();
        if node.kind != NodeKind::Array {
            return Err(Self::Error::custom("expected array"));
        }
        if node.child_len != len {
            return Err(Self::Error::custom("tuple length mismatch"));
        }
        let iter = ArrayAccess::new(self.arena, node.first_child, node.child_len);
        visitor.visit_seq(iter)
    }

    fn deserialize_tuple_struct<V>(
        self,
        _name: &'static str,
        len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_tuple(len, visitor)
    }

    fn deserialize_struct<V>(
        self,
        _name: &'static str,
        _fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_map(visitor)
    }

    fn deserialize_newtype_struct<V>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_enum<V>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let node = self.node();
        match node.kind {
            NodeKind::String => {
                let variant = self
                    .arena
                    .node_text(node)
                    .ok_or_else(|| Self::Error::custom("invalid string span"))?;
                visitor.visit_enum(variant.into_deserializer())
            }
            // Externally tagged enum: the sole key names the variant and its value
            // carries the payload. Unit variants also accept a string node above.
            NodeKind::Object if node.child_len == 1 => {
                let entry = ObjectAccess::new(self.arena, node.first_child, node.child_len);
                visitor.visit_enum(MapAccessDeserializer::new(entry))
            }
            // The visitor takes no such value and says what it expected.
            _ => self.deserialize_any(visitor),
        }
    }

    fn deserialize_ignored_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_unit()
    }

    serde::forward_to_deserialize_any! {
        char identifier
    }
}

struct ArrayAccess<'a> {
    arena: &'a ArenaView<'a>,
    start: usize,
    len: usize,
    index: usize,
}

impl<'a> ArrayAccess<'a> {
    fn new(arena: &'a ArenaView<'a>, start: usize, len: usize) -> Self {
        Self {
            arena,
            start,
            len,
            index: 0,
        }
    }
}

impl<'de, 'a> SeqAccess<'de> for ArrayAccess<'a>
where
    'a: 'de,
{
    type Error = ArenaDeError;

    fn next_element_seed<T>(&mut self, seed: T) -> Result<Option<T::Value>, Self::Error>
    where
        T: de::DeserializeSeed<'de>,
    {
        if self.index >= self.len {
            return Ok(None);
        }
        let node_index = self
            .arena
            .children
            .get(self.start + self.index)
            .copied()
            .ok_or_else(|| ArenaDeError::custom("invalid array index"))?;
        self.index += 1;
        let mut de = ArenaDeserializer::new(self.arena, node_index);
        seed.deserialize(&mut de).map(Some)
    }

    fn size_hint(&self) -> Option<usize> {
        Some(self.len - self.index)
    }
}

/// Map cursor following Serde's alternating key/value protocol. Reading a key
/// leaves the cursor in place; reading its value advances it exactly once.
struct ObjectAccess<'a> {
    arena: &'a ArenaView<'a>,
    start: usize,
    len: usize,
    index: usize,
}

impl<'a> ObjectAccess<'a> {
    fn new(arena: &'a ArenaView<'a>, start: usize, len: usize) -> Self {
        Self {
            arena,
            start,
            len,
            index: 0,
        }
    }
}

impl<'de, 'a> MapAccess<'de> for ObjectAccess<'a>
where
    'a: 'de,
{
    type Error = ArenaDeError;

    fn next_key_seed<K>(&mut self, seed: K) -> Result<Option<K::Value>, Self::Error>
    where
        K: de::DeserializeSeed<'de>,
    {
        if self.index >= self.len {
            return Ok(None);
        }
        let pair = self
            .arena
            .pairs
            .get(self.start + self.index)
            .ok_or_else(|| ArenaDeError::custom("invalid object index"))?;
        let key = self
            .arena
            .get_key(pair.key)
            .ok_or_else(|| ArenaDeError::custom("invalid object key"))?;
        seed.deserialize(key.into_deserializer()).map(Some)
    }

    fn next_value_seed<V>(&mut self, seed: V) -> Result<V::Value, Self::Error>
    where
        V: de::DeserializeSeed<'de>,
    {
        let pair = self
            .arena
            .pairs
            .get(self.start + self.index)
            .ok_or_else(|| ArenaDeError::custom("invalid object index"))?;
        self.index += 1;
        let mut de = ArenaDeserializer::new(self.arena, pair.value);
        seed.deserialize(&mut de)
    }

    fn size_hint(&self) -> Option<usize> {
        Some(self.len - self.index)
    }
}

fn parse_number_str<'a>(
    arena: &'a ArenaView<'a>,
    node: &crate::arena::Node,
) -> Result<&'a str, ArenaDeError> {
    if node.kind != NodeKind::Number {
        return Err(ArenaDeError::custom("invalid number payload"));
    }
    arena
        .node_text(node)
        .ok_or_else(|| ArenaDeError::custom("invalid number span"))
}

fn parse_i64(arena: &ArenaView<'_>, node: &crate::arena::Node) -> Result<i64, ArenaDeError> {
    if let NodeData::Number(value) = node.data {
        return i64::try_from(value).map_err(|_| ArenaDeError::custom("invalid i64"));
    }
    let s = parse_number_str(arena, node)?;
    s.parse::<i64>()
        .map_err(|_| ArenaDeError::custom("invalid i64"))
}

fn parse_u64(arena: &ArenaView<'_>, node: &crate::arena::Node) -> Result<u64, ArenaDeError> {
    if let NodeData::Number(value) = node.data {
        return Ok(value as u64);
    }
    let s = parse_number_str(arena, node)?;
    s.parse::<u64>()
        .map_err(|_| ArenaDeError::custom("invalid u64"))
}

fn parse_f64(arena: &ArenaView<'_>, node: &crate::arena::Node) -> Result<f64, ArenaDeError> {
    if let NodeData::Number(value) = node.data {
        return Ok(value as f64);
    }
    let s = parse_number_str(arena, node)?;
    s.parse::<f64>()
        .map_err(|_| ArenaDeError::custom("invalid f64"))
}

// Wide integer conversions use the original lexeme, including for cached values.
// This also preserves range checking for numbers too large for the cache.
fn parse_i128(arena: &ArenaView<'_>, node: &crate::arena::Node) -> Result<i128, ArenaDeError> {
    let s = parse_number_str(arena, node)?;
    s.parse::<i128>()
        .map_err(|_| ArenaDeError::custom("invalid i128"))
}

fn parse_u128(arena: &ArenaView<'_>, node: &crate::arena::Node) -> Result<u128, ArenaDeError> {
    let s = parse_number_str(arena, node)?;
    s.parse::<u128>()
        .map_err(|_| ArenaDeError::custom("invalid u128"))
}

fn parse_i64_checked<T>(arena: &ArenaView<'_>, node: &crate::arena::Node) -> Result<T, ArenaDeError>
where
    T: TryFrom<i64>,
{
    let value = parse_i64(arena, node)?;
    T::try_from(value).map_err(|_| ArenaDeError::custom("out of range"))
}

fn parse_u64_checked<T>(arena: &ArenaView<'_>, node: &crate::arena::Node) -> Result<T, ArenaDeError>
where
    T: TryFrom<u64>,
{
    let value = parse_u64(arena, node)?;
    T::try_from(value).map_err(|_| ArenaDeError::custom("out of range"))
}
