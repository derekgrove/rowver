//! Read chosen columns of an `.rvr` file, leaving every other array compressed on disk.
//!
//! Documentation: `docs/FORMAT.md` ("Arrays", "Checksums").
//! Every fact of the header is checked when the file is opened (`checked_header`), and each
//! array against its `sha256` when it is read (a `trusting` reader leaves the chunks' SHA-256s
//! to `validate_file`). Per-sample array checksums, column facts and
//! the event choice need every array; `validate_file` checks those.

use super::{count, text};
use crate::change::Handle;
use crate::chunks::{Rows, Table};
use crate::parallel::lock;
use crate::{invalid, Result};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// An open `.rvr` file whose header has been read and whose arrays are read on request.
#[derive(Debug)]
pub struct Reader {
    path: PathBuf,
    header: Value,
    arrays: Arrays,
    /// Whether the file is empty: its arrays let go, as it was when opened.
    empty: bool,
    /// The file's chunks, made when first wanted, or why they cannot be.
    chunks: std::sync::OnceLock<std::result::Result<Arc<Vec<Rows>>, String>>,
    /// Each array's place among the arrays, by where its record lies in the header.
    places: HashMap<usize, usize>,
    /// The chunk tables a read of some chunks of an array checked, kept for the next, by place.
    tables: Mutex<HashMap<usize, Arc<Table>>>,
    /// Whether each chunk read is checked against its SHA-256: not by a `trusting` reader.
    sums: bool,
    /// The derived columns checked against their records.
    checked: Mutex<HashSet<String>>,
    /// The tail it was read from, when it was read under a file's lock (`Locked::inspect`).
    pub(crate) seen: Option<crate::change::Seen>,
}

/// An array read whole: its record, kind, place, and how many values each chunk holds.
pub(crate) type Whole<'a> = (&'a Value, &'a str, String, std::borrow::Cow<'a, [usize]>);

/// What is handed each chunk of arrays read whole: the array, the chunk, its values, and with an
/// array's first chunk the bytes its chunks decode to.
pub(crate) type Chunked<'f> = dyn FnMut(usize, usize, Vec<u8>, Option<usize>) -> Result<()> + 'f;

/// The fewest bytes a chunk takes in the arrays: its `sample` array's table entry and four frames.
const LEAST: u64 = 64 + 4 * crate::chunks::FRAME as u64;

/// Where a Reader's arrays lie, in the file read through the handle it was opened with, whatever
/// is renamed over it since.
#[derive(Debug)]
struct Arrays {
    file: Handle,
    /// The file as it was opened, to tell that it changed in place since; `None` for a file still
    /// being written, its header to come.
    seen: Option<Stamp>,
    start: u64,
    length: u64,
}

/// A file's length and time of change.
pub(crate) type Stamp = (u64, Option<std::time::SystemTime>);

/// A file's length and time of change, as its handle sees them.
pub(crate) fn stamp(file: &File) -> Result<Stamp> {
    let held = file.metadata()?;
    Ok((held.len(), held.modified().ok()))
}

/// What a read of the file at `path`, changed in place since it was opened, fails with.
pub(crate) fn changed(path: &Path) -> crate::Error {
    changed_while_read(path).into()
}

/// The same failure, as a read of its bytes gives it.
fn changed_while_read(path: &Path) -> std::io::Error {
    crate::tagged(
        path,
        std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "the file changed while it was read",
        ),
    )
}

/// A debug build's note of an array about to be read, `size` bytes of the file at `path` from
/// `at`, in the file `RVR_READ_LOG` names when it is set: so a test sees what a change reads.
#[cfg(debug_assertions)]
fn logged(path: &Path, at: u64, size: u64) {
    use std::io::Write;
    if let Some(log) = std::env::var_os("RVR_READ_LOG") {
        let line = format!(
            "{}\t{at}\t{size}\n",
            std::fs::canonicalize(path)
                .unwrap_or_else(|_| path.to_path_buf())
                .display()
        );
        let _ = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log)
            .and_then(|mut f| f.write_all(line.as_bytes()));
    }
}

/// One array's compressed bytes, read from where they lie in an open file; a failure names the file.
#[derive(Clone)]
pub(crate) struct Span {
    file: Arc<File>,
    path: PathBuf,
    at: u64,
    end: u64,
}

impl Read for Span {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let room = buffer
            .len()
            .min(usize::try_from(self.end.saturating_sub(self.at)).unwrap_or(usize::MAX));
        #[cfg(unix)]
        let read = std::os::unix::fs::FileExt::read_at(&*self.file, &mut buffer[..room], self.at);
        #[cfg(windows)]
        let read =
            std::os::windows::fs::FileExt::seek_read(&*self.file, &mut buffer[..room], self.at);
        let read = read.map_err(|e| crate::tagged(&self.path, e))?;
        // Bytes its record lays out that are no longer there: the file was cut short since.
        if read == 0 && room > 0 {
            return Err(changed_while_read(&self.path));
        }
        self.at += read as u64;
        Ok(read)
    }
}

impl Span {
    /// Its bytes `from..to`, counted from its own beginning.
    fn range(&self, (from, to): (u64, u64)) -> std::io::Result<Vec<u8>> {
        let mut bytes = vec![0; (to - from) as usize];
        let mut span = Span {
            at: self.at + from,
            end: self.at + to,
            ..self.clone()
        };
        span.read_exact(&mut bytes)?;
        Ok(bytes)
    }
}

/// A chunk read: its SHA-256, its frames as the file holds them, and its values.
pub(crate) type ChunkRead = ([u8; 32], crate::chunks::Frames, Vec<u8>);

/// One array of an open file, read a chunk at a time on any thread.
#[derive(Clone)]
pub(crate) struct ArrayChunks<'r> {
    reader: &'r Reader,
    span: Span,
    table: Arc<Table>,
    label: String,
}

impl ArrayChunks<'_> {
    /// Chunk `k`, of `n` values: its SHA-256, its frames as the file holds them, and its values
    /// decoded and checked against its SHA-256.
    pub(crate) fn read(&self, k: usize, n: usize) -> Result<ChunkRead> {
        let read = || -> Result<_> {
            let frames = self.span.range(self.table.span(k))?;
            let values = crate::chunks::decode(&frames, &self.table, k, n, &self.label, true)?;
            Ok((
                self.table.sum(k),
                crate::chunks::Frames::Together(frames, self.table.sizes(k).to_vec()),
                values,
            ))
        };
        self.reader.unless_changed(read())
    }
}

/// One column as the file holds it: little-endian values, and for a list column each row's bounds.
#[derive(Clone, Debug, PartialEq)]
pub struct Held {
    /// The kind of the values: `f4`, `i8`, `b1`.
    pub kind: String,
    /// The values, little-endian.
    pub bytes: Vec<u8>,
    /// For a list column, row `r` holds values `offsets[r]..offsets[r + 1]`: one allocation for
    /// the list columns read together that share their offsets array (docs/FORMAT.md §7).
    pub offsets: Option<Arc<Vec<usize>>>,
}

impl Held {
    /// Rows `from..to` as they lie in it: their bytes, and a list column's offsets counted from 0;
    /// refused unless they lie in it.
    pub(super) fn part(&self, from: usize, to: usize) -> Result<(&[u8], Option<Vec<usize>>)> {
        let w = crate::numeric::width(&self.kind)?;
        let rows = self
            .offsets
            .as_ref()
            .map_or(self.bytes.len() / w, |o| o.len().saturating_sub(1));
        let outside = || {
            invalid(format!("rows {from} to {to} of a column of {rows} rows are asked for: ask for rows from 0 to {rows}, the first no later than the last"))
        };
        if from > to || to > rows {
            return Err(outside());
        }
        let (a, b, offsets) = match &self.offsets {
            None => (from, to, None),
            Some(o) => (
                o[from],
                o[to],
                Some(
                    o[from..=to]
                        .iter()
                        .map(|at| at.saturating_sub(o[from]))
                        .collect(),
                ),
            ),
        };
        Ok((self.bytes.get(a * w..b * w).ok_or_else(outside)?, offsets))
    }

    /// Its rows `from..to`: their values, and a list column's offsets counted from 0.
    pub fn rows(&self, from: usize, to: usize) -> Result<Held> {
        let (bytes, offsets) = self.part(from, to)?;
        Ok(Held {
            kind: self.kind.clone(),
            bytes: bytes.to_vec(),
            offsets: offsets.map(Arc::new),
        })
    }
}

/// A list column's offsets put together a chunk at a time: where they end, each chunk's members,
/// and, when kept, every offset.
pub(super) struct Stitched {
    pub end: usize,
    pub members: Vec<usize>,
    pub kept: Option<Vec<usize>>,
}

impl Stitched {
    /// None yet, every offset kept when `keep`.
    pub fn new(keep: bool) -> Self {
        Stitched {
            end: 0,
            members: Vec::new(),
            kept: keep.then(|| vec![0]),
        }
    }

    /// One chunk's offsets, counted on from where those before it end.
    pub fn add(&mut self, values: &[u8], label: &str) -> Result<()> {
        let (chunk, members) = crate::chunks::offsets(values, label)?;
        let past = || {
            invalid(format!("{label}: cumulative offsets exceed 2^63 - 1 (docs/FORMAT.md §4): the file is corrupt; re-copy or re-press it"))
        };
        let end = self
            .end
            .checked_add(members)
            .filter(|end| *end <= i64::MAX as usize)
            .ok_or_else(past)?;
        if let Some(kept) = &mut self.kept {
            kept.extend(chunk[1..].iter().map(|at| self.end + at));
        }
        self.end = end;
        self.members.push(members);
        Ok(())
    }
}

/// The place among `arrays` of the array that holds the column `record`, at `place` in the header
/// and of `kind`, row by row: its values, or a list column's offsets. It is added to them unless
/// it is an offsets array that an earlier list column shares (docs/FORMAT.md §7). A chunk of
/// values holds `per` of them, and one of offsets `more`.
pub(super) fn by_row<'a>(
    arrays: &mut Vec<Whole<'a>>,
    (record, place, kind): (&'a Value, &str, &'a str),
    per: &'a [usize],
    more: &'a [usize],
) -> usize {
    if kind != "jagged" {
        arrays.push((record, kind, place.to_owned(), per.into()));
        return arrays.len() - 1;
    }
    let offsets = &record["offsets"];
    let shared = offsets["size"].as_u64() > Some(0);
    let earlier = arrays
        .iter()
        .position(|(held, ..)| shared && *held == offsets);
    earlier.unwrap_or_else(|| {
        arrays.push((offsets, "i8", format!("{place}.offsets"), more.into()));
        arrays.len() - 1
    })
}

/// Refuse a list column at `place` whose offsets end at `end`, not at its content's count.
pub(super) fn ends(end: usize, content: &Value, place: &str) -> Result<()> {
    let values = count(content, place, "count")?;
    match end == values {
        true => Ok(()),
        false => Err(invalid(format!("{place}.offsets end at {end}, which disagrees with content.count ({values}) (docs/FORMAT.md §4): the file is corrupt; re-copy or re-press it"))),
    }
}

impl Reader {
    /// Open a file and check every fact its header holds, without reading event arrays.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let (reader, checked) = Self::inspect(path)?;
        checked.map(|()| reader)
    }

    /// Open a file to look inside it, even one whose header fails its checks: the reader, and what checking the header found.
    pub fn inspect(path: impl AsRef<Path>) -> Result<(Self, Result<()>)> {
        let path = path.as_ref();
        let (file, size, text, seen) = super::head(path)?;
        Self::looked(path, file, seen, &text, size - 20 - text.len())
    }

    /// The file at `path` read through `file`, the descriptor that holds its lock, its header
    /// `text` from `start`: as `inspect` reads it.
    pub(crate) fn locked(
        path: &Path,
        file: Arc<File>,
        text: &[u8],
        start: u64,
    ) -> Result<(Self, Result<()>)> {
        let seen = stamp(&file)?;
        Self::looked(
            path,
            file.into(),
            seen,
            text,
            start.saturating_sub(8) as usize,
        )
    }

    /// The file at `path`, opened as `file` (`seen`), its header `text` after `length` bytes of
    /// arrays: the reader, and what checking the header found.
    fn looked(
        path: &Path,
        file: Handle,
        seen: Stamp,
        text: &[u8],
        length: usize,
    ) -> Result<(Self, Result<()>)> {
        // Parsed once: strictly, or, when that fails, as it is, to look inside all the same.
        let (header, checked) = match crate::json::strict(text) {
            Ok(header) => {
                let checked =
                    super::checks(&header).and_then(|end| super::arrays::fill(end, length));
                (header, checked)
            }
            Err(e) => (serde_json::from_slice(text)?, Err(e)),
        };
        Ok((
            Self::of(path, file, seen, header, 8, length as u64),
            checked,
        ))
    }

    /// The file opened at `path` (`seen` as it was opened) whose `header`, already checked, is followed by `length` bytes of arrays from `start`.
    pub(super) fn of(
        path: &Path,
        file: Handle,
        seen: Stamp,
        header: Value,
        start: u64,
        length: u64,
    ) -> Self {
        let arrays = Arrays {
            file,
            seen: Some(seen),
            start,
            length,
        };
        Self::made(path, header, arrays)
    }

    /// Read the arrays of the file at `path` that is being written, through `file`, its `end` bytes
    /// from byte 8, under `header`, checked as `open` checks it, before the header is written.
    pub(crate) fn laid(path: &Path, file: Arc<File>, written: u64, header: Value) -> Result<Self> {
        let end = super::checked_to_write(&serde_json::to_vec(&header)?)?;
        super::arrays::fill(
            end,
            usize::try_from(written).map_err(|_| invalid(crate::change::LONG))?,
        )?;
        let arrays = Arrays {
            file: file.into(),
            seen: None,
            start: 8,
            length: written,
        };
        Ok(Self::made(path, header, arrays))
    }

    /// A reader of the `arrays` that `header` lays out.
    fn made(path: &Path, header: Value, arrays: Arrays) -> Self {
        let empty =
            arrays.length == 0 && super::arrays::end(&header["data"]).is_none_or(|end| end > 0);
        let mut reader = Self {
            path: path.to_path_buf(),
            header,
            arrays,
            empty,
            chunks: Default::default(),
            places: HashMap::new(),
            tables: Default::default(),
            sums: true,
            checked: Default::default(),
            seen: None,
        };
        // The records lie in the header's own allocations, which stay where they are as it moves.
        reader.places = super::arrays::records(&reader.header["data"])
            .iter()
            .enumerate()
            .map(|(at, (record, _, _))| (*record as *const Value as usize, at))
            .collect();
        reader
    }

    /// This reader, its reads leaving each chunk's SHA-256 to `validate_file` (docs/FORMAT.md §12).
    pub fn trusting(mut self) -> Self {
        self.sums = false;
        self
    }

    /// Whether the file is empty: its header alone, its arrays let go by `write::empty` (a file of
    /// no rows, whose arrays hold no bytes, is whole).
    pub fn empty(&self) -> bool {
        self.empty
    }

    /// The header's text as the file opened holds it, read through the handle it was opened with.
    pub fn header_text(&self) -> Result<Vec<u8>> {
        let Some((size, _)) = self.arrays.seen else {
            return Err(invalid(
                "the file is being written: its header has no text yet",
            ));
        };
        // The header lies after the arrays and before its length and the magic (docs/FORMAT.md §1).
        let start = self.arrays.start + self.arrays.length;
        let length = size.saturating_sub(12).saturating_sub(start);
        let read = self.span(start, length).range((0, length));
        // A change in place since it was opened leaves other bytes there, which read without error.
        match self.changed() {
            true => Err(changed(&self.path)),
            false => read.map_err(Into::into),
        }
    }

    /// Whether the file was changed in place since it was opened (emptied, cut short, written over).
    fn changed(&self) -> bool {
        let seen = &self.arrays.seen;
        seen.is_some() && stamp(&self.arrays.file).ok() != *seen
    }

    /// What was `read`, a failure being that the file changed in place while it was read, if it did.
    fn unless_changed<T>(&self, read: Result<T>) -> Result<T> {
        read.map_err(|e| match self.changed() {
            true => changed(&self.path),
            false => e,
        })
    }

    /// `size` bytes of the file from byte `at`.
    fn span(&self, at: u64, size: u64) -> Span {
        Span {
            file: Arc::clone(&self.arrays.file),
            path: self.path.clone(),
            at,
            end: at + size,
        }
    }

    /// Where the file is.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The whole header.
    pub fn header(&self) -> &Value {
        &self.header
    }

    /// The header's `data` section.
    fn data(&self) -> &Value {
        &self.header["data"]
    }

    /// How many rows the file has.
    pub fn rows(&self) -> Result<usize> {
        count(self.data(), "data", "rows")
    }

    /// The record of a row column, when the file itself holds one of that name.
    pub fn record(&self, name: &str) -> Option<&Value> {
        super::items(&self.data()["cols"])
            .iter()
            .find(|column| column["name"] == name)
    }

    /// Where one array's compressed bytes lie.
    fn placed(&self, record: &Value, label: &str) -> Result<Span> {
        if self.empty() {
            return Err(invalid(super::EMPTY));
        }
        let (at, size) = (
            count(record, label, "at")? as u64,
            count(record, label, "size")? as u64,
        );
        if at
            .checked_add(size)
            .is_none_or(|end| end > self.arrays.length)
        {
            return Err(invalid(format!(
                "{label}: its array lies past the end of the file: the file is damaged; copy it again"
            )));
        }
        let at = self.arrays.start + at;
        #[cfg(debug_assertions)]
        logged(&self.path, at, size);
        Ok(self.span(at, size))
    }

    /// The file's chunks: each one's sample, first row and end row; refused for an empty file, and
    /// when its header's rows make more chunks than its arrays could hold, before any is made.
    pub(crate) fn chunks(&self) -> Result<Arc<Vec<Rows>>> {
        if self.empty {
            return Err(invalid(super::EMPTY));
        }
        let made = self.chunks.get_or_init(|| {
            let length = self.arrays.length;
            match crate::chunks::count(self.data()) {
                Some(n) if n <= length / LEAST => crate::chunks::of(self.data()).map(Arc::new).map_err(|e| e.to_string()),
                Some(n) => Err(format!("header row counts imply {n} chunks, exceeding {length} array bytes (docs/FORMAT.md §7): the file is corrupt; re-copy or re-press it")),
                None => Err("data.samples row counts overflow 2^64: the file is corrupt; re-copy or re-press it".into()),
            }
        });
        made.clone().map_err(invalid)
    }

    /// The rows the file's arrays hold: those its chunks cover (`data.rows` for an empty file).
    fn held_rows(&self) -> Result<usize> {
        match self.empty {
            true => self.rows(),
            false => Ok(self.chunks()?.last().map_or(0, |chunk| chunk.2)),
        }
    }

    /// Refuse rows `from..to` of `what` unless they lie in the file, the first no later than the last.
    pub(super) fn within(&self, what: &str, from: usize, to: usize) -> Result<()> {
        let rows = self.held_rows()?;
        match from <= to && to <= rows {
            true => Ok(()),
            false => Err(outside(what, from, to, rows)),
        }
    }

    /// Rows `from..to` of `what`, asked for as signed numbers: refused unless they lie in the file.
    pub fn asked(&self, what: &str, from: i64, to: i64) -> Result<(usize, usize)> {
        let rows = self.held_rows()?;
        match (usize::try_from(from), usize::try_from(to)) {
            (Ok(first), Ok(end)) if first <= end && end <= rows => Ok((first, end)),
            _ => Err(outside(what, from, to, rows)),
        }
    }

    /// Whether derived column `name` was checked against its record; with `now`, that it is.
    pub(super) fn checked(&self, name: &str, now: bool) -> bool {
        let mut checked = lock(&self.checked);
        if now {
            checked.insert(name.to_owned());
        }
        checked.contains(name)
    }

    /// One array's chunk table, read and checked against its record (its size, sha256 and
    /// by_sample), or as an earlier read of some of its chunks kept it; kept when `keep`.
    fn table(
        &self,
        record: &Value,
        kind: &str,
        label: &str,
        span: &Span,
        keep: bool,
    ) -> Result<Arc<Table>> {
        // By the array's place among the arrays, as `at` is not one place: a file of no rows has
        // every array at 0.
        let place = self.places.get(&(record as *const Value as usize)).copied();
        let known = place.and_then(|place| lock(&self.tables).get(&place).cloned());
        if let Some(known) = known {
            return Ok(known);
        }
        let rows = self.chunks()?;
        let samples = super::items(&self.data()["samples"]).len();
        let w = crate::numeric::width(kind)?;
        let size = span.end - span.at;
        let table_bytes = (rows.len() as u64).saturating_mul(crate::chunks::entry(w) as u64);
        let start = size.checked_sub(table_bytes).ok_or_else(|| invalid(format!("{label}: {size} bytes is smaller than its {table_bytes}-byte chunk table (docs/FORMAT.md §7): the file is corrupt; re-copy or re-press it")))?;
        let table = crate::chunks::table(&span.range((start, size))?, size, w, rows.len(), label)?;
        crate::chunks::agree(record, &table, &rows, samples, label)?;
        let table = Arc::new(table);
        if let Some(place) = place.filter(|_| keep) {
            lock(&self.tables).insert(place, table.clone());
        }
        Ok(table)
    }

    /// One array of `kind`, its chunk table read and checked against its record, to read a chunk
    /// at a time on any thread.
    pub(crate) fn array_chunks(
        &self,
        record: &Value,
        kind: &str,
        label: &str,
    ) -> Result<ArrayChunks<'_>> {
        let span = self.placed(record, label)?;
        let table = self.unless_changed(self.table(record, kind, label, &span, false))?;
        Ok(ArrayChunks {
            reader: self,
            span,
            table,
            label: label.into(),
        })
    }

    /// Every chunk of every one of `arrays` (only those `wanted`, when given, each array's counts
    /// then from the first of them), decoded in one pool of threads a few ahead of `each`, which is
    /// handed them in order, each checked (its SHA-256 unless `trusting`); each array's table read
    /// with its first chunk, and kept for the next read when only some chunks are wanted.
    pub(crate) fn each_chunks(
        &self,
        arrays: &[Whole],
        wanted: Option<std::ops::Range<usize>>,
        each: &mut Chunked,
    ) -> Result<()> {
        let keep = wanted.is_some();
        let wanted = wanted.unwrap_or(0..self.chunks()?.len());
        let (first, chunks) = (wanted.start, wanted.len());
        let placed = arrays
            .iter()
            .map(|(record, _, label, _)| self.placed(record, label))
            .collect::<Result<Vec<_>>>()?;
        // With no chunk to read a table with (a file of no rows, or no rows wanted), each is checked all the same.
        if chunks == 0 {
            for ((record, kind, label, _), span) in arrays.iter().zip(&placed) {
                self.unless_changed(self.table(record, kind, label, span, keep))?;
            }
        }
        let tables: Vec<Mutex<Option<Arc<Table>>>> =
            arrays.iter().map(|_| Mutex::new(None)).collect();
        let work = |at: usize| {
            let (a, k) = (at / chunks, first + at % chunks);
            let ((record, kind, label, n), span) = (&arrays[a], &placed[a]);
            let read = || -> Result<(usize, usize, Vec<u8>, Option<usize>)> {
                let table = {
                    let mut held = lock(&tables[a]);
                    match held.as_ref() {
                        Some(table) => table.clone(),
                        None => held
                            .insert(self.table(record, kind, label, span, keep)?)
                            .clone(),
                    }
                };
                let frames = span.range(table.span(k))?;
                let count = |k: usize| {
                    k.checked_sub(first)
                        .and_then(|at| n.get(at))
                        .copied()
                        .unwrap_or(0)
                };
                let decoded =
                    crate::chunks::decode(&frames, &table, k, count(k), label, self.sums)?;
                Ok((
                    a,
                    k,
                    decoded,
                    (k == first).then(|| crate::chunks::decoded(&table, wanted.clone(), &count)),
                ))
            };
            self.unless_changed(read())
        };
        crate::parallel::ordered(
            arrays.len() * chunks,
            crate::parallel::cores(),
            work,
            |(a, k, values, bytes)| {
                // Every chunk wanted of the array is read: none needs its table again.
                if k + 1 == wanted.end {
                    *lock(&tables[a]) = None;
                }
                each(a, k, values, bytes)
            },
        )
    }

    /// Stored columns by name (`sample` and `entry` too), every chunk of every one decoded in one pool of threads; `None` for a name it stores no column of.
    pub fn stored_columns(&self, names: &[String]) -> Result<Vec<Option<Held>>> {
        self.together(names, None)
    }

    /// Row columns by name (`sample` and `entry` too), stored or derived, read together; `None` for a name there is no column of.
    pub fn columns(&self, names: &[String]) -> Result<Vec<Option<Held>>> {
        self.read(names, None)
    }

    /// Rows `from..to` of row columns by name, as `columns` reads them: only the chunks holding them read.
    pub fn slices(&self, names: &[String], from: usize, to: usize) -> Result<Vec<Option<Held>>> {
        self.read(names, Some((from, to)))
    }

    /// Row columns by name, whole or their `rows` alone: the stored ones read together, then the derived ones worked out together.
    fn read(&self, names: &[String], rows: Option<(usize, usize)>) -> Result<Vec<Option<Held>>> {
        let mut held = self.together(names, rows)?;
        if held.iter().all(Option::is_some) {
            return Ok(held);
        }
        let derived: Vec<String> = super::derived::listed(&self.header)
            .into_iter()
            .map(|(name, _)| name)
            .filter(|name| names.contains(name) && self.record(name).is_none())
            .collect();
        if derived.is_empty() {
            return Ok(held);
        }
        let worked = match rows {
            Some((from, to)) => super::derived::slice(self, &derived, from, to)?,
            None => super::derived::columns(self, &derived)?,
        };
        let mut worked: HashMap<_, _> = derived.iter().zip(worked).collect();
        for (at, (name, held)) in names
            .iter()
            .zip(&mut held)
            .enumerate()
            .filter(|(_, (_, held))| held.is_none())
        {
            // A name asked for twice is copied for all but its last.
            *held = if names[at + 1..].contains(name) {
                worked.get(name).cloned()
            } else {
                worked.remove(name)
            };
        }
        Ok(held)
    }

    /// Stored columns by name (`sample` and `entry` too), whole or their `rows` alone, the chunks
    /// holding them decoded in one pool of threads; `None` for a name it stores no column of.
    pub(super) fn together(
        &self,
        names: &[String],
        rows: Option<(usize, usize)>,
    ) -> Result<Vec<Option<Held>>> {
        let stored: Vec<Option<(&Value, String)>> =
            names.iter().map(|name| self.stored(name)).collect();
        if stored.iter().all(Option::is_none) {
            return Ok(vec![None; names.len()]);
        }
        if let Some((from, to)) = rows {
            self.within(&names.join(", "), from, to)?;
        }
        let chunks = self.chunks()?;
        // The chunks read, and the rows they hold: all of them, or those holding the rows asked for.
        let (wanted, first) = match rows {
            Some((from, to)) => Self::wanted(&chunks, from, to),
            None => (0..chunks.len(), 0),
        };
        let read = &chunks[wanted.clone()];
        let end = read.last().map_or(first, |chunk| chunk.2);
        let wanted = rows.map(|_| wanted);
        let (per, more) = (
            Self::rows_of(read),
            read.iter().map(|c| c.2 - c.1 + 1).collect::<Vec<_>>(),
        );
        // The flat columns' arrays and the list columns' offsets first, then the list columns'
        // content. `owner` is each column asked for and its array among `arrays`: list columns that
        // share one offsets array (docs/FORMAT.md §7) read it once.
        let (mut arrays, mut owner): (Vec<Whole>, Vec<(usize, usize)>) = (Vec::new(), Vec::new());
        let mut stitched: Vec<Option<Stitched>> = Vec::new();
        for (index, stored) in stored.iter().enumerate() {
            let Some((record, place)) = stored else {
                continue;
            };
            let kind = match names[index].as_str() {
                "sample" => "i4",
                "entry" => "i8",
                _ => text(record, place, "kind")?,
            };
            let array = by_row(&mut arrays, (record, place, kind), &per, &more);
            owner.push((index, array));
            if array == stitched.len() {
                stitched.push((kind == "jagged").then(|| Stitched::new(true)));
            }
        }
        let mut held: Vec<Option<Held>> = vec![None; names.len()];
        let mut bytes: Vec<Vec<u8>> = arrays.iter().map(|_| Vec::new()).collect();
        self.each_chunks(&arrays, wanted.clone(), &mut |a, _, values, whole| {
            match &mut stitched[a] {
                Some(stitched) => stitched.add(&values, &arrays[a].2)?,
                None => {
                    bytes[a].reserve(whole.unwrap_or(0));
                    bytes[a].extend_from_slice(&values);
                }
            }
            Ok(())
        })?;
        let mut contents: Vec<Whole> = Vec::new();
        let mut content_at = Vec::new();
        let kept: Vec<_> = stitched
            .iter_mut()
            .map(|s| s.as_mut().and_then(|s| s.kept.take()).map(Arc::new))
            .collect();
        for (index, a) in &owner {
            let Some((record, place)) = &stored[*index] else {
                continue;
            };
            let Some(offsets) = &stitched[*a] else {
                held[*index] = Some(Held {
                    kind: arrays[*a].1.to_owned(),
                    bytes: std::mem::take(&mut bytes[*a]),
                    offsets: None,
                });
                continue;
            };
            let content = &record["content"];
            if rows.is_none() {
                ends(offsets.end, content, place)?;
            }
            let kind = text(content, place, "kind")?;
            contents.push((
                content,
                kind,
                format!("{place}.content"),
                offsets.members.clone().into(),
            ));
            held[*index] = Some(Held {
                kind: kind.to_owned(),
                bytes: Vec::new(),
                offsets: kept[*a].clone(),
            });
            content_at.push(*index);
        }
        self.each_chunks(&contents, wanted, &mut |a, _, values, whole| {
            let column = held[content_at[a]].as_mut().map(|column| &mut column.bytes);
            if let Some(column) = column {
                column.reserve(whole.unwrap_or(0));
                column.extend_from_slice(&values);
            }
            Ok(())
        })?;
        // Rows that end within a chunk are cut from the chunks read: whole chunks are handed on as read.
        if let Some((from, to)) = rows.filter(|rows| *rows != (first, end)) {
            // Offsets shared as read stay one allocation, cut once: each as read, and as cut.
            let mut cut: Vec<[Arc<Vec<usize>>; 2]> = Vec::new();
            for column in held.iter_mut().flatten() {
                let read = column.offsets.clone();
                *column = column.rows(from - first, to - first)?;
                if let (Some(read), Some(offsets)) = (read, &mut column.offsets) {
                    match cut.iter().find(|[known, _]| Arc::ptr_eq(known, &read)) {
                        Some([_, shared]) => *offsets = shared.clone(),
                        None => cut.push([read, offsets.clone()]),
                    }
                }
            }
        }
        Ok(held)
    }

    /// The record of column `name` where the file stores it, and its place in the header;
    /// `sample` and `entry` are arrays of every file (docs/FORMAT.md §3).
    fn stored(&self, name: &str) -> Option<(&Value, String)> {
        match name {
            "sample" | "entry" => Some((&self.data()[name], format!("data.{name}"))),
            _ => Some((self.record(name)?, format!("data.cols[{name:?}]"))),
        }
    }

    /// Each chunk's rows.
    pub(super) fn rows_of(rows: &[Rows]) -> Vec<usize> {
        rows.iter().map(|chunk| chunk.2 - chunk.1).collect()
    }

    /// The chunks holding rows `from..to`, and the first row of the first of them; for no rows, no chunk, and `from`.
    fn wanted(rows: &[Rows], from: usize, to: usize) -> (std::ops::Range<usize>, usize) {
        let start = rows.partition_point(|c| c.2 <= from);
        if from >= to {
            return (start..start, from);
        }
        (
            start..rows.partition_point(|c| c.1 < to),
            rows.get(start).map_or(from, |c| c.1),
        )
    }

    /// Each chunk's first and end row, in order (docs/FORMAT.md §7).
    pub fn chunk_spans(&self) -> Result<Vec<(usize, usize)>> {
        Ok(self
            .chunks()?
            .iter()
            .map(|(_, first, end)| (*first, *end))
            .collect())
    }

    /// Rows `from..to`'s indices into `data.samples`.
    pub fn sample_slice(&self, from: usize, to: usize) -> Result<Vec<i32>> {
        self.numbers("sample", Some((from, to)), i32::from_le_bytes)
    }

    /// Rows `from..to`'s entry numbers in their source trees.
    pub fn entry_slice(&self, from: usize, to: usize) -> Result<Vec<i64>> {
        self.numbers("entry", Some((from, to)), i64::from_le_bytes)
    }

    /// Each row's index into `data.samples`.
    pub fn sample(&self) -> Result<Vec<i32>> {
        self.numbers("sample", None, i32::from_le_bytes)
    }

    /// Each row's entry number in its source tree.
    pub fn entry(&self) -> Result<Vec<i64>> {
        self.numbers("entry", None, i64::from_le_bytes)
    }

    /// The values of `sample` or `entry`, all of them or those of `rows`, each of `W` bytes that
    /// `value` reads.
    fn numbers<T, const W: usize>(
        &self,
        name: &str,
        rows: Option<(usize, usize)>,
        value: fn([u8; W]) -> T,
    ) -> Result<Vec<T>> {
        let held = self.together(&[name.to_owned()], rows)?.pop().flatten();
        let bytes = held.map(|held| held.bytes).unwrap_or_default();
        Ok(bytes.as_chunks().0.iter().map(|v| value(*v)).collect())
    }

    /// Read one row column, stored or derived (worked out and checked), or `sample` or `entry`; `None` when there is none.
    pub fn column(&self, name: &str) -> Result<Option<Held>> {
        Ok(self.columns(&[name.to_owned()])?.pop().flatten())
    }

    /// Rows `from..to` of a row column, as `column` reads it: only the chunks holding them read and checked.
    pub fn slice(&self, name: &str, from: usize, to: usize) -> Result<Option<Held>> {
        Ok(self.slices(&[name.to_owned()], from, to)?.pop().flatten())
    }
}

/// The refusal of rows `from..to` of `what` that do not lie in a file of `rows` rows.
fn outside(
    what: &str,
    from: impl std::fmt::Display,
    to: impl std::fmt::Display,
    rows: usize,
) -> crate::Error {
    invalid(format!("rows {from} to {to} of {what} are asked for, and the file has {rows}: ask for rows from 0 to {rows}, the first no later than the last"))
}
