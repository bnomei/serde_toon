//! Typed values must encode exactly like their `serde_json::to_value` tree.
use std::collections::BTreeMap;

use rstest::rstest;
use serde::ser::{SerializeMap, SerializeSeq};
use serde::{Serialize, Serializer};

/// Repeats a key, as `#[serde(flatten)]` can. The last value wins, in first position.
struct Repeated(usize);

impl Serialize for Repeated {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        for index in 0..self.0 {
            map.serialize_entry(&format!("k{index}"), &index)?;
        }
        map.serialize_entry("k0", &["last"])?;
        map.end()
    }
}

struct Bytes;

impl Serialize for Bytes {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bytes(&[0, 255])
    }
}

/// A `Serialize` impl may call the encoder itself.
struct Reentrant;

impl Serialize for Reentrant {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(None)?;
        for value in ["a", "b"] {
            let inner = serde_toon::to_string(&[value]).map_err(serde::ser::Error::custom)?;
            seq.serialize_element(&inner)?;
        }
        seq.end()
    }
}

#[derive(Serialize)]
enum Shape {
    Unit,
    Newtype(f32),
    Tuple(u8, Option<bool>),
    Struct { x: i128, y: char },
}

#[rstest]
#[case::repeated_key(Repeated(3))]
#[case::repeated_key_in_a_wide_map(Repeated(40))]
#[case::rows_with_repeated_keys([Repeated(3), Repeated(3), Repeated(2)])]
#[case::integer_keys(BTreeMap::from([(-1, "a"), (2, "b")]))]
#[case::bool_keys(BTreeMap::from([(false, 1.5), (true, f64::NAN)]))]
#[case::bytes(Bytes)]
#[case::reentrant(Reentrant)]
#[case::enums([Shape::Unit, Shape::Newtype(0.1), Shape::Tuple(1, None), Shape::Struct { x: -5, y: ',' }])]
fn matches_the_json_value_tree(#[case] value: impl Serialize) {
    let tree = serde_json::to_value(&value).unwrap();
    assert_eq!(
        serde_toon::to_string(&value).unwrap(),
        serde_toon::to_string(&tree).unwrap()
    );
}

#[test]
fn reports_unsupported_values_like_serde_json() {
    let key = BTreeMap::from([(vec![1], 1)]);
    let err = serde_toon::to_string(&key).unwrap_err();
    assert_eq!(err.message, "serialize failed: key must be a string");

    let err = serde_toon::to_string(&u128::MAX).unwrap_err();
    assert_eq!(err.message, "serialize failed: number out of range");
}
