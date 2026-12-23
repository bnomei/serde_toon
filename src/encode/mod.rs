//! TOON layout selection and output from an owned, preformatted document.
//!
//! All input values are collected before output begins so table headers can describe
//! every row. Writer output is chunked at line boundaries, not streamed from Serde.

mod document;

use std::cell::Cell;
use std::collections::HashMap;
use std::io::Write;

use serde::Serialize;
use serde_json::Value;

use self::document::{Document, Key, Node};
use crate::decode::as_value;
use crate::text::string::escape_string_into_bytes;
use crate::{EncodeOptions, Error, Indent, Result};

/// Up to this many columns, comparing a key with all names is cheaper than hashing it.
const LINEAR_COLUMNS: usize = 16;

/// Writer flush threshold, checked after each complete line; a line may exceed it.
const WRITE_CHUNK: usize = 8 * 1024;
/// Output that should fit in this many bytes is collected in `SCRATCH` and then copied.
/// glibc may serve blocks up to this size from memory that another thread allocated. When
/// the estimate is too low, `realloc` would grow them there and threads would wait.
const SHORT_OUTPUT: usize = 1024;
/// A larger `SCRATCH` is not kept.
const MAX_SCRATCH: usize = 64 * 1024;
/// A line break and the indentation of all but very deep lines.
const LINE_START: &[u8; 33] = b"\n                                ";

thread_local! {
    static SCRATCH: Cell<Vec<u8>> = const { Cell::new(Vec::new()) };
}

pub fn to_string<T: Serialize>(value: &T, options: &EncodeOptions) -> Result<String> {
    to_vec(value, options).map(bytes_to_string)
}

/// Replaces `out`, reusing its allocation after validation and serialization succeed.
/// Returned errors leave its previous contents unchanged; panics are not transactional.
pub fn to_string_into<T: Serialize>(
    value: &T,
    options: &EncodeOptions,
    out: &mut String,
) -> Result<()> {
    validate_options(options)?;
    let document = serialize(value, options)?;
    // The in-memory sink returns no errors after this ownership transfer.
    let mut bytes = std::mem::take(out).into_bytes();
    bytes.clear();
    *out = bytes_to_string(encode_document_into(&document, options, bytes)?);
    Ok(())
}

/// Parses one complete JSON value, rejecting trailing non-whitespace before encoding.
pub fn to_string_from_json_str(input: &str, options: &EncodeOptions) -> Result<String> {
    validate_options(options)?;
    let document = Document::from_json(input, options.delimiter.as_char())
        .map_err(|err| Error::serialize_with_source(format!("invalid json: {err}"), err))?;
    encode_document(&document, options).map(bytes_to_string)
}

pub(crate) fn value_to_string(value: &Value, options: &EncodeOptions) -> Result<String> {
    validate_options(options)?;
    let document = Document::from_value(value, options.delimiter.as_char());
    encode_document(&document, options).map(bytes_to_string)
}

pub fn to_vec<T: Serialize>(value: &T, options: &EncodeOptions) -> Result<Vec<u8>> {
    validate_options(options)?;
    encode_document(&serialize(value, options)?, options)
}

/// Collects the value before writing, then sends complete-line chunks with `write_all`.
/// A write error may leave partial output; the caller's writer is not flushed.
pub fn to_writer<T: Serialize, W: Write>(
    mut writer: W,
    value: &T,
    options: &EncodeOptions,
) -> Result<()> {
    validate_options(options)?;
    write_document(&serialize(value, options)?, options, &mut writer)
}

fn write_document(
    document: &Document,
    options: &EncodeOptions,
    writer: &mut dyn Write,
) -> Result<()> {
    let mut encoder = Encoder::new(document, options, take_scratch(), Writer(writer));
    encoder.encode_root()?;
    encoder.sink.write(&mut encoder.out)?;
    keep_scratch(encoder.out);
    Ok(())
}

fn take_scratch() -> Vec<u8> {
    // This fails only while the thread ends.
    let mut scratch = SCRATCH.try_with(Cell::take).unwrap_or_default();
    scratch.reserve(2 * SHORT_OUTPUT);
    scratch
}

fn keep_scratch(mut scratch: Vec<u8>) {
    if scratch.capacity() <= MAX_SCRATCH {
        scratch.clear();
        let _ = SCRATCH.try_with(|kept| kept.set(scratch));
    }
}

fn validate_options(options: &EncodeOptions) -> Result<()> {
    let Indent::Spaces(indent_size) = options.indent;
    if indent_size == 0 {
        return Err(Error::encode("indent size must be greater than zero"));
    }
    Ok(())
}

fn serialize<T: Serialize>(value: &T, options: &EncodeOptions) -> Result<Document> {
    let delimiter = options.delimiter.as_char();
    if let Some(value) = as_value(value) {
        return Ok(Document::from_value(value, delimiter));
    }
    Document::from_serialize(value, delimiter)
        .map_err(|err| Error::serialize_with_source(format!("serialize failed: {err}"), err))
}

fn encode_document(document: &Document, options: &EncodeOptions) -> Result<Vec<u8>> {
    if estimate_len(document) > SHORT_OUTPUT {
        return encode_document_into(document, options, Vec::new());
    }
    let scratch = encode_document_into(document, options, take_scratch())?;
    let out = scratch.as_slice().to_vec();
    keep_scratch(scratch);
    Ok(out)
}

fn encode_document_into(
    document: &Document,
    options: &EncodeOptions,
    mut out: Vec<u8>,
) -> Result<Vec<u8>> {
    out.reserve(estimate_len(document));
    let mut encoder = Encoder::new(document, options, out, InMemory);
    encoder.encode_root()?;
    Ok(encoder.out)
}

fn estimate_len(document: &Document) -> usize {
    // Allocation heuristic, not a bound: shared keys can be emitted repeatedly, while
    // discarded duplicate values and unused delimiters can leave text that is never emitted.
    document.text.len() + document.nodes.len() * 2
}

fn bytes_to_string(bytes: Vec<u8>) -> String {
    debug_assert!(
        std::str::from_utf8(&bytes).is_ok(),
        "encoder emitted non-utf8 bytes"
    );
    // SAFETY: Scalar and key ranges contain complete UTF-8 strings. Escaping replaces
    // only ASCII bytes, and layout adds only ASCII (including the supported delimiters).
    unsafe { String::from_utf8_unchecked(bytes) }
}

/// Where finished lines go.
trait Sink {
    fn finish_line(&mut self, out: &mut Vec<u8>) -> Result<()>;
}

struct InMemory;

impl Sink for InMemory {
    fn finish_line(&mut self, _out: &mut Vec<u8>) -> Result<()> {
        Ok(())
    }
}

/// Not generic, or every caller would compile the encoder again.
struct Writer<'w>(&'w mut dyn Write);

impl Writer<'_> {
    fn write(&mut self, out: &mut Vec<u8>) -> Result<()> {
        if !out.is_empty() {
            self.0
                .write_all(out)
                .map_err(|err| Error::encode_with_source(format!("write failed: {err}"), err))?;
            out.clear();
        }
        Ok(())
    }
}

impl Sink for Writer<'_> {
    fn finish_line(&mut self, out: &mut Vec<u8>) -> Result<()> {
        if out.len() < WRITE_CHUNK {
            return Ok(());
        }
        self.write(out)
    }
}

/// The columns of a tabular array or keyed object.
enum Table {
    /// Every row has the keys of this row in order, in nested objects too.
    Uniform(usize),
    Grid(Grid),
}

/// Header-ordered cells for rows not recognized by shared key-list identity.
/// Nested objects can occur in either this layout or a uniform table.
struct Grid {
    /// Keys of the first row.
    names: Vec<usize>,
    /// Value nodes in header order, row by row.
    cells: Vec<usize>,
    /// The nested columns of each column, for fields that hold objects.
    children: Vec<Option<Grid>>,
}

/// The values of a container, each with its key when the container is an object.
#[derive(Clone)]
struct Children<'d> {
    document: &'d Document,
    at: usize,
    left: usize,
    key: Option<usize>,
}

impl Iterator for Children<'_> {
    type Item = (Option<usize>, usize);

    fn next(&mut self) -> Option<Self::Item> {
        self.left = self.left.checked_sub(1)?;
        let (key, value) = (self.key, self.at);
        self.at += self.document.nodes[value].size();
        self.key = key.map(|key| self.document.keys[key].next as usize);
        Some((key, value))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.left, Some(self.left))
    }
}

/// Borrows a completed document; all node, key, and grid indices refer to it.
/// Collection must be finished before encoding, and its delimiter must match the options.
struct Encoder<'d, S> {
    document: &'d Document,
    delimiter: char,
    indent_size: usize,
    out: Vec<u8>,
    has_lines: bool,
    sink: S,
}

impl<'d, S: Sink> Encoder<'d, S> {
    fn new(document: &'d Document, options: &EncodeOptions, out: Vec<u8>, sink: S) -> Self {
        let Indent::Spaces(indent_size) = options.indent;
        Self {
            document,
            delimiter: options.delimiter.as_char(),
            indent_size,
            out,
            has_lines: false,
            sink,
        }
    }

    fn node(&self, at: usize) -> Node {
        self.document.nodes[at]
    }

    fn children(&self, at: usize) -> Children<'d> {
        let (left, key) = match self.node(at) {
            Node::Array { len, .. } => (len, None),
            Node::Object { len, keys, .. } => (len, Some(keys as usize)),
            _ => (0, None),
        };
        Children {
            document: self.document,
            at: at + 1,
            left,
            key,
        }
    }

    fn encode_root(&mut self) -> Result<()> {
        match self.node(0) {
            Node::Object { .. } => match self.keyed_table(0) {
                Some(table) => self.encode_keyed_object(0, &table, None, 0, false),
                None => self.encode_entries(0, 0, false),
            },
            Node::Array { .. } => self.encode_array(0, None, 0, false),
            _ => {
                self.start_line(0, false);
                self.append_scalar(0);
                self.finish_line()
            }
        }
    }

    /// Writes the entries of an object. `marked` puts the first one on a hyphen line.
    fn encode_entries(&mut self, at: usize, level: usize, marked: bool) -> Result<()> {
        let mut marked = marked;
        for (key, value) in self.children(at) {
            self.encode_entry(key, value, level, marked)?;
            marked = false;
        }
        Ok(())
    }

    fn encode_entry(
        &mut self,
        key: Option<usize>,
        value: usize,
        level: usize,
        marked: bool,
    ) -> Result<()> {
        match self.node(value) {
            Node::Array { .. } => self.encode_array(value, key, level, marked),
            Node::Object { .. } => {
                if let Some(table) = self.keyed_table(value) {
                    return self.encode_keyed_object(value, &table, key, level, marked);
                }
                self.start_entry(key, level, marked);
                self.out.push(b':');
                self.finish_line()?;
                self.encode_entries(value, level + 1, false)
            }
            _ => {
                self.start_entry(key, level, marked);
                self.out.extend_from_slice(b": ");
                self.append_scalar(value);
                self.finish_line()
            }
        }
    }

    fn encode_array(
        &mut self,
        at: usize,
        key: Option<usize>,
        level: usize,
        marked: bool,
    ) -> Result<()> {
        let len = self.children(at).left;
        self.start_entry(key, level, marked);
        // A keyless array on a hyphen line declares its length even when it is empty,
        // and has no tabular form.
        let bare_item = marked && key.is_none();
        if len == 0 && !bare_item {
            self.out
                .extend_from_slice(if key.is_some() { b": []" } else { b"[]" });
            return self.finish_line();
        }
        let table = if bare_item { None } else { self.table(at) };
        self.append_length(len, false);
        if let Some(table) = table {
            self.append_fields(&table);
            self.out.push(b':');
            self.finish_line()?;
            return self.encode_rows(at, &table, level + 1);
        }

        self.out.push(b':');
        if let Node::Array {
            flat: true, dense, ..
        } = self.node(at)
        {
            if len > 0 {
                self.out.push(b' ');
                if dense {
                    self.append_scalars(at + 1, at + len);
                } else {
                    self.append_each_scalar(at + 1, at + len);
                }
            }
            return self.finish_line();
        }
        self.finish_line()?;
        for (_, value) in self.children(at) {
            self.encode_list_item(value, level + 1)?;
        }
        Ok(())
    }

    fn encode_list_item(&mut self, at: usize, level: usize) -> Result<()> {
        match self.node(at) {
            Node::Array { .. } => self.encode_array(at, None, level, true),
            Node::Object { len, .. } if len > 0 => self.encode_entries(at, level + 1, true),
            Node::Object { .. } => {
                self.start_line(level, false);
                self.out.push(b'-');
                self.finish_line()
            }
            _ => {
                self.start_line(level, true);
                self.append_scalar(at);
                self.finish_line()
            }
        }
    }

    fn encode_keyed_object(
        &mut self,
        at: usize,
        table: &Table,
        key: Option<usize>,
        level: usize,
        marked: bool,
    ) -> Result<()> {
        self.start_entry(key, level, marked);
        self.append_length(self.children(at).left, true);
        self.append_fields(table);
        self.out.push(b':');
        self.finish_line()?;
        self.encode_rows(at, table, level + 1)
    }

    fn encode_rows(&mut self, at: usize, table: &Table, level: usize) -> Result<()> {
        for (index, (key, row)) in self.children(at).enumerate() {
            self.start_line(level, false);
            if let Some(key) = key {
                self.append_key(key);
                self.out.extend_from_slice(b": ");
            }
            match table {
                Table::Uniform(_) => self.append_row(row),
                Table::Grid(grid) => self.append_grid_row(grid, index, true),
            }
            self.finish_line()?;
        }
        Ok(())
    }

    /// Writes the scalars of a row of a uniform table.
    fn append_row(&mut self, row: usize) {
        let Node::Object { dense, size, .. } = self.node(row) else {
            return;
        };
        let last = row + size - 1;
        // Table recognition excludes arrays and empty objects, so descending past the
        // leading objects reaches a scalar, and the subtree's final node is also a scalar.
        let mut first = row + 1;
        while !self.node(first).is_scalar() {
            first += 1;
        }
        if dense {
            self.append_scalars(first, last);
        } else {
            self.append_each_scalar(first, last);
        }
    }

    fn append_grid_row(&mut self, grid: &Grid, row: usize, first: bool) {
        let columns = grid.names.len();
        for (column, child) in grid.children.iter().enumerate() {
            let first = first && column == 0;
            if let Some(child) = child {
                self.append_grid_row(child, row, first);
                continue;
            }
            if !first {
                self.out.push(self.delimiter as u8);
            }
            self.append_scalar(grid.cells[row * columns + column]);
        }
    }

    /// The columns of an object whose values are all rows of one table.
    fn keyed_table(&self, at: usize) -> Option<Table> {
        if self.children(at).left < 2 {
            return None;
        }
        self.table(at)
    }

    fn table(&self, at: usize) -> Option<Table> {
        let rows = self.children(at);
        let (_, first) = rows.clone().next()?;
        let Node::Object {
            flat, keys, len, ..
        } = self.node(first)
        else {
            return None;
        };
        let same_as_first = |row| match self.node(row) {
            Node::Object {
                flat: true,
                keys: other_keys,
                len: other_len,
                ..
            } => other_keys == keys && other_len == len,
            _ => false,
        };
        let uniform = if flat {
            len > 0 && rows.clone().all(|(_, row)| same_as_first(row))
        } else {
            // Rows of different sizes end this at once. Looking through the first row before
            // that would cost its whole size again at every level of a deep document.
            let mut others = rows.clone().skip(1);
            others.all(|(_, row)| self.is_uniform(first, row)) && self.is_row(first)
        };
        if uniform {
            return Some(Table::Uniform(first));
        }
        // Most arrays that are not tables hold an array or differ in length.
        let could_be_row =
            |row| matches!(self.node(row), Node::Object { len: other, .. } if other == len);
        if self.holds_array(first) || !rows.clone().all(|(_, row)| could_be_row(row)) {
            return None;
        }
        let rows: Vec<usize> = rows.map(|(_, row)| row).collect();
        self.grid(&rows).map(Table::Grid)
    }

    /// Whether all containers in `object` are objects with keys.
    fn is_row(&self, object: usize) -> bool {
        let nodes = &self.document.nodes[object..];
        nodes[..nodes[0].size()].iter().all(|node| match *node {
            Node::Scalar { .. } => true,
            Node::Array { .. } | Node::Open { .. } => false,
            Node::Object { len, .. } => len > 0,
        })
    }

    /// Whether two objects have the same keys in the same order, in nested objects too.
    fn is_uniform(&self, first: usize, other: usize) -> bool {
        let same = |(first, other): (&Node, &Node)| match (*first, *other) {
            (Node::Object { keys, len, .. }, other) => {
                matches!(other, Node::Object { keys: other_keys, len: other_len, .. }
                    if other_keys == keys && other_len == len)
            }
            (_, other) => other.is_scalar(),
        };
        let size = self.node(first).size();
        self.node(other).size() == size
            && self.document.nodes[first..first + size]
                .iter()
                .zip(&self.document.nodes[other..other + size])
                .all(same)
    }

    fn holds_array(&self, object: usize) -> bool {
        self.children(object)
            .any(|(_, value)| matches!(self.node(value), Node::Array { .. }))
    }

    /// Lines up nonempty `rows` by key, following the first row's order at every level.
    /// Completed objects have unique keys, so equal lengths and successful key lookups
    /// fill every cell exactly once. Empty objects, arrays, and incompatible columns fail.
    fn grid(&self, rows: &[usize]) -> Option<Grid> {
        let first = self.children(rows[0]);
        let columns = first.left;
        if columns == 0 || self.holds_array(rows[0]) {
            return None;
        }
        let names: Vec<usize> = first
            .map(|(key, _)| key.expect("a row is an object"))
            .collect();
        let mut positions = None;
        let mut cells = vec![0; rows.len() * columns];
        for (&row, cells) in rows.iter().zip(cells.chunks_exact_mut(columns)) {
            let entries = self.children(row);
            if entries.left != columns {
                return None;
            }
            for (index, (key, value)) in entries.enumerate() {
                let key = key?;
                let column = if key == names[index]
                    || self.document.key(key) == self.document.key(names[index])
                {
                    index
                } else if columns <= LINEAR_COLUMNS {
                    let text = self.document.key(key);
                    let same = |&name: &usize| self.document.key(name) == text;
                    names.iter().position(same)?
                } else {
                    *positions
                        .get_or_insert_with(|| {
                            let names = names.iter().map(|&name| self.document.key(name));
                            names.zip(0..).collect::<HashMap<_, _>>()
                        })
                        .get(self.document.key(key))?
                };
                cells[column] = value;
            }
        }
        // Collecting into an `Option` would forget the length and grow the list.
        let mut children = Vec::with_capacity(columns);
        for column in 0..columns {
            let mut values = cells[column..].iter().step_by(columns).copied();
            children.push(if !self.node(cells[column]).is_scalar() {
                let values: Vec<usize> = values.collect();
                Some(self.grid(&values)?)
            } else if values.all(|value| self.node(value).is_scalar()) {
                None
            } else {
                return None;
            });
        }
        Some(Grid {
            names,
            cells,
            children,
        })
    }

    fn append_length(&mut self, len: usize, keyed: bool) {
        self.out.push(b'[');
        self.out
            .extend_from_slice(itoa::Buffer::new().format(len).as_bytes());
        if keyed {
            self.out.push(b':');
        }
        if self.delimiter != ',' {
            self.out.push(self.delimiter as u8);
        }
        self.out.push(b']');
    }

    fn append_fields(&mut self, table: &Table) {
        match table {
            Table::Uniform(first) => self.append_uniform_fields(*first),
            Table::Grid(grid) => self.append_grid_fields(grid),
        }
    }

    fn append_uniform_fields(&mut self, row: usize) {
        self.out.push(b'{');
        for (index, (key, value)) in self.children(row).enumerate() {
            if index > 0 {
                self.out.push(self.delimiter as u8);
            }
            self.append_key(key.expect("a row is an object"));
            if !self.node(value).is_scalar() {
                self.append_uniform_fields(value);
            }
        }
        self.out.push(b'}');
    }

    fn append_grid_fields(&mut self, grid: &Grid) {
        self.out.push(b'{');
        for (index, (&name, child)) in grid.names.iter().zip(&grid.children).enumerate() {
            if index > 0 {
                self.out.push(self.delimiter as u8);
            }
            self.append_key(name);
            if let Some(child) = child {
                self.append_grid_fields(child);
            }
        }
        self.out.push(b'}');
    }

    fn append_key(&mut self, at: usize) {
        let Key {
            start,
            len,
            needs_quotes,
            ..
        } = self.document.keys[at];
        let key = &self.document.text[start..start + len];
        if !needs_quotes {
            self.out.extend_from_slice(key);
        } else {
            self.out.push(b'"');
            escape_string_into_bytes(
                &mut self.out,
                std::str::from_utf8(key).expect("a key is text"),
            );
            self.out.push(b'"');
        }
    }

    /// Copies an inclusive scalar range whose container is marked `dense`.
    /// That flag guarantees the text contains only row scalars and their delimiters,
    /// with no intervening key text, array boundaries, or failed values.
    fn append_scalars(&mut self, first: usize, last: usize) {
        if let (Node::Scalar { start, .. }, Node::Scalar { start: end, len }) =
            (self.node(first), self.node(last))
        {
            self.out
                .extend_from_slice(&self.document.text[start..end + len]);
        }
    }

    /// Writes the scalars among the nodes from one scalar to another.
    fn append_each_scalar(&mut self, first: usize, last: usize) {
        self.append_scalar(first);
        for at in first + 1..=last {
            if self.node(at).is_scalar() {
                self.out.push(self.delimiter as u8);
                self.append_scalar(at);
            }
        }
    }

    fn append_scalar(&mut self, at: usize) {
        if let Node::Scalar { start, len } = self.node(at) {
            self.out
                .extend_from_slice(&self.document.text[start..start + len]);
        }
    }

    /// Starts a line for a field, or for a value without a key.
    ///
    /// The first field of a list item shares its hyphen's line, one level up.
    fn start_entry(&mut self, key: Option<usize>, level: usize, marked: bool) {
        self.start_line(level - usize::from(marked && key.is_some()), marked);
        if let Some(key) = key {
            self.append_key(key);
        }
    }

    fn start_line(&mut self, level: usize, marked: bool) {
        let indent = level
            .checked_mul(self.indent_size)
            .expect("capacity overflow");
        if self.has_lines && (1..LINE_START.len()).contains(&indent) {
            self.out.extend_from_slice(&LINE_START[..=indent]);
        } else {
            if self.has_lines {
                self.out.push(b'\n');
            }
            self.has_lines = true;
            self.out.extend(std::iter::repeat_n(b' ', indent));
        }
        if marked {
            self.out.extend_from_slice(b"- ");
        }
    }

    fn finish_line(&mut self) -> Result<()> {
        self.sink.finish_line(&mut self.out)
    }
}
