//! Canonical-profile encoding through the shared TOON layout and number formatter.
//! Object order comes from the supplied `Value`; this layer does not sort keys.

pub mod profile;

use serde_json::Value;

use crate::{encode, Delimiter, EncodeOptions, Indent, Result};

pub use profile::{CanonicalDelimiter, CanonicalProfile};

/// Encodes an existing JSON value directly, without serializing it into another `Value`.
/// A zero indentation width is rejected by the shared encoder.
pub fn encode_canonical(value: &Value, profile: CanonicalProfile) -> Result<String> {
    let options = EncodeOptions {
        indent: Indent::Spaces(profile.indent_spaces),
        delimiter: match profile.delimiter {
            CanonicalDelimiter::Comma => Delimiter::Comma,
            CanonicalDelimiter::Tab => Delimiter::Tab,
            CanonicalDelimiter::Pipe => Delimiter::Pipe,
        },
    };
    encode::value_to_string(value, &options)
}
