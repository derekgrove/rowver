//! Streaming `.rvr` writer (docs/FORMAT.md): packs columns from memory, disk spools, or existing
//! `.rvr` files (`stream`, `write_laid`), plus header rewriting, emptying, and refilling.

use crate::json::{canonical, canonical_object};
use crate::rvr::samples::{kind_of, value_checksum, RESERVED};
use crate::rvr::{digest, items};
use crate::{invalid, Result};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::io::Write;
use std::path::Path;

mod column;
pub(crate) mod facts;
mod spool;

pub use column::Source;
pub(crate) use column::{read_at, write_at, Measuring};
pub use spool::{Order, Spool, Spooled};

/// Contiguous little-endian byte buffer of typed scalar values.
#[derive(Debug)]
pub struct NumericBuffer {
    /// Format scalar type (`f4`, `i8`, `b1`, etc.).
    pub kind: String,
    /// Number of scalar elements.
    pub count: usize,
    /// Raw little-endian bytes (`count * width(kind)`).
    pub bytes: Vec<u8>,
}

/// In-memory column payload: either one scalar value per row or a variable-length list per row.
#[derive(Debug)]
pub enum Values {
    /// One scalar value per row.
    Flat(NumericBuffer),
    /// Variable-length lists: row `r` owns `counts[r]` consecutive elements of `content`.
    Jagged {
        /// Number of elements in each row's list.
        counts: Vec<usize>,
        /// Concatenated list elements in row order.
        content: NumericBuffer,
    },
}

impl Values {
    /// Splits into `(scalar_buffer, optional_row_counts)`.
    pub(crate) fn parts(self) -> (NumericBuffer, Option<Vec<usize>>) {
        match self {
            Values::Flat(buffer) => (buffer, None),
            Values::Jagged { counts, content } => (content, Some(counts)),
        }
    }
}

/// Scalar Rust type supported in `.rvr` column arrays.
pub trait Scalar: Copy {
    /// Format type string (e.g. `"f4"`, `"i8"`, `"u4"`, `"b1"`).
    const KIND: &'static str;
    /// Appends this value's little-endian bytes to `bytes`.
    fn put(self, bytes: &mut Vec<u8>);
}

macro_rules! scalar {
    ($($type:ty => $kind:literal),*) => {$(
        impl Scalar for $type {
            const KIND: &'static str = $kind;
            fn put(self, bytes: &mut Vec<u8>) {
                bytes.extend(self.to_le_bytes());
            }
        }
    )*};
}
scalar!(f64 => "f8", f32 => "f4", i64 => "i8", i32 => "i4", i16 => "i2", i8 => "i1",
        u64 => "u8", u32 => "u4", u16 => "u2", u8 => "u1");

impl Scalar for bool {
    const KIND: &'static str = "b1";
    fn put(self, bytes: &mut Vec<u8>) {
        bytes.push(u8::from(self));
    }
}

/// Encodes a slice of typed scalars into a little-endian `NumericBuffer`.
pub fn array<T: Scalar>(values: &[T]) -> NumericBuffer {
    let mut bytes = Vec::with_capacity(std::mem::size_of_val(values));
    for value in values {
        value.put(&mut bytes);
    }
    NumericBuffer {
        kind: T::KIND.into(),
        count: values.len(),
        bytes,
    }
}

/// Sample metadata entry for `data.samples`.
#[derive(Clone, Debug, PartialEq)]
pub struct Sample {
    /// Programmatic sample name.
    pub name: String,
    /// Human-readable plot label.
    pub label: String,
    /// Number of kept rows in this sample.
    pub rows: usize,
}

/// Row structure metadata (`samples`, `files`, `entry` numbers, and `chunk_rows`) passed to `stream`.
pub struct Rows<'a> {
    /// Samples in row order.
    pub samples: Vec<Sample>,
    /// Source file records in row order (`{"sample", "path", "rows"}`).
    pub files: Vec<Value>,
    /// Per-row source tree entry numbers (`i8`).
    pub entry: Source<'a>,
    /// Maximum rows per chunk (docs/FORMAT.md §7).
    pub chunk_rows: usize,
}

/// Computes cumulative row boundary offsets across `samples`.
fn edges(samples: &[Sample]) -> Result<Vec<usize>> {
    crate::chunks::edges(samples.iter().map(|sample| sample.rows as u64)).ok_or_else(|| {
        invalid("the samples' rows add up past what a count holds: give each sample its own rows")
    })
}

/// Validates column names against `taken` and prepares each `Source` for packing.
fn readied<'a>(
    columns: Vec<(String, Source<'a>)>,
    taken: &[&str],
    wrong: &str,
) -> Result<Vec<(String, column::Ready<'a>)>> {
    let mut names: HashSet<&str> = taken.iter().copied().collect();
    if let Some((name, _)) = columns
        .iter()
        .find(|(name, _)| name.is_empty() || !names.insert(name))
    {
        return Err(invalid(format!(
            "the column name {name:?} is {wrong}: give each column a name of its own"
        )));
    }
    columns
        .into_iter()
        .map(|(name, source)| column::Ready::of(source, &name).map(|ready| (name, ready)))
        .collect()
}

/// Streams `rows` and `columns` onto `workers` threads into `path`, returning `(data_json, Laid)`.
/// The target file is deleted automatically on drop if `write_laid` is not called.
// Arrays are written sequentially starting at byte 8; `write_laid` appends the header and footer.
pub fn stream(
    rows: Rows,
    columns: Vec<(String, Source)>,
    workers: usize,
    path: &Path,
) -> Result<(Value, Laid)> {
    let mut seen = HashSet::new();
    for Sample { name, .. } in &rows.samples {
        if name.is_empty() || !seen.insert(name) {
            return Err(invalid(format!("the sample name {name:?} is empty or given twice: give each sample a name of its own")));
        }
    }
    let ready = readied(columns, &[], "empty or given twice")?;
    let edges = edges(&rows.samples)?;
    bounded(rows.chunk_rows)?;
    let cut = crate::chunks::rows(&edges, rows.chunk_rows);
    // Cumulative row boundaries per input file, used to verify strictly increasing entries per file.
    let held = rows.files.iter().map(|file| {
        file["rows"].as_u64().ok_or_else(|| invalid(format!("the data.files record {file} has no rows: give each file record its rows, a whole number")))
    });
    let files = crate::chunks::edges(held.collect::<Result<Vec<_>>>()?).ok_or_else(|| {
        invalid("the data.files records' rows add up past what a count holds: give each file record its own rows")
    })?;
    let entry = column::Ready::of(rows.entry, "entry")?;
    let entry = entry.pieces().ok_or_else(|| invalid("the entry array cannot be copied from another file: give it as values or spooled pieces"))?;
    let about = |e: std::io::Error| crate::about(path, e.into());
    let file = std::fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .map_err(about)?;
    // Unlink `path` automatically if an error occurs before `write_laid` marks it finished.
    let mut laid = Laid {
        path: path.to_path_buf(),
        file: std::sync::Arc::new(file),
        end: 0,
        finished: false,
    };
    write_at(&laid.file, crate::rvr::MAGIC, 0).map_err(about)?;
    let (mut records, end) = packing(
        column::Out::new(Some(laid.file.clone()), 0),
        &cut,
        rows.samples.len(),
        Some((entry, &files)),
        &ready,
        workers,
        path,
    )?;
    laid.end = end;
    let cols = records.split_off(2);
    let samples = rows.samples.iter();
    let samples: Vec<Value> = samples
        .map(|s| json!({"name": s.name, "label": s.label, "rows": s.rows}))
        .collect();
    let mut data = json!({
        "rows": edges[edges.len() - 1],
        "chunk_rows": rows.chunk_rows,
        "samples": samples,
        "files": rows.files,
        "sample": records[0],
        "entry": records[1],
        "cols": cols,
    });
    data_sealed(&mut data)?;
    Ok((data, laid))
}

/// Packs optional `sample`/`entry` arrays plus `ready` columns into `out` on `workers` threads,
/// returning finalized JSON records and the new array end offset.
fn packing<'e>(
    mut out: column::Out,
    cut: &[crate::chunks::Rows],
    samples: usize,
    own: Option<(&'e dyn column::Pieces, &[usize])>,
    ready: &'e [(String, column::Ready)],
    workers: usize,
    path: &Path,
) -> Result<(Vec<Map<String, Value>>, u64)> {
    let written = |e: crate::Error| match e {
        e @ crate::Error::Io(_) => crate::about(path, e),
        e => e,
    };
    let mut records = std::thread::scope(|scope| -> Result<Vec<_>> {
        let pool = crate::parallel::Pool::new(scope, workers);
        let mut records = Vec::new();
        if let Some((entry, files)) = own {
            records.push(column::sample(cut, &mut out, &pool)?);
            records.push(column::entry(entry, cut, samples, files, &mut out, &pool)?);
        }
        for (name, ready) in ready {
            records.push(column::packed(name, ready, cut, samples, &mut out, &pool)?);
        }
        out.settle()?;
        Ok(records)
    })
    .map_err(written)?;
    for record in &mut records {
        out.placed(record, cut)?;
    }
    let end = out.at;
    out.flushed().map_err(written)?;
    Ok((records, end))
}

/// Appends new `columns` after offset `at` (relative to byte 8) in an existing file matching `data`.
/// Passing `file = None` validates and measures bytes without writing (used for 0-row files).
pub(crate) fn added(
    file: Option<std::sync::Arc<std::fs::File>>,
    at: u64,
    data: &Value,
    columns: Vec<(String, Source)>,
    workers: usize,
    path: &Path,
) -> Result<(Vec<Value>, u64)> {
    let cols = items(&data["cols"]);
    let taken: Vec<&str> = cols.iter().filter_map(|c| c["name"].as_str()).collect();
    let ready = readied(columns, &taken, "empty, given twice, or one the file has")?;
    let cut = crate::chunks::of(data)?;
    let samples = items(&data["samples"]).len();
    // Pre-populate existing jagged offsets arrays so newly appended columns with matching offsets share them.
    let mut out = column::Out::new(file, at);
    for held in cols.iter().filter_map(|c| c["offsets"].as_object()) {
        out.share(held);
    }
    let (records, end) = packing(out, &cut, samples, None, &ready, workers, path)?;
    Ok((records.into_iter().map(Value::Object).collect(), end))
}

/// Verifies that newly produced rows (`samples`, `entry`) match an existing file's `data` and per-file entries `read`.
// Checks row counts, sample-array SHA-256 against `data.sample.sha256` without writing arrays, and exact entry sequence.
pub fn rows_agree(samples: &[Sample], entry: Source, data: &Value, read: &[&[u64]]) -> Result<()> {
    let cut = crate::chunks::of(data)?;
    let edges = edges(samples)?;
    let (rows, held) = (edges[edges.len() - 1], cut.last().map_or(0, |last| last.2));
    if rows != held {
        return Err(invalid(format!(
            "they are {rows} rows, and the file holds {held}"
        )));
    }
    let files = items(&data["files"]);
    let file = |at: usize| {
        format!(
            "{} of {}",
            files[at]["path"].as_str().unwrap_or("?"),
            files[at]["sample"].as_str().unwrap_or("?")
        )
    };
    if read.len() != files.len() {
        return Err(invalid(format!("the entries read are of {} files, and the file lists {}: give the entries of each of its files, in order", read.len(), files.len())));
    }
    if let Some(at) =
        (0..files.len()).find(|at| files[*at]["rows"].as_u64() != Some(read[*at].len() as u64))
    {
        return Err(invalid(format!("{} entries of {} were read, and the file lists {} rows of it: give the entries of each of its files, in order", read[at].len(), file(at), files[at]["rows"])));
    }
    let sha256 = column::sample_sha256(&edges, &cut)?;
    if data["sample"]["sha256"].as_str() != Some(sha256.as_str()) {
        return Err(invalid(format!(
            "their sample array's sha256 is {sha256}, and the file's data.sample.sha256 is {}",
            data["sample"]["sha256"]
        )));
    }
    let entry = column::Ready::of(entry, "entry")?;
    let pieces = entry.pieces().ok_or_else(|| {
        invalid(
            "the entries are copied from a file, and they are given as values or spooled pieces",
        )
    })?;
    if pieces.kind() != "i8" || pieces.listed() {
        return Err(invalid(format!(
            "their entries are {} values{}, and an entry is one i8",
            pieces.kind(),
            if pieces.listed() { " in lists" } else { "" }
        )));
    }
    // Map a global row index back to the index of the file in `data.files` that owns it.
    let of = |row: usize| {
        let mut end = 0;
        (0..files.len()).find(|at| {
            end += read[*at].len();
            row < end
        })
    };
    match column::entries_differ(pieces, read)? {
        None => Ok(()),
        Some((row, Some(entry), Some(was))) => Err(invalid(format!(
            "row {row}'s entry is {entry}, and the file's is {was} (a row of {})",
            of(row).map_or("?".into(), file)
        ))),
        Some((row, Some(_), None)) => Err(invalid(format!(
            "they hold more entries than the file's {row}"
        ))),
        Some((row, None, _)) => Err(invalid(format!(
            "they hold {row} entries, fewer than the file's {rows}"
        ))),
    }
}

/// Recomputes `data.sha256` from the array records in `data` (docs/FORMAT.md §8).
pub fn data_sealed(data: &mut Value) -> Result<()> {
    let checksum = data_checksum(data).map_err(|place| {
        invalid(format!(
            "a bug: the array record {place} has no sha256; please report it"
        ))
    })?;
    data["sha256"] = checksum.into();
    Ok(())
}

/// In-progress `.rvr` file whose arrays have been written; removed on drop unless completed via `write_laid`.
#[derive(Debug)]
pub struct Laid {
    path: std::path::PathBuf,
    file: std::sync::Arc<std::fs::File>,
    end: u64,
    finished: bool,
}

impl Drop for Laid {
    fn drop(&mut self) {
        if !self.finished {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

impl Laid {
    /// Evaluates `derived` expressions against the arrays already written and returns their header records.
    pub fn derived(&self, header: &Value, derived: &[(String, String)]) -> Result<Vec<Value>> {
        let file =
            crate::rvr::Reader::laid(&self.path, self.file.clone(), self.end, header.clone())?;
        crate::rvr::derived::records(&file, derived, &[])
    }
}

/// Computes flat column summary statistics (`lim`, `nice`, and optional `vals`) from little-endian bytes.
pub fn measured(kind: &str, bytes: &[u8]) -> Result<Map<String, Value>> {
    let width = crate::numeric::width(kind)?;
    if !bytes.len().is_multiple_of(width) {
        return Err(invalid(format!(
            "{} bytes are not whole {kind} values of {width} bytes each: give every value's bytes",
            bytes.len()
        )));
    }
    let mut seen = facts::Facts::new(kind);
    seen.add(bytes)?;
    Ok(seen.finish())
}

/// Computes the SHA-256 of concatenated array `sha256` hex strings in record order, or returns the missing record path.
pub(crate) fn data_checksum(data: &Value) -> std::result::Result<String, String> {
    let mut all = String::new();
    for (record, place, _) in crate::rvr::arrays::records(data) {
        all.push_str(
            record
                .get("sha256")
                .and_then(Value::as_str)
                .ok_or_else(|| place.to_string())?,
        );
    }
    Ok(digest(all.as_bytes()))
}

/// Builds `data.sample_cols` entries from per-sample metadata in `files`, skipping reserved and `taken` names.
pub fn sample_cols(samples: &[&str], files: &Value, taken: &[&str]) -> Result<Vec<Value>> {
    let metadata: Vec<Option<&Map<String, Value>>> = samples
        .iter()
        .map(|name| files.get(name)?.get("metadata")?.as_object())
        .collect();
    let mut seen: HashSet<&str> = taken.iter().copied().chain(RESERVED).collect();
    let mut cols = Vec::new();
    for key in metadata
        .iter()
        .flatten()
        .flat_map(|metadata| metadata.keys())
    {
        if !seen.insert(key) {
            continue;
        }
        let values: Vec<&Value> = metadata
            .iter()
            .map(|metadata| metadata.and_then(|m| m.get(key)).unwrap_or(&Value::Null))
            .collect();
        if let Some(kind) = kind_of(&values) {
            let sha256 = value_checksum(kind, &values, key)?;
            cols.push(json!({"name": key, "kind": kind, "values": values, "sha256": sha256}));
        }
    }
    Ok(cols)
}

/// Computes the SHA-256 hex digest of UTF-8 text (used for `made.recipe`, `made.samples`, and `made.lock`).
pub fn text_checksum(text: &str) -> String {
    digest(text.as_bytes())
}

/// Computes the SHA-256 hex digest of canonical JSON for `made`, excluding its own `sha256` field.
pub fn made_checksum(made: &Value) -> Result<String> {
    let text = match made.as_object() {
        Some(made) => canonical_object(made.iter().filter(|(key, _)| *key != "sha256"))?,
        None => canonical(made)?,
    };
    Ok(digest(text.as_bytes()))
}

/// Writes a serialized JSON header, its 4-byte little-endian length, and trailing magic to `out` (docs/FORMAT.md §1).
pub(crate) fn tail(mut out: impl Write, header: &Value) -> Result<u64> {
    framing(&mut out, serde_json::to_string(header)?.as_bytes(), FEWER)
}

/// Default remediation advice when a header exceeds the 4-byte length limit (`u32::MAX`).
pub(crate) const FEWER: &str =
    "press fewer samples, files or columns into one file, or give its tool keys less to hold";

/// Writes raw header `text`, its 4-byte little-endian length, and trailing magic to `out`, returning bytes written.
pub(crate) fn framing(mut out: impl Write, text: &[u8], advice: &str) -> Result<u64> {
    let length = length(text.len(), advice)?;
    out.write_all(text)?;
    out.write_all(&length.to_le_bytes())?;
    out.write_all(crate::rvr::MAGIC)?;
    Ok(text.len() as u64 + 12)
}

/// Validates that a header byte length fits in `u32` (`<= 2^32 - 1`).
pub(crate) fn length(bytes: usize, advice: &str) -> Result<u32> {
    u32::try_from(bytes).map_err(|_| invalid(format!("the header would be {} bytes, more than the 4,294,967,295 (2^32 − 1) its length's four bytes hold (docs/FORMAT.md §1): {advice}", crate::rvr::grouped(bytes as u64))))
}

/// Finalizes a `Laid` file by writing `header`, its length, and trailing magic, then truncating to exact size.
pub fn write_laid(header: &Value, mut laid: Laid) -> Result<()> {
    let path = laid.path.clone();
    let mut out = std::io::BufWriter::new(&*laid.file);
    std::io::Seek::seek(&mut out, std::io::SeekFrom::Start(8 + laid.end))
        .map_err(|e| crate::about(&path, e.into()))?;
    let tail = tail(&mut out, header).map_err(|e| crate::about(&path, e))?;
    let file = out
        .into_inner()
        .map_err(|e| crate::about(&path, e.into_error().into()))?;
    file.set_len(8 + laid.end + tail)
        .map_err(|e| crate::about(&path, e.into()))?;
    laid.finished = true;
    Ok(())
}

/// Copies all arrays verbatim from `from` into `to` and appends a replacement `header`.
pub fn rewrite(from: impl AsRef<Path>, to: impl AsRef<Path>, header: &Value) -> Result<()> {
    use crate::about;
    let (from, to) = (from.as_ref(), to.as_ref());
    if same_file(from, to) {
        return Err(invalid(format!(
            "{} cannot be overwritten in place: write to another path, then move it into place",
            from.display()
        )));
    }
    crate::change::restored(from)?;
    let (source, _, start) = crate::rvr::framed(from).map_err(|e| about(from, e))?;
    let mut out =
        std::io::BufWriter::new(std::fs::File::create(to).map_err(|e| about(to, e.into()))?);
    copied(&source, 0, start as u64, from, &mut out, to)?;
    tail(&mut out, header).map_err(|e| about(to, e))?;
    out.flush().map_err(|e| about(to, e.into()))
}

/// Returns whether two paths refer to the same underlying file (by `(dev, ino)` on Unix, else canonical path).
pub fn same_file(a: impl AsRef<Path>, b: impl AsRef<Path>) -> bool {
    let (a, b) = (a.as_ref(), b.as_ref());
    if cfg!(unix) {
        matches!((std::fs::metadata(a), std::fs::metadata(b)), (Ok(a), Ok(b)) if crate::change::ids(&a) == crate::change::ids(&b))
    } else {
        matches!((std::fs::canonicalize(a), std::fs::canonicalize(b)), (Ok(a), Ok(b)) if a == b)
    }
}

/// Copies `length` bytes from `source` at offset `at` into `out` in 1 MiB chunks, attributing read/write errors to `from`/`to`.
pub(crate) fn copied(
    source: &std::fs::File,
    at: u64,
    length: u64,
    from: &Path,
    mut out: impl Write,
    to: &Path,
) -> Result<()> {
    let mut buffer = vec![0; length.min(1 << 20) as usize];
    let mut done = 0;
    while done < length {
        let piece = &mut buffer[..(length - done).min(1 << 20) as usize];
        read_at(source, piece, at + done).map_err(|e| crate::about(from, e.into()))?;
        out.write_all(piece)
            .map_err(|e| crate::about(to, e.into()))?;
        done += piece.len() as u64;
    }
    Ok(())
}

/// Strips column arrays from `locked`, preserving its header verbatim, and returns bytes reclaimed.
// Stages a header-only `FILE.empty-PID-N` beside the target and atomically renames it into place (docs/FORMAT.md §1).
pub fn empty(locked: crate::change::Locked) -> Result<u64> {
    let path = locked.path().to_path_buf();
    let (_, start, tail) = locked.tail().map_err(|e| crate::about(&path, e))?;
    let (staged, file) = crate::change::staged(&locked, ".empty")?;
    let written = (|| -> Result<()> {
        let mut out = std::io::BufWriter::new(file);
        out.write_all(crate::rvr::MAGIC)?;
        out.write_all(&tail)?;
        out.into_inner().map_err(|e| e.into_error())?.sync_all()?;
        locked.replace(&staged)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&staged);
    }
    written.map_err(|e| crate::about(&path, e))?;
    Ok(start - 8)
}

/// Optionally applies `permissions` to `staged` and atomically renames it over `target`.
pub fn moved_over(
    staged: &Path,
    target: &Path,
    permissions: Option<std::fs::Permissions>,
) -> std::io::Result<()> {
    if let Some(permissions) = permissions {
        std::fs::set_permissions(staged, permissions).map_err(|e| crate::tagged(staged, e))?;
    }
    std::fs::rename(staged, target).map_err(|e| crate::tagged(target, e))
}

/// Appends `suffix` directly to `path`'s filename (preserving directory components).
pub fn beside(path: &Path, suffix: &str) -> std::path::PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

/// Restores column arrays into `to` for an emptied file `shell` by copying matching arrays from `from`.
// Verifies every array's `sha256` and `size` match before writing arrays in `shell`'s recorded offset order.
pub fn refilled(
    shell: &crate::change::Locked,
    from: impl AsRef<Path>,
    to: impl AsRef<Path>,
) -> Result<()> {
    use crate::about;
    let (from, to) = (from.as_ref(), to.as_ref());
    let (locked, shell) = (shell, shell.path());
    if same_file(from, shell) {
        return Err(invalid(format!(
            "{} is {} itself: refill it from another file, a press of its own study",
            from.display(),
            shell.display()
        )));
    }
    if same_file(shell, to) || same_file(from, to) {
        return Err(invalid(format!(
            "{} cannot overwrite an input file: write to a temporary path and move it into place",
            to.display()
        )));
    }
    crate::change::restored(from)?;
    // Read through the locked descriptor so no extra descriptor is opened while the lock is held.
    let (_, start, mut text) = locked.tail().map_err(|e| about(shell, e))?;
    if start != 8 {
        return Err(about(
            shell,
            invalid(
                "file already contains column arrays: `rvr refill` only works on a file emptied by `rvr empty`",
            ),
        ));
    }
    text.truncate(text.len() - 12);
    // Open `from` once and validate both headers.
    let (source, _, from_text, _) = crate::rvr::head(from).map_err(|e| about(from, e))?;
    let header =
        |text: &[u8], path: &Path| crate::rvr::checked_header(text).map_err(|e| about(path, e));
    let (was, now) = (header(&text, shell)?, header(&from_text, from)?);
    let (records, from_records) = (
        crate::rvr::arrays::records(&was["data"]),
        crate::rvr::arrays::records(&now["data"]),
    );
    if records.len() != from_records.len() {
        return Err(invalid(format!(
            "{} holds other arrays than {} records: refill it from a press of its own study",
            from.display(),
            shell.display()
        )));
    }
    for ((shell_record, place, _), (record, _, _)) in records.iter().zip(&from_records) {
        if record["sha256"] != shell_record["sha256"] || record["size"] != shell_record["size"] {
            return Err(invalid(format!("{} does not hold the arrays {} records ({place} differs): refill it from a press of its own study", from.display(), shell.display())));
        }
    }
    // Pair each array's target offset in `shell` with its source span in `from`, then sort by target offset.
    let ((_, laid), (_, lying)) = (
        crate::rvr::spans(&was).map_err(|e| about(shell, e))?,
        crate::rvr::spans(&now).map_err(|e| about(from, e))?,
    );
    let mut spans: Vec<(u64, u64, u64)> = laid
        .iter()
        .zip(&lying)
        .map(|(&(shell_at, _), &(at, size))| (shell_at, at, size))
        .collect();
    spans.sort_unstable();
    let written = |e: std::io::Error| about(to, e.into());
    let mut out = std::io::BufWriter::new(std::fs::File::create(to).map_err(written)?);
    out.write_all(crate::rvr::MAGIC).map_err(written)?;
    // Skip duplicate entries for shared jagged offsets arrays so each span is written once.
    let mut end = 0;
    for (shell_at, at, size) in spans {
        if shell_at < end {
            continue;
        }
        copied(&source, 8 + at, size, from, &mut out, to)?;
        end = shell_at + size;
    }
    framing(&mut out, &text, FEWER).map_err(|e| about(to, e))?;
    out.flush().map_err(written)
}

/// Validates that `chunk_rows` is within `rvr_recipe::CHUNK_BOUNDS` (1,024..=16,777,216).
pub(crate) fn bounded(chunk_rows: usize) -> Result<()> {
    let (fewest, most) = rvr_recipe::CHUNK_BOUNDS;
    if (fewest..=most).contains(&chunk_rows) {
        Ok(())
    } else {
        Err(invalid(format!("chunk_rows is {chunk_rows}, and a chunk holds from 1,024 to 16,777,216 rows (docs/FORMAT.md §3): give the recipe's chunk_rows within them, or leave it out")))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn measured_gives_a_columns_facts_and_refuses_part_of_a_value() {
        let bytes: Vec<u8> = [3_i32, 1, 3].iter().flat_map(|v| v.to_le_bytes()).collect();
        let facts = super::measured("i4", &bytes).unwrap();
        assert_eq!(
            (&facts["lim"], &facts["vals"]),
            (&serde_json::json!([1, 3]), &serde_json::json!([1, 3]))
        );
        assert!(super::measured("i4", &bytes[..3])
            .unwrap_err()
            .to_string()
            .contains("whole i4 values"));
        assert!(super::measured("no kind", &bytes).is_err());
    }

    /// A writer that fails every write.
    struct Full;

    impl std::io::Write for Full {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::from(std::io::ErrorKind::StorageFull))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    // FORMAT 1; SPEC 8.11, 8.12
    #[test]
    #[cfg(target_pointer_width = "64")]
    fn a_header_of_two_to_the_32_bytes_is_refused_and_one_byte_fewer_is_framed() {
        assert_eq!(
            super::length((1 << 32) - 1, super::FEWER).unwrap(),
            u32::MAX
        );
        let said = super::length(1 << 32, super::FEWER)
            .unwrap_err()
            .to_string();
        assert_eq!(said, "the header would be 4,294,967,296 bytes, more than the 4,294,967,295 (2^32 − 1) its length's four bytes hold (docs/FORMAT.md §1): press fewer samples, files or columns into one file, or give its tool keys less to hold");
    }

    // SPEC 1.5
    #[test]
    fn a_failed_copy_names_the_file_it_read_or_the_file_it_wrote() {
        let (from, to) = (
            std::path::Path::new("from.rvr"),
            std::path::Path::new("to.rvr"),
        );
        let path =
            std::env::temp_dir().join(format!("rowver-unit-{}-copied.rvr", std::process::id()));
        std::fs::write(&path, vec![7; 3 << 20]).unwrap();
        let source = std::fs::File::open(&path).unwrap();
        // Read past its end (the file cut short as it was read), then written where there is no room.
        let said = crate::plain(
            from,
            &super::copied(&source, 1 << 20, 3 << 20, from, Vec::new(), to).unwrap_err(),
        );
        assert!(said.starts_with("from.rvr ended unexpectedly"), "{said}");
        // A source that cannot be read (opened only to be written) is the file read.
        let unreadable = std::fs::File::options().write(true).open(&path).unwrap();
        let said = crate::plain(
            to,
            &super::copied(&unreadable, 0, 3 << 20, from, Vec::new(), to).unwrap_err(),
        );
        assert!(
            said.starts_with("from.rvr") && !said.contains("to.rvr"),
            "{said}"
        );
        let said = crate::plain(
            from,
            &super::copied(&source, 0, 3 << 20, from, Full, to).unwrap_err(),
        );
        assert!(
            said.starts_with("to.rvr") && !said.contains("from.rvr"),
            "{said}"
        );
        // Copied whole, a mebibyte at a time and the rest.
        let mut out = Vec::new();
        super::copied(&source, 5, (3 << 20) - 5, from, &mut out, to).unwrap();
        assert_eq!(out, vec![7; (3 << 20) - 5]);
        std::fs::remove_file(&path).unwrap();
    }

    // SPEC 1.5, 8.12
    #[test]
    fn a_column_added_that_cannot_be_written_is_told_against_the_file_written() {
        let fixture = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/conformance/rvr/valid/fixture.rvr"
        ))
        .unwrap();
        let length = u32::from_le_bytes(
            fixture[fixture.len() - 12..fixture.len() - 8]
                .try_into()
                .unwrap(),
        ) as usize;
        let header: serde_json::Value =
            serde_json::from_slice(&fixture[fixture.len() - 12 - length..fixture.len() - 12])
                .unwrap();
        let path =
            std::env::temp_dir().join(format!("rowver-unit-{}-added.rvr", std::process::id()));
        std::fs::write(&path, &fixture).unwrap();
        // Opened only to be read, the file refuses the arrays written to it.
        let file = std::sync::Arc::new(std::fs::File::open(&path).unwrap());
        let column = vec![(
            "more".to_owned(),
            super::Source::Values(super::Values::Flat(super::array(&[1_u8; 5]))),
        )];
        let refused = super::added(
            Some(file),
            (fixture.len() - 20 - length) as u64,
            &header["data"],
            column,
            1,
            &path,
        )
        .unwrap_err();
        assert!(
            matches!(&refused, crate::Error::File(at, _) if *at == path),
            "{refused:?}"
        );
        std::fs::remove_file(&path).unwrap();
    }
}
