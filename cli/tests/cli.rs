use std::fs;
use std::path::Path;

use assert_cmd::cargo::cargo_bin_cmd;
use predicates::prelude::PredicateBooleanExt;
use predicates::str::contains;
use serde_json::json;
use tempfile::TempDir;

fn write_file(path: &Path, contents: &str) {
    fs::write(path, contents).expect("write test file");
}

#[test]
fn encode_auto_detects_json() {
    let dir = TempDir::new().expect("tempdir");
    let input = dir.path().join("input.json");
    write_file(&input, r#"{"name":"Ada","age":37}"#);

    cargo_bin_cmd!("toon")
        .arg(&input)
        .assert()
        .success()
        .stdout("name: Ada\nage: 37");
}

#[test]
fn decode_auto_detects_toon() {
    let dir = TempDir::new().expect("tempdir");
    let input = dir.path().join("input.toon");
    write_file(&input, "name: Ada\nage: 37");

    let expected = "{\n  \"name\": \"Ada\",\n  \"age\": 37\n}";

    cargo_bin_cmd!("toon")
        .arg(&input)
        .assert()
        .success()
        .stdout(expected);
}

#[test]
fn auto_detects_json_with_unknown_extension() {
    let dir = TempDir::new().expect("tempdir");
    let input = dir.path().join("input.data");
    write_file(&input, r#"{"name":"Ada","age":37}"#);

    cargo_bin_cmd!("toon")
        .arg(&input)
        .assert()
        .success()
        .stdout("name: Ada\nage: 37");
}

#[test]
fn auto_detects_toon_with_unknown_extension() {
    let dir = TempDir::new().expect("tempdir");
    let input = dir.path().join("input.data");
    write_file(&input, "name: Ada\nage: 37");

    let expected = "{\n  \"name\": \"Ada\",\n  \"age\": 37\n}";

    cargo_bin_cmd!("toon")
        .arg(&input)
        .assert()
        .success()
        .stdout(expected);
}

#[test]
fn auto_detects_root_arrays_in_text_files() {
    let dir = TempDir::new().expect("tempdir");
    let input = dir.path().join("input.txt");
    for (text, expected) in [
        ("[1]{id,name}:\n  7,Ada", json!([{"id":7,"name":"Ada"}])),
        ("[2|]: red|blue", json!(["red", "blue"])),
        ("[2\t]: 1\t2", json!([1, 2])),
        ("\u{feff}# names\n\n[2]: Ada,Lin", json!(["Ada", "Lin"])),
        ("[0]:", json!([])),
    ] {
        write_file(&input, text);
        cargo_bin_cmd!("toon")
            .arg(&input)
            .assert()
            .success()
            .stdout(serde_json::to_string_pretty(&expected).unwrap());
    }

    write_file(&input, r#"[{"id":7,"name":"Ada"}]"#);
    cargo_bin_cmd!("toon")
        .arg(&input)
        .assert()
        .success()
        .stdout("[1]{id,name}:\n  7,Ada");
}

#[test]
fn auto_detect_is_uncertain_for_ambiguous_input() {
    let dir = TempDir::new().expect("tempdir");
    let input = dir.path().join("input.data");
    write_file(&input, "{}");

    cargo_bin_cmd!("toon")
        .arg(&input)
        .assert()
        .failure()
        .stderr(contains(
            "unable to auto-detect mode; use --encode or --decode",
        ));
}

#[test]
fn decode_from_stdin_streams() {
    let input = "items[3]{id,name}:\n  1,Alice\n  2,Bob\n  3,Cara";
    let expected = "{\n  \"items\": [\n    {\n      \"id\": 1,\n      \"name\": \"Alice\"\n    },\n    {\n      \"id\": 2,\n      \"name\": \"Bob\"\n    },\n    {\n      \"id\": 3,\n      \"name\": \"Cara\"\n    }\n  ]\n}";

    cargo_bin_cmd!("toon")
        .arg("--decode")
        .write_stdin(input)
        .assert()
        .success()
        .stdout(expected);
}

#[test]
fn decode_large_file_streams() {
    let dir = TempDir::new().expect("tempdir");
    let input = dir.path().join("input.toon");
    let mut contents = String::from("items[20]{id,name}:\n");
    for idx in 0..20 {
        contents.push_str(&format!("  {idx},Item {idx}\n"));
    }
    write_file(&input, &contents);

    cargo_bin_cmd!("toon")
        .arg(&input)
        .assert()
        .success()
        .stdout(
            contains("\"items\"")
                .and(contains("\"id\": 0"))
                .and(contains("\"id\": 19")),
        );
}

#[test]
fn encode_with_custom_delimiter() {
    let dir = TempDir::new().expect("tempdir");
    let input = dir.path().join("input.json");
    write_file(&input, r#"{"items":[1,2,3]}"#);

    cargo_bin_cmd!("toon")
        .arg(&input)
        .args(["--delimiter", "|"])
        .assert()
        .success()
        .stdout("items[3|]: 1|2|3");
}

#[test]
fn encode_with_stats_writes_output_and_stdout() {
    let dir = TempDir::new().expect("tempdir");
    let input = dir.path().join("input.json");
    write_file(&input, r#"{"items":[1,2]}"#);

    cargo_bin_cmd!("toon")
        .arg(&input)
        .arg("--stats")
        .assert()
        .success()
        .stdout(
            contains("items[2]: 1,2")
                .and(contains("Token estimates:"))
                .and(contains("Saved")),
        )
        .stderr("");
}

#[test]
fn no_strict_allows_tabs_in_indentation() {
    let dir = TempDir::new().expect("tempdir");
    let input = dir.path().join("input.toon");
    write_file(&input, "a:\n\tb: 1");

    cargo_bin_cmd!("toon")
        .arg(&input)
        .assert()
        .failure()
        .stderr(contains("tabs not allowed in indentation"));

    let expected = "{\n  \"a\": {\n    \"b\": 1\n  }\n}";

    cargo_bin_cmd!("toon")
        .arg(&input)
        .arg("--no-strict")
        .assert()
        .success()
        .stdout(expected);
}

#[test]
fn writes_to_output_file() {
    let dir = TempDir::new().expect("tempdir");
    let input = dir.path().join("input.json");
    let output = dir.path().join("output.toon");
    write_file(&input, r#"{"name":"Ada"}"#);

    cargo_bin_cmd!("toon")
        .arg(&input)
        .args(["-o", output.to_str().expect("output path")])
        .assert()
        .success()
        .stdout(
            contains("Encoded")
                .and(contains("output.toon"))
                .and(contains("→")),
        );

    let contents = fs::read_to_string(&output).expect("read output");
    assert_eq!(contents, "name: Ada");
}

#[test]
fn tab_prefixed_hash_is_data_not_a_comment() {
    cargo_bin_cmd!("toon")
        .args(["--decode", "--no-strict"])
        .write_stdin("items[1]{x}:\n\t#x")
        .assert()
        .success()
        .stdout("{\n  \"items\": [\n    {\n      \"x\": \"#x\"\n    }\n  ]\n}");
}

#[test]
fn indent_zero_is_rejected() {
    cargo_bin_cmd!("toon")
        .args(["--indent", "0"])
        .assert()
        .failure()
        .stderr(contains("indent size must be greater than zero"));
}

#[cfg(target_os = "linux")]
#[test]
fn decode_reports_a_failed_write() {
    let dir = TempDir::new().expect("tempdir");
    let input = dir.path().join("input.toon");
    write_file(&input, "name: Ada");

    cargo_bin_cmd!("toon")
        .arg(&input)
        .args(["-o", "/dev/full"])
        .assert()
        .failure()
        .stdout("")
        .stderr("ERROR  No space left on device (os error 28)\n");
}
