//! Line metadata for input-backed parsing, preserving original byte offsets.
//! Comments are marked blank but remain distinguishable from structural blank lines.

use memchr::memchr_iter;

use crate::error::Location;
use crate::{Error, Result};

#[derive(Clone, Copy, Debug)]
pub struct ScanLine {
    /// For nonblank lines, `start..end` excludes indentation and trailing spaces.
    /// Comment lines have an empty range; blank-line ranges are not content.
    pub start: usize,
    pub end: usize,
    level: u32,
    pub is_blank: bool,
    pub is_comment: bool,
}

impl ScanLine {
    pub fn level(&self) -> usize {
        self.level as usize
    }
}

#[derive(Debug)]
pub struct ScanResult {
    pub lines: Vec<ScanLine>,
    pub non_blank: usize,
}

/// Scans into reusable storage; callers provide empty `lines` and zero `non_blank`.
/// Offsets include any initial BOM, while content excludes it. `validate` adds
/// trailing-space checks independently of strict indentation checks. On error,
/// `scan` may contain a partial result and must be reset before reuse.
pub fn scan_lines(
    scan: &mut ScanResult,
    input: &str,
    indent_size: usize,
    strict: bool,
    validate: bool,
) -> Result<()> {
    if indent_size == 0 {
        return Err(Error::decode("indent size must be greater than zero"));
    }
    let bytes = input.as_bytes();
    let ScanResult { lines, non_blank } = scan;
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
            *non_blank += 1;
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
        *non_blank += 1;
    }
    lines.push(line);

    Ok(())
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
            start,
            end,
            level: 0,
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
    // Space-indented comments bypass the indentation-multiple check. Keep their
    // marker so parsers skip them rather than treat them as structural blanks.
    if rest.first() == Some(&b'#') {
        return Ok(ScanLine {
            start: end,
            end,
            level: 0,
            is_blank: true,
            is_comment: true,
        });
    }
    if strict && !indent_columns.is_multiple_of(indent_size) {
        return Err(Error::decode("invalid indentation"));
    }
    Ok(ScanLine {
        start: start + indent_chars,
        end,
        // Saturate levels that cannot be represented by the compact metadata.
        level: u32::try_from(indent_columns / indent_size).unwrap_or(u32::MAX),
        is_blank: false,
        is_comment: false,
    })
}
