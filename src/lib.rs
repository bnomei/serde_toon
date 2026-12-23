//! Encode Serde values as TOON 4.1 and decode TOON into owned Rust types.
//!
//! Use [`from_str`] for a known type or [`decode_to_value`] for a dynamic document
//! with normalized numbers. [`from_reader_streaming`] avoids buffering the source
//! text, but still builds the whole decoded document before returning.
//!
//! # Examples
//!
//! Quick encode/decode:
//!
//! ```rust
//! use serde::Serialize;
//! use serde_toon::toon;
//!
//! #[derive(Serialize)]
//! struct User {
//!     name: String,
//!     age: u32,
//! }
//!
//! let user = User {
//!     name: "Ada Lovelace".to_string(),
//!     age: 37,
//! };
//! let toon = toon!(encode: user)?;
//! let toon_from_json = toon!(encode_json: r#"{"name":"Grace Hopper"}"#)?;
//! let value = toon!("name: Ada Lovelace")?;
//! assert_eq!(toon, "name: Ada Lovelace\nage: 37");
//! assert_eq!(toon_from_json, "name: Grace Hopper");
//! assert_eq!(value, serde_json::json!({"name": "Ada Lovelace"}));
//! # Ok::<(), serde_toon::Error>(())
//! ```
//!
//! Encode to TOON:
//!
//! ```rust
//! use serde::{Deserialize, Serialize};
//! use serde_toon::to_string;
//!
//! #[derive(Debug, Serialize, Deserialize, PartialEq)]
//! struct User {
//!     name: String,
//!     age: u32,
//! }
//!
//! let user = User {
//!     name: "Ada Lovelace".to_string(),
//!     age: 37,
//! };
//!
//! let toon = to_string(&user)?;
//! assert_eq!(toon, "name: Ada Lovelace\nage: 37");
//! # Ok::<(), serde_toon::Error>(())
//! ```
//!
//! Decode back:
//!
//! ```rust
//! use serde::Deserialize;
//! use serde_toon::from_str;
//!
//! #[derive(Debug, Deserialize, PartialEq)]
//! struct User {
//!     name: String,
//!     age: u32,
//! }
//!
//! let toon = "name: Ada Lovelace\nage: 37";
//! let round_trip: User = from_str(toon)?;
//! assert_eq!(
//!     round_trip,
//!     User {
//!         name: "Ada Lovelace".to_string(),
//!         age: 37
//!     }
//! );
//! # Ok::<(), serde_toon::Error>(())
//! ```
//!
//! JSON string round-trip:
//!
//! ```rust
//! use serde_toon::{from_str, to_string_from_json_str};
//!
//! let json = r#"{"name":"Grace Hopper","field":"computer science","year":1952}"#;
//! let toon = to_string_from_json_str(json)?;
//! assert_eq!(
//!     toon,
//!     "name: Grace Hopper\nfield: computer science\nyear: 1952"
//! );
//!
//! let back_to_json = serde_json::to_string(&from_str::<serde_json::Value>(&toon)?)?;
//! assert_eq!(back_to_json, json);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! Untyped values:
//!
//! ```rust
//! use serde_toon::Value;
//!
//! let value: Value = serde_toon::from_str("name: Margaret Hamilton\nage: 32")?;
//! assert_eq!(value, serde_json::json!({"name": "Margaret Hamilton", "age": 32}));
//! # Ok::<(), serde_toon::Error>(())
//! ```
//!
//! Custom options:
//!
//! ```rust
//! use serde_toon::{Delimiter, EncodeOptions, Indent};
//!
//! let opts = EncodeOptions::new()
//!     .with_indent(Indent::spaces(4))
//!     .with_delimiter(Delimiter::Pipe);
//! let toon = serde_toon::to_string_with_options(&serde_json::json!({"items": ["a", "b"]}), &opts)?;
//! assert_eq!(toon, "items[2|]: a|b");
//! # Ok::<(), serde_toon::Error>(())
//! ```
//!
//! # Removed APIs
//!
//! ```compile_fail
//! use serde_toon::tabular;
//! ```

pub mod arena;
pub mod canonical;
pub mod decode;
pub mod encode;
pub mod error;
pub mod num;
pub mod options;
pub mod text;

use std::io::{BufRead, Read, Write};

pub use crate::error::{Error, ErrorKind, ErrorStage, Location};
pub use crate::options::{DecodeOptions, Delimiter, EncodeOptions, Indent};
pub use canonical::{encode_canonical, CanonicalProfile};
use serde::de::DeserializeOwned;
use serde::Serialize;
pub use serde_json::Value;

pub type Result<T> = std::result::Result<T, Error>;

/// Encode one TOON document with two-space indentation and comma delimiters.
pub fn to_string<T: Serialize>(value: &T) -> Result<String> {
    to_string_with_options(value, &EncodeOptions::default())
}

/// Encode one TOON document with the requested indentation and delimiter.
pub fn to_string_with_options<T: Serialize>(value: &T, options: &EncodeOptions) -> Result<String> {
    encode::to_string(value, options)
}

/// Replace `out` with TOON, reusing its allocation. Serialization errors leave it unchanged.
pub fn to_string_into<T: Serialize>(value: &T, out: &mut String) -> Result<()> {
    to_string_into_with_options(value, &EncodeOptions::default(), out)
}

/// Like [`to_string_into`], with explicit formatting. Invalid options leave `out` unchanged.
pub fn to_string_into_with_options<T: Serialize>(
    value: &T,
    options: &EncodeOptions,
    out: &mut String,
) -> Result<()> {
    encode::to_string_into(value, options, out)
}

/// Convert JSON text to TOON without requiring the caller to parse a [`Value`].
pub fn to_string_from_json_str(input: &str) -> Result<String> {
    to_string_from_json_str_with_options(input, &EncodeOptions::default())
}

/// Convert JSON text to TOON with explicit formatting. Invalid JSON is a serialization error.
pub fn to_string_from_json_str_with_options(
    input: &str,
    options: &EncodeOptions,
) -> Result<String> {
    encode::to_string_from_json_str(input, options)
}

/// Return the UTF-8 bytes of the document produced by [`to_string`].
pub fn to_vec<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    to_vec_with_options(value, &EncodeOptions::default())
}

/// Return the UTF-8 bytes of the document produced by [`to_string_with_options`].
pub fn to_vec_with_options<T: Serialize>(value: &T, options: &EncodeOptions) -> Result<Vec<u8>> {
    encode::to_vec(value, options)
}

/// Collect the document in memory, then write TOON in chunks.
/// A write error can leave a partial document. The caller owns flushing the writer.
pub fn to_writer<T: Serialize, W: Write>(writer: W, value: &T) -> Result<()> {
    to_writer_with_options(writer, value, &EncodeOptions::default())
}

/// Like [`to_writer`], with explicit formatting. Serialization finishes before the first write.
pub fn to_writer_with_options<T: Serialize, W: Write>(
    writer: W,
    value: &T,
    options: &EncodeOptions,
) -> Result<()> {
    encode::to_writer(writer, value, options)
}

/// Decode TOON into an owned type with strict count and row-width checks.
pub fn from_str<T: DeserializeOwned>(input: &str) -> Result<T> {
    from_str_with_options(input, &DecodeOptions::default())
}

/// Decode TOON with explicit indentation and strictness settings.
pub fn from_str_with_options<T: DeserializeOwned>(
    input: &str,
    options: &DecodeOptions,
) -> Result<T> {
    decode::from_str(input, options)
}

/// Decode a root array in input order. Large documents can distribute element
/// deserialization across Rayon workers after parsing.
#[cfg(feature = "parallel")]
pub fn from_str_parallel<T: DeserializeOwned + Send>(input: &str) -> Result<Vec<T>> {
    from_str_parallel_with_options(input, &DecodeOptions::default())
}

/// Like [`from_str_parallel`], with explicit decoding options.
#[cfg(feature = "parallel")]
pub fn from_str_parallel_with_options<T: DeserializeOwned + Send>(
    input: &str,
    options: &DecodeOptions,
) -> Result<Vec<T>> {
    decode::from_str_parallel(input, options)
}

/// Check that the bytes are UTF-8, then decode them as TOON with [`from_str`].
pub fn from_slice<T: DeserializeOwned>(input: &[u8]) -> Result<T> {
    from_slice_with_options(input, &DecodeOptions::default())
}

/// Decode UTF-8 TOON bytes with explicit decoding options.
pub fn from_slice_with_options<T: DeserializeOwned>(
    input: &[u8],
    options: &DecodeOptions,
) -> Result<T> {
    decode::from_slice(input, options)
}

/// Decode a value from a reader by buffering the entire input into memory.
///
/// `from_reader` reads all bytes from `reader` into a `Vec<u8>` before decoding, so
/// large or untrusted inputs can exhaust memory. [`from_reader_streaming`] and
/// [`from_reader_streaming_with_options`] read line by line and keep the decoded value
/// in memory, but not the text. See [`DecodeOptions`] for alternate decoding behavior.
pub fn from_reader<T: DeserializeOwned, R: Read>(reader: R) -> Result<T> {
    from_reader_with_options(reader, &DecodeOptions::default())
}

/// Decode a value from a reader with explicit [`DecodeOptions`].
///
/// This buffers the entire input into memory, so large or untrusted inputs can
/// exhaust memory. [`from_reader_streaming_with_options`] (or
/// [`from_reader_streaming`] with defaults) reads line by line and keeps the decoded
/// value in memory, but not the text.
pub fn from_reader_with_options<T: DeserializeOwned, R: Read>(
    reader: R,
    options: &DecodeOptions,
) -> Result<T> {
    decode::from_reader(reader, options)
}

/// Read TOON line by line until EOF. The decoder builds a complete [`Value`]
/// before converting it to `T`, so this does not yield individual rows.
pub fn from_reader_streaming<T: DeserializeOwned, R: BufRead>(reader: R) -> Result<T> {
    from_reader_streaming_with_options(reader, &DecodeOptions::default())
}

/// Like [`from_reader_streaming`], with explicit decoding options.
pub fn from_reader_streaming_with_options<T: DeserializeOwned, R: BufRead>(
    reader: R,
    options: &DecodeOptions,
) -> Result<T> {
    decode::from_reader_streaming(reader, options)
}

/// Decode TOON with normalized numbers. For example, `-0` becomes integer `0`,
/// whereas `from_str::<Value>` preserves floating-point negative zero.
pub fn decode_to_value(input: &str) -> Result<Value> {
    decode_to_value_with_options(input, &DecodeOptions::default())
}

/// Apply [`decode_to_value`] number normalization with explicit TOON parsing options.
pub fn decode_to_value_with_options(input: &str, options: &DecodeOptions) -> Result<Value> {
    decode::from_str_canonical(input, options)
}

/// Parse JSON or TOON and normalize numbers. Ambiguous input is tried as JSON first.
pub fn decode_to_value_auto<S: AsRef<str>>(input: S) -> Result<Value> {
    decode_to_value_auto_with_options(input, &DecodeOptions::default())
}

/// Like [`decode_to_value_auto`]. The options apply only to the TOON parser.
pub fn decode_to_value_auto_with_options<S: AsRef<str>>(
    input: S,
    options: &DecodeOptions,
) -> Result<Value> {
    let input = input.as_ref();
    match detect_auto_kind(input) {
        AutoDetectKind::Json | AutoDetectKind::Uncertain => {
            match serde_json::from_str::<Value>(input) {
                Ok(value) => Ok(canonicalize_numbers(value)),
                Err(json_err) => match decode_to_value_with_options(input, options) {
                    Ok(value) => Ok(value),
                    Err(toon_err) => Err(auto_detect_error(json_err, toon_err)),
                },
            }
        }
        AutoDetectKind::Toon => match decode_to_value_with_options(input, options) {
            Ok(value) => Ok(value),
            Err(toon_err) => match serde_json::from_str::<Value>(input) {
                Ok(value) => Ok(canonicalize_numbers(value)),
                Err(json_err) => Err(auto_detect_error(json_err, toon_err)),
            },
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AutoDetectKind {
    Json,
    Toon,
    Uncertain,
}

fn detect_auto_kind(input: &str) -> AutoDetectKind {
    let Some(ch) = input.chars().find(|ch| !ch.is_whitespace()) else {
        return AutoDetectKind::Uncertain;
    };
    if ch.is_ascii_alphabetic() || ch == '_' {
        return AutoDetectKind::Toon;
    }
    if is_root_array_header(input) {
        return AutoDetectKind::Toon;
    }
    // Both key detectors require a colon. Skip their scans on long scalar arrays.
    if ch == '[' && input.len() >= 64 && memchr::memchr(b':', input.as_bytes()).is_none() {
        return AutoDetectKind::Uncertain;
    }
    let json_key = if matches!(ch, '{' | '[') {
        find_json_quoted_key(input)
    } else {
        None
    };
    // Only a TOON key before the first JSON key can take precedence.
    if has_toon_key_token(&input[..json_key.unwrap_or(input.len())]) {
        AutoDetectKind::Toon
    } else if json_key.is_some() {
        AutoDetectKind::Json
    } else {
        AutoDetectKind::Uncertain
    }
}

/// Whether the input starts like `[3]{` or `[3]:`, where JSON would have to end after `]`.
fn is_root_array_header(input: &str) -> bool {
    let Some(rest) = input.trim_start().strip_prefix('[') else {
        return false;
    };
    let rest = rest.trim_start_matches(|ch: char| ch.is_ascii_digit());
    let rest = rest.strip_prefix(['|', '\t']).unwrap_or(rest);
    rest.starts_with("]{") || rest.starts_with("]:")
}

fn find_json_quoted_key(input: &str) -> Option<usize> {
    let bytes = input.as_bytes();
    let mut at = 0;
    loop {
        let start = at + memchr::memchr(b'"', &bytes[at..])?;
        at = decode::skip_quoted(bytes, start + 1)?;
        let is_space = |byte: &u8| matches!(byte, b' ' | b'\t' | b'\r' | b'\n');
        at += bytes[at..].iter().position(|byte| !is_space(byte))?;
        if bytes[at] == b':' {
            return Some(start);
        }
    }
}

fn has_toon_key_token(input: &str) -> bool {
    for line in input.split_terminator('\n') {
        let bytes = line.as_bytes();
        let mut idx = 0;
        while idx < bytes.len() && matches!(bytes[idx], b' ' | b'\t' | b'\r') {
            idx += 1;
        }
        if idx < bytes.len() && is_ident_start_byte(bytes[idx]) {
            idx += 1;
            while idx < bytes.len() && is_ident_continue_byte(bytes[idx]) {
                idx += 1;
            }
            while idx < bytes.len() && matches!(bytes[idx], b' ' | b'\t') {
                idx += 1;
            }
            if idx < bytes.len() && bytes[idx] == b':' {
                return true;
            }
        }
    }
    false
}

fn is_ident_start_byte(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_'
}

fn is_ident_continue_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'.'
}

fn auto_detect_error(json_err: serde_json::Error, toon_err: Error) -> Error {
    Error::decode(format!(
        "input is neither valid JSON nor TOON: json error: {json_err}; toon error: {toon_err}"
    ))
}

fn canonicalize_numbers(mut value: Value) -> Value {
    canonicalize_numbers_in_place(&mut value);
    value
}

fn canonicalize_numbers_in_place(value: &mut Value) {
    match value {
        Value::Array(items) => {
            for item in items {
                canonicalize_numbers_in_place(item);
            }
        }
        Value::Object(map) => {
            for item in map.values_mut() {
                canonicalize_numbers_in_place(item);
            }
        }
        Value::Number(number) => canonicalize_number(number),
        _ => {}
    }
}

fn canonicalize_number(number: &mut serde_json::Number) {
    // Rebuild integers: arbitrary_precision can store a spelling such as "-0".
    if let Some(integer) = number.as_i64() {
        *number = integer.into();
        return;
    }
    if let Some(integer) = number.as_u64() {
        *number = integer.into();
        return;
    }
    // Below 2^53 an integral float has one exact integer. From 1e-5 to 1e16 any
    // other float already prints as a plain decimal.
    const MAX_EXACT: f64 = 9_007_199_254_740_992.0;
    if let Some(float) = number.as_f64() {
        if float.abs() <= MAX_EXACT && float.fract() == 0.0 {
            *number = (float as i64).into();
            return;
        }
        if (1e-5..1e16).contains(&float.abs()) && float.fract() != 0.0 {
            // Rebuild it too: arbitrary_precision keeps spellings such as "1.50".
            if let Some(canonical) = serde_json::Number::from_f64(float) {
                *number = canonical;
            }
            return;
        }
    }
    let canonical = crate::num::number::format_json_number(number);
    if let Ok(Value::Number(parsed)) = serde_json::from_str::<Value>(&canonical) {
        *number = parsed;
    }
}

/// Check TOON syntax and reject trailing ASCII spaces on non-comment lines.
/// This does not require the encoder's canonical spelling.
pub fn validate_str(input: &str) -> Result<()> {
    validate_str_with_options(input, &DecodeOptions::default())
}

/// Apply [`validate_str`] checks with explicit indentation and strictness settings.
pub fn validate_str_with_options(input: &str, options: &DecodeOptions) -> Result<()> {
    decode::validate_str(input, options)
}

#[macro_export]
/// Parse a JSON or TOON string into a `serde_json::Value`, or encode values into TOON.
///
/// The unprefixed form calls [`decode_to_value_auto`]. The `encode:` and
/// `encode_json:` forms return TOON text instead.
///
/// # Examples
///
/// ```rust
/// use serde_toon::toon;
///
/// let value = toon!("name: \"Snoopy\"\nage: 5")?;
/// assert_eq!(value, serde_json::json!({"name": "Snoopy", "age": 5}));
/// # Ok::<(), serde_toon::Error>(())
/// ```
///
/// ```rust
/// use serde_toon::toon;
///
/// let toon = toon!(encode_json: r#"{"name":"Grace Hopper"}"#)?;
/// assert_eq!(toon, "name: Grace Hopper");
/// # Ok::<(), serde_toon::Error>(())
/// ```
macro_rules! toon {
    (encode: $input:expr) => {
        $crate::to_string(&$input)
    };
    (encode: $input:expr, $options:expr) => {
        $crate::to_string_with_options(&$input, $options)
    };
    (encode_json: $input:expr) => {
        $crate::to_string_from_json_str($input)
    };
    (encode_json: $input:expr, $options:expr) => {
        $crate::to_string_from_json_str_with_options($input, $options)
    };
    ($input:expr) => {
        $crate::decode_to_value_auto($input)
    };
    ($input:expr, $options:expr) => {
        $crate::decode_to_value_auto_with_options($input, $options)
    };
}
