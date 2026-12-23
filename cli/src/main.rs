//! Convert one document per process. Explicit flags and known extensions select
//! the codec before reading. Only files of unknown type need buffered detection.

use std::error::Error;
use std::fs;
use std::io::{self, BufRead, BufReader, BufWriter, IntoInnerError, Read, Write};
use std::mem::ManuallyDrop;
use std::path::Path;

use clap::{ArgAction, Parser};
use serde::Serialize;
use serde_json::Value;
use serde_toon::{DecodeOptions, Delimiter, EncodeOptions, Indent};
use tiktoken_rs::cl100k_base_singleton;

/// Size of the read and write buffers.
const BUFFER: usize = 64 * 1024;

#[derive(Parser, Debug)]
#[command(name = "toon", version, about = "TOON encoder/decoder")]
struct Args {
    /// Input file (.json, .toon, or auto-detected). Omit or use '-' for stdin (JSON by default).
    input: Option<String>,

    /// Output file path (prints to stdout if omitted).
    #[arg(short, long, value_name = "file")]
    output: Option<String>,

    /// Force encode mode (overrides auto-detection).
    #[arg(short = 'e', long)]
    encode: bool,

    /// Force decode mode (overrides auto-detection).
    #[arg(short = 'd', long)]
    decode: bool,

    /// Array delimiter: , (comma), \\t (tab), | (pipe).
    #[arg(long, value_name = "char", value_parser = parse_delimiter)]
    delimiter: Option<Delimiter>,

    /// Indentation size (default: 2).
    #[arg(long = "indentSize", alias = "indent", alias = "indent-size", value_name = "number", default_value_t = 2, value_parser = parse_indent)]
    indent: usize,

    /// Show token statistics.
    #[arg(long)]
    stats: bool,

    /// Disable strict validation when decoding.
    #[arg(long = "no-strict", action = ArgAction::SetFalse, default_value_t = true)]
    strict: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Encode,
    Decode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ModeSelection {
    Fixed(Mode),
    AutoDetect,
}

#[derive(Debug)]
enum InputSource {
    Stdin,
    File(String),
}

fn main() {
    if let Err(err) = run() {
        eprintln!("ERROR  {err}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let args = Args::parse();
    let input_source = input_source_from_arg(args.input.as_deref());
    let mode = resolve_mode(&args, &input_source)?;

    match mode {
        ModeSelection::Fixed(Mode::Encode) => {
            let input_text = read_input_text(&input_source)?;
            run_encode(&args, &input_text, &input_source)
        }
        ModeSelection::Fixed(Mode::Decode) => run_decode(&args, &input_source),
        ModeSelection::AutoDetect => run_auto_detect(&args, &input_source),
    }
}

fn run_encode(args: &Args, input: &str, input_source: &InputSource) -> Result<(), Box<dyn Error>> {
    let toon = encode_json(args, input)?;
    write_toon(args, input, &toon, input_source)
}

fn encode_json(args: &Args, input: &str) -> Result<String, Box<dyn Error>> {
    let options = build_encode_options(args);
    serde_toon::to_string_from_json_str_with_options(input, &options).map_err(|err| {
        // Report what `serde_json` says, without the library's prefix.
        match err.source() {
            Some(json_err) => json_err.to_string().into(),
            None => err.into(),
        }
    })
}

/// Writes the encoded form of the JSON text `input`.
fn write_toon(
    args: &Args,
    input: &str,
    toon: &str,
    input_source: &InputSource,
) -> Result<(), Box<dyn Error>> {
    let output_target = OutputTarget::from_arg(args.output.as_deref());

    with_output_writer(output_target.path(), |writer| {
        writer.write_all(toon.as_bytes()).map_err(|err| {
            if args.stats {
                err.into()
            } else {
                format!("write failed: {err}").into()
            }
        })
    })?;
    if let OutputTarget::File(path) = &output_target {
        report_status(Mode::Encode, input_source, path);
    }
    if args.stats {
        let leading_newlines = match output_target {
            OutputTarget::File(_) => 1,
            OutputTarget::Stdout => 2,
        };
        print_stats(&serde_json::from_str(input)?, toon, leading_newlines)?;
    }
    Ok(())
}

fn run_decode(args: &Args, input_source: &InputSource) -> Result<(), Box<dyn Error>> {
    let reader = open_input_reader(input_source)?;
    run_decode_value(args, decode_value_from_reader(args, reader)?, input_source)
}

fn run_decode_value(
    args: &Args,
    value: Value,
    input_source: &InputSource,
) -> Result<(), Box<dyn Error>> {
    // The process ends after writing, so freeing the tree node by node is wasted work.
    let value = ManuallyDrop::new(value);
    let output_target = OutputTarget::from_arg(args.output.as_deref());

    with_output_writer(output_target.path(), |writer| {
        write_json(writer, &value, args.indent)
    })?;
    if let OutputTarget::File(path) = &output_target {
        report_status(Mode::Decode, input_source, path);
    }
    Ok(())
}

fn run_auto_detect(args: &Args, input_source: &InputSource) -> Result<(), Box<dyn Error>> {
    let input = read_input_text(input_source)?;
    match detect_auto_kind(&input) {
        AutoDetectKind::Json => match encode_json(args, &input) {
            Ok(toon) => write_toon(args, &input, &toon, input_source),
            Err(json_err) => match decode_value_from_str(args, &input) {
                Ok(value) => run_decode_value(args, value, input_source),
                Err(toon_err) => Err(auto_detect_error(json_err, toon_err)),
            },
        },
        AutoDetectKind::Toon => match decode_value_from_str(args, &input) {
            Ok(value) => run_decode_value(args, value, input_source),
            Err(toon_err) => match encode_json(args, &input) {
                Ok(toon) => write_toon(args, &input, &toon, input_source),
                Err(json_err) => Err(auto_detect_error(json_err, toon_err)),
            },
        },
        AutoDetectKind::Uncertain => {
            Err("unable to auto-detect mode; use --encode or --decode".into())
        }
    }
}

fn resolve_mode(args: &Args, input_source: &InputSource) -> Result<ModeSelection, Box<dyn Error>> {
    if args.encode {
        return Ok(ModeSelection::Fixed(Mode::Encode));
    }

    if args.decode {
        return Ok(ModeSelection::Fixed(Mode::Decode));
    }

    match input_source {
        InputSource::Stdin => Ok(ModeSelection::Fixed(Mode::Encode)),
        InputSource::File(path) => match Path::new(path)
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| ext.to_ascii_lowercase())
            .as_deref()
        {
            Some("json") => Ok(ModeSelection::Fixed(Mode::Encode)),
            Some("toon") => Ok(ModeSelection::Fixed(Mode::Decode)),
            _ => Ok(ModeSelection::AutoDetect),
        },
    }
}

fn build_encode_options(args: &Args) -> EncodeOptions {
    let mut options = EncodeOptions::new().with_indent(Indent::Spaces(args.indent));

    if let Some(delimiter) = args.delimiter {
        options = options.with_delimiter(delimiter);
    }

    options
}

fn build_decode_options(args: &Args) -> DecodeOptions {
    DecodeOptions::new()
        .with_indent(Indent::Spaces(args.indent))
        .with_strict(args.strict)
}

fn decode_value_from_reader<R: BufRead>(args: &Args, reader: R) -> Result<Value, Box<dyn Error>> {
    let options = build_decode_options(args);
    Ok(serde_toon::from_reader_streaming_with_options(
        reader, &options,
    )?)
}

fn decode_value_from_str(args: &Args, input: &str) -> Result<Value, Box<dyn Error>> {
    decode_value_from_reader(args, input.as_bytes())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AutoDetectKind {
    Json,
    Toon,
    Uncertain,
}

fn detect_auto_kind(input: &str) -> AutoDetectKind {
    let Some(ch) = input.chars().find(|ch| !ch.is_whitespace()) else {
        return AutoDetectKind::Uncertain;
    };
    if ch.is_ascii_alphabetic() || ch == '_' || is_root_array_header(input) {
        return AutoDetectKind::Toon;
    }
    // Both key detectors require a colon. Skip their scans on long scalar arrays.
    if ch == '[' && input.len() >= 64 && memchr::memchr(b':', input.as_bytes()).is_none() {
        return AutoDetectKind::Uncertain;
    }
    let json_key = if matches!(ch, '{' | '[') {
        find_json_quoted_key(input)
    } else {
        None
    };
    // Only a TOON key before the first JSON key can take precedence.
    if has_toon_key_token(&input[..json_key.unwrap_or(input.len())]) {
        AutoDetectKind::Toon
    } else if json_key.is_some() {
        AutoDetectKind::Json
    } else {
        AutoDetectKind::Uncertain
    }
}

/// A JSON array can end at `[3]`, but only TOON continues with `:` or `{`.
/// Leave count and field validation to the decoder.
fn is_root_array_header(input: &str) -> bool {
    let mut text = input
        .strip_prefix('\u{feff}')
        .unwrap_or(input)
        .trim_start_matches([' ', '\r', '\n']);
    while text.starts_with('#') {
        let Some((_, rest)) = text.split_once('\n') else {
            return false;
        };
        text = rest.trim_start_matches([' ', '\r', '\n']);
    }
    let Some(rest) = text.strip_prefix('[') else {
        return false;
    };
    let rest = rest.trim_start_matches(|ch: char| ch.is_ascii_digit());
    let rest = rest.strip_prefix(['|', '\t']).unwrap_or(rest);
    rest.starts_with("]{") || rest.starts_with("]:")
}

fn find_json_quoted_key(input: &str) -> Option<usize> {
    let bytes = input.as_bytes();
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'"' {
            let start = idx;
            idx += 1;
            let mut escape = false;
            while idx < bytes.len() {
                let byte = bytes[idx];
                if escape {
                    escape = false;
                    idx += 1;
                    continue;
                }
                if byte == b'\\' {
                    escape = true;
                    idx += 1;
                    continue;
                }
                if byte == b'"' {
                    idx += 1;
                    break;
                }
                idx += 1;
            }
            if idx >= bytes.len() {
                break;
            }
            let mut lookahead = idx;
            while lookahead < bytes.len()
                && matches!(bytes[lookahead], b' ' | b'\t' | b'\r' | b'\n')
            {
                lookahead += 1;
            }
            if lookahead < bytes.len() && bytes[lookahead] == b':' {
                return Some(start);
            }
            idx = lookahead;
            continue;
        }
        idx += 1;
    }
    None
}

fn has_toon_key_token(input: &str) -> bool {
    for line in input.split_terminator('\n') {
        let bytes = line.as_bytes();
        let mut idx = 0;
        while idx < bytes.len() && matches!(bytes[idx], b' ' | b'\t' | b'\r') {
            idx += 1;
        }
        if idx < bytes.len() && is_ident_start_byte(bytes[idx]) {
            idx += 1;
            while idx < bytes.len() && is_ident_continue_byte(bytes[idx]) {
                idx += 1;
            }
            while idx < bytes.len() && matches!(bytes[idx], b' ' | b'\t') {
                idx += 1;
            }
            if idx < bytes.len() && bytes[idx] == b':' {
                return true;
            }
        }
    }
    false
}

fn is_ident_start_byte(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_'
}

fn is_ident_continue_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'.'
}

fn auto_detect_error(json_err: Box<dyn Error>, toon_err: Box<dyn Error>) -> Box<dyn Error> {
    format!("input is neither valid JSON nor TOON: json error: {json_err}; toon error: {toon_err}")
        .into()
}

fn input_source_from_arg(input: Option<&str>) -> InputSource {
    match input {
        None | Some("-") => InputSource::Stdin,
        Some(path) => InputSource::File(path.to_string()),
    }
}

fn read_input_text(input_source: &InputSource) -> Result<String, Box<dyn Error>> {
    match input_source {
        InputSource::Stdin => {
            let mut buf = String::new();
            io::stdin().read_to_string(&mut buf)?;
            Ok(buf)
        }
        InputSource::File(path) => Ok(fs::read_to_string(path)?),
    }
}

fn open_input_reader(input_source: &InputSource) -> Result<Box<dyn BufRead>, Box<dyn Error>> {
    match input_source {
        InputSource::Stdin => Ok(Box::new(BufReader::with_capacity(
            BUFFER,
            io::stdin().lock(),
        ))),
        InputSource::File(path) => Ok(Box::new(BufReader::with_capacity(
            BUFFER,
            fs::File::open(path)?,
        ))),
    }
}

fn parse_delimiter(raw: &str) -> Result<Delimiter, String> {
    match raw {
        "," => Ok(Delimiter::Comma),
        "|" => Ok(Delimiter::Pipe),
        "\t" => Ok(Delimiter::Tab),
        _ => Err(format!(
            "Invalid delimiter \"{raw}\". Valid delimiters are: comma (,), tab (\\t), pipe (|)"
        )),
    }
}

fn parse_indent(raw: &str) -> Result<usize, String> {
    let value: usize = raw
        .parse()
        .map_err(|_| format!("Invalid indent \"{raw}\": expected a positive integer"))?;
    if value == 0 {
        return Err("indent size must be greater than zero".to_string());
    }
    Ok(value)
}

#[derive(Clone, Debug)]
enum OutputTarget {
    Stdout,
    File(String),
}

impl OutputTarget {
    fn from_arg(output: Option<&str>) -> Self {
        match output {
            Some(path) if path != "-" => OutputTarget::File(path.to_string()),
            _ => OutputTarget::Stdout,
        }
    }

    fn path(&self) -> Option<&str> {
        match self {
            OutputTarget::Stdout => None,
            OutputTarget::File(path) => Some(path.as_str()),
        }
    }
}

fn with_output_writer<F>(path: Option<&str>, f: F) -> Result<(), Box<dyn Error>>
where
    F: FnOnce(&mut dyn Write) -> Result<(), Box<dyn Error>>,
{
    match path {
        Some(path) if path != "-" => {
            let mut file = fs::File::create(path)?;
            f(&mut file)
        }
        _ => {
            let stdout = io::stdout();
            let mut handle = stdout.lock();
            f(&mut handle)
        }
    }
}

fn write_json(writer: &mut dyn Write, value: &Value, indent: usize) -> Result<(), Box<dyn Error>> {
    // The formatter writes every token on its own.
    let mut writer = BufWriter::with_capacity(BUFFER, writer);
    if indent == 0 {
        serde_json::to_writer(&mut writer, value)?;
    } else {
        let indent_bytes = vec![b' '; indent];
        let formatter = serde_json::ser::PrettyFormatter::with_indent(&indent_bytes);
        let mut serializer = serde_json::Serializer::with_formatter(&mut writer, formatter);
        value.serialize(&mut serializer)?;
    }
    // Dropping a BufWriter hides write errors. `flush` would also flush stdout, which
    // reports errors for an unterminated last line that are ignored at exit today.
    writer.into_inner().map_err(IntoInnerError::into_error)?;
    Ok(())
}

fn report_status(mode: Mode, input_source: &InputSource, output_path: &str) {
    let input_label = match input_source {
        InputSource::Stdin => "stdin".to_string(),
        InputSource::File(path) => display_path(path),
    };
    let output_label = display_path(output_path);
    let verb = match mode {
        Mode::Encode => "Encoded",
        Mode::Decode => "Decoded",
    };
    println!("✔ {verb} {input_label} → {output_label}");
}

fn print_stats(value: &Value, toon: &str, leading_newlines: usize) -> Result<(), Box<dyn Error>> {
    let json = serde_json::to_string(value)?;
    // The process ends after printing, and only this instance is never freed.
    let bpe = cl100k_base_singleton();
    let json_tokens = count_tokens(bpe, &json);
    let toon_tokens = count_tokens(bpe, toon);
    let saved = json_tokens as isize - toon_tokens as isize;
    let pct = if json_tokens > 0 {
        ((toon_tokens as f64 - json_tokens as f64) / json_tokens as f64) * 100.0
    } else {
        0.0
    };

    for _ in 0..leading_newlines {
        println!();
    }
    println!("ℹ Token estimates: ~{json_tokens} (JSON) → ~{toon_tokens} (TOON)");
    println!("✔ Saved ~{saved} tokens ({pct:.1}%)");
    Ok(())
}

fn count_tokens(bpe: &tiktoken_rs::CoreBPE, text: &str) -> usize {
    bpe.encode_with_special_tokens(text).len()
}

fn display_path(path: &str) -> String {
    let path = Path::new(path);
    let Ok(cwd) = std::env::current_dir() else {
        return path.to_string_lossy().into_owned();
    };
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    let rel = diff_paths(&abs, &cwd).unwrap_or(abs);
    rel.to_string_lossy().into_owned()
}

fn diff_paths(path: &Path, base: &Path) -> Option<std::path::PathBuf> {
    let path_components: Vec<_> = path.components().collect();
    let base_components: Vec<_> = base.components().collect();

    if path_components.first()? != base_components.first()? {
        return None;
    }

    let mut common = 0;
    while common < path_components.len()
        && common < base_components.len()
        && path_components[common] == base_components[common]
    {
        common += 1;
    }

    let mut result = std::path::PathBuf::new();
    for _ in common..base_components.len() {
        result.push("..");
    }
    for component in &path_components[common..] {
        result.push(component.as_os_str());
    }

    Some(result)
}
