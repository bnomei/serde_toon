//! Typed values must encode exactly like their `serde_json::to_value` tree.
use std::collections::BTreeMap;

use rstest::rstest;
use serde::ser::{SerializeMap, SerializeSeq, SerializeStruct};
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

/// Fails after a part of it was written.
struct Failing;

impl Serialize for Failing {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut row = serializer.serialize_struct("Failing", 2)?;
        row.serialize_field("x", &["written"])?;
        Err(serde::ser::Error::custom("fails"))
    }
}

/// Leaves out what fails.
struct SkippingList;

impl Serialize for SkippingList {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(None)?;
        seq.serialize_element(&1)?;
        let _ = seq.serialize_element(&Failing);
        seq.serialize_element(&2)?;
        seq.end()
    }
}

struct SkippingRow;

impl Serialize for SkippingRow {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut row = serializer.serialize_struct("SkippingRow", 3)?;
        row.serialize_field("a", &1)?;
        let _ = row.serialize_field("b", &Failing);
        row.serialize_field("c", &2)?;
        row.end()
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
#[case::repeated_key_in_a_wide_map(Repeated(100))]
#[case::rows_with_repeated_keys([Repeated(3), Repeated(3), Repeated(2)])]
#[case::integer_keys(BTreeMap::from([(-1, "a"), (2, "b")]))]
#[case::bool_keys(BTreeMap::from([(false, 1.5), (true, f64::NAN)]))]
#[case::bytes(Bytes)]
#[case::reentrant(Reentrant)]
#[case::ignored_error_in_a_list(SkippingList)]
#[case::ignored_errors_in_rows([SkippingRow, SkippingRow])]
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

#[rstest]
#[case::equal_size_but_other_nesting(
    r#"[{"a":{"x":1,"y":2},"b":3},{"a":{"x":4,"y":5,"z":6}}]"#,
    "[2]:\n  - a:\n      x: 1\n      y: 2\n    b: 3\n  - a:\n      x: 4\n      y: 5\n      z: 6"
)]
#[case::repeated_key_after_the_keys_of_another_object(
    r#"[{"p":{"a":1,"b":2},"q":{"a":1,"b":2,"a":3}},{"p":{"a":4,"b":5,"a":6},"q":{"a":7,"b":8}}]"#,
    "[2]{p{a,b},q{a,b}}:\n  1,2,3,2\n  6,5,7,8"
)]
fn tells_similar_rows_apart(#[case] json: &str, #[case] toon: &str) {
    assert_eq!(serde_toon::to_string_from_json_str(json).unwrap(), toon);
}

#[test]
fn tells_field_names_apart_that_start_at_one_address() {
    struct Row(&'static str);
    impl Serialize for Row {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut row = serializer.serialize_struct("Row", 1)?;
            row.serialize_field(self.0, &1)?;
            row.end()
        }
    }
    static NAME: &str = "identity";
    let rows = [Row(&NAME[..2]), Row(NAME)];
    let toon = serde_toon::to_string(&rows).unwrap();
    assert_eq!(toon, "[2]:\n  - id: 1\n  - identity: 1");
}
