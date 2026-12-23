use serde_json::json;
use std::io::{BufReader, Cursor};

#[test]
fn from_reader_matches_from_str_output() {
    let items: Vec<_> = (0..512)
        .map(|idx| {
            json!({
                "id": idx,
                "label": format!("Item {idx}"),
                "active": idx % 2 == 0,
                "score": idx as f64 / 10.0,
            })
        })
        .collect();
    let value = json!({
        "items": items,
        "meta": {
            "count": 512,
            "source": "streaming",
        }
    });
    let toon = serde_toon::to_string_with_options(&value, &serde_toon::EncodeOptions::default())
        .expect("to_string_with_options");
    let reader = BufReader::new(Cursor::new(toon.as_bytes()));
    let from_reader: serde_json::Value = serde_toon::from_reader_streaming_with_options(
        reader,
        &serde_toon::DecodeOptions::default(),
    )
    .expect("from_reader_streaming_with_options");
    let from_str: serde_json::Value =
        serde_toon::from_str_with_options(&toon, &serde_toon::DecodeOptions::default())
            .expect("from_str_with_options");
    assert_eq!(from_reader, from_str);
}

#[test]
fn list_item_that_repeats_its_first_array_field() {
    let input = "[1]:\n  - tags[2]: a,b\n    id: 1\n    tags: last\n";
    let decode = |strict: bool| {
        let options = serde_toon::DecodeOptions::new().with_strict(strict);
        [
            serde_toon::from_str_with_options::<serde_json::Value>(input, &options),
            serde_toon::from_reader_streaming_with_options(input.as_bytes(), &options),
        ]
    };
    for result in decode(true) {
        let message = result.unwrap_err().message;
        assert!(message.starts_with("duplicate"), "{message}");
    }
    for result in decode(false) {
        assert_eq!(result.unwrap().to_string(), r#"[{"tags":"last","id":1}]"#);
    }
}
