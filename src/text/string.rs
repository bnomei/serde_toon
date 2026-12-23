use memchr::memchr;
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
    table
};

/// Returns whether `value` needs quotes and, if so, whether it also needs escapes.
pub fn analyze_string(value: &str, delimiter: char) -> (bool, bool) {
    let bytes = value.as_bytes();
    let (Some(&first), Some(&last)) = (bytes.first(), bytes.last()) else {
        return (true, false);
    };
    let classes = bytes
        .iter()
        .fold(0, |classes, &byte| classes | CLASS[byte as usize]);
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
            _ => value.starts_with('\u{feff}'),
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

pub fn escape_string_into_bytes<B: ByteSink>(out: &mut B, value: &str) {
    let bytes = value.as_bytes();
    let mut start = 0;
    for (idx, &byte) in bytes.iter().enumerate() {
        if CLASS[byte as usize] & ESCAPE == 0 {
            continue;
        }
        out.extend_bytes(&bytes[start..idx]);
        start = idx + 1;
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
    out.extend_bytes(&bytes[start..]);
}

pub fn is_canonical_unquoted_key(key: &str) -> bool {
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
        .all(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'.')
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
