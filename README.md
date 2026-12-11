# Serde TOON

[![Crates.io](https://img.shields.io/crates/v/serde_toon_format)](https://crates.io/crates/serde_toon_format) [![CI](https://img.shields.io/github/actions/workflow/status/bnomei/serde_toon/ci.yml?branch=main)](https://github.com/bnomei/serde_toon/actions/workflows/ci.yml) [![CodSpeed](https://img.shields.io/endpoint?url=https://codspeed.io/badge.json)](https://codspeed.io/bnomei/serde_toon)

Encode Rust values as [TOON](https://toonformat.dev) and decode TOON directly into your Serde types. This crate targets the [TOON 4.1 Working Draft](https://github.com/toon-format/spec/blob/d6db4b04303bdea132351ce45aed612311c850b2/SPEC.md) and tests 179 upstream encode fixtures and 359 decode fixtures.

```toml
[dependencies]
serde_toon_format = "0.3" # import as serde_toon
serde = { version = "1", features = ["derive"] }
```

```rust
use serde::{Deserialize, Serialize};
use serde_toon::{from_str, to_string};

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct User { name: String, age: u8 }

fn main() -> serde_toon::Result<()> {
    let user = User { name: "Ada Lovelace".into(), age: 37 };
    let text = to_string(&user)?;
    assert_eq!(text, "name: Ada Lovelace\nage: 37");
    assert_eq!(from_str::<User>(&text)?, user);
    Ok(())
}
```

## Choosing an API

- Use `to_string` / `from_str` for typed data, `decode_to_value` for a `serde_json::Value`, or `toon!(input)` to accept either JSON or TOON.
- `to_writer` writes output incrementally after serializing the input into a `Value`. `from_reader` buffers the input; `from_reader_streaming` reads incrementally from a `BufRead` but still builds the decoded value.
- Use `EncodeOptions` for indentation and delimiters. Decoding is strict by default. `validate_str` also rejects trailing ASCII spaces on non-comment lines; it does not check encoder canonicality.

TOON 4.1 supports nested tabular field groups, keyed tabular objects, and full-line `#` comments. Dotted keys are literal. Only ASCII spaces are trimmed from tokens; other Unicode whitespace is data. The value model preserves `i64`/`u64` integers; larger integers and decimals can round to `f64`. Overflow beyond finite `f64` decodes as a string. Encoding uses plain decimal notation, turns negative zero into `0`, and follows Serde JSON's treatment of non-finite floats as `null`.

See the [API docs](https://docs.rs/serde_toon_format), [CLI usage](cli/README.md), and [migration notes for 0.1.x users](CHANGELOG.md#migration).

## Benchmarks

On the 100-repository table, 0.3.0 encoded **35–58% more documents per second than 0.2.0** across two runs with opposite implementation orders (26–37% less time per document). On the nested Peanuts Universe fixture, encoding a `serde_json::Value` took 27–28% less time. These gains are specific to those workloads.

First run, median microseconds per document (lower is better):

| Workload | `serde_toon_format` 0.2.0 | `serde_toon_format` 0.3.0 | Official [`toon-format` 0.7.0](https://github.com/toon-format/toon-rust) |
| --- | ---: | ---: | ---: |
| GitHub repositories · typed encode | 315.7 | 234.3 | 692.1 |
| GitHub repositories · typed decode | 109.0 | 98.6 | 429.1 |
| Peanuts Universe · `Value` encode | 43.3 | 31.6 | 78.0 |
| Peanuts Universe · `Value` decode | 45.3 | 34.2 | 57.1 |

All three ran in one release binary with shared dependency versions and default codec options. The [harness](benchmarks/toon/benches/comparison.rs) checks every decoder against the same unmodified TOON and paired JSON, and checks each encoder by round trip. These inputs work under both spec versions: 4.1 here and 4.4 in the official crate.

Measured with Criterion (100 samples, 3 s warm-up) on one pinned x86-64 Intel Xeon core, Linux, Rust 1.100.1. To rerun from the repository root:

```sh
cargo bench --locked --manifest-path benchmarks/toon/Cargo.toml --target-dir target --bench comparison -- --noplot
```

## License

[MIT](LICENSE)
