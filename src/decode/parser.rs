//! Parses TOON into input-backed arena nodes with document-local interned keys.
//!
//! Unfinished containers use scratch suffixes until nested containers close, then
//! publish contiguous ranges in the arena. Scratch capacity survives documents,
//! but its entries and all key predictions are reset for each parse.

use std::borrow::Cow;
use std::collections::HashMap;
use std::mem::{size_of, take};
use std::ops::Range;

use memchr::{memchr, memchr2, memchr3};
use smallvec::SmallVec;
use smol_str::SmolStr;

use crate::arena::{ArenaView, Node, NodeData, NodeKind, Pair, Span, StringRef};
use crate::error::Location;
use crate::text::string::{is_canonical_unquoted_key, key_tag};
use crate::{DecodeOptions, Error, Indent, Result};

use super::pool::with_lists;
use super::scan::{scan_lines, ScanLine, ScanResult};
use super::{
    first_unquoted, has_control_character, matching_brace, number_syntax, skip_quoted,
    split_delimited, split_field, split_key_value, split_row, split_top_level, trim_ascii,
    NumberSyntax, Structure, TokenBuf,
};

/// Up to this many distinct keys, comparing them is cheaper than building any index.
const LINEAR_KEYS: usize = 8;
/// Up to this many, comparing their tags is cheaper than building a hash index.
const TAGGED_KEYS: usize = 64;

/// Up to this many pairs, comparing ids is cheaper than building a hash index.
const LINEAR_PAIRS: usize = 64;

/// Up to this many fields in a table header, comparing names is cheaper than hashing them.
const LINEAR_FIELDS: usize = 32;

/// An id that no key has.
const NO_KEY: usize = usize::MAX;

/// Populates an empty arena and returns its root index. On error the arena may
/// contain partial nodes; clear it before parsing another document.
pub fn parse_into<'a>(arena: &mut ArenaView<'a>, options: &DecodeOptions) -> Result<usize> {
    with_lists(|lists| ArenaParser::new(arena, lists, options, false).parse())
}

/// Parses with additional source-validation checks, still constructing arena nodes.
/// Requires the same empty-arena contract as `parse_into`.
pub fn parse_into_validate<'a>(
    arena: &mut ArenaView<'a>,
    options: &DecodeOptions,
) -> Result<usize> {
    with_lists(|lists| ArenaParser::new(arena, lists, options, true).parse())
}

/// Working lists that a thread keeps for its next document.
#[derive(Default)]
pub struct ParserLists {
    lines: Vec<ScanLine>,
    /// `key_tag` of the first `TAGGED_KEYS` keys, once there are more than `LINEAR_KEYS`.
    key_tags: Vec<u64>,
    /// The key that last followed each key, or `NO_KEY`.
    next_keys: Vec<usize>,
    /// The pairs of every unfinished object, innermost last.
    open_pairs: Vec<Pair>,
    /// The items of every unfinished list, innermost last.
    open_items: Vec<usize>,
}

impl ParserLists {
    /// Estimated retained vector storage, excluding the bounded key-tag buffer.
    pub fn room(&self) -> usize {
        self.lines.capacity() * size_of::<ScanLine>()
            + self.next_keys.capacity() * size_of::<usize>()
            + self.open_pairs.capacity() * size_of::<Pair>()
            + self.open_items.capacity() * size_of::<usize>()
    }
}

struct ArenaParser<'a, 'b> {
    arena: &'b mut ArenaView<'a>,
    indent_size: usize,
    strict: bool,
    /// Ids by key, once there are more than `TAGGED_KEYS`.
    key_lookup: HashMap<SmolStr, usize>,
    lists: &'b mut ParserLists,
    /// The last key seen.
    last_key: usize,
    null_node: Option<usize>,
    empty_string_node: Option<usize>,
    validate: bool,
    /// The last blank line looked past, and the line with content after it.
    blank_run: Option<(usize, usize)>,
}

impl<'a, 'b> ArenaParser<'a, 'b> {
    fn new(
        arena: &'b mut ArenaView<'a>,
        lists: &'b mut ParserLists,
        options: &DecodeOptions,
        validate: bool,
    ) -> Self {
        let Indent::Spaces(indent_size) = options.indent;
        lists.lines.clear();
        lists.key_tags.clear();
        lists.next_keys.clear();
        lists.open_pairs.clear();
        lists.open_items.clear();
        Self {
            arena,
            indent_size,
            strict: options.strict,
            key_lookup: HashMap::new(),
            lists,
            last_key: 0,
            null_node: None,
            empty_string_node: None,
            validate,
            blank_run: None,
        }
    }

    fn parse(mut self) -> Result<usize> {
        let mut scan = ScanResult {
            lines: take(&mut self.lists.lines),
            non_blank: 0,
        };
        let input = self.arena.input;
        let root = scan_lines(
            &mut scan,
            input,
            self.indent_size,
            self.strict,
            self.validate,
        )
        .and_then(|()| self.parse_document(&scan));
        // Blank lines need far more room here than the rest of the document needs elsewhere.
        if scan.lines.capacity() <= self.arena.nodes.capacity() {
            self.lists.lines = scan.lines;
        }
        root
    }

    fn parse_document(&mut self, scan: &ScanResult) -> Result<usize> {
        self.reserve_from_scan(scan);
        self.reject_blanks_in_header_spans(scan)?;
        if scan.non_blank == 0 {
            return Ok(self.push_object(&[]));
        }

        let first_non_blank_idx = scan
            .lines
            .iter()
            .position(|line| !line.is_blank)
            .unwrap_or(0);
        let first_line = &scan.lines[first_non_blank_idx];
        let before = &self.arena.input.as_bytes()[..first_line.start];
        let is_indented = matches!(before.last(), Some(b' ' | b'\t'));
        let first_content = trim_ascii(self.line_content(first_line));
        if first_content.starts_with('\t') {
            return Err(Error::decode("tabs not allowed in indentation"));
        }
        if first_content == "[]" {
            if self.strict && is_indented {
                return Err(Error::decode("unexpected indentation"));
            }
            self.ensure_no_trailing_content(scan, first_non_blank_idx + 1)?;
            return Ok(self.push_node(NodeKind::Array, NodeData::None));
        }
        if first_content.starts_with('[') {
            if let Some(header) = self.parse_array_header(first_content)? {
                if header.key.is_none() {
                    if is_indented {
                        return Err(self.attach_location_for_line(
                            scan,
                            first_non_blank_idx,
                            Error::decode("unexpected indentation"),
                        ));
                    }
                    let parsed = self
                        .parse_array_from_header(&header, scan, first_non_blank_idx + 1, 0)
                        .map_err(|err| self.attach_location_for_slice(scan, first_content, err))?;
                    self.ensure_no_trailing_content(scan, parsed.next_idx)?;
                    return Ok(parsed.node_id);
                }
            }
        }

        if scan.non_blank == 1 && (!is_indented || !self.strict) {
            return self
                .decode_single_line(first_content, scan)
                .map_err(|err| self.attach_location_for_slice(scan, first_content, err));
        }

        if scan.non_blank == 1 && self.strict && is_indented {
            return Err(self.attach_location_for_line(
                scan,
                first_non_blank_idx,
                Error::decode("unexpected indentation"),
            ));
        }

        let (node_id, idx) = self.parse_object_block(scan, 0, 0, None)?;
        if idx < scan.lines.len() {
            return Err(self.attach_location_for_line(
                scan,
                idx,
                Error::decode("unexpected trailing content"),
            ));
        }
        Ok(node_id)
    }

    fn ensure_no_trailing_content(&self, scan: &ScanResult, start_idx: usize) -> Result<()> {
        if let Some((idx, _)) = scan
            .lines
            .iter()
            .enumerate()
            .skip(start_idx)
            .find(|(_, line)| !line.is_blank)
        {
            return Err(self.attach_location_for_line(
                scan,
                idx,
                Error::decode("unexpected trailing content"),
            ));
        }
        Ok(())
    }

    fn decode_single_line(&mut self, line: &'a str, scan: &ScanResult) -> Result<usize> {
        if let Some(array) = self
            .parse_array_line(line)
            .map_err(|err| self.attach_location_for_slice(scan, line, err))?
        {
            return Ok(array);
        }
        if let Some(header) = self
            .parse_array_header(line)
            .map_err(|err| self.attach_location_for_slice(scan, line, err))?
        {
            if let Some(key) = header.key.as_ref() {
                let value = self
                    .build_array_value(&header)
                    .map_err(|err| self.attach_location_for_slice(scan, line, err))?;
                let key_id = self.intern_key(&key.value);
                let pairs = [Pair { key: key_id, value }];
                return Ok(self.push_object(&pairs));
            }
        }

        if let Some((key, value)) =
            split_key_value(line).map_err(|err| self.attach_location_for_slice(scan, line, err))?
        {
            let key = self
                .parse_key_token(trim_ascii(key))
                .map_err(|err| self.attach_location_for_slice(scan, key, err))?;
            let value_id = if trim_ascii(value).is_empty() {
                self.push_object(&[])
            } else {
                let value_trimmed = trim_ascii(value);
                self.parse_value_token(value)
                    .map_err(|err| self.attach_location_for_slice(scan, value_trimmed, err))?
            };
            let key_id = self.intern_key(&key.value);
            let pairs = [Pair {
                key: key_id,
                value: value_id,
            }];
            return Ok(self.push_object(&pairs));
        }

        self.parse_value_token(line)
            .map_err(|err| self.attach_location_for_slice(scan, line, err))
    }

    fn parse_array_line(&mut self, line: &'a str) -> Result<Option<usize>> {
        let trimmed = line.trim_start();
        if !trimmed.starts_with('[') {
            return Ok(None);
        }
        let header = match self.parse_array_header(trimmed)? {
            Some(header) => header,
            None => return Ok(None),
        };
        if header.key.is_some() {
            return Ok(None);
        }
        self.build_array_value(&header).map(Some)
    }

    fn build_array_value(&mut self, header: &HeaderLine<'a>) -> Result<usize> {
        if header.keyed && header.inline.is_none() {
            if self.strict && header.len != 0 {
                return Err(Error::decode("array length mismatch"));
            }
            return Ok(self.push_object(&[]));
        }
        if header.fields.is_some() && header.inline.is_some() {
            return Err(Error::decode(
                "fields-bearing header cannot have inline content",
            ));
        }
        let start = self.arena.children.len();
        if let Some(inline) = header.inline {
            self.parse_inline_array(inline, header.delimiter, header.len)?;
        }
        if self.strict && header.inline.is_none() && header.len > 0 {
            return Err(Error::decode("array payload required"));
        }
        self.close_array(start, header.len)
    }

    /// Adds the items to the arena's children.
    fn parse_inline_array(&mut self, inline: &'a str, delimiter: char, len: usize) -> Result<()> {
        if !self.read_plain_cells(inline, delimiter, delimiter as u8, len) {
            for token in split_delimited(inline, delimiter)? {
                self.push_cell(token)?;
            }
        }
        Ok(())
    }

    fn parse_array_from_header(
        &mut self,
        header: &HeaderLine<'a>,
        scan: &ScanResult,
        idx: usize,
        base_level: usize,
    ) -> Result<ParsedArray> {
        if header.fields.is_some() && header.inline.is_some() {
            return Err(Error::decode(
                "fields-bearing header cannot have inline content",
            ));
        }
        if header.keyed {
            let fields = header
                .fields
                .as_ref()
                .ok_or_else(|| Error::decode("keyed header requires fields"))?;
            let (node_id, next_idx) = self.parse_keyed_block(
                scan,
                idx,
                base_level,
                fields,
                header.delimiter,
                header.len,
            )?;
            return Ok(ParsedArray { node_id, next_idx });
        }
        let start = self.arena.children.len();
        if let Some(inline) = header.inline {
            self.parse_inline_array(inline, header.delimiter, header.len)?;
            return Ok(ParsedArray {
                node_id: self.close_array(start, header.len)?,
                next_idx: idx,
            });
        }

        if let Some(fields) = header.fields.as_ref() {
            let next_idx =
                self.parse_tabular_block(scan, idx, base_level, fields, header.delimiter)?;
            return Ok(ParsedArray {
                node_id: self.close_array(start, header.len)?,
                next_idx,
            });
        }

        if header.len == 0 && self.strict {
            return Ok(ParsedArray {
                node_id: self.push_node(NodeKind::Array, NodeData::None),
                next_idx: idx,
            });
        }

        let open = self.lists.open_items.len();
        let next_idx = self.parse_list_block(scan, idx, base_level + 1)?;
        if self.strict && header.len > 0 && self.lists.open_items.len() == open {
            return Err(Error::decode("array payload required"));
        }
        // The arrays inside this one have added their children by now.
        let start = self.arena.children.len();
        let items = self.lists.open_items.drain(open..);
        self.arena.children.extend(items);
        Ok(ParsedArray {
            node_id: self.close_array(start, header.len)?,
            next_idx,
        })
    }

    fn parse_keyed_block(
        &mut self,
        scan: &ScanResult,
        mut idx: usize,
        base_level: usize,
        fields: &[FieldEntry],
        delimiter: char,
        expected_len: usize,
    ) -> Result<(usize, usize)> {
        let mut plan = RowPlan::new(fields);
        let leaf_count = plan.cells;
        let start = self.lists.open_pairs.len();
        let mut seen = SeenKeys::default();
        let mut entries = 0;
        while idx < scan.lines.len() {
            let line = &scan.lines[idx];
            if line.is_comment {
                idx += 1;
                continue;
            }
            if line.is_blank {
                if !self.strict || entries == 0 {
                    idx += 1;
                    continue;
                }
                let next = self.next_content(scan, idx);
                if scan
                    .lines
                    .get(next)
                    .is_none_or(|line| line.level() <= base_level)
                {
                    break;
                }
                return Err(self.attach_location_for_line(
                    scan,
                    idx,
                    Error::decode("blank line not allowed in keyed object"),
                ));
            }
            if line.level() <= base_level {
                break;
            }
            if line.level() != base_level + 1 {
                return Err(self.attach_location_for_line(
                    scan,
                    idx,
                    Error::decode("unexpected indentation"),
                ));
            }
            let content = trim_ascii(self.line_content(line));
            if content.starts_with('\t') {
                return Err(Error::decode("tabs not allowed in indentation"));
            }
            let Some((key, cells)) = split_key_value(content)? else {
                if self.strict {
                    return Err(self.attach_location_for_slice(
                        scan,
                        content,
                        Error::decode("entry row missing ':'"),
                    ));
                }
                idx += 1;
                continue;
            };
            let key = self.parse_key_token(key)?;
            let cells = trim_ascii(cells);
            let first_cell = self.arena.children.len();
            if cells.is_empty()
                || !self.read_plain_cells(cells, delimiter, delimiter as u8, leaf_count)
            {
                let tokens = if cells.is_empty() {
                    TokenBuf::new()
                } else {
                    split_delimited(cells, delimiter)?
                };
                if self.strict && tokens.len() != leaf_count {
                    return Err(self.attach_location_for_slice(
                        scan,
                        content,
                        Error::decode("tabular row field count mismatch"),
                    ));
                }
                for token in tokens {
                    self.push_cell(token)?;
                }
            }
            let value = self.push_row(fields, &mut plan, first_cell);
            let key_id = self.intern_key(&key.value);
            insert_pair(
                &mut self.lists.open_pairs,
                start,
                &mut seen,
                key_id,
                value,
                self.strict,
            )?;
            entries += 1;
            idx += 1;
        }
        if self.strict && entries != expected_len {
            return Err(Error::decode("array length mismatch"));
        }
        Ok((self.close_object(start), idx))
    }

    /// Adds the rows to the arena's children. Their cells are scalars and objects, which add
    /// none. Returns the line after the block.
    fn parse_tabular_block(
        &mut self,
        scan: &ScanResult,
        mut idx: usize,
        base_level: usize,
        fields: &[FieldEntry],
        delimiter: char,
    ) -> Result<usize> {
        let start = self.arena.children.len();
        let mut tokens = TokenBuf::new();
        let mut plan = RowPlan::new(fields);
        let leaf_count = plan.cells;
        let mut row_level = None;
        while idx < scan.lines.len() {
            let line = &scan.lines[idx];
            if line.is_comment {
                idx += 1;
                continue;
            }
            if line.is_blank {
                if !self.strict || self.arena.children.len() == start {
                    idx += 1;
                    continue;
                }
                let next = self.next_content(scan, idx);
                if scan
                    .lines
                    .get(next)
                    .is_none_or(|line| line.level() <= base_level)
                {
                    break;
                }
                return Err(self.attach_location_for_line(
                    scan,
                    idx,
                    Error::decode("blank line not allowed in array"),
                ));
            }
            let level = line.level();
            if row_level.is_none() {
                if level <= base_level {
                    return Ok(idx);
                }
                if self.strict && level != base_level + 1 {
                    return Err(self.attach_location_for_line(
                        scan,
                        idx,
                        Error::decode("unexpected indentation"),
                    ));
                }
                row_level = Some(level);
            }
            let row_level = row_level.unwrap();
            if level < row_level {
                return Ok(idx);
            }
            if level > row_level {
                return Err(self.attach_location_for_line(
                    scan,
                    idx,
                    Error::decode("unexpected indentation"),
                ));
            }
            let row_content = trim_ascii(self.line_content(line));
            if delimiter != '\t' && row_content.starts_with('\t') {
                return Err(Error::decode("tabs not allowed in indentation"));
            }
            let first_cell = self.arena.children.len();
            // A colon before the first delimiter ends the table.
            if !self.read_plain_cells(row_content, delimiter, b':', leaf_count) {
                if !split_row(row_content, delimiter, &mut tokens)
                    .map_err(|err| self.attach_location_for_slice(scan, row_content, err))?
                {
                    return Ok(idx);
                }
                if tokens.len() != leaf_count && self.strict {
                    return Err(self.attach_location_for_slice(
                        scan,
                        row_content,
                        Error::decode("tabular row field count mismatch"),
                    ));
                }
                for token in tokens.iter() {
                    self.push_cell(token)
                        .map_err(|err| self.attach_location_for_slice(scan, token, err))?;
                }
            }
            let row = self.push_row(fields, &mut plan, first_cell);
            self.arena.children.push(row);
            idx += 1;
        }
        Ok(idx)
    }

    /// Adds a trimmed cell or inline item to the arena's children.
    fn push_cell(&mut self, token: &str) -> Result<()> {
        let node = if token.is_empty() {
            self.empty_string_node()
        } else if token == "[]" {
            let span = self.span_for(token);
            self.push_span(NodeKind::String, span)
        } else {
            self.parse_value_token_trimmed(token)?
        };
        self.arena.children.push(node);
        Ok(())
    }

    /// Adds `count` cells to the arena's children in one pass over `text`, or any number of
    /// them in non-strict mode. Returns false and adds nothing if anything is unusual, such as
    /// a wrong count or `stop` before the first delimiter. The caller then splits the text
    /// first, which finds errors in their order.
    fn read_plain_cells(&mut self, text: &str, delimiter: char, stop: u8, count: usize) -> bool {
        let children = self.arena.children.len();
        let nodes = self.arena.nodes.len();
        let strings = self.arena.strings.len();
        let shared = (self.null_node, self.empty_string_node);
        let limit = if self.strict { count } else { usize::MAX };
        let is_read = self.try_read_cells(text, delimiter as u8, stop, limit);
        let is_complete = self.arena.children.len() - children == count;
        if is_read.is_some() && (is_complete || !self.strict) {
            return true;
        }
        self.arena.children.truncate(children);
        self.arena.nodes.truncate(nodes);
        self.arena.strings.truncate(strings);
        (self.null_node, self.empty_string_node) = shared;
        false
    }

    /// Reads the cell at `at` if it is an integer or decimal with nothing after it.
    #[inline]
    fn read_number_cell(
        &mut self,
        bytes: &[u8],
        at: usize,
        delimiter: u8,
    ) -> Option<(usize, usize)> {
        let digits = at + usize::from(bytes[at] == b'-');
        let (value, integer_end) = read_digits(bytes, digits);
        let integer = &bytes[digits..integer_end];
        let mut end = integer_end;
        if bytes.get(end) == Some(&b'.') {
            end = read_digits(bytes, end + 1).1;
        }
        let is_whole_cell = bytes.get(end).is_none_or(|&byte| byte == delimiter);
        // Without an exponent, a number this short is below 10^308 and thus finite.
        if integer.is_empty() || !is_whole_cell || end - at > 308 {
            return None;
        }
        let span = Span { start: at, end };
        let node = if end > integer_end + 1 {
            self.push_span(NodeKind::Number, span)
        } else if end > integer_end || (integer.len() > 1 && integer[0] == b'0') {
            // `1.` and `007` are text.
            return None;
        } else if digits == at && is_bounded_uint(integer) {
            self.push_uint(value, span)
        } else {
            self.push_span(NodeKind::Number, span)
        };
        Some((node, end))
    }

    /// Reads the cell at `at` if it is `true`, `false` or `null` with nothing after it.
    #[inline]
    fn read_word_cell(&mut self, bytes: &[u8], at: usize, delimiter: u8) -> Option<(usize, usize)> {
        let end = at + if bytes[at] == b'f' { 5 } else { 4 };
        if bytes.get(end).is_some_and(|&byte| byte != delimiter) {
            return None;
        }
        let node = match bytes.get(at..end)? {
            b"true" => self.push_bool(true),
            b"false" => self.push_bool(false),
            b"null" => self.null_node(),
            _ => return None,
        };
        Some((node, end))
    }

    /// Speculatively appends cells, possibly leaving partial output on failure.
    /// `read_plain_cells` owns rollback, including shared scalar-node indices.
    #[inline]
    fn try_read_cells(
        &mut self,
        text: &str,
        delimiter: u8,
        mut stop: u8,
        limit: usize,
    ) -> Option<()> {
        let span = self.span_for(text);
        let input = self.arena.input;
        let bytes = &input.as_bytes()[..span.end];
        let mut at = span.start;
        for _ in 0..limit {
            while bytes.get(at) == Some(&b' ') {
                at += 1;
            }
            let begin = at;
            let first = bytes.get(at).copied().unwrap_or(delimiter);
            let value = if first == delimiter {
                self.empty_string_node()
            } else if first == b'"' {
                let body = at + 1;
                let len = memchr2(b'"', b'\\', &bytes[body..])?;
                let id = if bytes[body + len] == b'"' {
                    if has_control_character(&bytes[body..body + len]) {
                        return None;
                    }
                    at = body + len + 1;
                    let span = Span {
                        start: body,
                        end: body + len,
                    };
                    self.push_span(NodeKind::String, span)
                } else {
                    at = skip_quoted(bytes, body + len)?;
                    let string = self.parse_quoted_ref(&input[begin..at]).ok()?;
                    self.push_string(string)
                };
                while bytes.get(at) == Some(&b' ') {
                    at += 1;
                }
                id
            } else if let Some((id, end)) = match first {
                // One range, because a branch on the sign would be hard to predict.
                b'-'..=b'9' => self.read_number_cell(bytes, at, delimiter),
                b't' | b'f' | b'n' => self.read_word_cell(bytes, at, delimiter),
                _ => None,
            } {
                at = end;
                id
            } else {
                at = cell_end(bytes, at, delimiter, stop)?;
                let mut end = at;
                while bytes[end - 1] == b' ' {
                    end -= 1;
                }
                let token = &input[begin..end];
                match (first, token) {
                    (b'0'..=b'9' | b'-', _) | (_, "true" | "false" | "null") => {
                        self.parse_value_token_trimmed(token).ok()?
                    }
                    _ => self.push_span(NodeKind::String, Span { start: begin, end }),
                }
            };
            self.arena.children.push(value);
            match bytes.get(at) {
                None => return Some(()),
                Some(&byte) if byte == delimiter => at += 1,
                Some(_) => return None,
            }
            stop = delimiter;
        }
        None
    }

    /// Adds the object with these fields to `plan`. `cells` counts the cells before it.
    fn plan_object(
        &mut self,
        fields: &[FieldEntry],
        plan: &mut RowPlan,
        cells: &mut usize,
    ) -> usize {
        let object = plan.objects.len();
        let start = plan.fields.len();
        let end = start + fields.len();
        plan.objects.push(start..end);
        plan.fields.resize(end, (0, Source::Cell(0)));
        for (at, field) in (start..).zip(fields) {
            let key = self.intern_key(&field.key.value);
            let source = if field.children.is_empty() {
                *cells += 1;
                Source::Cell(*cells - 1)
            } else {
                Source::Object(self.plan_object(&field.children, plan, cells))
            };
            plan.fields[at] = (key, source);
        }
        // Strict headers have already rejected duplicate fields.
        if !self.strict {
            let mut keys: Vec<usize> = plan.fields[start..end].iter().map(|f| f.0).collect();
            keys.sort_unstable();
            plan.repeats_key |= keys.windows(2).any(|pair| pair[0] == pair[1]);
        }
        object
    }

    /// Replaces the trailing cell indices with row objects and returns the row node.
    /// Complete rows with unique field names reuse the plan; permissive rows with
    /// missing cells or duplicate names use the general object builder instead.
    fn push_row(&mut self, fields: &[FieldEntry], plan: &mut RowPlan, first_cell: usize) -> usize {
        if plan.objects.is_empty() {
            self.plan_object(fields, plan, &mut 0);
        }
        let is_complete = || self.arena.children.len() - first_cell == plan.cells;
        if !self.strict && (plan.repeats_key || !is_complete()) {
            let row = self.build_field_object(fields, &mut { first_cell });
            self.arena.children.truncate(first_cell);
            return row;
        }
        let row = self.arena.nodes.len();
        let first_pair = self.arena.pairs.len();
        let cells = &self.arena.children[first_cell..];
        let pairs = plan.fields.iter().map(|&(key, source)| Pair {
            key,
            value: match source {
                Source::Cell(at) => cells[at],
                Source::Object(at) => row + at,
            },
        });
        self.arena.pairs.extend(pairs);
        let objects = plan.objects.iter().map(|fields| Node {
            kind: NodeKind::Object,
            data: NodeData::None,
            first_child: first_pair + fields.start,
            child_len: fields.len(),
        });
        self.arena.nodes.extend(objects);
        self.arena.children.truncate(first_cell);
        row
    }

    /// A row may have fewer cells than fields, and fields may repeat.
    fn build_field_object(&mut self, fields: &[FieldEntry], cell: &mut usize) -> usize {
        let mut pairs = Vec::with_capacity(fields.len());
        let mut seen = SeenKeys::default();
        for field in fields {
            let value = if field.children.is_empty() {
                let value = self.arena.children.get(*cell).copied();
                *cell += 1;
                let Some(value) = value else {
                    continue;
                };
                value
            } else {
                self.build_field_object(&field.children, cell)
            };
            let key = self.intern_key(&field.key.value);
            insert_pair(&mut pairs, 0, &mut seen, key, value, false)
                .expect("non-strict insertion cannot fail");
        }
        self.push_object(&pairs)
    }

    /// Adds the items to `open_items`. Returns the line after the block.
    fn parse_list_block(
        &mut self,
        scan: &ScanResult,
        mut idx: usize,
        item_level: usize,
    ) -> Result<usize> {
        let start = self.lists.open_items.len();
        while idx < scan.lines.len() {
            let line = &scan.lines[idx];
            if line.is_comment {
                idx += 1;
                continue;
            }
            if line.is_blank {
                if !self.strict || self.lists.open_items.len() == start {
                    idx += 1;
                    continue;
                }
                let next = self.next_content(scan, idx);
                if scan
                    .lines
                    .get(next)
                    .is_none_or(|line| line.level() < item_level)
                {
                    break;
                }
                return Err(self.attach_location_for_line(
                    scan,
                    idx,
                    Error::decode("blank line not allowed in array"),
                ));
            }
            let level = line.level();
            if level < item_level {
                break;
            }
            if level > item_level {
                return Err(self.attach_location_for_line(
                    scan,
                    idx,
                    Error::decode("unexpected indentation"),
                ));
            }
            let content = trim_ascii(self.line_content(line));
            if content != "-" && !content.starts_with("- ") {
                return Err(self.attach_location_for_slice(
                    scan,
                    content,
                    Error::decode("expected list item"),
                ));
            }
            let item_content = if content == "-" {
                ""
            } else {
                trim_ascii(&content[2..])
            };
            let (item, next_idx) = self.parse_list_item(item_content, scan, idx + 1, item_level)?;
            self.lists.open_items.push(item);
            idx = next_idx;
        }
        Ok(idx)
    }

    fn parse_list_item(
        &mut self,
        item_content: &'a str,
        scan: &ScanResult,
        idx: usize,
        item_level: usize,
    ) -> Result<(usize, usize)> {
        if item_content.is_empty() {
            return Ok((self.push_object(&[]), idx));
        }
        if item_content == "[]" {
            return Ok((self.push_node(NodeKind::Array, NodeData::None), idx));
        }

        if let Some(field) = self.parse_expected_field(item_content) {
            return self
                .parse_object_item_from_line(field, item_content, scan, idx, item_level)
                .map_err(|err| self.attach_location_for_slice(scan, item_content, err));
        }
        let content = self
            .parse_line(item_content)
            .map_err(|err| self.attach_location_for_slice(scan, item_content, err))?;
        if let LineContent::Header(header) = content {
            if header.key.is_none() {
                if header.fields.is_some() {
                    return Err(self.attach_location_for_slice(
                        scan,
                        item_content,
                        Error::decode("fields-bearing header requires a key in a list item"),
                    ));
                }
                let parsed = self
                    .parse_array_from_header(&header, scan, idx, item_level)
                    .map_err(|err| self.attach_location_for_slice(scan, item_content, err))?;
                return Ok((parsed.node_id, parsed.next_idx));
            }
            let key = header.key.clone().ok_or_else(|| {
                self.attach_location_for_slice(
                    scan,
                    item_content,
                    Error::decode("array header missing key in object context"),
                )
            })?;
            let array_base_level = item_level + 1;
            let parsed = self
                .parse_array_from_header(&header, scan, idx, array_base_level)
                .map_err(|err| self.attach_location_for_slice(scan, item_content, err))?;
            let first = Pair {
                key: self.intern_key(&key.value),
                value: parsed.node_id,
            };
            return self
                .parse_object_block(scan, parsed.next_idx, item_level + 1, Some(first))
                .map_err(|err| self.attach_location_for_slice(scan, item_content, err));
        }

        if let LineContent::Field(key, value) = content {
            let key = self
                .parse_object_key_id(key)
                .map_err(|err| self.attach_location_for_slice(scan, key, err))?;
            return self
                .parse_object_item_from_line((key, value), item_content, scan, idx, item_level)
                .map_err(|err| self.attach_location_for_slice(scan, item_content, err));
        }

        let value = self
            .parse_value_token_trimmed(item_content)
            .map_err(|err| self.attach_location_for_slice(scan, item_content, err))?;
        Ok((value, idx))
    }

    fn parse_object_item_from_line(
        &mut self,
        first_field: (usize, &'a str),
        first_content: &'a str,
        scan: &ScanResult,
        idx: usize,
        item_level: usize,
    ) -> Result<(usize, usize)> {
        let base_level = item_level + 1;
        let (key, value, idx) =
            self.parse_field(first_field, first_content, scan, idx, base_level)?;
        self.parse_object_block(scan, idx, base_level, Some(Pair { key, value }))
            .map_err(|err| self.attach_location_for_slice(scan, first_content, err))
    }

    /// Parses `key: value`, or `key:` and the object below it, which starts at `idx`.
    /// Returns the key, the value, and the line after them.
    // Inlined so that nested objects take one stack frame less per level.
    #[inline(always)]
    fn parse_field(
        &mut self,
        (key_id, value): (usize, &'a str),
        content: &'a str,
        scan: &ScanResult,
        idx: usize,
        level: usize,
    ) -> Result<(usize, usize, usize)> {
        let value = trim_ascii(value);
        if value.is_empty() {
            let (nested, next_idx) = self
                .parse_object_block(scan, idx, level + 1, None)
                .map_err(|err| self.attach_location_for_slice(scan, content, err))?;
            return Ok((key_id, nested, next_idx));
        }
        let value_id = self
            .parse_value_token_trimmed(value)
            .map_err(|err| self.attach_location_for_slice(scan, value, err))?;
        Ok((key_id, value_id, idx))
    }

    /// Parses the fields at `base_level`, after the `first` one if a list item starts them.
    fn parse_object_block(
        &mut self,
        scan: &ScanResult,
        mut idx: usize,
        base_level: usize,
        first: Option<Pair>,
    ) -> Result<(usize, usize)> {
        let in_list_item = first.is_some();
        let start = self.lists.open_pairs.len();
        self.lists.open_pairs.extend(first);
        let mut seen = SeenKeys {
            next: first.map_or(0, |pair| pair.key + 1),
            index: None,
        };
        while idx < scan.lines.len() {
            let line = &scan.lines[idx];
            if line.is_comment {
                idx += 1;
                continue;
            }
            if line.is_blank {
                if self.strict && in_list_item {
                    let next = self.next_content(scan, idx);
                    if scan
                        .lines
                        .get(next)
                        .is_some_and(|line| line.level() >= base_level)
                    {
                        return Err(self.attach_location_for_line(
                            scan,
                            idx,
                            Error::decode("blank line not allowed inside list item"),
                        ));
                    }
                    idx = next;
                    continue;
                }
                idx += 1;
                continue;
            }
            let level = line.level();
            if level < base_level {
                break;
            }
            if level > base_level {
                return Err(self.attach_location_for_line(
                    scan,
                    idx,
                    Error::decode("unexpected indentation"),
                ));
            }
            let content = trim_ascii(self.line_content(line));
            if content.starts_with('\t') {
                return Err(Error::decode("tabs not allowed in indentation"));
            }

            let parsed = match self.parse_expected_field(content) {
                Some((key, value)) => LineContent::Known(key, value),
                None => self
                    .parse_line(content)
                    .map_err(|err| self.attach_location_for_slice(scan, content, err))?,
            };
            let field = match parsed {
                LineContent::Header(header) => {
                    let key = header.key.as_ref().ok_or_else(|| {
                        self.attach_location_for_slice(
                            scan,
                            content,
                            Error::decode("array header missing key in object context"),
                        )
                    })?;
                    let parsed = self
                        .parse_array_from_header(&header, scan, idx + 1, base_level)
                        .map_err(|err| self.attach_location_for_slice(scan, content, err))?;
                    let key_id = self.intern_key(&key.value);
                    insert_pair(
                        &mut self.lists.open_pairs,
                        start,
                        &mut seen,
                        key_id,
                        parsed.node_id,
                        self.strict,
                    )?;
                    idx = parsed.next_idx;
                    continue;
                }
                LineContent::Known(key, value) => (key, value),
                LineContent::Field(key, value) => {
                    let key = self
                        .parse_object_key_id(key)
                        .map_err(|err| self.attach_location_for_slice(scan, key, err))?;
                    (key, value)
                }
                LineContent::Other => {
                    return Err(self.attach_location_for_slice(
                        scan,
                        content,
                        Error::decode("object field missing ':'"),
                    ));
                }
            };
            let (key_id, value_id, next_idx) =
                self.parse_field(field, content, scan, idx + 1, base_level)?;
            insert_pair(
                &mut self.lists.open_pairs,
                start,
                &mut seen,
                key_id,
                value_id,
                self.strict,
            )?;
            idx = next_idx;
        }
        Ok((self.close_object(start), idx))
    }

    fn parse_value_token(&mut self, token: &str) -> Result<usize> {
        let token = trim_ascii(token);
        self.parse_value_token_trimmed(token)
    }

    fn parse_value_token_trimmed(&mut self, token: &str) -> Result<usize> {
        if token.is_empty() {
            return Err(Error::decode("empty value"));
        }
        if token.starts_with('"') {
            let string_ref = self.parse_quoted_ref(token)?;
            return Ok(self.push_string(string_ref));
        }
        if token == "[]" {
            return Ok(self.push_node(NodeKind::Array, NodeData::None));
        }
        match token {
            "null" => return Ok(self.null_node()),
            "true" => return Ok(self.push_bool(true)),
            "false" => return Ok(self.push_bool(false)),
            _ => {}
        }
        let span = self.span_for(token);
        if !matches!(token.as_bytes()[0], b'0'..=b'9' | b'-') {
            return Ok(self.push_span(NodeKind::String, span));
        }
        let (value, end) = read_digits(token.as_bytes(), 0);
        if end == token.len() && is_bounded_uint(token.as_bytes()) {
            return Ok(self.push_uint(value, span));
        }
        let kind = if is_number_token(token) {
            NodeKind::Number
        } else {
            NodeKind::String
        };
        Ok(self.push_span(kind, span))
    }

    fn parse_key_token(&self, token: &'a str) -> Result<KeyToken> {
        Ok(KeyToken {
            value: SmolStr::new(self.parse_key_text(token)?),
        })
    }

    fn parse_key_text(&self, token: &'a str) -> Result<Cow<'a, str>> {
        let token = trim_ascii(token);
        if !token.starts_with('"') {
            return Ok(Cow::Borrowed(token));
        }
        match self.parse_quoted_ref(token)? {
            StringRef::Span(span) => self
                .arena
                .input
                .get(span.start..span.end)
                .map(Cow::Borrowed)
                .ok_or_else(|| Error::decode("invalid string span")),
            StringRef::Owned(value) => Ok(Cow::Owned(value)),
        }
    }

    fn parse_quoted_ref(&self, token: &str) -> Result<StringRef> {
        let token = trim_ascii(token);
        if token.len() < 2 || !token.starts_with('"') || !token.ends_with('"') {
            return Err(Error::decode("unterminated string"));
        }
        let inner = &token[1..token.len() - 1];
        let bytes = inner.as_bytes();
        if has_control_character(bytes) {
            return Err(Error::decode("literal control character in quoted string"));
        }
        if memchr(b'\\', bytes).is_none() {
            if memchr(b'"', bytes).is_some() {
                return Err(Error::decode("unexpected content after quoted token"));
            }
            let span = self.span_for(inner);
            return Ok(StringRef::Span(span));
        }
        let mut out = String::with_capacity(inner.len());
        let mut idx = 0;
        while idx < bytes.len() {
            let Some(offset) = memchr2(b'\\', b'"', &bytes[idx..]) else {
                out.push_str(&inner[idx..]);
                break;
            };
            let pos = idx + offset;
            match bytes[pos] {
                b'\\' => {
                    out.push_str(&inner[idx..pos]);
                    let next_idx = pos + 1;
                    let next = bytes
                        .get(next_idx)
                        .ok_or_else(|| Error::decode("unterminated escape"))?;
                    match next {
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'u' => {
                            let hex_end = next_idx + 5;
                            let hex = inner
                                .get(next_idx + 1..hex_end)
                                .ok_or_else(|| Error::decode("unterminated unicode escape"))?;
                            if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                                return Err(Error::decode("invalid unicode escape"));
                            }
                            let code = u16::from_str_radix(hex, 16)
                                .map_err(|_| Error::decode("invalid unicode escape"))?;
                            if (0xd800..=0xdfff).contains(&code) {
                                return Err(Error::decode("unicode surrogate escapes not allowed"));
                            }
                            out.push(
                                char::from_u32(code as u32)
                                    .ok_or_else(|| Error::decode("invalid unicode escape"))?,
                            );
                            idx = hex_end;
                            continue;
                        }
                        _ => return Err(Error::decode("invalid escape")),
                    }
                    idx = pos + 2;
                }
                _ => return Err(Error::decode("unterminated string")),
            }
        }
        Ok(StringRef::Owned(out))
    }

    fn parse_line(&self, line: &'a str) -> Result<LineContent<'a>> {
        let field = match Structure::of(line)? {
            Structure::Bracket(at) => match self.parse_array_header_at(line, at)? {
                Some(header) => return Ok(LineContent::Header(header)),
                // Text such as `[x] task`. No colon and no open quote comes before the bracket.
                None if memchr2(b':', b'"', &line.as_bytes()[at..]).is_none() => None,
                None => split_key_value(line)?,
            },
            Structure::Colon(at) => Some((&line[..at], &line[at + 1..])),
            Structure::Plain => None,
        };
        Ok(field.map_or(LineContent::Other, |(key, value)| {
            LineContent::Field(key, value)
        }))
    }

    fn parse_array_header(&self, line: &'a str) -> Result<Option<HeaderLine<'a>>> {
        match Structure::of(line)? {
            Structure::Bracket(at) => self.parse_array_header_at(line, at),
            _ => Ok(None),
        }
    }

    fn parse_array_header_at(
        &self,
        line: &'a str,
        bracket_start: usize,
    ) -> Result<Option<HeaderLine<'a>>> {
        match self.parse_array_header_inner(line, bracket_start) {
            Ok(header) => Ok(header),
            Err(err)
                if !self.strict
                    && matches!(
                        err.message.as_str(),
                        "array length missing"
                            | "invalid array length"
                            | "invalid array delimiter"
                            | "invalid array header suffix"
                            | "unterminated array header"
                            | "unterminated field list"
                            | "unmatched field brace"
                            | "empty field name"
                            | "invalid field name"
                            | "field delimiter mismatch"
                            | "keyed header requires fields"
                    ) =>
            {
                Ok(None)
            }
            Err(err) => Err(err),
        }
    }

    fn parse_array_header_inner(
        &self,
        line: &'a str,
        bracket_start: usize,
    ) -> Result<Option<HeaderLine<'a>>> {
        let bracket_end = match line[bracket_start + 1..].find(']') {
            Some(idx) => bracket_start + 1 + idx,
            None => return Err(Error::decode("unterminated array header")),
        };

        let raw_key_part = &line[..bracket_start];
        if raw_key_part.ends_with(' ') || raw_key_part.ends_with('\t') {
            if self.strict {
                return Err(Error::decode("whitespace before bracket segment"));
            }
            return Ok(None);
        }
        let key_part = trim_ascii(raw_key_part);
        let key = if key_part.is_empty() {
            None
        } else {
            Some(self.parse_key_token(key_part)?)
        };

        let inner = &line[bracket_start + 1..bracket_end];
        if inner.is_empty() {
            return Err(Error::decode("array length missing"));
        }
        let mut digits_end = 0;
        for (idx, ch) in inner.char_indices() {
            if ch.is_ascii_digit() {
                digits_end = idx + ch.len_utf8();
            } else {
                break;
            }
        }
        if digits_end == 0 {
            return Err(Error::decode("array length missing"));
        }
        let len: usize = inner[..digits_end]
            .parse()
            .map_err(|_| Error::decode("invalid array length"))?;
        if digits_end > 1 && inner.starts_with('0') {
            return Err(Error::decode("invalid array length"));
        }
        let mut remainder = &inner[digits_end..];
        let keyed = remainder.starts_with(':');
        if keyed {
            remainder = &remainder[1..];
        }
        let delimiter = match remainder {
            "" => ',',
            "\t" => '\t',
            "|" => '|',
            _ => return Err(Error::decode("invalid array delimiter")),
        };

        let mut rest = &line[bracket_end + 1..];
        if rest.starts_with(char::is_whitespace) {
            return Err(Error::decode("invalid array header suffix"));
        }
        let mut fields = None;
        if rest.starts_with('{') {
            let end =
                matching_brace(rest).ok_or_else(|| Error::decode("unterminated field list"))?;
            let field_segment = &rest[1..end];
            if b",|\t".iter().copied().any(|candidate| {
                candidate != delimiter as u8 && first_unquoted(field_segment, candidate).is_some()
            }) {
                return Err(Error::decode("field delimiter mismatch"));
            }
            fields = Some(self.parse_field_entries(field_segment, delimiter)?);
            rest = &rest[end + 1..];
        }
        if keyed && fields.is_none() {
            return Err(Error::decode("keyed header requires fields"));
        }

        let Some(after_colon) = rest.strip_prefix(':') else {
            return Err(Error::decode(if rest.contains(':') {
                "invalid array header suffix"
            } else {
                "array header missing ':'"
            }));
        };
        let inline = trim_ascii(after_colon);
        let inline = if inline.is_empty() {
            None
        } else {
            Some(inline)
        };
        if !self.strict && fields.is_some() && inline.is_some() {
            return Ok(None);
        }

        Ok(Some(HeaderLine {
            key,
            len,
            delimiter,
            keyed,
            fields,
            inline,
        }))
    }

    fn parse_field_entries(&self, input: &'a str, delimiter: char) -> Result<Vec<FieldEntry>> {
        let tokens = split_top_level(input, delimiter)?;
        let mut result: Vec<FieldEntry> = Vec::with_capacity(tokens.len());
        let mut names = HashMap::<SmolStr, ()>::new();
        for token in tokens {
            let (name, nested) = split_field(token)?;
            let children = match nested {
                Some(nested) => self.parse_field_entries(nested, delimiter)?,
                None => Vec::new(),
            };
            let key = self.parse_key_token(name)?;
            if self.strict {
                let is_duplicate = if result.len() < LINEAR_FIELDS {
                    result.iter().any(|field| field.key.value == key.value)
                } else {
                    if names.is_empty() {
                        names.extend(result.iter().map(|field| (field.key.value.clone(), ())));
                    }
                    names.insert(key.value.clone(), ()).is_some()
                };
                if is_duplicate {
                    return Err(Error::decode("duplicate field name"));
                }
            }
            result.push(FieldEntry { key, children });
        }
        if result.is_empty() {
            return Err(Error::decode("empty field name"));
        }
        Ok(result)
    }

    /// Finds the next line with content. Every block that a blank line may end asks for
    /// the same one, so the answer is kept.
    fn next_content(&mut self, scan: &ScanResult, idx: usize) -> usize {
        if let Some((_, next)) = self.blank_run.filter(|&(start, _)| start == idx) {
            return next;
        }
        let blanks = scan.lines[idx..].iter().take_while(|line| line.is_blank);
        let next = idx + blanks.count();
        self.blank_run = Some((idx, next));
        next
    }

    fn line_content(&self, line: &ScanLine) -> &'a str {
        &self.arena.input[line.start..line.end]
    }

    /// Where the line begins, including its indentation. Only errors need this.
    fn line_start(&self, line: &ScanLine) -> usize {
        let before = &self.arena.input[..line.start];
        match before.rfind('\n') {
            Some(newline) => newline + 1,
            None if before.starts_with('\u{feff}') => '\u{feff}'.len_utf8(),
            None => 0,
        }
    }

    fn reject_blanks_in_header_spans(&self, scan: &ScanResult) -> Result<()> {
        if !self.strict {
            return Ok(());
        }
        // Trailing blank lines cannot interrupt a header span. Most encoder
        // output has no other blanks, so avoid reparsing every line as a header.
        let Some(last_content) = scan.lines.iter().rposition(|line| !line.is_blank) else {
            return Ok(());
        };
        if !scan.lines[..last_content]
            .iter()
            .any(|line| line.is_blank && !line.is_comment)
        {
            return Ok(());
        }
        // The lines whose span may still be open, by strictly increasing level. All but
        // the last have content below them.
        let mut open: Vec<(usize, &'a str)> = Vec::new();
        let mut lines = scan.lines.iter().enumerate().peekable();
        while let Some((idx, line)) = lines.next() {
            if line.is_comment {
                continue;
            }
            if !line.is_blank {
                let content = trim_ascii(self.line_content(line));
                // A keyed field carried by a list marker stands one level
                // deeper than the marker for scope purposes (§10).
                let (candidate, level) = match content.strip_prefix("- ") {
                    Some(rest) => (rest, line.level() + usize::from(!rest.starts_with('['))),
                    None => (content, line.level()),
                };
                while open.pop_if(|(level, _)| *level >= line.level()).is_some() {}
                open.push((level, candidate));
                continue;
            }
            while lines.next_if(|(_, line)| line.is_blank).is_some() {}
            let Some((_, next)) = lines.peek() else {
                break;
            };
            // The next line closes every header that it does not belong to, and other lines
            // never matter again, so look at each line once.
            let started = open.len().saturating_sub(1);
            for (level, candidate) in open.drain(..started) {
                if next.level() > level
                    && matches!(self.parse_array_header(candidate), Ok(Some(header)) if header.inline.is_none())
                {
                    return Err(self.attach_location_for_line(
                        scan,
                        idx,
                        Error::decode("blank line not allowed inside array header span"),
                    ));
                }
            }
        }
        Ok(())
    }

    fn reserve_from_scan(&mut self, scan: &ScanResult) {
        let estimated_nodes = scan.non_blank.saturating_mul(2).max(4);
        self.arena.nodes.reserve(estimated_nodes);
        self.arena.pairs.reserve(scan.non_blank);
        self.arena.children.reserve(scan.non_blank);
    }

    /// Converts a subslice of this arena's original input to byte offsets.
    /// An unrelated or newly allocated string is not a valid argument, even if
    /// its contents match the input; offsets are derived from pointer addresses.
    fn span_for(&self, slice: &str) -> Span {
        let base = self.arena.input.as_ptr() as usize;
        let start = slice.as_ptr() as usize - base;
        Span {
            start,
            end: start + slice.len(),
        }
    }

    fn location_from_offset(&self, scan: &ScanResult, offset: usize) -> Option<Location> {
        for (idx, line) in scan.lines.iter().enumerate() {
            if offset <= line.end {
                let column = offset.saturating_sub(self.line_start(line));
                return Some(Location {
                    offset,
                    line: idx + 1,
                    column: column + 1,
                });
            }
        }
        None
    }

    fn attach_location_from_offset(&self, scan: &ScanResult, offset: usize, err: Error) -> Error {
        if err.location.is_some() {
            return err;
        }
        match self.location_from_offset(scan, offset) {
            Some(location) => err.with_location(location),
            None => err,
        }
    }

    fn attach_location_for_line(&self, scan: &ScanResult, line_idx: usize, err: Error) -> Error {
        let offset = scan
            .lines
            .get(line_idx)
            .map(|line| self.line_start(line))
            .unwrap_or(0);
        self.attach_location_from_offset(scan, offset, err)
    }

    fn attach_location_for_slice(&self, scan: &ScanResult, slice: &str, err: Error) -> Error {
        let offset = self.span_for(slice).start;
        self.attach_location_from_offset(scan, offset, err)
    }

    fn intern_key(&mut self, key: &SmolStr) -> usize {
        self.find_key(key)
            .unwrap_or_else(|| self.insert_new_key(key.clone()))
    }

    fn parse_object_key_id(&mut self, token: &'a str) -> Result<usize> {
        let text = self.parse_key_text(token)?;
        Ok(self
            .find_key(&text)
            .unwrap_or_else(|| self.insert_new_key(SmolStr::new(text))))
    }

    /// Looks a key up, trying first the one that followed the previous key last time.
    /// List items mostly repeat their keys in order.
    fn find_key(&mut self, key: &str) -> Option<usize> {
        let keys = &self.arena.keys;
        let guess = *self.lists.next_keys.get(self.last_key)?;
        if keys.get(guess).is_some_and(|guess| guess == key) {
            self.last_key = guess;
            return Some(guess);
        }
        let id = if keys.len() <= LINEAR_KEYS {
            keys.iter().position(|other| other == key)?
        } else if keys.len() <= TAGGED_KEYS {
            let tag = key_tag(key.as_bytes());
            let mut tags = self.lists.key_tags.iter().zip(keys);
            tags.position(|(other, text)| *other == tag && text == key)?
        } else {
            *self.key_lookup.get(key)?
        };
        self.lists.next_keys[self.last_key] = id;
        self.last_key = id;
        Some(id)
    }

    /// Recognizes a field whose key followed the previous key last time.
    fn parse_expected_field(&mut self, line: &'a str) -> Option<(usize, &'a str)> {
        let guess = *self.lists.next_keys.get(self.last_key)?;
        let key = self.arena.keys.get(guess)?.as_str();
        let value = line.strip_prefix(key)?.strip_prefix(':')?;
        // Other keys may hold quotes, brackets or colons, which mean something in a line.
        if !is_canonical_unquoted_key(key) {
            return None;
        }
        self.last_key = guess;
        Some((guess, value))
    }

    fn insert_new_key(&mut self, key: SmolStr) -> usize {
        let id = self.arena.keys.len();
        self.arena.keys.push(key);
        if (LINEAR_KEYS..TAGGED_KEYS).contains(&id) {
            let untagged = &self.arena.keys[self.lists.key_tags.len()..];
            let tags = untagged.iter().map(|key| key_tag(key.as_bytes()));
            self.lists.key_tags.extend(tags);
        } else if id == TAGGED_KEYS {
            self.key_lookup
                .extend(self.arena.keys.iter().cloned().zip(0..));
        } else if id > TAGGED_KEYS {
            if self.key_lookup.len() == self.key_lookup.capacity() {
                // Growing hashes every key again, so do it half as often as the map would.
                self.key_lookup.reserve(3 * id);
            }
            self.key_lookup.insert(self.arena.keys[id].clone(), id);
        }
        if let Some(next) = self.lists.next_keys.get_mut(self.last_key) {
            *next = id;
        }
        self.lists.next_keys.push(NO_KEY);
        self.last_key = id;
        id
    }

    fn push_node(&mut self, kind: NodeKind, data: NodeData) -> usize {
        let index = self.arena.nodes.len();
        self.arena.nodes.push(Node {
            kind,
            data,
            first_child: 0,
            child_len: 0,
        });
        index
    }

    /// Makes an array of the arena's children since `start`.
    fn close_array(&mut self, start: usize, expected_len: usize) -> Result<usize> {
        let len = self.arena.children.len() - start;
        if self.strict && len != expected_len {
            return Err(Error::decode("array length mismatch"));
        }
        let node = self.push_node(NodeKind::Array, NodeData::None);
        self.arena.nodes[node].first_child = start;
        self.arena.nodes[node].child_len = len;
        Ok(node)
    }

    /// Makes an object of the open pairs since `start`.
    fn close_object(&mut self, start: usize) -> usize {
        let node = self.push_node(NodeKind::Object, NodeData::None);
        self.arena.nodes[node].first_child = self.arena.pairs.len();
        self.arena.nodes[node].child_len = self.lists.open_pairs.len() - start;
        self.arena
            .pairs
            .extend(self.lists.open_pairs.drain(start..));
        node
    }

    fn push_object(&mut self, pairs: &[Pair]) -> usize {
        let node_index = self.push_node(NodeKind::Object, NodeData::None);
        let start = self.arena.pairs.len();
        self.arena.pairs.extend_from_slice(pairs);
        self.arena.nodes[node_index].first_child = start;
        self.arena.nodes[node_index].child_len = pairs.len();
        node_index
    }

    fn push_string(&mut self, string_ref: StringRef) -> usize {
        match string_ref {
            StringRef::Span(span) => self.push_span(NodeKind::String, span),
            StringRef::Owned(_) => {
                let index = self.arena.strings.len();
                self.arena.strings.push(string_ref);
                self.push_node(NodeKind::String, NodeData::String(index))
            }
        }
    }

    /// Adds a string or number that appears in the input as it is.
    fn push_span(&mut self, kind: NodeKind, span: Span) -> usize {
        let index = self.arena.nodes.len();
        self.arena.nodes.push(Node {
            kind,
            data: NodeData::None,
            first_child: span.start,
            child_len: span.end - span.start,
        });
        index
    }

    /// Caches an unsigned value only when it fits `usize`, retaining the lexeme
    /// on every target for conversions that cannot use the cache.
    fn push_uint(&mut self, value: u64, span: Span) -> usize {
        let index = self.push_span(NodeKind::Number, span);
        if let Ok(value) = usize::try_from(value) {
            self.arena.nodes[index].data = NodeData::Number(value);
        }
        index
    }

    fn push_bool(&mut self, value: bool) -> usize {
        self.push_node(NodeKind::Bool, NodeData::Bool(value))
    }

    fn null_node(&mut self) -> usize {
        if let Some(id) = self.null_node {
            return id;
        }
        let id = self.push_node(NodeKind::Null, NodeData::None);
        self.null_node = Some(id);
        id
    }

    fn empty_string_node(&mut self) -> usize {
        if let Some(id) = self.empty_string_node {
            return id;
        }
        let id = self.push_span(NodeKind::String, Span { start: 0, end: 0 });
        self.empty_string_node = Some(id);
        id
    }
}

#[derive(Clone)]
struct KeyToken {
    value: SmolStr,
}

struct HeaderLine<'a> {
    key: Option<KeyToken>,
    len: usize,
    delimiter: char,
    keyed: bool,
    fields: Option<Vec<FieldEntry>>,
    inline: Option<&'a str>,
}

enum LineContent<'a> {
    Header(HeaderLine<'a>),
    Field(&'a str, &'a str),
    /// A field whose key is already interned.
    Known(usize, &'a str),
    Other,
}

/// How the cells of a table's rows become objects. The row itself comes first.
#[derive(Default)]
struct RowPlan {
    /// Which `fields` belong to each object.
    objects: SmallVec<[Range<usize>; 2]>,
    /// Keys, and where their values come from.
    fields: SmallVec<[(usize, Source); 16]>,
    /// Cells in a complete row.
    cells: usize,
    /// Whether an object has two fields of one name, which only non-strict mode allows.
    repeats_key: bool,
}

impl RowPlan {
    fn new(fields: &[FieldEntry]) -> Self {
        Self {
            cells: fields.iter().map(FieldEntry::leaf_count).sum(),
            ..Self::default()
        }
    }
}

#[derive(Clone, Copy)]
enum Source {
    Cell(usize),
    Object(usize),
}

struct FieldEntry {
    key: KeyToken,
    children: Vec<FieldEntry>,
}

impl FieldEntry {
    fn leaf_count(&self) -> usize {
        if self.children.is_empty() {
            1
        } else {
            self.children.iter().map(Self::leaf_count).sum()
        }
    }
}

struct ParsedArray {
    node_id: usize,
    next_idx: usize,
}

/// Where the unquoted cell at `at` ends. `None` if a quote or `stop` comes first.
#[inline]
fn cell_end(bytes: &[u8], at: usize, delimiter: u8, stop: u8) -> Option<usize> {
    match memchr3(delimiter, stop, b'"', &bytes[at..]) {
        Some(offset) => (bytes[at + offset] == delimiter).then_some(at + offset),
        None => Some(bytes.len()),
    }
}

/// Whether these digits are a canonical integer that always fits in `u64`.
#[inline]
fn is_bounded_uint(digits: &[u8]) -> bool {
    matches!(digits, [_] | [b'1'..=b'9', ..]) && digits.len() <= 19
}

/// The value of the digits from `at`, modulo 2^64, and where they end.
#[inline]
fn read_digits(bytes: &[u8], mut at: usize) -> (u64, usize) {
    let mut value = 0u64;
    while let Some(&byte) = bytes.get(at) {
        let digit = byte.wrapping_sub(b'0');
        if digit > 9 {
            break;
        }
        value = value.wrapping_mul(10).wrapping_add(u64::from(digit));
        at += 1;
    }
    (value, at)
}

fn is_number_token(token: &str) -> bool {
    match number_syntax(token) {
        // Without an exponent, a number this short is below 10^308 and thus finite.
        Some(NumberSyntax::Integer | NumberSyntax::Decimal) if token.len() <= 308 => true,
        Some(_) => token.parse::<f64>().is_ok_and(f64::is_finite),
        None => false,
    }
}

/// The keys of an unfinished object.
#[derive(Default)]
struct SeenKeys {
    /// Every key so far has a lower id. Ids follow the order in which a document first uses
    /// its keys, so most objects never get a key that could be a repeated one.
    next: usize,
    /// Positions by key, for an object of more than `LINEAR_PAIRS` that does get one.
    index: Option<HashMap<usize, usize>>,
}

/// Inserts into the unfinished object's suffix beginning at `start`.
/// Strict insertion rejects duplicates; permissive insertion replaces the value
/// in its original position. `seen` belongs to this suffix, not to nested objects.
fn insert_pair(
    pairs: &mut Vec<Pair>,
    start: usize,
    seen: &mut SeenKeys,
    key: usize,
    value: usize,
    reject_duplicate: bool,
) -> Result<()> {
    let existing = if key >= seen.next {
        seen.next = key + 1;
        None
    } else if pairs.len() - start <= LINEAR_PAIRS {
        let at = pairs[start..].iter().position(|pair| pair.key == key);
        at.map(|at| start + at)
    } else {
        let index = seen.index.get_or_insert_with(|| {
            pairs[start..]
                .iter()
                .map(|pair| pair.key)
                .zip(start..)
                .collect()
        });
        index.get(&key).copied()
    };
    if let Some(idx) = existing {
        if reject_duplicate {
            return Err(Error::decode("duplicate key"));
        }
        pairs[idx].value = value;
        return Ok(());
    }
    if let Some(index) = &mut seen.index {
        index.insert(key, pairs.len());
    }
    pairs.push(Pair { key, value });
    Ok(())
}
