# Serde TOON

[![Crates.io](https://img.shields.io/crates/v/serde_toon_format)](https://crates.io/crates/serde_toon_format) [![CI](https://img.shields.io/github/actions/workflow/status/bnomei/serde_toon/ci.yml?branch=main)](https://github.com/bnomei/serde_toon/actions/workflows/ci.yml) [![CodSpeed](https://img.shields.io/endpoint?url=https://codspeed.io/badge.json)](https://codspeed.io/bnomei/serde_toon)

Encode Rust values as [TOON](https://toonformat.dev) and decode TOON directly into your Serde types. This crate targets the [TOON 4.1 Working Draft](https://github.com/toon-format/spec/blob/d6db4b04303bdea132351ce45aed612311c850b2/SPEC.md) and tests 179 upstream encode fixtures and 359 decode fixtures.

```toml
[dependencies]
serde_toon_format = "0.4" # import as serde_toon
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
- `to_writer` writes output incrementally after collecting the whole input in memory. `from_reader` buffers the input; `from_reader_streaming` reads incrementally from a `BufRead` but still builds the decoded value.
- Use `EncodeOptions` for indentation and delimiters. Decoding is strict by default. `validate_str` also rejects trailing ASCII spaces on non-comment lines; it does not check encoder canonicality.

TOON 4.1 supports nested tabular field groups, keyed tabular objects, and full-line `#` comments. Dotted keys are literal. Only ASCII spaces are trimmed from tokens; other Unicode whitespace is data. The value model preserves `i64`/`u64` integers; larger integers and decimals can round to `f64`. Overflow beyond finite `f64` decodes as a string. Encoding uses plain decimal notation, turns negative zero into `0`, and follows Serde JSON's treatment of non-finite floats as `null`.

See the [API docs](https://docs.rs/serde_toon_format), [CLI usage](cli/README.md), and [migration notes for 0.1.x users](CHANGELOG.md#migration).

## Benchmarks

On the 100-repository table, 0.4.0 took **85–86% less time to encode and 39–40% less time to decode** than 0.3.0. On the nested Peanuts Universe fixture, encoding a `serde_json::Value` took 83–85% less time and decoding took 33–35% less time. The ranges cover two runs with opposite implementation orders.

First run, median microseconds per document (lower is better):

| Workload | `serde_toon_format` 0.3.0 | `serde_toon_format` 0.4.0 | Official [`toon-format` 0.7.0](https://github.com/toon-format/toon-rust) |
| --- | ---: | ---: | ---: |
| GitHub repositories · typed encode | 206.7 | 29.7 | 705.3 |
| GitHub repositories · typed decode | 98.7 | 59.9 | 432.8 |
| Peanuts Universe · `Value` encode | 31.8 | 4.7 | 78.4 |
| Peanuts Universe · `Value` decode | 35.2 | 22.9 | 58.6 |

All three ran in one release binary with shared dependency versions and default codec options. The [harness](benchmarks/toon/benches/comparison.rs) checks every decoder against the same unmodified TOON and paired JSON, and checks each encoder by round trip. These inputs work under both spec versions: 4.1 here and 4.4 in the official crate.

Measured with Criterion (100 samples, 3 s warm-up) on one pinned x86-64 Intel Xeon core, Linux, Rust 1.100.1. To rerun from the repository root:

```sh
cargo bench --locked --manifest-path benchmarks/toon/Cargo.toml --target-dir target --bench comparison -- --noplot
```

## License

[MIT](LICENSE)
