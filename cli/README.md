# toon CLI

Command-line interface for encoding JSON to TOON and decoding TOON back to JSON.
Version 0.4.0 targets the TOON 4.1 Working Draft. See the
[release notes and migration guide](../CHANGELOG.md#020---2026-09-28) before upgrading from 0.1.x.

## Install

Local install from this repo (workspace):

```bash
cargo install --path cli
```

Install the released package from crates.io:

```bash
cargo install serde_toon_format_cli --locked
```

Run from the workspace without install:

```bash
cargo run -p serde_toon_format_cli -- <input> [options]
```

## Usage

```bash
toon <input> [options]
```

Omit the input or pass `-` to read JSON from stdin. Use `--decode` for TOON on stdin.
The CLI encodes `.json` files and decodes `.toon` files. For other filenames it
checks the contents, including root arrays such as `[2]: red,blue` and tables
such as `[2]{id,name}:`. Use `--encode` or `--decode` for ambiguous input.

## Options

- `-o, --output <file>` Output file path (prints to stdout if omitted)
- `-e, --encode` Force encode mode (overrides auto-detection)
- `-d, --decode` Force decode mode (overrides auto-detection)
- `--delimiter <char>` Array delimiter: , (comma), \t (tab), | (pipe)
- `--indentSize <number>` Indentation size (default: 2; aliases: `--indent-size`, `--indent`)
- `--stats` Show token count estimates and savings (encode only)
- `--no-strict` Disable strict count/width validation and accept leading indentation tabs as one indentation unit each. Comment classification still happens before indentation handling; tab-prefixed `#` lines are data, not comments. Uses the library's whitespace policy (see the repository README).

## Buffered IO

- Encode: buffers JSON input in memory before encoding.
- Decode: reads TOON line by line and builds the decoded value in memory.
- Auto-detection: buffers the entire file so the CLI can try the other format if parsing fails.
- Stats: `--stats` buffers the full TOON output to compute token estimates.
