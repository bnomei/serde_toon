use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use serde_toon::{decode_to_value_with_options, DecodeOptions};

#[derive(Debug, Deserialize)]
struct FixtureFile {
    tests: Vec<FixtureCase>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FixtureCase {
    name: String,
    input: Value,
    expected: Value,
    #[serde(default)]
    options: FixtureOptions,
    #[serde(default)]
    should_error: bool,
}

#[derive(Debug, Default, Deserialize)]
struct FixtureOptions {
    strict: Option<bool>,
}

fn fixture_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn load_fixture_file(path: &Path) -> FixtureFile {
    let contents = fs::read_to_string(path)
        .unwrap_or_else(|err| panic!("failed to read fixture {}: {err}", path.display()));
    serde_json::from_str(&contents)
        .unwrap_or_else(|err| panic!("failed to parse fixture {}: {err}", path.display()))
}

#[test]
fn arena_decode_matches_tabular_fixtures() {
    let path = fixture_root().join("decode/arrays-tabular.json");
    let fixture = load_fixture_file(&path);
    for case in fixture.tests {
        let name = format!("{}::{}", path.display(), case.name);
        let mut options = DecodeOptions::new();
        if let Some(strict) = case.options.strict {
            options.strict = strict;
        }
        let input = case
            .input
            .as_str()
            .unwrap_or_else(|| panic!("decode input must be a string for {name}"));
        if case.should_error {
            assert!(
                decode_to_value_with_options(input, &options).is_err(),
                "expected error for {name}"
            );
            continue;
        }
        let actual = decode_to_value_with_options(input, &options)
            .unwrap_or_else(|err| panic!("decode failed for {name}: {}", err.message));
        assert_eq!(actual, case.expected, "decode mismatch for {name}");
    }
}

#[test]
fn only_numbers_decode_as_numbers() {
    use serde_toon::from_str;

    assert_eq!(from_str::<u8>("5").unwrap(), 5);
    // Quotes make a string, even around digits.
    for input in ["\"5\"", "5a", "true", "null", "a: 5", "[1]: 5"] {
        assert!(from_str::<u8>(input).is_err(), "u8 from {input}");
        assert!(from_str::<i32>(input).is_err(), "i32 from {input}");
        assert!(from_str::<f32>(input).is_err(), "f32 from {input}");
        assert!(from_str::<u64>(input).is_err(), "u64 from {input}");
    }
}

/// Small, medium and large objects find their keys in different ways.
#[test]
fn objects_tell_long_similar_keys_apart_in_any_order() {
    for size in [5, 40, 100] {
        let keys: Vec<String> = (0..size).map(|i| format!("k{i:03}_identifier")).collect();
        let object = |indexes: &mut dyn Iterator<Item = usize>| -> String {
            indexes.map(|i| format!("  {}: {i}\n", keys[i])).collect()
        };
        let forward = object(&mut (0..size));
        let backward = object(&mut (0..size).rev());
        let input = format!("forward:\n{forward}backward:\n{backward}");

        let strict = DecodeOptions::new();
        let value = decode_to_value_with_options(&input, &strict).unwrap();
        for name in ["forward", "backward"] {
            let fields = value[name].as_object().unwrap();
            assert_eq!(fields.len(), size);
            for (i, key) in keys.iter().enumerate() {
                assert_eq!(fields[key], i, "{name} {key}");
            }
        }

        let repeated = format!("{input}  {}: 7000\n", keys[1]);
        let error = decode_to_value_with_options(&repeated, &strict).unwrap_err();
        assert_eq!(error.message, "duplicate key");
        let lenient = DecodeOptions::new().with_strict(false);
        let value = decode_to_value_with_options(&repeated, &lenient).unwrap();
        let fields = value["backward"].as_object().unwrap();
        assert_eq!(fields.len(), size);
        assert_eq!(fields[&keys[1]], 7000);
        assert_eq!(fields.keys().next(), keys.last());
    }
}

#[test]
fn cells_and_inline_items_decode_like_fields() {
    let too_long = "9".repeat(309);
    let tokens = [
        "0",
        "-0",
        "-7",
        "007",
        "1.",
        "1.50",
        "1e5",
        "9223372036854775808",
        "18446744073709551615",
        "18446744073709551616",
        &too_long,
        "true",
        "nulll",
        "null",
        "two words",
        "a \"b\"",
        "\"5\"",
        "\"a\\nb\"",
        "\"a\\xb\"",
        "\"a\"b",
        "\"a\u{1}b\"",
    ];
    let options = DecodeOptions::new();
    let decode = |input: &str, path: &str| {
        decode_to_value_with_options(input, &options)
            .map(|value| value.pointer(path).unwrap().clone())
            .map_err(|error| error.message)
    };
    for token in tokens {
        let field = decode(&format!("a: {token}"), "/a");
        for (input, path) in [
            (format!("a[2]: {token},1"), "/a/0"),
            (format!("a[2]: 1, {token} "), "/a/1"),
            (format!("a[1]{{x,y}}:\n  {token},1"), "/a/0/x"),
            (format!("a[1]{{x,y{{z}}}}:\n  1,{token}"), "/a/0/y/z"),
            (format!("a[1:]{{x,y}}:\n  k: {token} ,1"), "/a/k/x"),
        ] {
            assert_eq!(decode(&input, path), field, "{input}");
        }
    }
    // One more than `u64::MAX`.
    let value = decode("a: 18446744073709551616", "/a").unwrap();
    assert_eq!(value.as_f64(), Some(18446744073709551616.0));
    let error = serde_toon::from_str::<Vec<i64>>("[1]: 9223372036854775808").unwrap_err();
    assert_eq!(error.message, "deserialize failed: invalid i64");
}

#[test]
fn every_entry_point_keeps_its_own_negative_zero() {
    let options = DecodeOptions::new();
    let typed: Value = serde_toon::from_str("-0").unwrap();
    assert_eq!(typed.to_string(), "-0.0");
    let plain = serde_toon::decode::from_str_value("-0", &options).unwrap();
    assert_eq!(plain.to_string(), "0.0");
    let canonical = decode_to_value_with_options("-0", &options).unwrap();
    assert_eq!(canonical.to_string(), "0");
}

#[test]
fn derived_enums_decode_from_text_and_readers() {
    #[derive(Debug, Deserialize, PartialEq, Serialize)]
    enum Shape {
        Unit,
        #[serde(rename = "42")]
        Quoted,
        Newtype(f32),
        Optional(Option<Box<Shape>>),
        Tuple(u8, String),
        Struct {
            x: i64,
            y: Vec<Shape>,
        },
        NoFields {},
    }
    #[derive(Debug, Deserialize, PartialEq, Serialize)]
    struct Row {
        id: u8,
        shape: Shape,
    }

    let row = |id| Row {
        id,
        shape: Shape::Unit,
    };
    let table = vec![row(1), row(2)];
    let toon = serde_toon::to_string(&table).unwrap();
    assert_eq!(toon, "[2]{id,shape}:\n  1,Unit\n  2,Unit");
    assert_eq!(serde_toon::from_str::<Vec<Row>>(&toon).unwrap(), table);

    let shapes = vec![
        Shape::Unit,
        Shape::Quoted,
        Shape::Newtype(0.5),
        Shape::Optional(None),
        Shape::Optional(Some(Box::new(Shape::Tuple(1, "a,b".into())))),
        Shape::Struct {
            x: -3,
            y: vec![Shape::Unit, Shape::NoFields {}],
        },
    ];
    let toon = serde_toon::to_string(&shapes).unwrap();
    assert_eq!(
        serde_toon::from_str::<Vec<Shape>>(&toon).unwrap(),
        shapes,
        "{toon}"
    );
    let streamed: Vec<Shape> = serde_toon::from_reader_streaming(toon.as_bytes()).unwrap();
    assert_eq!(streamed, shapes);

    for toon in ["Other", "Unit: 1", "Newtype", "Unit: null\nNewtype: 1", "7"] {
        assert!(serde_toon::from_str::<Shape>(toon).is_err(), "{toon:?}");
        assert!(serde_toon::from_reader_streaming::<Shape, _>(toon.as_bytes()).is_err());
    }
}

#[test]
fn similar_objects_keep_their_own_keys() {
    // Objects with keys that were seen before are copied from an earlier one.
    let object = |i: usize| match i % 5 {
        0 => json!({"a": i, "b": "x"}),
        1 => json!({"a": i, "b": "x", "c": null}),
        2 => json!({"a": i, "c": "x"}),
        3 => json!({"b": i, "a": "x"}),
        _ => json!({"c": {"a": i, "b": i}, "b": "x"}),
    };
    let value: Value = (0..60).map(|i| (format!("o{i}"), object(i))).collect();
    let input = serde_toon::to_string(&value).unwrap();
    let decoded = serde_toon::decode_to_value(&input).unwrap();
    // Compares the order of keys too.
    assert_eq!(decoded.to_string(), value.to_string());
}
