//! Streaming chunk-by-chunk array packer (docs/FORMAT.md §7): slices column pieces at chunk
//! boundaries, hashes each chunk, compresses byte lanes in parallel, and writes sequentially.

use super::facts::Facts;
use super::spool::Spooled;
use super::Values;
use crate::chunks::{self, Frames, Rows};
use crate::numeric::width;
use crate::parallel::{Pending, Pool};
use crate::rvr::Reader;
use crate::{invalid, Result};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::sync::{Arc, Mutex};

/// Input source for a column passed to `write::stream` or `Change::pack`.
pub enum Source<'a> {
    /// Complete column values held in memory.
    Values(Values),
    /// Disk-spooled column pieces.
    Spooled(Spooled<'a>),
    /// Existing column copied chunk-by-chunk from an `.rvr` file with identical rows and chunks.
    Copied(&'a Reader, String),
}

/// Piece payload layout: either contiguous little-endian scalars or pre-shuffled byte lanes.
pub(super) enum Piece<'a> {
    Raw(Cow<'a, [u8]>),
    Lanes(Vec<Cow<'a, [u8]>>),
}

impl Piece<'_> {
    /// Returns contiguous little-endian scalar bytes (`w` bytes per element), merging lanes if needed.
    fn whole(&self, w: usize) -> Cow<'_, [u8]> {
        match self {
            Piece::Raw(raw) => Cow::Borrowed(raw),
            Piece::Lanes(lanes) => Cow::Owned(crate::codec::merge(
                lanes,
                w,
                lanes.first().map_or(0, |lane| lane.len()),
            )),
        }
    }
}

/// Thread-safe source of column values split into ordered pieces.
pub(super) trait Pieces: Sync {
    /// Scalar element type (`f4`, `i8`, `b1`, etc.).
    fn kind(&self) -> &str;
    /// Number of pieces in this column.
    fn pieces(&self) -> usize;
    /// Number of scalar elements in piece `piece`.
    fn values(&self, piece: usize) -> usize;
    /// Reads the element payload of piece `piece`.
    fn piece(&self, piece: usize) -> Result<Piece<'_>>;
    /// Returns per-row element counts for piece `piece` if this is a jagged column.
    fn counts(&self, _piece: usize) -> Result<Option<Cow<'_, [usize]>>> {
        Ok(None)
    }
    /// Returns true if this is a jagged (variable-length list) column.
    fn listed(&self) -> bool {
        false
    }
}

/// Single-piece adapter wrapping an in-memory `Values` buffer.
pub(super) struct Whole<'a> {
    kind: String,
    w: usize,
    bytes: Cow<'a, [u8]>,
    counts: Option<Cow<'a, [usize]>>,
}

impl Whole<'_> {
    /// Validates `values`'s type and byte length and wraps it as a single-piece source.
    pub(super) fn new(values: Values, name: &str) -> Result<Self> {
        let (buffer, counts) = values.parts();
        let w = width(&buffer.kind)?;
        if buffer.count.checked_mul(w) != Some(buffer.bytes.len()) {
            return Err(invalid(format!("{name}: its {} bytes are not {} values of {}, {w} bytes each: give it exactly its values' bytes", buffer.bytes.len(), buffer.count, buffer.kind)));
        }
        Ok(Self {
            kind: buffer.kind,
            w,
            bytes: Cow::Owned(buffer.bytes),
            counts: counts.map(Cow::Owned),
        })
    }
}

impl Pieces for Whole<'_> {
    fn kind(&self) -> &str {
        &self.kind
    }
    fn pieces(&self) -> usize {
        1
    }
    fn values(&self, _piece: usize) -> usize {
        self.bytes.len() / self.w
    }
    fn piece(&self, _piece: usize) -> Result<Piece<'_>> {
        Ok(Piece::Raw(Cow::Borrowed(&self.bytes)))
    }
    fn counts(&self, _piece: usize) -> Result<Option<Cow<'_, [usize]>>> {
        Ok(self.counts.as_deref().map(Cow::Borrowed))
    }
    fn listed(&self) -> bool {
        self.counts.is_some()
    }
}

/// Reads exactly `buffer.len()` bytes from `file` at offset `at` without modifying the file cursor.
pub(crate) fn read_at(file: &std::fs::File, buffer: &mut [u8], at: u64) -> std::io::Result<()> {
    #[cfg(unix)]
    return std::os::unix::fs::FileExt::read_exact_at(file, buffer, at);
    #[cfg(windows)]
    {
        let (mut buffer, mut at) = (buffer, at);
        while !buffer.is_empty() {
            match std::os::windows::fs::FileExt::seek_read(file, buffer, at)? {
                0 => return Err(std::io::ErrorKind::UnexpectedEof.into()),
                n => (buffer, at) = (&mut buffer[n..], at + n as u64),
            }
        }
        Ok(())
    }
}

/// Writes all of `bytes` to `file` at offset `at` without modifying the file cursor.
pub(crate) fn write_at(file: &std::fs::File, bytes: &[u8], at: u64) -> std::io::Result<()> {
    #[cfg(unix)]
    return std::os::unix::fs::FileExt::write_all_at(file, bytes, at);
    #[cfg(windows)]
    {
        let (mut bytes, mut at) = (bytes, at);
        while !bytes.is_empty() {
            match std::os::windows::fs::FileExt::seek_write(file, bytes, at)? {
                0 => return Err(std::io::ErrorKind::WriteZero.into()),
                n => (bytes, at) = (&bytes[n..], at + n as u64),
            }
        }
        Ok(())
    }
}

/// Reads piece `piece` from `pieces` and validates lane dimensions if returned in lane-shuffled form.
fn piece<'a>(pieces: &'a dyn Pieces, piece: usize, w: usize) -> Result<Piece<'a>> {
    let held = pieces.piece(piece)?;
    if let Piece::Lanes(lanes) = &held {
        if lanes.len() != w || lanes.iter().any(|lane| lane.len() != pieces.values(piece)) {
            return Err(invalid(format!(
                "chunk piece {piece} lane count/length mismatch (expected {w} lanes of {} values)",
                pieces.values(piece)
            )));
        }
    }
    Ok(held)
}

/// Pipelined sequential array writer starting at file offset `8 + at` (docs/FORMAT.md §7).
/// Compresses chunks asynchronously on a `Pool` and flushes them in submission order.
pub(crate) struct Out {
    file: std::io::BufWriter<Placed>,
    pub(crate) at: u64,
    arrays: Vec<Array>,
    coming: VecDeque<Coming>,
    /// Number of queued chunks and their total uncompressed byte size.
    chunks: usize,
    waiting: usize,
    /// Map from offsets-array SHA-256 to its finalized record for deduplicating identical jagged offsets (§7).
    shared: HashMap<String, Map<String, Value>>,
}

/// Tracking state for one array written through `Out` (start offset, byte size, chunk table, and hashes).
#[derive(Default)]
struct Array {
    start: Option<u64>,
    size: usize,
    table: Vec<u8>,
    hashes: Vec<[u8; 32]>,
    samples: Option<usize>,
}

/// Queued item in `Out`'s ordered write pipeline.
enum Coming {
    Chunk(usize, usize, Pending<Stored>),
    End(usize),
    Check(Box<dyn FnOnce() -> Result<()>>),
}

/// Positional `Write` adapter targeting `file` at `at` (or counting bytes only when `file` is `None`).
struct Placed {
    file: Option<Arc<std::fs::File>>,
    at: u64,
}

impl Write for Placed {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if let Some(file) = &self.file {
            write_at(file, bytes, self.at)?;
        }
        self.at += bytes.len() as u64;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Out {
    /// Creates an `Out` writing from `8 + at`, or measuring bytes without I/O when `file` is `None`.
    pub(crate) fn new(file: Option<Arc<std::fs::File>>, at: u64) -> Self {
        let file = std::io::BufWriter::with_capacity(1 << 20, Placed { file, at: 8 + at });
        Self {
            file,
            at,
            arrays: Vec::new(),
            coming: VecDeque::new(),
            chunks: 0,
            waiting: 0,
            shared: HashMap::new(),
        }
    }

    /// Registers an existing non-empty offsets record so newly written jagged columns can share it.
    pub(crate) fn share(&mut self, record: &Map<String, Value>) {
        if let Some(sha256) = record
            .get("sha256")
            .and_then(Value::as_str)
            .filter(|_| record.get("size").and_then(Value::as_u64) > Some(0))
        {
            self.shared
                .entry(sha256.to_owned())
                .or_insert_with(|| record.clone());
        }
    }

    /// Finishes offsets array `id`, or rewinds and reuses an identical previously written offsets record.
    fn ended_or_shared(
        &mut self,
        id: usize,
        samples: Option<usize>,
        workers: usize,
    ) -> Result<Map<String, Value>> {
        self.settle()?;
        let sha256 = chunks::joined(&self.arrays[id].hashes);
        if let Some(shared) = self.shared.get(&sha256).cloned() {
            if let Some(start) = std::mem::take(&mut self.arrays[id]).start {
                self.file.flush()?;
                (self.file.get_mut().at, self.at) = (8 + start, start);
            }
            return Ok(shared);
        }
        let record = self.ended(id, samples, workers)?;
        self.shared.insert(sha256, record.clone());
        Ok(record)
    }

    /// Allocates a new array slot and returns its internal id.
    fn array(&mut self) -> usize {
        self.arrays.push(Array::default());
        self.arrays.len() - 1
    }

    /// Queues the chunk table for array `id` and returns a placeholder record populated later by `placed`.
    fn ended(
        &mut self,
        id: usize,
        samples: Option<usize>,
        workers: usize,
    ) -> Result<Map<String, Value>> {
        self.arrays[id].samples = samples;
        self.hand(Coming::End(id), workers)?;
        let mut record = Map::new();
        record.insert("at".into(), id.into());
        record.insert("size".into(), 0.into());
        record.insert("sha256".into(), Value::Null);
        if samples.is_some() {
            record.insert("by_sample".into(), Value::Null);
        }
        Ok(record)
    }

    /// Flushes the buffered writer to the underlying file.
    pub(crate) fn flushed(self) -> Result<()> {
        self.file
            .into_inner()
            .map(drop)
            .map_err(|e| e.into_error().into())
    }

    /// Enqueues `coming` and drains completed chunks while queued count exceeds `2 * workers` or `AHEAD` bytes.
    fn hand(&mut self, coming: Coming, workers: usize) -> Result<()> {
        if let Coming::Chunk(_, bytes, _) = &coming {
            (self.chunks, self.waiting) = (self.chunks + 1, self.waiting + bytes);
        }
        self.coming.push_back(coming);
        while self.chunks > 2 * workers || (self.chunks > 1 && self.waiting > AHEAD) {
            self.next()?;
        }
        Ok(())
    }

    /// Waits for and writes the next item at the front of `self.coming`.
    fn next(&mut self) -> Result<()> {
        let at = self.at;
        match self.coming.pop_front() {
            Some(Coming::Chunk(id, bytes, pending)) => {
                (self.chunks, self.waiting) = (self.chunks - 1, self.waiting - bytes);
                let (digest, frames) = pending.wait().ok_or_else(|| {
                    invalid("a bug in rowver: a thread packing a chunk stopped; please report it")
                })??;
                let sizes: Vec<u64> = match &frames {
                    Frames::Apart(frames) => {
                        for frame in frames {
                            self.write_all(frame)?;
                        }
                        frames.iter().map(|frame| frame.len() as u64).collect()
                    }
                    Frames::Together(bytes, sizes) => {
                        self.write_all(bytes)?;
                        sizes.clone()
                    }
                };
                let array = &mut self.arrays[id];
                array.start.get_or_insert(at);
                for size in sizes {
                    array.size += size as usize;
                    array.table.extend(size.to_le_bytes());
                }
                array.table.extend_from_slice(&digest);
                array.hashes.push(digest);
            }
            Some(Coming::End(id)) => {
                let table = std::mem::take(&mut self.arrays[id].table);
                self.write_all(&table)?;
                let array = &mut self.arrays[id];
                array.start.get_or_insert(at);
                array.size += table.len();
            }
            Some(Coming::Check(check)) => check()?,
            None => {}
        }
        Ok(())
    }

    /// Drains all queued chunks, chunk tables, and post-write checks.
    pub(crate) fn settle(&mut self) -> Result<()> {
        while !self.coming.is_empty() {
            self.next()?;
        }
        Ok(())
    }

    /// Replaces placeholder `(at, size, sha256, by_sample)` fields in `record` (and nested jagged parts)
    /// with their final offsets and checksums after `settle`.
    pub(crate) fn placed(&self, record: &mut Map<String, Value>, rows: &[Rows]) -> Result<()> {
        for part in ["offsets", "content"] {
            if let Some(Value::Object(inner)) = record.get_mut(part) {
                self.placed(inner, rows)?;
            }
        }
        if record.get("sha256") != Some(&Value::Null) {
            return Ok(());
        }
        let bug = || {
            invalid("a bug in rowver: an array's record was made before it was written; please report it")
        };
        let id = record["at"].as_u64().ok_or_else(bug)? as usize;
        let array = self
            .arrays
            .get(id)
            .filter(|_| self.coming.is_empty())
            .ok_or_else(bug)?;
        let (sha256, by_sample) = chunks::sums(rows, &array.hashes, array.samples.unwrap_or(0));
        record.insert("at".into(), array.start.ok_or_else(bug)?.into());
        record.insert("size".into(), array.size.into());
        record.insert("sha256".into(), sha256.into());
        if array.samples.is_some() {
            record.insert("by_sample".into(), by_sample.into());
        }
        Ok(())
    }
}

impl Write for Out {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let n = self.file.write(bytes)?;
        self.at += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

/// Result of compressing or copying one chunk: `(sha256_digest, compressed_lane_frames)`.
type Stored = Result<([u8; 32], Frames)>;

/// Maximum uncompressed bytes kept in flight ahead of the writer (256 MiB).
const AHEAD: usize = 256 << 20;

/// Accumulates chunks for a single array: hashes and compresses them via `Out`/`Pool`, or only
/// computes SHA-256 digests when `out` is `None` (for derived column records).
struct Chunked<'o, 'e> {
    w: usize,
    /// Destination writer, worker pool, and array slot id (`None` when only hashing).
    out: Option<(&'o mut Out, &'o Pool<'e>, usize)>,
    hashes: Vec<[u8; 32]>,
    /// True for non-empty jagged offsets arrays eligible for deduplication (docs/FORMAT.md §7).
    share: bool,
}

impl<'o, 'e> Chunked<'o, 'e> {
    fn new(kind: &str, out: Option<(&'o mut Out, &'o Pool<'e>)>) -> Result<Self> {
        let out = out.map(|(out, pool)| {
            let id = out.array();
            (out, pool, id)
        });
        Ok(Self {
            w: width(kind)?,
            out,
            hashes: Vec::new(),
            share: false,
        })
    }

    /// Submits one chunk's little-endian `values` (and pre-shuffled `lanes`, if available) to hash and compress.
    fn chunk(&mut self, values: Vec<u8>, lanes: Option<Vec<Vec<u8>>>) -> Result<()> {
        let Some((out, pool, id)) = &mut self.out else {
            self.hashes.push(Sha256::digest(&values).into());
            return Ok(());
        };
        let (w, bytes) = (self.w, values.len());
        let pending = pool.run(move || {
            let frames = match lanes {
                Some(lanes) => lanes.iter().map(|lane| crate::codec::pack(lane)).collect(),
                None => chunks::frames(&values, w),
            };
            Ok((Sha256::digest(&values).into(), Frames::Apart(frames)))
        });
        out.hand(Coming::Chunk(*id, bytes, pending), pool.workers())
    }

    /// Finalizes the array record (queuing its chunk table if writing, or computing checksums if hashing only).
    fn finish(self, rows: &[Rows], samples: Option<usize>) -> Result<Map<String, Value>> {
        if let Some((out, pool, id)) = self.out {
            return if self.share {
                out.ended_or_shared(id, samples, pool.workers())
            } else {
                out.ended(id, samples, pool.workers())
            };
        }
        let mut record = Map::new();
        let (sha256, by_sample) = chunks::sums(rows, &self.hashes, samples.unwrap_or(0));
        record.insert("sha256".into(), sha256.into());
        if samples.is_some() {
            record.insert("by_sample".into(), by_sample.into());
        }
        Ok(record)
    }
}

/// Output mode for `Cutting`: writing a flat column, jagged offsets, jagged content, or measuring only.
enum Cut<'o, 'e> {
    Flat(Chunked<'o, 'e>),
    Offsets(Chunked<'o, 'e>),
    Content(Chunked<'o, 'e>),
    Measured(Option<Chunked<'o, 'e>>, Chunked<'o, 'e>),
}

/// Streaming chunk slicer that buffers incoming pieces until each chunk boundary and flushes completed chunks.
struct Cutting<'o, 'e> {
    name: String,
    kind: String,
    w: usize,
    rows: Vec<Rows>,
    /// Current chunk index, total rows consumed, and in-progress chunk buffers (raw or lane-shuffled).
    next: usize,
    taken: usize,
    values: Vec<u8>,
    lanes: Option<Vec<Vec<u8>>>,
    counts: Vec<usize>,
    members: usize,
    facts: Option<Facts>,
    cut: Cut<'o, 'e>,
}

impl<'o, 'e> Cutting<'o, 'e> {
    /// Creates a chunk slicer for column `name` of scalar type `kind` over chunk spans `rows`.
    fn new(name: &str, kind: &str, rows: &[Rows], cut: Cut<'o, 'e>) -> Result<Self> {
        let flat = matches!(cut, Cut::Flat(_) | Cut::Measured(None, _));
        Ok(Self {
            name: name.into(),
            kind: kind.into(),
            w: width(kind)?,
            rows: rows.to_vec(),
            next: 0,
            taken: 0,
            values: Vec::new(),
            lanes: None,
            counts: Vec::new(),
            members: 0,
            facts: flat.then(|| Facts::new(kind)),
            cut,
        })
    }

    /// Consumes the next piece's `n` values (omitted in `Cut::Offsets` mode) and optional jagged row `counts`.
    fn take(&mut self, values: Option<&Piece>, n: usize, counts: Option<&[usize]>) -> Result<()> {
        if let Some(values) = values {
            let (held, truths) = match values {
                Piece::Raw(raw) if raw.len() % self.w != 0 => return Err(invalid(format!("{}: its {} bytes are not whole values of {}, {} bytes each: give it exactly its values' bytes", self.name, raw.len(), self.kind, self.w))),
                Piece::Raw(raw) => (raw.len() / self.w, &raw[..]),
                Piece::Lanes(lanes) => (lanes.first().map_or(0, |lane| lane.len()), lanes.first().map_or(&[][..], |lane| &lane[..])),
            };
            if held != n {
                return Err(invalid(format!("{}: a piece of it holds {held} values where it says {n}: a bug in rowver; please report it", self.name)));
            }
            if let Some(byte) = crate::numeric::untrue(&self.kind, truths) {
                return Err(invalid(format!("{}: a b1 value is the byte 0 or 1, and one is {byte}: give false as 0 and true as 1", self.name)));
            }
        }
        let (name, rows) = (self.name.clone(), self.rows.last().map_or(0, |last| last.2));
        let per = if counts.is_some() { "list" } else { "value" };
        let too_many = move || {
            invalid(format!(
                "{name}: it holds more rows than the file's {rows}: give it one {per} per row"
            ))
        };
        let Some(counts) = counts else {
            let values = values.ok_or_else(|| {
                invalid("a bug in rowver: a flat column's values were not read; please report it")
            })?;
            let mut at = 0;
            while at < n {
                let end = self.rows.get(self.next).ok_or_else(&too_many)?.2;
                let take = (end - self.taken).min(n - at);
                self.gather(values, at, at + take);
                (self.taken, at) = (self.taken + take, at + take);
                if self.taken == end {
                    self.close()?;
                }
            }
            return Ok(());
        };
        let (mut at, mut from) = (0_usize, 0_usize);
        for count in counts {
            let end = self.rows.get(self.next).ok_or_else(&too_many)?.2;
            at = at.checked_add(*count).filter(|to| *to <= n).ok_or_else(|| invalid(format!("{}: its lists hold more values than it has: give it one list per row, the lists together holding every value", self.name)))?;
            self.counts.push(*count);
            self.members = self.members.checked_add(*count).ok_or_else(|| invalid(format!("{}: its lists hold more values than an offset counts: write fewer rows into one file", self.name)))?;
            self.taken += 1;
            if self.taken == end {
                if let Some(values) = values {
                    self.gather(values, from, at);
                }
                from = at;
                self.close()?;
            }
        }
        if at != n {
            return Err(invalid(format!("{}: it holds values no row's list holds: give it one list per row, the lists together holding every value", self.name)));
        }
        if let Some(values) = values {
            self.gather(values, from, at);
        }
        Ok(())
    }

    /// Appends elements `from..to` of `values` into the current chunk buffer (switching to lanes if needed).
    fn gather(&mut self, values: &Piece, from: usize, to: usize) {
        let w = self.w;
        match (values, &mut self.lanes) {
            (Piece::Raw(raw), None) => self.values.extend_from_slice(&raw[from * w..to * w]),
            (Piece::Raw(raw), Some(gathered)) => {
                for (lane, into) in gathered.iter_mut().enumerate() {
                    into.extend(raw[from * w..to * w].iter().skip(lane).step_by(w));
                }
            }
            (Piece::Lanes(lanes), gathered) => {
                let gathered = gathered.get_or_insert_with(|| vec![Vec::new(); w]);
                if !self.values.is_empty() {
                    for (lane, into) in gathered.iter_mut().enumerate() {
                        into.extend(self.values.iter().skip(lane).step_by(w));
                    }
                    self.values.clear();
                }
                for (into, lane) in gathered.iter_mut().zip(lanes) {
                    into.extend_from_slice(&lane[from..to]);
                }
            }
        }
    }

    /// Flushes the completed chunk: updates flat statistics, submits values/lanes for hashing and compression,
    /// and emits cumulative `i8` offsets for jagged columns.
    fn close(&mut self) -> Result<()> {
        let (array, offsets) = match &mut self.cut {
            Cut::Flat(array) | Cut::Content(array) => (Some(array), None),
            Cut::Offsets(offsets) => (None, Some(offsets)),
            Cut::Measured(offsets, array) => (Some(array), offsets.as_mut()),
        };
        if let Some(array) = array {
            let lanes = self
                .lanes
                .as_mut()
                .map(|lanes| std::mem::replace(lanes, vec![Vec::new(); self.w]));
            let values = match &lanes {
                Some(lanes) => {
                    crate::codec::merge(lanes, self.w, lanes.first().map_or(0, Vec::len))
                }
                None => std::mem::take(&mut self.values),
            };
            if let Some(facts) = &mut self.facts {
                facts.add(&values)?;
            }
            array.chunk(values, lanes)?;
        }
        if let Some(offsets) = offsets {
            let mut steps = Vec::with_capacity((self.counts.len() + 1) * 8);
            let mut at = 0_i64;
            steps.extend(at.to_le_bytes());
            for count in self.counts.drain(..) {
                at = i64::try_from(count).ok().and_then(|count| at.checked_add(count)).ok_or_else(|| invalid(format!("{}: its lists hold more values than an offset counts (2^63 − 1): write fewer rows into one file", self.name)))?;
                steps.extend(at.to_le_bytes());
            }
            offsets.chunk(steps, None)?;
        }
        self.counts.clear();
        self.next += 1;
        Ok(())
    }

    /// Verifies all rows were consumed and returns the JSON metadata record for this `Cutting` mode.
    fn finish(self, samples: usize) -> Result<Map<String, Value>> {
        let rows = self.rows.last().map_or(0, |last| last.2);
        if self.next != self.rows.len()
            || !self.values.is_empty()
            || self.lanes.iter().flatten().any(|lane| !lane.is_empty())
        {
            return Err(invalid(format!(
                "{}: it holds {} rows, and the file {rows}: give it one value (or list) per row",
                self.name, self.taken
            )));
        }
        let content = |array: Chunked| -> Result<Map<String, Value>> {
            let mut content = Map::new();
            content.insert("kind".into(), self.kind.clone().into());
            content.insert("count".into(), self.members.into());
            content.append(&mut array.finish(&self.rows, Some(samples))?);
            Ok(content)
        };
        let mut record = Map::new();
        match self.cut {
            Cut::Flat(array) | Cut::Measured(None, array) => {
                record.insert("kind".into(), self.kind.clone().into());
                record.append(&mut array.finish(&self.rows, Some(samples))?);
                if let Some(facts) = self.facts {
                    record.append(&mut facts.finish());
                }
                Ok(record)
            }
            Cut::Measured(Some(offsets), array) => {
                record.insert("kind".into(), "jagged".into());
                record.insert(
                    "offsets".into(),
                    Value::Object(offsets.finish(&self.rows, Some(samples))?),
                );
                record.insert("content".into(), Value::Object(content(array)?));
                Ok(record)
            }
            Cut::Offsets(offsets) => offsets.finish(&self.rows, Some(samples)),
            Cut::Content(array) => content(array),
        }
    }
}

/// Prefetched piece data: optional values (omitted in `Cut::Offsets` mode) and optional jagged row counts.
type Read<'e> = (Option<Piece<'e>>, Option<Cow<'e, [usize]>>);

/// Streams all pieces of `pieces` into `cutting` with read-ahead on `pool`, invoking `check` on each piece.
fn fed<'e>(
    pieces: &'e dyn Pieces,
    cutting: &mut Cutting,
    pool: &Pool<'e>,
    check: &mut dyn FnMut(&Piece) -> Result<()>,
) -> Result<()> {
    let w = width(pieces.kind())?;
    let counts_only = matches!(cutting.cut, Cut::Offsets(_));
    let read = move |at: usize| -> Result<Read<'e>> {
        let values = if counts_only {
            None
        } else {
            Some(piece(pieces, at, w)?)
        };
        Ok((values, pieces.counts(at)?))
    };
    pool.read_ahead(pieces.pieces(), read, |at, (values, counts)| {
        if let Some(values) = &values {
            check(values)?;
        }
        cutting.take(values.as_ref(), pieces.values(at), counts.as_deref())
    })
}

/// Encodes `rows` copies of little-endian `i32` sample index `sample`.
fn index(sample: usize, rows: usize) -> Result<Vec<u8>> {
    let index = i32::try_from(sample).map_err(|_| {
        invalid(format!(
            "sample index {sample} exceeds maximum ({})",
            i32::MAX
        ))
    })?;
    Ok(index.to_le_bytes().repeat(rows))
}

/// Packs the `data.sample` (`i4`) system array across chunks `rows`.
pub(super) fn sample(rows: &[Rows], out: &mut Out, pool: &Pool) -> Result<Map<String, Value>> {
    let mut array = Chunked::new("i4", Some((out, pool)))?;
    for (sample, first, end) in rows {
        array.chunk(index(*sample, end - first)?, None)?;
    }
    array.finish(rows, None)
}

/// Computes `data.sample.sha256` for sample row boundaries `edges` cut at chunks `rows` without writing an array.
pub(super) fn sample_sha256(edges: &[usize], rows: &[Rows]) -> Result<String> {
    let mut array = Chunked::new("i4", None)?;
    // Advance `sample` so `edges[sample] <= row < edges[sample + 1]`, skipping empty samples.
    let mut sample = 0;
    for (_, first, end) in rows {
        let mut values = Vec::with_capacity((end - first) * 4);
        let mut row = *first;
        while row < *end {
            while edges.get(sample + 1).is_some_and(|edge| *edge <= row) {
                sample += 1;
            }
            let to = edges.get(sample + 1).map_or(*end, |edge| (*edge).min(*end));
            values.extend(index(sample, to - row)?);
            row = to;
        }
        array.chunk(values, None)?;
    }
    Ok(array.finish(rows, None)?["sha256"]
        .as_str()
        .unwrap_or_default()
        .to_owned())
}

/// First mismatch location between two entry sequences: `(row, given_entry, expected_entry)`.
pub(super) type Differ = (usize, Option<i64>, Option<u64>);

/// Compares `i8` entry numbers in `pieces` against expected per-file entries `read`, returning the first mismatch.
pub(super) fn entries_differ(pieces: &dyn Pieces, read: &[&[u64]]) -> Result<Option<Differ>> {
    let mut was = read.iter().flat_map(|file| file.iter().copied());
    let mut row = 0;
    for at in 0..pieces.pieces() {
        for value in piece(pieces, at, 8)?.whole(8).as_chunks::<8>().0 {
            let value = i64::from_le_bytes(*value);
            match was.next() {
                Some(entry) if entry as i64 == value => row += 1,
                entry => return Ok(Some((row, Some(value), entry))),
            }
        }
    }
    Ok(was.next().map(|entry| (row, None, Some(entry))))
}

/// Validated column input ready to be packed or copied.
pub(super) enum Ready<'a> {
    Whole(Whole<'a>),
    Spooled(Spooled<'a>),
    Copied(&'a Reader, String),
}

impl<'a> Ready<'a> {
    /// Validates and prepares `source` for column `name`.
    pub(super) fn of(source: Source<'a>, name: &str) -> Result<Self> {
        Ok(match source {
            Source::Values(values) => Ready::Whole(Whole::new(values, name)?),
            Source::Spooled(spooled) => Ready::Spooled(spooled),
            Source::Copied(reader, from) => Ready::Copied(reader, from),
        })
    }

    /// Borrows the `Pieces` view if this source is in-memory or spooled (`None` if copied from a reader).
    pub(super) fn pieces(&self) -> Option<&dyn Pieces> {
        match self {
            Ready::Whole(whole) => Some(whole),
            Ready::Spooled(spooled) => Some(spooled),
            Ready::Copied(..) => None,
        }
    }
}

/// Packs column `name` from `ready` (copying arrays if `Ready::Copied`, else encoding from pieces).
pub(super) fn packed<'e>(
    name: &str,
    ready: &'e Ready,
    rows: &[Rows],
    samples: usize,
    out: &mut Out,
    pool: &Pool<'e>,
) -> Result<Map<String, Value>> {
    match ready {
        Ready::Copied(reader, from) => copied(name, reader, from, rows, samples, out, pool),
        Ready::Whole(whole) => column(name, whole, rows, samples, out, pool),
        Ready::Spooled(spooled) => column(name, spooled, rows, samples, out, pool),
    }
}

/// Packs the `data.entry` (`i8`) system array, verifying strictly increasing entries within each file boundary in `files`.
pub(super) fn entry<'e>(
    pieces: &'e dyn Pieces,
    rows: &[Rows],
    samples: usize,
    files: &[usize],
    out: &mut Out,
    pool: &Pool<'e>,
) -> Result<Map<String, Value>> {
    let total: usize = (0..pieces.pieces()).map(|p| pieces.values(p)).sum();
    let end = rows.last().map_or(0, |last| last.2);
    if pieces.listed() || pieces.kind() != "i8" || total != end {
        return Err(invalid(format!("the entry array holds {total} {} values{}, and it holds one i8 value per row, {end}: give each row's entry as an i8", pieces.kind(), if pieces.listed() { " in lists" } else { "" })));
    }
    let array = Chunked::new("i8", Some((out, pool)))?;
    let mut cutting = Cutting::new("entry", "i8", rows, Cut::Flat(array))?;
    cutting.facts = None;
    let (mut row, mut file, mut last) = (0_usize, 0_usize, None::<i64>);
    // Validate entry monotonicity per file on merged `i8` values while preserving lane layout for writing.
    let mut check = |held: &Piece| -> Result<()> {
        for value in held.whole(8).as_chunks::<8>().0 {
            let entry = i64::from_le_bytes(*value);
            while file + 1 < files.len() && row >= files[file + 1] {
                (file, last) = (file + 1, None);
            }
            // Only enforce monotonicity for rows covered by `files`.
            if file + 1 < files.len() {
                if last.is_some_and(|last| entry <= last) {
                    return Err(invalid(format!("the entries of a file's rows must be strictly increasing, and row {row} holds entry {entry} after a row of entry {}: keep each file's rows in the order of their entries", last.unwrap_or_default())));
                }
                last = Some(entry);
            }
            row += 1;
        }
        Ok(())
    };
    fed(pieces, &mut cutting, pool, &mut check)?;
    let mut record = cutting.finish(samples)?;
    record.remove("kind");
    Ok(record)
}

/// Packs one flat or jagged column from `pieces` into `out` (deduplicating identical jagged offsets arrays).
pub(super) fn column<'e>(
    name: &str,
    pieces: &'e dyn Pieces,
    rows: &[Rows],
    samples: usize,
    out: &mut Out,
    pool: &Pool<'e>,
) -> Result<Map<String, Value>> {
    let mut record = Map::new();
    record.insert("name".into(), name.into());
    let kind = pieces.kind();
    let none = &mut |_: &Piece| Ok(());
    if !pieces.listed() {
        let array = Chunked::new(kind, Some((out, pool)))?;
        let mut cutting = Cutting::new(name, kind, rows, Cut::Flat(array))?;
        fed(pieces, &mut cutting, pool, none)?;
        record.append(&mut cutting.finish(samples)?);
        return Ok(record);
    }
    // Pack offsets first and deduplicate against identical offsets arrays already written (docs/FORMAT.md §7).
    let mut array = Chunked::new("i8", Some((&mut *out, pool)))?;
    array.share = !rows.is_empty();
    let mut offsets = Cutting::new(name, kind, rows, Cut::Offsets(array))?;
    fed(pieces, &mut offsets, pool, none)?;
    let offsets = offsets.finish(samples)?;
    let array = Chunked::new(kind, Some((out, pool)))?;
    let mut content = Cutting::new(name, kind, rows, Cut::Content(array))?;
    fed(pieces, &mut content, pool, none)?;
    record.insert("kind".into(), "jagged".into());
    record.insert("offsets".into(), Value::Object(offsets));
    record.insert("content".into(), Value::Object(content.finish(samples)?));
    Ok(record)
}

/// Computes a column's chunk checksums and summary statistics without writing array bytes (used for derived columns).
pub(crate) struct Measuring(Cutting<'static, 'static>);

impl Measuring {
    /// Creates a `Measuring` accumulator for column `name` of scalar type `kind` over chunk spans `rows`.
    pub(crate) fn new(name: &str, kind: &str, listed: bool, rows: &[Rows]) -> Result<Self> {
        let offsets = listed.then(|| Chunked::new("i8", None)).transpose()?;
        let cut = Cut::Measured(offsets, Chunked::new(kind, None)?);
        Ok(Self(Cutting::new(name, kind, rows, cut)?))
    }

    /// Feeds the next batch of little-endian `values` (and optional jagged row `counts`).
    pub(crate) fn take(&mut self, values: &[u8], counts: Option<&[usize]>) -> Result<()> {
        let n = values.len() / self.0.w;
        self.0
            .take(Some(&Piece::Raw(Cow::Borrowed(values))), n, counts)
    }

    /// Finalizes and returns the header metadata fields (`kind`, checksums, and flat stats or jagged parts).
    pub(crate) fn finish(self, samples: usize) -> Result<Map<String, Value>> {
        self.0.finish(samples)
    }
}

/// Copies column `from` from `reader` into `out` under name `name`, re-verifying every chunk's
/// checksum and recomputing flat statistics before reusing compressed frames verbatim.
pub(super) fn copied<'e>(
    name: &str,
    reader: &'e Reader,
    from: &str,
    rows: &[Rows],
    samples: usize,
    out: &mut Out,
    pool: &Pool<'e>,
) -> Result<Map<String, Value>> {
    let Some(held) = reader.record(from).filter(|held| held.is_object()) else {
        return Err(invalid(format!(
            "{name}: the file it is copied from does not hold {from}"
        )));
    };
    if reader.chunks()?.as_slice() != rows {
        return Err(invalid(format!(
            "{name}: source file {} uses a different chunk layout; re-press the study from scratch",
            reader.path().display()
        )));
    }
    let mut record = held.as_object().cloned().unwrap_or_default();
    record.insert("name".into(), name.into());
    let path = reader.path().display();
    let unlike: Arc<str> = format!(
        "{name}: column array in {path} does not match header metadata; validate the file or re-press from scratch"
    )
    .into();
    let damaged: Arc<str> = format!(
        "{name}: column array in {path} is corrupt; validate the file or re-press from scratch"
    )
    .into();
    let place = format!("data.cols[{from:?}]");
    let mut copying = Copying {
        reader,
        out,
        pool,
        chunks: rows.len(),
        samples,
        unlike: unlike.clone(),
        damaged: damaged.clone(),
    };
    let kind = |held: &Value| held["kind"].as_str().unwrap_or("").to_owned();
    if held["kind"] != "jagged" {
        let kind = kind(held);
        let facts = Arc::new(Mutex::new(
            (0..rows.len()).map(|_| Facts::new(&kind)).collect(),
        ));
        record.extend(copying.array(
            held,
            &kind,
            &place,
            &|k| rows[k].2 - rows[k].1,
            Some(&facts),
        )?);
        // Merge per-chunk statistics in row order once all chunks complete and verify against `held`.
        let expected = held.clone();
        let check = move || {
            let mut chunks = std::mem::take(&mut *crate::parallel::lock(&facts)).into_iter();
            let mut made = chunks.next().unwrap_or_else(|| Facts::new(&kind));
            chunks.for_each(|chunk| made.merge(chunk));
            crate::rvr::facts::agree(&expected, &made.finish(), &kind, "")
                .map_err(|_| invalid(&*unlike))
        };
        out.hand(Coming::Check(Box::new(check)), pool.workers())?;
        return Ok(record);
    }
    let (offsets, content) = (&held["offsets"], &held["content"]);
    // Read offsets first with read-ahead to derive each content chunk's element count.
    let chunks = reader
        .array_chunks(offsets, "i8", &format!("{place}.offsets"))
        .map_err(|e| refused(e, &unlike))?;
    // Reuse an already-written offsets array with matching SHA-256; still decode offsets for chunk counts.
    let sha256 = offsets["sha256"].as_str().unwrap_or_default().to_owned();
    let shared = copying
        .out
        .shared
        .get(&sha256)
        .filter(|_| !rows.is_empty())
        .cloned();
    let id = shared.is_none().then(|| copying.out.array());
    let mut members = Vec::with_capacity(rows.len());
    let steps: Arc<[usize]> = rows.iter().map(|(_, from, to)| to - from + 1).collect();
    let read = move |k: usize| chunks.read(k, steps[k]).map_err(|e| refused(e, &damaged));
    pool.read_ahead(rows.len(), read, |_, (digest, frames, values)| {
        members.push(
            crate::chunks::offsets(&values, name)
                .map_err(|_| invalid(&*unlike))?
                .1,
        );
        if let Some(id) = id {
            copying.out.hand(
                Coming::Chunk(id, values.len(), Pending::Done(Ok((digest, frames)))),
                pool.workers(),
            )?;
        }
        Ok(())
    })?;
    let placed = match id {
        None => shared.unwrap_or_default(),
        Some(id) => {
            let mut placed = offsets.as_object().cloned().unwrap_or_default();
            placed.extend(copying.out.ended(id, Some(samples), pool.workers())?);
            copying.out.shared.insert(sha256, placed.clone());
            placed
        }
    };
    record.insert("offsets".into(), Value::Object(placed));
    let total = members
        .iter()
        .try_fold(0_u64, |sum, m| sum.checked_add(*m as u64));
    if total.is_none() || total != content["count"].as_u64() {
        return Err(invalid(&*unlike));
    }
    let mut placed = content.as_object().cloned().unwrap_or_default();
    placed.extend(copying.array(
        content,
        &kind(content),
        &format!("{place}.content"),
        &|k| members[k],
        None,
    )?);
    record.insert("content".into(), Value::Object(placed));
    Ok(record)
}

/// Shared context for streaming verified chunks of one array from `reader` into `out`.
struct Copying<'c, 'e> {
    reader: &'e Reader,
    out: &'c mut Out,
    pool: &'c Pool<'e>,
    chunks: usize,
    samples: usize,
    unlike: Arc<str>,
    damaged: Arc<str>,
}

impl Copying<'_, '_> {
    /// Streams all chunks of `record` (`n(k)` elements per chunk), verifying checksums and optional
    /// flat statistics on `pool` while writing raw compressed frames into `self.out`.
    fn array(
        &mut self,
        record: &Value,
        kind: &str,
        label: &str,
        n: &dyn Fn(usize) -> usize,
        facts: Option<&Arc<Mutex<Vec<Facts>>>>,
    ) -> Result<Map<String, Value>> {
        let chunks = self
            .reader
            .array_chunks(record, kind, label)
            .map_err(|e| refused(e, &self.unlike))?;
        let (id, w) = (self.out.array(), width(kind)?);
        for k in 0..self.chunks {
            let (chunks, facts, kind, n) = (chunks.clone(), facts.cloned(), kind.to_owned(), n(k));
            let (unlike, damaged) = (self.unlike.clone(), self.damaged.clone());
            let job = move || -> Stored {
                let (digest, frames, values) =
                    chunks.read(k, n).map_err(|e| refused(e, &damaged))?;
                if crate::numeric::untrue(&kind, &values).is_some() {
                    return Err(invalid(&*unlike));
                }
                if let Some(facts) = facts {
                    let mut seen = Facts::new(&kind);
                    seen.add(&values)?;
                    crate::parallel::lock(&facts)[k] = seen;
                }
                Ok((digest, frames))
            };
            self.out.hand(
                Coming::Chunk(id, n * w, self.pool.run(job)),
                self.pool.workers(),
            )?;
        }
        self.out.ended(id, Some(self.samples), self.pool.workers())
    }
}

/// Replaces `Error::Invalid` with `said` while preserving I/O and other error variants verbatim.
fn refused(e: crate::Error, said: &str) -> crate::Error {
    match e {
        crate::Error::Invalid(_) => invalid(said.to_owned()),
        e => e,
    }
}

#[cfg(test)]
mod tests {
    use super::{Chunked, Out};

    // FORMAT 7, 8
    #[test]
    fn the_sample_array_hashed_by_stretches_is_the_one_of_each_row_s_sample() {
        // Each row's sample found by a search of the edges, row by row.
        let by_row = |edges: &[usize], rows: &[crate::chunks::Rows]| {
            let mut array = Chunked::new("i4", None).unwrap();
            for (_, first, end) in rows {
                let values: Vec<u8> = (*first..*end)
                    .flat_map(|row| {
                        (edges.partition_point(|edge| *edge <= row).saturating_sub(1) as i32)
                            .to_le_bytes()
                    })
                    .collect();
                array.chunk(values, None).unwrap();
            }
            array.finish(rows, None).unwrap()["sha256"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        let cases: [(Vec<usize>, Vec<crate::chunks::Rows>); 5] = [
            (vec![0, 4, 7], vec![(0, 0, 2), (0, 2, 4), (1, 4, 7)]),
            // Samples of no rows, first, between and last.
            (
                vec![0, 0, 3, 3, 7, 7],
                vec![(1, 0, 3), (3, 3, 5), (3, 5, 7)],
            ),
            // A chunk across two samples' rows, as rows given otherwise than the file's lay them.
            (vec![0, 2, 7], vec![(0, 0, 3), (1, 3, 7)]),
            (vec![0, 1, 2, 3], vec![(0, 0, 3)]),
            (vec![0, 0], vec![]),
        ];
        for (edges, rows) in cases {
            assert_eq!(
                super::sample_sha256(&edges, &rows).unwrap(),
                by_row(&edges, &rows),
                "{edges:?} {rows:?}"
            );
        }
    }

    // SPEC 8.12
    #[test]
    fn arrays_written_with_no_file_are_only_counted() {
        let mut placed = super::Placed { file: None, at: 8 };
        assert_eq!(std::io::Write::write(&mut placed, b"bytes").unwrap(), 5);
        assert_eq!(placed.at, 13);
    }

    // SPEC 7.6.1
    #[test]
    fn the_next_arrays_are_packed_while_earlier_ones_wait_to_be_written_two_chunks_a_worker() {
        let path = std::env::temp_dir().join(format!("rowver-unit-{}-ahead", std::process::id()));
        let mut out = Out::new(Some(std::fs::File::create(&path).unwrap().into()), 0);
        let rows = vec![(0, 0, 1000)];
        let records = std::thread::scope(|scope| {
            let pool = crate::parallel::Pool::new(scope, 2);
            assert_eq!(pool.workers(), 2);
            let mut records = Vec::new();
            for n in 0..20_u64 {
                let mut array = Chunked::new("i8", Some((&mut out, &pool))).unwrap();
                array.chunk(n.to_le_bytes().repeat(1000), None).unwrap();
                records.push(array.finish(&rows, None).unwrap());
                assert!(out.chunks <= 4, "{} chunks wait", out.chunks);
                if n == 2 {
                    assert_eq!(
                        out.chunks, 3,
                        "no array waits for the one before it to be written"
                    );
                }
            }
            out.settle().unwrap();
            records
        });
        // Written in the order they were handed over, each where its record says.
        let mut end = 0;
        for mut record in records {
            out.placed(&mut record, &rows).unwrap();
            assert_eq!(record["at"], end);
            end += record["size"].as_u64().unwrap();
            assert!(record["sha256"].is_string());
        }
        assert_eq!(out.at, end);
        std::fs::remove_file(&path).unwrap();
    }
}
