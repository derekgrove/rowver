//! On-demand reader for `.rvr` files; decodes only requested columns and chunks.
//!
//! See `docs/FORMAT.md` ("Arrays", "Checksums"). Opening validates the full header
//! (`checked_header`), and reading verifies chunk checksums (unless `.trusting()` defers
//! chunk SHA-256 verification to `validate_file`).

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

/// Open `.rvr` file handle with parsed header and on-demand parallel chunk decoding.
#[derive(Debug)]
pub struct Reader {
    path: PathBuf,
    header: Value,
    arrays: Arrays,
    /// True if column arrays were stripped (`rvr empty`) at the time of open.
    empty: bool,
    /// Lazily computed chunk row spans, or the error if header row counts are invalid.
    chunks: std::sync::OnceLock<std::result::Result<Arc<Vec<Rows>>, String>>,
    /// Map from header record pointer address to array index, for chunk-table caching.
    places: HashMap<usize, usize>,
    /// Cached validated chunk tables keyed by array index, populated during partial chunk reads.
    tables: Mutex<HashMap<usize, Arc<Table>>>,
    /// Whether to verify per-chunk SHA-256 digests on decode (`false` for `.trusting()`).
    sums: bool,
    /// Names of derived columns already verified against their full-file header records.
    checked: Mutex<HashSet<String>>,
    /// Cached tail snapshot when opened via `Locked::inspect`, allowing `Change::of` to avoid re-reading.
    pub(crate) seen: Option<crate::change::Seen>,
}

/// Specification of one array to stream: `(header_record, scalar_kind, label, counts_per_chunk)`.
pub(crate) type Whole<'a> = (&'a Value, &'a str, String, std::borrow::Cow<'a, [usize]>);

/// Callback invoked per decoded chunk: `(array_index, chunk_index, decoded_bytes, total_decoded_bytes_on_first_chunk)`.
pub(crate) type Chunked<'f> = dyn FnMut(usize, usize, Vec<u8>, Option<usize>) -> Result<()> + 'f;

/// Minimum bytes per chunk in the array section (`sample` table entry plus 4 lane frames).
const LEAST: u64 = 64 + 4 * crate::chunks::FRAME as u64;

/// Backing file handle and byte bounds of the array section for a `Reader`.
#[derive(Debug)]
struct Arrays {
    file: Handle,
    /// Initial `(len, mtime)` used to detect concurrent in-place edits; `None` while still writing.
    seen: Option<Stamp>,
    start: u64,
    length: u64,
}

/// File length and modification timestamp snapshot.
pub(crate) type Stamp = (u64, Option<std::time::SystemTime>);

/// Reads the current `(len, mtime)` stamp of an open file descriptor.
pub(crate) fn stamp(file: &File) -> Result<Stamp> {
    let held = file.metadata()?;
    Ok((held.len(), held.modified().ok()))
}

/// Returns an error indicating `path` was modified in place while open.
pub(crate) fn changed(path: &Path) -> crate::Error {
    changed_while_read(path).into()
}

/// Builds an `UnexpectedEof` I/O error indicating `path` changed while being read.
fn changed_while_read(path: &Path) -> std::io::Error {
    crate::tagged(
        path,
        std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "the file changed while it was read",
        ),
    )
}

/// Debug-only trace hook: appends `path\toffset\tsize` to `RVR_READ_LOG` so tests can verify array I/O.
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

/// Positional `Read` view over one array's byte range `[at, end)` in an open file.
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
        // Unexpected EOF within a validated span indicates the file was truncated concurrently.
        if read == 0 && room > 0 {
            return Err(changed_while_read(&self.path));
        }
        self.at += read as u64;
        Ok(read)
    }
}

impl Span {
    /// Reads relative byte slice `from..to` within this span.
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

/// Decoded chunk data along with its SHA-256 digest and raw compressed lane frames.
pub(crate) type ChunkRead = ([u8; 32], crate::chunks::Frames, Vec<u8>);

/// Thread-safe handle for reading individual chunks of one array.
#[derive(Clone)]
pub(crate) struct ArrayChunks<'r> {
    reader: &'r Reader,
    span: Span,
    table: Arc<Table>,
    label: String,
}

impl ArrayChunks<'_> {
    /// Reads, decodes, and verifies chunk `k` containing `n` elements.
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

/// Decoded column buffer: raw little-endian scalar values plus optional jagged row offsets.
#[derive(Clone, Debug, PartialEq)]
pub struct Held {
    /// Scalar element type (`f4`, `f8`, `i8`, `b1`, etc.).
    pub kind: String,
    /// Raw little-endian element bytes.
    pub bytes: Vec<u8>,
    /// Row boundary offsets for jagged columns: row `r` owns elements `offsets[r]..offsets[r + 1]`.
    /// Shared via `Arc` across jagged columns that share an on-disk offsets array (docs/FORMAT.md §7).
    pub offsets: Option<Arc<Vec<usize>>>,
}

impl Held {
    /// Borrows the byte slice and re-based offsets for row range `from..to`.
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

    /// Returns an owned copy of rows `from..to`, with jagged offsets re-based to 0.
    pub fn rows(&self, from: usize, to: usize) -> Result<Held> {
        let (bytes, offsets) = self.part(from, to)?;
        Ok(Held {
            kind: self.kind.clone(),
            bytes: bytes.to_vec(),
            offsets: offsets.map(Arc::new),
        })
    }
}

/// Accumulates chunk-local jagged offsets into file-wide cumulative offsets and per-chunk element counts.
pub(super) struct Stitched {
    pub end: usize,
    pub members: Vec<usize>,
    pub kept: Option<Vec<usize>>,
}

impl Stitched {
    /// Creates an empty accumulator, retaining the full offset vector when `keep` is true.
    pub fn new(keep: bool) -> Self {
        Stitched {
            end: 0,
            members: Vec::new(),
            kept: keep.then(|| vec![0]),
        }
    }

    /// Appends one chunk's decoded `i8` offsets, validating monotonic accumulation within `i64::MAX`.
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

/// Registers a column's row-indexed array (flat values or jagged offsets) in `arrays` and returns
/// its index, deduplicating shared jagged offsets arrays (docs/FORMAT.md §7).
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

/// Verifies that stitched offsets end at `content.count`.
pub(super) fn ends(end: usize, content: &Value, place: &str) -> Result<()> {
    let values = count(content, place, "count")?;
    if end == values {
        Ok(())
    } else {
        Err(invalid(format!("{place}.offsets end at {end}, which disagrees with content.count ({values}) (docs/FORMAT.md §4): the file is corrupt; re-copy or re-press it")))
    }
}

impl Reader {
    /// Opens an `.rvr` file and validates its header without reading column arrays.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let (reader, checked) = Self::inspect(path)?;
        checked.map(|()| reader)
    }

    /// Opens an `.rvr` file and returns `(Reader, header_validation_result)` even if validation fails.
    pub fn inspect(path: impl AsRef<Path>) -> Result<(Self, Result<()>)> {
        let path = path.as_ref();
        let (file, size, text, seen) = super::head(path)?;
        Self::looked(path, file, seen, &text, size - 20 - text.len())
    }

    /// Builds a `Reader` sharing a `Locked` file descriptor and its already-read header bytes.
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

    /// Parses and validates `text` and constructs a `Reader` over `length` array bytes.
    fn looked(
        path: &Path,
        file: Handle,
        seen: Stamp,
        text: &[u8],
        length: usize,
    ) -> Result<(Self, Result<()>)> {
        // Parse strictly first; on §1 failure, fall back to plain JSON so `inspect` still exposes the header.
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

    /// Constructs a `Reader` from an open handle, initial file stamp, parsed header, and array bounds.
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

    /// Constructs a `Reader` over newly written arrays before their header is flushed to disk.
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

    /// Initializes a `Reader` and indexes header array record pointers for chunk-table caching.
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
        // Record addresses inside `header` stay stable across moves of `Reader` (heap-allocated `Value`).
        reader.places = super::arrays::records(&reader.header["data"])
            .iter()
            .enumerate()
            .map(|(at, (record, _, _))| (*record as *const Value as usize, at))
            .collect();
        reader
    }

    /// Disables per-chunk SHA-256 verification on read (relying on zstd frame checksums; docs/FORMAT.md §12).
    pub fn trusting(mut self) -> Self {
        self.sums = false;
        self
    }

    /// Returns true if the file is header-only (`rvr empty`); zero-row files with no arrays return false.
    pub fn empty(&self) -> bool {
        self.empty
    }

    /// Reads the raw JSON header bytes through the open file descriptor.
    pub fn header_text(&self) -> Result<Vec<u8>> {
        let Some((size, _)) = self.arrays.seen else {
            return Err(invalid(
                "the file is being written: its header has no text yet",
            ));
        };
        // Header sits between the array payload and the 12-byte length+magic footer (docs/FORMAT.md §1).
        let start = self.arrays.start + self.arrays.length;
        let length = size.saturating_sub(12).saturating_sub(start);
        let read = self.span(start, length).range((0, length));
        // Detect concurrent in-place edits that left different bytes at the old offset.
        if self.changed() {
            Err(changed(&self.path))
        } else {
            read.map_err(Into::into)
        }
    }

    /// Returns true if the underlying file's length or mtime changed since this `Reader` was opened.
    fn changed(&self) -> bool {
        let seen = &self.arrays.seen;
        seen.is_some() && stamp(&self.arrays.file).ok() != *seen
    }

    /// Replaces a read error with a concurrent-modification error if the file changed while open.
    fn unless_changed<T>(&self, read: Result<T>) -> Result<T> {
        read.map_err(|e| {
            if self.changed() {
                changed(&self.path)
            } else {
                e
            }
        })
    }

    /// Creates a `Span` covering `size` bytes starting at absolute file offset `at`.
    fn span(&self, at: u64, size: u64) -> Span {
        Span {
            file: Arc::clone(&self.arrays.file),
            path: self.path.clone(),
            at,
            end: at + size,
        }
    }

    /// Returns the path this file was opened from.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the parsed JSON header.
    pub fn header(&self) -> &Value {
        &self.header
    }

    /// Returns the header's `data` object.
    fn data(&self) -> &Value {
        &self.header["data"]
    }

    /// Returns the total row count declared in `data.rows`.
    pub fn rows(&self) -> Result<usize> {
        count(self.data(), "data", "rows")
    }

    /// Looks up a stored column record by `name` in `data.cols`.
    pub fn record(&self, name: &str) -> Option<&Value> {
        super::items(&self.data()["cols"])
            .iter()
            .find(|column| column["name"] == name)
    }

    /// Resolves an array record's `(at, size)` to a validated `Span` within the array section.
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

    /// Lazily computes chunk row spans, rejecting headers whose implied chunk count exceeds array bytes.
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

    /// Returns the total row count covered by chunks (or `data.rows` for an empty file).
    fn held_rows(&self) -> Result<usize> {
        if self.empty {
            self.rows()
        } else {
            Ok(self.chunks()?.last().map_or(0, |chunk| chunk.2))
        }
    }

    /// Validates that row slice `from..to` lies within `0..=rows` with `from <= to`.
    pub(super) fn within(&self, what: &str, from: usize, to: usize) -> Result<()> {
        let rows = self.held_rows()?;
        if from <= to && to <= rows {
            Ok(())
        } else {
            Err(outside(what, from, to, rows))
        }
    }

    /// Validates signed row bounds `from..to` against the file's row count and converts them to `usize`.
    pub fn asked(&self, what: &str, from: i64, to: i64) -> Result<(usize, usize)> {
        let rows = self.held_rows()?;
        match (usize::try_from(from), usize::try_from(to)) {
            (Ok(first), Ok(end)) if first <= end && end <= rows => Ok((first, end)),
            _ => Err(outside(what, from, to, rows)),
        }
    }

    /// Queries whether derived column `name` has been verified, marking it verified when `now` is true.
    pub(super) fn checked(&self, name: &str, now: bool) -> bool {
        let mut checked = lock(&self.checked);
        if now {
            checked.insert(name.to_owned());
        }
        checked.contains(name)
    }

    /// Reads and validates an array's chunk table (caching it when `keep` is true for slice reads).
    fn table(
        &self,
        record: &Value,
        kind: &str,
        label: &str,
        span: &Span,
        keep: bool,
    ) -> Result<Arc<Table>> {
        // Key by record index rather than `at`, since zero-row files place every array at offset 0.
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

    /// Opens an `ArrayChunks` handle for streaming individual verified chunks of one array.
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

    /// Decodes the requested chunks (`wanted`, or all chunks if `None`) across `arrays` in parallel
    /// and delivers them to `each` in deterministic `(array, chunk)` order.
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
        // Validate chunk tables even when 0 chunks are decoded (zero-row file or empty slice).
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
                // Release the per-call table reference once the last chunk of array `a` is delivered.
                if k + 1 == wanted.end {
                    *lock(&tables[a]) = None;
                }
                each(a, k, values, bytes)
            },
        )
    }

    /// Reads stored columns by name (including `sample` and `entry`) in parallel; returns `None` for missing names.
    pub fn stored_columns(&self, names: &[String]) -> Result<Vec<Option<Held>>> {
        self.together(names, None)
    }

    /// Reads stored or derived columns by name (including `sample` and `entry`); returns `None` for missing names.
    pub fn columns(&self, names: &[String]) -> Result<Vec<Option<Held>>> {
        self.read(names, None)
    }

    /// Reads rows `from..to` of stored or derived columns by name, decoding only intersecting chunks.
    pub fn slices(&self, names: &[String], from: usize, to: usize) -> Result<Vec<Option<Held>>> {
        self.read(names, Some((from, to)))
    }

    /// Reads full or sliced columns: fetches stored columns together, then evaluates any derived columns.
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
            // Clone duplicate requests, moving out on the final occurrence.
            *held = if names[at + 1..].contains(name) {
                worked.get(name).cloned()
            } else {
                worked.remove(name)
            };
        }
        Ok(held)
    }

    /// Decodes requested stored columns (full or sliced to `rows`) in one parallel chunk pass.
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
        // Select all chunks or only those overlapping `from..to`.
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
        // Pass 1: decode flat columns and jagged offsets (deduplicating shared offsets arrays, §7).
        // Pass 2: decode jagged contents using the element counts derived from pass 1.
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
        // Trim partial edge chunks to the exact requested row window; return full-chunk slices as-is.
        if let Some((from, to)) = rows.filter(|rows| *rows != (first, end)) {
            // Preserve `Arc` sharing of jagged offsets across columns when slicing.
            struct SlicedOffsets {
                original: Arc<Vec<usize>>,
                sliced: Arc<Vec<usize>>,
            }
            let mut cut: Vec<SlicedOffsets> = Vec::new();
            for column in held.iter_mut().flatten() {
                let original = column.offsets.clone();
                *column = column.rows(from - first, to - first)?;
                if let (Some(original), Some(offsets)) = (original, &mut column.offsets) {
                    match cut.iter().find(|c| Arc::ptr_eq(&c.original, &original)) {
                        Some(shared) => *offsets = shared.sliced.clone(),
                        None => cut.push(SlicedOffsets {
                            original,
                            sliced: offsets.clone(),
                        }),
                    }
                }
            }
        }
        Ok(held)
    }

    /// Looks up a stored column record (including `sample` and `entry`) and its header label.
    fn stored(&self, name: &str) -> Option<(&Value, String)> {
        match name {
            "sample" | "entry" => Some((&self.data()[name], format!("data.{name}"))),
            _ => Some((self.record(name)?, format!("data.cols[{name:?}]"))),
        }
    }

    /// Returns the row count of each chunk in `rows`.
    pub(super) fn rows_of(rows: &[Rows]) -> Vec<usize> {
        rows.iter().map(|chunk| chunk.2 - chunk.1).collect()
    }

    /// Returns the chunk index range covering rows `from..to` and the starting row of the first chunk.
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

    /// Returns `(start_row, end_row)` for each chunk in file order (docs/FORMAT.md §7).
    pub fn chunk_spans(&self) -> Result<Vec<(usize, usize)>> {
        Ok(self
            .chunks()?
            .iter()
            .map(|(_, first, end)| (*first, *end))
            .collect())
    }

    /// Reads sample indices (`i32`) for rows `from..to`.
    pub fn sample_slice(&self, from: usize, to: usize) -> Result<Vec<i32>> {
        self.numbers("sample", Some((from, to)), i32::from_le_bytes)
    }

    /// Reads source tree entry numbers (`i64`) for rows `from..to`.
    pub fn entry_slice(&self, from: usize, to: usize) -> Result<Vec<i64>> {
        self.numbers("entry", Some((from, to)), i64::from_le_bytes)
    }

    /// Reads sample indices (`i32`) for all rows.
    pub fn sample(&self) -> Result<Vec<i32>> {
        self.numbers("sample", None, i32::from_le_bytes)
    }

    /// Reads source tree entry numbers (`i64`) for all rows.
    pub fn entry(&self) -> Result<Vec<i64>> {
        self.numbers("entry", None, i64::from_le_bytes)
    }

    /// Reads a fixed-width integer system array (`sample` or `entry`), full or sliced.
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

    /// Reads one stored or derived column (or `sample`/`entry`); returns `None` if absent.
    pub fn column(&self, name: &str) -> Result<Option<Held>> {
        Ok(self.columns(&[name.to_owned()])?.pop().flatten())
    }

    /// Reads rows `from..to` of one stored or derived column (or `sample`/`entry`); returns `None` if absent.
    pub fn slice(&self, name: &str, from: usize, to: usize) -> Result<Option<Held>> {
        Ok(self.slices(&[name.to_owned()], from, to)?.pop().flatten())
    }
}

/// Formats an out-of-bounds row slice error for `what` against a file with `rows` rows.
fn outside(
    what: &str,
    from: impl std::fmt::Display,
    to: impl std::fmt::Display,
    rows: usize,
) -> crate::Error {
    invalid(format!("rows {from} to {to} of {what} are asked for, and the file has {rows}: ask for rows from 0 to {rows}, the first no later than the last"))
}
