use memchr::memchr_iter;

use crate::error::Location;
use crate::{Error, Result};

#[derive(Clone, Copy, Debug)]
pub struct ScanLine {
    pub raw_start: usize,
    pub indent: usize,
    pub level: usize,
    pub start: usize,
    pub end: usize,
    pub is_blank: bool,
    pub is_comment: bool,
}

#[derive(Debug)]
pub struct ScanResult {
    pub lines: Vec<ScanLine>,
    pub non_blank: usize,
}

pub fn scan_lines(
    input: &str,
    indent_size: usize,
    strict: bool,
    validate: bool,
) -> Result<ScanResult> {
    if indent_size == 0 {
        return Err(Error::decode("indent size must be greater than zero"));
    }
    let bytes = input.as_bytes();
    let mut lines = Vec::new();
    let mut non_blank = 0;
    // A BOM is syntax only at byte zero. Keeping offsets in the original input
    // lets arena spans and diagnostics continue to refer to the caller's text.
    let mut start = if bytes.starts_with(b"\xEF\xBB\xBF") {
        3
    } else {
        0
    };
    for idx in memchr_iter(b'\n', bytes) {
        let mut end = idx;
        if end > start && bytes[end - 1] == b'\r' {
            end -= 1;
        }
        if validate
            && end > start
            && bytes[end - 1] == b' '
            && bytes[start..end].iter().find(|&&byte| byte != b' ') != Some(&b'#')
        {
            return Err(Error::decode("trailing whitespace not allowed"));
        }
        let line_idx = lines.len();
        let line = build_line(bytes, start, end, indent_size, strict).map_err(|err| {
            err.with_location(Location {
                offset: start,
                line: line_idx + 1,
                column: 1,
            })
        })?;
        if !line.is_blank {
            non_blank += 1;
        }
        lines.push(line);
        start = idx + 1;
    }

    let mut end = bytes.len();
    if end > start && bytes[end - 1] == b'\r' {
        end -= 1;
    }
    if validate
        && end > start
        && bytes[end - 1] == b' '
        && bytes[start..end].iter().find(|&&byte| byte != b' ') != Some(&b'#')
    {
        return Err(Error::decode("trailing whitespace not allowed"));
    }
    let line_idx = lines.len();
    let line = build_line(bytes, start, end, indent_size, strict).map_err(|err| {
        err.with_location(Location {
            offset: start,
            line: line_idx + 1,
            column: 1,
        })
    })?;
    if !line.is_blank {
        non_blank += 1;
    }
    lines.push(line);

    Ok(ScanResult { lines, non_blank })
}

fn build_line(
    bytes: &[u8],
    start: usize,
    end: usize,
    indent_size: usize,
    strict: bool,
) -> Result<ScanLine> {
    let mut end = end;
    while end > start && bytes[end - 1] == b' ' {
        end -= 1;
    }
    let line = &bytes[start..end];
    let spaces = line.iter().take_while(|&&byte| byte == b' ').count();
    let rest = &line[spaces..];
    // After a complete space indent, a tab belongs to the content (it may be
    // a TSV delimiter). Otherwise a whitespace-only line is blank even in strict mode.
    let indent_tab =
        rest.first() == Some(&b'\t') && (spaces == 0 || !spaces.is_multiple_of(indent_size));
    if rest.is_empty() || (indent_tab && rest.iter().all(|&byte| matches!(byte, b' ' | b'\t'))) {
        return Ok(ScanLine {
            raw_start: start,
            indent: 0,
            level: 0,
            start,
            end,
            is_blank: true,
            is_comment: false,
        });
    }
    let mut indent_columns = spaces;
    let mut indent_chars = spaces;
    if indent_tab {
        if strict {
            return Err(Error::decode("tabs not allowed in indentation"));
        }
        for &byte in rest {
            match byte {
                b' ' => indent_columns += 1,
                b'\t' => indent_columns = indent_columns.saturating_add(indent_size),
                _ => break,
            }
            indent_chars += 1;
        }
    }
    // Comments are removed before indentation and every structural operation.
    // In particular, oddly-indented comments are valid and do not become blank
    // lines inside an array scope.
    if rest.first() == Some(&b'#') {
        return Ok(ScanLine {
            raw_start: start,
            indent: 0,
            level: 0,
            start: end,
            end,
            is_blank: true,
            is_comment: true,
        });
    }
    if strict && !indent_columns.is_multiple_of(indent_size) {
        return Err(Error::decode("invalid indentation"));
    }
    let level = indent_columns / indent_size;
    let content_start = start + indent_chars;
    Ok(ScanLine {
        raw_start: start,
        indent: indent_columns,
        level,
        start: content_start,
        end,
        is_blank: false,
        is_comment: false,
    })
}
