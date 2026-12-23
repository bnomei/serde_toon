# Changelog

## [Unreleased]

## [0.4.0] - 2026-12-23

### Fixed

- `toon rows.txt` now recognizes TOON root arrays, including `[3]{id,name}:` tables and inline lists with comma, pipe or tab delimiters. A leading byte-order mark or comment no longer hides the array header.

### Changed

- Encode JSON text directly with the 0.4.0 codec and buffer JSON writes when decoding. Stdin still defaults to JSON. Use `--decode` to read TOON from stdin.

## [0.3.0] - 2026-12-11

- Use the 0.3.0 codec and avoid redundant key scans when detecting JSON or TOON. Commands, flags, and the TOON 4.1 format stay the same.
- Update CLI dependencies, including the tokenizer used by `--stats`.

## [0.2.0] - 2026-09-28

First crates.io release of `serde_toon_format_cli`, providing the `toon` binary.

- Targets the TOON 4.1 Working Draft through `serde_toon_format` 0.2.0.
- Encodes JSON and decodes TOON, including nested tabular fields, keyed tabular objects, and full-line comments on decode.
- Removes key-folding, flatten-depth, and path-expansion flags. Dotted keys are literal.
- Uses the library's streaming decoder and whitespace rules without CLI-only tab preprocessing.
- Documents `--indentSize` and retains `--indent-size` and `--indent` aliases.

See the [workspace changelog](../CHANGELOG.md) for compatibility changes and migration guidance.
