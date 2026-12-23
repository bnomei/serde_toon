//! TOON number spelling shared by document collection and number canonicalization.
//! Integers representable as i64 or u64 stay exact. Floating-point output uses plain
//! decimal notation, folds negative zero to zero, and maps non-finite values to `null`.

use serde_json::Number;
use smallvec::SmallVec;

use crate::text::string::ByteSink;

pub fn format_json_number(number: &Number) -> String {
    let mut out = Vec::with_capacity(32);
    append_json_number(&mut out, number);
    String::from_utf8(out).unwrap_or_else(|_| "null".to_string())
}

pub fn append_json_number(out: &mut Vec<u8>, number: &Number) {
    append_json_number_bytes(out, number);
}

/// Appends through the first available i64, u64, or f64 representation.
/// Arbitrary-precision numbers can therefore round through f64; if no representation
/// is available, appends `null` rather than preserving the original JSON token.
pub fn append_json_number_bytes<B: ByteSink>(out: &mut B, number: &Number) {
    if let Some(value) = number.as_i64() {
        let mut buffer = itoa::Buffer::new();
        out.extend_bytes(buffer.format(value).as_bytes());
        return;
    }
    if let Some(value) = number.as_u64() {
        let mut buffer = itoa::Buffer::new();
        out.extend_bytes(buffer.format(value).as_bytes());
        return;
    }
    if let Some(value) = number.as_f64() {
        append_f64(out, value);
        return;
    }
    out.extend_bytes(b"null");
}

/// Appends shortest-round-trip digits expanded to plain decimal, without a `.0` suffix.
/// Both zero signs become `0`; NaN and infinities become `null`.
pub(crate) fn append_f64<B: ByteSink>(out: &mut B, value: f64) {
    if !value.is_finite() {
        out.extend_bytes(b"null");
        return;
    }
    if value == 0.0 {
        out.push_byte(b'0');
        return;
    }
    let mut buffer = zmij::Buffer::new();
    let raw = buffer.format_finite(value);
    let bytes = raw.as_bytes();
    // The shortest significand needs no fractional-zero trimming beyond the formatter's
    // integral `.0` suffix. Zeros in an integer's magnitude must be preserved.
    if let Some(integer) = bytes.strip_suffix(b".0") {
        out.extend_bytes(integer);
    } else {
        // An exponent has at most a sign and three digits.
        match bytes {
            [.., b'e', _] | [.., b'e', _, _] | [.., b'e', _, _, _] | [.., b'e', _, _, _, _] => {
                expand_exponent_into(out, raw)
            }
            _ => out.extend_bytes(bytes),
        }
    }
}

/// Expands trusted finite formatter output, not arbitrary numeric input.
/// The f64 exponent range bounds both exponent arithmetic and inserted zero padding.
fn expand_exponent_into<B: ByteSink>(out: &mut B, raw: &str) {
    let bytes = raw.as_bytes();
    let mut i = 0;
    let mut negative = false;
    if bytes.get(i) == Some(&b'-') {
        negative = true;
        i += 1;
    }

    let mut digits: SmallVec<[u8; 32]> = SmallVec::new();
    let mut dot_pos = None;
    while i < bytes.len() {
        match bytes[i] {
            b'0'..=b'9' => {
                digits.push(bytes[i]);
                i += 1;
            }
            b'.' => {
                dot_pos = Some(digits.len());
                i += 1;
            }
            b'e' | b'E' => {
                i += 1;
                break;
            }
            _ => {
                i += 1;
            }
        }
    }

    let mut exp_sign = 1i32;
    if i < bytes.len() {
        if bytes[i] == b'-' {
            exp_sign = -1;
            i += 1;
        } else if bytes[i] == b'+' {
            i += 1;
        }
    }

    let mut exp: i32 = 0;
    while i < bytes.len() {
        if let b'0'..=b'9' = bytes[i] {
            exp = exp
                .saturating_mul(10)
                .saturating_add((bytes[i] - b'0') as i32);
        }
        i += 1;
    }
    exp *= exp_sign;

    let dot_pos = dot_pos.unwrap_or(digits.len());
    let new_pos = dot_pos as i32 + exp;
    if negative {
        out.push_byte(b'-');
    }

    if new_pos <= 0 {
        out.push_byte(b'0');
        out.push_byte(b'.');
        for _ in 0..(-new_pos) {
            out.push_byte(b'0');
        }
        out.extend_bytes(&digits);
        return;
    }

    let new_pos = new_pos as usize;
    if new_pos >= digits.len() {
        out.extend_bytes(&digits);
        for _ in 0..(new_pos - digits.len()) {
            out.push_byte(b'0');
        }
        return;
    }

    out.extend_bytes(&digits[..new_pos]);
    out.push_byte(b'.');
    out.extend_bytes(&digits[new_pos..]);
}
