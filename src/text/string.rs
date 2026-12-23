//! TOON scalar quoting, UTF-8-preserving escaping, and key classification.
//! Scalar strings and object keys use different unquoted grammars; key tags only
//! filter equality candidates and never replace comparison of the complete key.

use memchr::{memchr, memchr3};
use smallvec::SmallVec;

pub trait ByteSink {
    fn push_byte(&mut self, byte: u8);
    fn extend_bytes(&mut self, bytes: &[u8]);
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn truncate(&mut self, len: usize);
    fn last_byte(&self) -> Option<u8>;
    fn pop_byte(&mut self) -> Option<u8>;
    fn as_slice(&self) -> &[u8];
}

impl ByteSink for Vec<u8> {
    fn push_byte(&mut self, byte: u8) {
        self.push(byte);
    }

    fn extend_bytes(&mut self, bytes: &[u8]) {
        self.extend_from_slice(bytes);
    }

    fn len(&self) -> usize {
        Vec::len(self)
    }

    fn truncate(&mut self, len: usize) {
        Vec::truncate(self, len);
    }

    fn last_byte(&self) -> Option<u8> {
        self.last().copied()
    }

    fn pop_byte(&mut self) -> Option<u8> {
        self.pop()
    }

    fn as_slice(&self) -> &[u8] {
        self.as_slice()
    }
}

macro_rules! impl_bytesink_for_smallvec {
    ($len:expr) => {
        impl ByteSink for SmallVec<[u8; $len]> {
            fn push_byte(&mut self, byte: u8) {
                self.push(byte);
            }

            fn extend_bytes(&mut self, bytes: &[u8]) {
                self.extend_from_slice(bytes);
            }

            fn len(&self) -> usize {
                SmallVec::len(self)
            }

            fn truncate(&mut self, len: usize) {
                SmallVec::truncate(self, len);
            }

            fn last_byte(&self) -> Option<u8> {
                self.last().copied()
            }

            fn pop_byte(&mut self) -> Option<u8> {
                self.pop()
            }

            fn as_slice(&self) -> &[u8] {
                self.as_slice()
            }
        }
    };
}

impl_bytesink_for_smallvec!(32);
impl_bytesink_for_smallvec!(256);

/// Byte classes that decide how a string is written. A tab is a control character.
const ESCAPE: u8 = 1;
const STRUCTURE: u8 = 2;
const COMMA: u8 = 4;
const PIPE: u8 = 8;
/// May appear in a key without quotes.
const KEY: u8 = 16;

const CLASS: [u8; 256] = {
    let mut table = [0; 256];
    let mut byte = 0;
    while byte < 0x20 {
        table[byte] = ESCAPE;
        byte += 1;
    }
    table[b'"' as usize] = ESCAPE;
    table[b'\\' as usize] = ESCAPE;
    table[b'[' as usize] = STRUCTURE;
    table[b']' as usize] = STRUCTURE;
    table[b'{' as usize] = STRUCTURE;
    table[b'}' as usize] = STRUCTURE;
    table[b':' as usize] = STRUCTURE;
    table[b',' as usize] = COMMA;
    table[b'|' as usize] = PIPE;
    table[b'_' as usize] = KEY;
    table[b'.' as usize] = KEY;
    let mut byte = 0;
    while byte < 128 {
        if (byte as u8).is_ascii_alphanumeric() {
            table[byte] = KEY;
        }
        byte += 1;
    }
    table
};

/// Returns whether `value` needs quotes and, if so, whether it also needs escapes.
/// Escape requirements always imply quotes. Numeric-looking strings are quoted
/// conservatively; this is not a numeric parser. Encoder delimiters are comma, pipe, or tab.
pub fn analyze_string(value: &str, delimiter: char) -> (bool, bool) {
    let bytes = value.as_bytes();
    let (Some(&first), Some(&last)) = (bytes.first(), bytes.last()) else {
        return (true, false);
    };
    let classes = if bytes.len() <= 64 || !delimiter.is_ascii() {
        bytes
            .iter()
            .fold(0, |classes, &byte| classes | CLASS[byte as usize])
    } else if find_escape(bytes).is_some() {
        // Long strings use an escape scan before the separate structural/delimiter scans.
        // Any escape already implies both flags, so no further classification is needed.
        ESCAPE
    } else if memchr3(delimiter as u8, b':', b'[', bytes).is_some()
        || memchr3(b']', b'{', b'}', bytes).is_some()
    {
        STRUCTURE
    } else {
        0
    };
    if classes & ESCAPE != 0 {
        return (true, true);
    }
    let has_delimiter = match delimiter {
        ',' => classes & COMMA != 0,
        '|' => classes & PIPE != 0,
        '\t' => false,
        // The ASCII-value path historically compares the delimiter's low byte.
        _ if delimiter.is_ascii() || value.is_ascii() => memchr(delimiter as u8, bytes).is_some(),
        _ => value.contains(delimiter),
    };
    let needs_quote = has_delimiter
        || classes & STRUCTURE != 0
        || last == b' '
        || match first {
            b' ' | b'-' | b'#' => true,
            b'0' if bytes.get(1).is_some_and(u8::is_ascii_digit) => true,
            b'0'..=b'9' | b'+' => is_numeric_like(value),
            b't' | b'f' | b'n' => is_keyword(value),
            0xEF => value.starts_with('\u{feff}'),
            _ => false,
        };
    (needs_quote, false)
}

pub fn escape_string_into(out: &mut String, value: &str) {
    let bytes = value.as_bytes();
    let mut start = 0;
    for (idx, byte) in bytes.iter().enumerate() {
        let escaped = match byte {
            b'\n' => "\\n",
            b'\r' => "\\r",
            b'\t' => "\\t",
            b'"' => "\\\"",
            b'\\' => "\\\\",
            0x00..=0x1f => {
                if start < idx {
                    out.push_str(&value[start..idx]);
                }
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{byte:04x}");
                start = idx + 1;
                continue;
            }
            _ => continue,
        };
        if start < idx {
            out.push_str(&value[start..idx]);
        }
        out.push_str(escaped);
        start = idx + 1;
    }
    if start < value.len() {
        out.push_str(&value[start..]);
    }
}

/// Appends escaped string contents without surrounding quotes.
/// Only ASCII controls, quotes, and backslashes are replaced; all multibyte UTF-8
/// sequences are copied intact, so appending to valid UTF-8 preserves its validity.
pub fn escape_string_into_bytes<B: ByteSink>(out: &mut B, value: &str) {
    let mut rest = value.as_bytes();
    while let Some(at) = find_escape(rest) {
        out.extend_bytes(&rest[..at]);
        let byte = rest[at];
        rest = &rest[at + 1..];
        match byte {
            b'\n' => out.extend_bytes(b"\\n"),
            b'\r' => out.extend_bytes(b"\\r"),
            b'\t' => out.extend_bytes(b"\\t"),
            b'"' => out.extend_bytes(b"\\\""),
            b'\\' => out.extend_bytes(b"\\\\"),
            _ => {
                const HEX: &[u8; 16] = b"0123456789abcdef";
                out.extend_bytes(b"\\u00");
                out.extend_bytes(&[HEX[(byte >> 4) as usize], HEX[(byte & 15) as usize]]);
            }
        }
    }
    out.extend_bytes(rest);
}

fn find_escape(bytes: &[u8]) -> Option<usize> {
    let needs_escape = |byte: u8| (byte < b' ') | (byte == b'"') | (byte == b'\\');
    let mut at = 0;
    for chunk in bytes.as_chunks::<16>().0 {
        // A full-chunk reduction permits vectorization; the scalar scan below finds
        // the first escape in the matching chunk or the remaining short tail.
        if chunk
            .iter()
            .fold(false, |found, &byte| found | needs_escape(byte))
        {
            break;
        }
        at += chunk.len();
    }
    let offset = bytes[at..].iter().position(|&byte| needs_escape(byte))?;
    Some(at + offset)
}

pub fn is_canonical_unquoted_key(key: &str) -> bool {
    let bytes = key.as_bytes();
    let starts_well = matches!(bytes, [first, ..] if first.is_ascii_alphabetic() || *first == b'_');
    starts_well
        && bytes
            .iter()
            .fold(KEY, |classes, &byte| classes & CLASS[byte as usize])
            != 0
}

/// Cheap equality prefilter using key length and trailing bytes.
/// Equal keys have equal tags, but collisions require a full byte comparison.
pub(crate) fn key_tag(bytes: &[u8]) -> u64 {
    let tail = if let Some(tail) = bytes.last_chunk() {
        u64::from_le_bytes(*tail)
    } else if let (Some(head), Some(tail)) = (bytes.first_chunk(), bytes.last_chunk()) {
        u64::from(u32::from_le_bytes(*head)) << 32 | u64::from(u32::from_le_bytes(*tail))
    } else {
        bytes
            .iter()
            .fold(0, |tail, &byte| tail << 8 | u64::from(byte))
    };
    tail.wrapping_add((bytes.len() as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15))
}

pub fn is_identifier_segment(key: &str) -> bool {
    let bytes = key.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    let first = bytes[0];
    if !first.is_ascii_alphabetic() && first != b'_' {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

fn is_keyword(value: &str) -> bool {
    matches!(value, "true" | "false" | "null")
}

fn is_numeric_like(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    let mut i = 0;
    if matches!(bytes[0], b'-' | b'+') {
        i = 1;
    }
    if i >= bytes.len() {
        return false;
    }
    let first = bytes[i];
    if !first.is_ascii_digit() {
        return false;
    }
    bytes[i..].iter().all(|b| {
        b.is_ascii_digit() || *b == b'.' || *b == b'e' || *b == b'E' || *b == b'+' || *b == b'-'
    })
}
