mod document;

use std::cell::Cell;
use std::collections::HashMap;
use std::io::Write;

use serde::Serialize;
use serde_json::Value;

use self::document::{Document, Node};
use crate::num::number::append_f64;
use crate::text::string::{analyze_string, escape_string_into_bytes};
use crate::{EncodeOptions, Error, Indent, Result};

/// `to_writer` collects this many bytes before it calls the writer.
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

pub fn to_string_into<T: Serialize>(
    value: &T,
    options: &EncodeOptions,
    out: &mut String,
) -> Result<()> {
    validate_options(options)?;
    let document = serialize(value)?;
    // Nothing below can fail, so `out` keeps its content when an error is returned.
    let mut bytes = std::mem::take(out).into_bytes();
    bytes.clear();
    *out = bytes_to_string(encode_document_into(&document, options, bytes)?);
    Ok(())
}

pub fn to_string_from_json_str(input: &str, options: &EncodeOptions) -> Result<String> {
    validate_options(options)?;
    let document = Document::from_json(input)
        .map_err(|err| Error::serialize_with_source(format!("invalid json: {err}"), err))?;
    encode_document(&document, options).map(bytes_to_string)
}

pub(crate) fn value_to_string(value: &Value, options: &EncodeOptions) -> Result<String> {
    validate_options(options)?;
    let document = Document::from_value(value);
    encode_document(&document, options).map(bytes_to_string)
}

pub fn to_vec<T: Serialize>(value: &T, options: &EncodeOptions) -> Result<Vec<u8>> {
    validate_options(options)?;
    encode_document(&serialize(value)?, options)
}

pub fn to_writer<T: Serialize, W: Write>(
    writer: W,
    value: &T,
    options: &EncodeOptions,
) -> Result<()> {
    validate_options(options)?;
    let document = serialize(value)?;
    let mut encoder = Encoder::new(&document, options, take_scratch(), Writer(writer));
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

fn serialize<T: Serialize>(value: &T) -> Result<Document> {
    Document::from_serialize(value)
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
    // Every byte of text is written once per use. The rest is mostly separators.
    document.text.len() + document.nodes.len() * 2
}

fn bytes_to_string(bytes: Vec<u8>) -> String {
    debug_assert!(
        std::str::from_utf8(&bytes).is_ok(),
        "encoder emitted non-utf8 bytes"
    );
    // The encoder copies whole `str`s and adds only ASCII.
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

struct Writer<W>(W);

impl<W: Write> Writer<W> {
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

impl<W: Write> Sink for Writer<W> {
    fn finish_line(&mut self, out: &mut Vec<u8>) -> Result<()> {
        if out.len() < WRITE_CHUNK {
            return Ok(());
        }
        self.write(out)
    }
}

/// The columns of a tabular array or keyed object.
enum Table {
    /// Every row repeats the first row's keys in order and holds only scalars.
    Flat {
        first: usize,
        columns: usize,
    },
    Grid(Grid),
}

/// The cells of rows that differ in key order or hold nested objects.
struct Grid {
    /// Key nodes of the first row.
    names: Vec<usize>,
    /// Value nodes in header order, row by row.
    cells: Vec<usize>,
    /// The nested columns of each column, for fields that hold objects.
    children: Vec<Option<Grid>>,
}

/// The values of a container, each with its key node when the container is an object.
#[derive(Clone)]
struct Children<'d> {
    nodes: &'d [Node],
    at: usize,
    left: usize,
    keyed: bool,
}

impl Iterator for Children<'_> {
    type Item = (Option<usize>, usize);

    fn next(&mut self) -> Option<Self::Item> {
        self.left = self.left.checked_sub(1)?;
        let key = self.keyed.then_some(self.at);
        let value = self.at + usize::from(self.keyed);
        self.at = value + self.nodes[value].size();
        Some((key, value))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.left, Some(self.left))
    }
}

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
        let (left, keyed) = match self.node(at) {
            Node::Array { len, .. } => (len, false),
            Node::Object { len, .. } => (len, true),
            _ => (0, false),
        };
        Children {
            nodes: &self.document.nodes,
            at: at + 1,
            left,
            keyed,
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

        let children = self.children(at);
        self.out.push(b':');
        if children
            .clone()
            .all(|(_, value)| self.node(value).is_scalar())
        {
            for (index, (_, value)) in children.enumerate() {
                self.out.push(if index == 0 {
                    b' '
                } else {
                    self.delimiter as u8
                });
                self.append_scalar(value);
            }
            return self.finish_line();
        }
        self.finish_line()?;
        for (_, value) in children {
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
                Table::Flat { columns, .. } => {
                    for column in 0..*columns {
                        if column > 0 {
                            self.out.push(self.delimiter as u8);
                        }
                        // Scalars take one node each, so cells alternate with keys.
                        self.append_scalar(row + 2 + 2 * column);
                    }
                }
                Table::Grid(grid) => self.append_grid_row(grid, index, true),
            }
            self.finish_line()?;
        }
        Ok(())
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
            flat, shape, len, ..
        } = self.node(first)
        else {
            return None;
        };
        let same_as_first = |row| {
            matches!(self.node(row), Node::Object { flat: true, shape: other, .. }
                if other == shape)
        };
        if flat && len > 0 && shape != 0 && rows.clone().all(|(_, row)| same_as_first(row)) {
            return Some(Table::Flat {
                first,
                columns: len,
            });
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

    fn holds_array(&self, object: usize) -> bool {
        self.children(object)
            .any(|(_, value)| matches!(self.node(value), Node::Array { .. }))
    }

    /// Lines up rows of equal length by key, following the order of the first row.
    fn grid(&self, rows: &[usize]) -> Option<Grid> {
        let first = self.children(rows[0]);
        let columns = first.left;
        if columns == 0 || self.holds_array(rows[0]) {
            return None;
        }
        let names: Vec<usize> = first
            .map(|(key, _)| key.expect("a row is an object"))
            .collect();
        // Rows of the same shape have the first row's keys in order.
        let shape = |row| match self.node(row) {
            Node::Object { shape, .. } => shape,
            _ => 0,
        };
        let first_shape = shape(rows[0]);
        let mut positions = None;
        let mut cells = vec![0; rows.len() * columns];
        for (&row, cells) in rows.iter().zip(cells.chunks_exact_mut(columns)) {
            let entries = self.children(row);
            if entries.left != columns {
                return None;
            }
            if first_shape != 0 && shape(row) == first_shape {
                for (cell, (_, value)) in cells.iter_mut().zip(entries) {
                    *cell = value;
                }
                continue;
            }
            for (index, (key, value)) in entries.enumerate() {
                let key = self.document.string(key?);
                let column = if key == self.document.string(names[index]) {
                    index
                } else {
                    *positions
                        .get_or_insert_with(|| {
                            let names = names.iter().map(|&name| self.document.string(name));
                            names.zip(0..).collect::<HashMap<_, _>>()
                        })
                        .get(key)?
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
            Table::Flat { first, .. } => {
                self.out.push(b'{');
                for (index, (key, _)) in self.children(*first).enumerate() {
                    if index > 0 {
                        self.out.push(self.delimiter as u8);
                    }
                    self.append_key(key.expect("a row is an object"));
                }
                self.out.push(b'}');
            }
            Table::Grid(grid) => self.append_grid_fields(grid),
        }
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
        let Node::Key {
            start,
            len,
            needs_quotes,
        } = self.node(at)
        else {
            unreachable!("node {at} is not a key");
        };
        if !needs_quotes {
            // Copying bytes spares `string`'s character boundary checks.
            self.out
                .extend_from_slice(&self.document.text.as_bytes()[start..start + len]);
        } else {
            let key = self.document.string(at);
            self.out.push(b'"');
            escape_string_into_bytes(&mut self.out, key);
            self.out.push(b'"');
        }
    }

    fn append_scalar(&mut self, at: usize) {
        match self.node(at) {
            Node::Bool(true) => self.out.extend_from_slice(b"true"),
            Node::Bool(false) => self.out.extend_from_slice(b"false"),
            Node::Int(value) => self
                .out
                .extend_from_slice(itoa::Buffer::new().format(value).as_bytes()),
            Node::Uint(value) => self
                .out
                .extend_from_slice(itoa::Buffer::new().format(value).as_bytes()),
            Node::Float(value) => append_f64(&mut self.out, value),
            Node::String { start, len } => {
                self.append_string(&self.document.text[start..start + len]);
            }
            Node::Null | Node::Key { .. } | Node::Array { .. } | Node::Object { .. } => {
                self.out.extend_from_slice(b"null");
            }
        }
    }

    fn append_string(&mut self, value: &str) {
        let (needs_quote, needs_escape) = analyze_string(value, self.delimiter);
        if needs_quote {
            self.out.push(b'"');
        }
        if needs_escape {
            escape_string_into_bytes(&mut self.out, value);
        } else {
            self.out.extend_from_slice(value.as_bytes());
        }
        if needs_quote {
            self.out.push(b'"');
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
            self.out.resize(self.out.len() + indent, b' ');
        }
        if marked {
            self.out.extend_from_slice(b"- ");
        }
    }

    fn finish_line(&mut self) -> Result<()> {
        self.sink.finish_line(&mut self.out)
    }
}
