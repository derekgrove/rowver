//! Reading and validation of `.rvr` files: header checks on open, and full file verification.

use crate::write::data_checksum;
use crate::{invalid, Error, Result, VERSION};
use serde::Serialize;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::path::Path;

pub(crate) mod arrays;
mod columns;
pub mod derived;
pub(crate) mod facts;
mod identity;
mod reader;
pub(crate) mod samples;
mod snapshot;
mod texts;

pub use crate::numeric::{push_shown, width};
pub use identity::chosen_in_holes;
pub use reader::{Held, Reader};
pub use snapshot::{study_name, toolchain};
pub use texts::{derived_kinds, kinds};

/// Leading and trailing 8-byte magic sequence for `.rvr` files.
pub const MAGIC: &[u8; 8] = b"\x89RVR\r\n\x1a\n";

/// Allowed hole kind strings in file metadata (docs/FORMAT.md §6.2).
pub const HOLE_KINDS: [&str; 5] = ["unreachable", "damaged", "gone", "changed", "refused"];

/// Standard remediation hint for format validation failures.
pub(crate) const MEND: &str =
    "re-press the study with rvr press so the file conforms to docs/FORMAT.md";

/// Standard remediation hint for `[derived]` validation failures.
pub(crate) const DERIVED_MEND: &str =
    "Fix [derived] in the study's recipe.toml and re-press the study.";

/// Entry range `[first, last)` in a source tree that was selected during pressing but unreadable.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Hole {
    /// Sample name containing the file.
    pub sample: String,
    /// Source file path as recorded in `data.files`.
    pub file: String,
    /// Inclusive starting entry index of the hole.
    pub first: u64,
    /// Exclusive ending entry index of the hole.
    pub last: u64,
    /// Failure category (one of `HOLE_KINDS`).
    pub kind: String,
    /// Human-readable error message from the failed read.
    pub why: String,
}

/// Returns whether a source file with `chosen` selected entries (`in_holes` lost) was actually
/// read and therefore contributes `[totals]` (docs/FORMAT.md §6).
pub fn read_file(chosen: u64, in_holes: u64, random: bool) -> bool {
    // Non-random modes still open zero-entry files; random sampling skips files with zero chosen entries.
    chosen > in_holes || (chosen == 0 && !random)
}

/// Collects all holes recorded in a validated header, ordered by `data.files` then entry range.
pub fn holes(header: &Value) -> Vec<Hole> {
    let files = header["data"]["files"].as_array().into_iter().flatten();
    files
        .flat_map(|file| {
            let (sample, at) = (
                file["sample"].as_str().unwrap_or(""),
                file["path"].as_str().unwrap_or(""),
            );
            let record = &header["made"]["files"][sample]["files"][at];
            record["holes"]
                .as_array()
                .into_iter()
                .flatten()
                .map(move |hole| Hole {
                    sample: sample.into(),
                    file: at.into(),
                    first: whole_count(&hole["entries"][0]).unwrap_or(0),
                    last: whole_count(&hole["entries"][1]).unwrap_or(0),
                    kind: hole["kind"].as_str().unwrap_or("").into(),
                    why: hole["why"].as_str().unwrap_or("").into(),
                })
        })
        .collect()
}

/// Summary returned by full file validation (`validate_file`).
#[derive(Debug, Clone, Serialize)]
pub struct Validated {
    /// Total row count in the file.
    pub rows: usize,
    /// Number of stored data columns.
    pub columns: usize,
    /// Number of derived columns evaluated and verified (over zero rows if empty).
    pub derived: usize,
    /// True if column arrays have been stripped (header-only file).
    pub empty: bool,
    /// Parsed and validated header JSON.
    pub header: Value,
}

/// Performs full `.rvr` validation (docs/FORMAT.md §12), verifying header, arrays, and derived columns.
pub fn validate_file(path: impl AsRef<Path>) -> Result<Validated> {
    let path = path.as_ref();
    let (file, size, text, seen) = head(path)?;
    let length = size - 20 - text.len();
    let (header, end) = checked(&text)
        .and_then(|(header, end)| arrays::fill(end, length).map(|()| (header, end)))?;
    let empty = length == 0 && end > 0;
    let reads = identity::choices(&header)?;
    let worked = texts::validate(&header, &reads)?;
    // Reuse the validated handle for all array and derived-column reads.
    let file = Reader::of(path, file, seen, header.clone(), 8, length as u64);
    if !empty {
        read_body(&file, &reads, &worked)?;
    }
    let derived = match (listed_derived(&header), empty) {
        (0, _) => 0,
        (_, true) => derived::checked_empty(&file)?,
        (_, false) => derived::checked(&file)?,
    };
    let data = &header["data"];
    Ok(Validated {
        rows: count(data, "data", "rows")?,
        columns: list(data, "data", "cols")?.len(),
        derived,
        empty,
        header,
    })
}

/// Opens `path` for reading, rejecting directories and files currently locked by this process.
pub(crate) fn opened(path: &Path) -> Result<(crate::change::Handle, usize, reader::Stamp)> {
    // Check lock registry before opening so a rejection does not open an extra file descriptor.
    crate::change::unheld_at(path)?;
    let file = crate::change::Handle::new(crate::change::unheld(std::fs::File::open(path)?, path)?);
    if file.metadata()?.is_dir() {
        return Err(std::io::Error::from(std::io::ErrorKind::IsADirectory).into());
    }
    let seen = reader::stamp(&file)?;
    let size = usize::try_from(seen.0).map_err(|_| invalid(crate::change::LONG))?;
    Ok((file, size, seen))
}

/// Returns the number of derived columns listed in a validated header.
fn listed_derived(header: &Value) -> usize {
    items(&header["derived"]["columns"]).len()
}

/// Reads the raw, unchecked JSON header bytes from `path`.
pub fn header_text(path: impl AsRef<Path>) -> Result<Vec<u8>> {
    head(path.as_ref()).map(|(_, _, text, _)| text)
}

/// Opens `path` and consistently reads its raw JSON header bytes along with its initial file stamp.
pub(crate) fn head(path: &Path) -> Result<(crate::change::Handle, usize, Vec<u8>, reader::Stamp)> {
    let (file, size, seen) = opened(path)?;
    let text = headed(path, &file, size, &seen)?;
    Ok((file, size, text, seen))
}

/// Reads the raw header bytes of an open file with concurrent-modification detection via `agreed`.
fn headed(path: &Path, file: &std::fs::File, size: usize, seen: &reader::Stamp) -> Result<Vec<u8>> {
    agreed(path, file, seen, || framed_text(file, size))
}

/// Verifies outer `.rvr` framing and reads the raw JSON header bytes from `file`.
fn framed_text(file: &std::fs::File, size: usize) -> Result<Vec<u8>> {
    let start = frame(file, size)?;
    let mut text = vec![0; size - 12 - start];
    crate::write::read_at(file, &mut text, start as u64)?;
    Ok(text)
}

/// Runs `read` until two consecutive reads agree without any intervening journal or file change
/// (docs/SPEC.md §8.12). Retries at most twice before reporting concurrent modification.
fn agreed<T: PartialEq>(
    path: &Path,
    file: &std::fs::File,
    seen: &reader::Stamp,
    mut read: impl FnMut() -> Result<T>,
) -> Result<T> {
    let mut was = read();
    for _ in 0..2 {
        settled(path, file, seen)?;
        let now = read();
        let same = match (&was, &now) {
            (Ok(was), Ok(now)) => was == now,
            (Err(was), Err(now)) => was.to_string() == now.to_string(),
            _ => false,
        };
        if same {
            return now;
        }
        was = now;
    }
    Err(reader::changed(path))
}

/// Opens `path` and returns its handle, byte length, and validated header start offset.
pub(crate) fn framed(path: &Path) -> Result<(crate::change::Handle, usize, usize)> {
    let (file, size, seen) = opened(path)?;
    let start = agreed(path, &file, &seen, || frame(&file, size))?;
    Ok((file, size, start))
}

/// Error when a reader encounters a file actively locked by a writer.
fn busy(path: &Path) -> crate::Error {
    invalid(format!(
        "{} is locked by another writer: wait for it to finish, then reopen it",
        path.display()
    ))
}

/// Verifies `path` was not modified concurrently and has no active or leftover rollback journal.
fn settled(path: &Path, file: &std::fs::File, seen: &reader::Stamp) -> Result<()> {
    let journal = crate::change::journal(&crate::change::resolved(path));
    if journal.exists() {
        // A writer holding the file lock is updating it now; otherwise a prior update crashed.
        return Err(match file.try_lock_shared() {
            Err(std::fs::TryLockError::WouldBlock) => busy(path),
            _ => invalid(format!(
                "{}: an incomplete update left {} behind: run any rvr command on the file to roll it back",
                path.display(),
                journal.display()
            )),
        });
    }
    if reader::stamp(file).ok().as_ref() == Some(seen) {
        Ok(())
    } else {
        Err(reader::changed(path))
    }
}

/// Check the outer framing of `file` (`size` bytes, docs/FORMAT.md §1) and return the header start offset.
pub(crate) fn frame(file: &std::fs::File, size: usize) -> Result<usize> {
    if size < 20 {
        return Err(invalid(format!(
            "not an .rvr file: expected at least 20 bytes, got {size}"
        )));
    }
    let (mut first, mut last) = ([0; 8], [0; 12]);
    crate::write::read_at(file, &mut first, 0)?;
    crate::write::read_at(file, &mut last, size as u64 - 12)?;
    if &first != MAGIC {
        return Err(invalid(NOT_RVR));
    }
    if &last[4..] != MAGIC {
        return Err(invalid(CUT_SHORT));
    }
    let length = u32::from_le_bytes([last[0], last[1], last[2], last[3]]) as usize;
    match (size - 20).checked_sub(length) {
        Some(arrays) => Ok(8 + arrays),
        None => Err(invalid(format!(
            "header length ({length} bytes) exceeds available file size: the file is truncated; re-copy or re-press it"
        ))),
    }
}

/// Message when a file lacks the trailing `.rvr` magic bytes.
pub(crate) const CUT_SHORT: &str = "missing trailing .rvr magic bytes: the file or an in-place update was truncated (run any rvr command on it to recover a partial update, or re-copy/re-press it)";

/// Message when a reader tries to read column data from an emptied `.rvr` file.
const EMPTY: &str = "file is empty (column arrays stripped by rvr empty): run rvr refill to restore them from the study";

/// Message when a file lacks the leading `.rvr` magic bytes.
const NOT_RVR: &str = "not an .rvr file (missing leading .rvr magic bytes)";

/// Validates that `header["rowver"]` equals `VERSION`.
fn version(header: &Value) -> Result<()> {
    match header.get("rowver").and_then(Value::as_u64) {
        Some(VERSION) => Ok(()),
        Some(other) => Err(invalid(format!(
            "This file is rowver {other}; this reader reads rowver {VERSION} only. Press its study again with rvr press."
        ))),
        None => Err(invalid(format!("rowver must be the whole number {VERSION}, the format version: {MEND}"))),
    }
}

/// Format-reserved top-level header keys; all other top-level keys are tool keys.
pub(crate) const TOP: [&str; 5] = ["rowver", "data", "made", "derived", "signature"];

/// Formats an integer with ASCII comma thousands separators (e.g. `50,000`).
pub fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Formats a half-open entry range `[first, last)` for user output (`entry 7` or `entries 50,000 to 99,999`).
pub fn span(first: u64, last: u64) -> String {
    match last.saturating_sub(first) {
        1 => format!("entry {}", grouped(first)),
        _ => format!(
            "entries {} to {}",
            grouped(first),
            grouped(last.saturating_sub(1))
        ),
    }
}

/// Scans raw header JSON bytes for top-level tool keys and returns their names and value byte ranges (docs/FORMAT.md §11).
pub fn tool_texts(text: &[u8]) -> Result<Vec<(String, std::ops::Range<usize>)>> {
    let members = crate::json::members(text).ok_or_else(|| invalid("header is not a JSON object (docs/FORMAT.md §1): the file is corrupt; re-copy or re-press it"))?;
    let named = members
        .into_iter()
        .map(|m| (crate::json::name(&text[m.name]), m.value));
    Ok(named
        .filter(|(name, _)| !TOP.contains(&name.as_str()))
        .collect())
}

/// Iterates over the top-level tool key names in `header` in header order (docs/FORMAT.md §11).
pub fn tool_names(header: &Value) -> impl Iterator<Item = &str> {
    header
        .as_object()
        .into_iter()
        .flatten()
        .map(|(key, _)| key.as_str())
        .filter(|key| !TOP.contains(key))
}

/// Clones all top-level tool keys from `header` into a map (docs/FORMAT.md §11).
pub fn tool_keys(header: &Value) -> Map<String, Value> {
    tool_names(header)
        .map(|key| (key.to_owned(), header[key].clone()))
        .collect()
}

/// Returns the reserved key if `key` is within Damerau-Levenshtein distance 1 (case-insensitive) of one (docs/FORMAT.md §11).
fn slip(key: &str) -> Option<&'static str> {
    let lower = key.to_lowercase();
    TOP.iter()
        .find(|top| **top != key && rvr_recipe::slips(&lower, top) <= 1)
        .copied()
}

/// Returns whether `name` contains only valid tool key characters (ASCII alphanumeric, `_`, `-`, `.`).
fn tool_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// Validates array layout and checks that arrays fill `length` bytes (or `0` for an empty file).
pub(crate) fn placed(header: &Value, length: usize) -> Result<u64> {
    let end = arrays::layout(&header["data"])?;
    arrays::fill(end, length)?;
    Ok(end)
}

/// Returns the total array end offset and `(at, size)` spans of all arrays in record order.
pub(crate) fn spans(header: &Value) -> Result<(u64, Vec<(u64, u64)>)> {
    let end = arrays::layout(&header["data"])?;
    let spans = arrays::records(&header["data"])
        .iter()
        .map(|(record, _, _)| {
            (
                record["at"].as_u64().unwrap_or(0),
                record["size"].as_u64().unwrap_or(0),
            )
        })
        .collect();
    Ok((end, spans))
}

/// Validates that `key` is a legal tool key name (docs/FORMAT.md §11).
pub fn tool_key(key: &str) -> Result<()> {
    not_own(key)?;
    if let Some(near) = slip(key) {
        return Err(invalid(format!("top-level key {key:?} looks like a typo for reserved key {near:?}, not a valid tool key (docs/FORMAT.md §11): choose a distinct tool key name")));
    }
    if !tool_name(key) {
        return Err(invalid(format!("{key:?} is not a valid tool key name (use ASCII letters, digits, _, -, or .; docs/FORMAT.md §11): rename the tool key")));
    }
    Ok(())
}

/// Rejects `key` if it is one of the format-reserved top-level keys (docs/FORMAT.md §2, §11).
pub(crate) fn not_own(key: &str) -> Result<()> {
    if TOP.contains(&key) {
        Err(invalid(format!("{key:?} is a reserved format key, not a tool key (docs/FORMAT.md §2, §11): choose a distinct tool key name")))
    } else {
        Ok(())
    }
}

/// Strictly parses and validates header JSON per docs/FORMAT.md §12 ("On opening"), excluding file-size array fill.
pub fn checked_header(text: &[u8]) -> Result<Value> {
    checked(text).map(|(header, _)| header)
}

/// Validates a candidate header before writing and returns the byte offset where its arrays end.
pub fn checked_to_write(text: &[u8]) -> Result<u64> {
    checked(text).map(|(_, end)| end).map_err(to_write)
}

/// Rewrites header validation errors for newly constructed headers to point at the writer's input.
pub(crate) fn to_write(e: Error) -> Error {
    match e {
        Error::Breaks { fact, under: Some(key), .. } if !TOP.contains(&key.as_str()) => invalid(format!("new header violates docs/FORMAT.md §1: {fact}, under tool key {key:?}: update that tool key's data to conform to §1")),
        Error::Breaks { fact, .. } => invalid(format!("new header violates docs/FORMAT.md §1: {fact}: update the header data to conform to §1")),
        Error::Tool { fact, key } => invalid(format!("new header rejected: {fact}: update tool key {key:?} per docs/FORMAT.md §11")),
        e => e,
    }
}

/// Strictly parses and validates header JSON, returning `(header, arrays_end)`.
fn checked(text: &[u8]) -> Result<(Value, u64)> {
    let header = crate::json::strict(text)?;
    let end = checks(&header)?;
    Ok((header, end))
}

/// Formats remediation advice for inspecting or dropping an invalid tool key on `path`.
pub(crate) fn dropping(path: Option<&std::path::Path>) -> String {
    let on = crate::in_command(path);
    format!(
        "the writer did not follow the format; inspect or drop the tool key with `rvr tool {on}`"
    )
}

/// Validates a parsed JSON header (`json::strict`) and returns the byte offset where arrays end.
fn checks(header: &Value) -> Result<u64> {
    let root = header
        .as_object()
        .ok_or_else(|| invalid(format!("header must be a JSON object: {MEND}")))?;
    version(header)?;
    for (key, value) in root {
        let tool = |fact: String| Error::Tool {
            fact,
            key: key.clone(),
        };
        match slip(key) {
            // If a misspelled core key were dropped, the file would still lack the required field.
            Some(near) if ["rowver", "data", "made"].contains(&near) && !root.contains_key(near) => return Err(invalid(format!("top-level key {key:?} looks like a typo for required key {near:?}, which is missing (docs/FORMAT.md §2, §11): {MEND}"))),
            Some(near) => return Err(tool(format!("top-level key {key:?} looks like a typo for reserved key {near:?}, not a tool key (docs/FORMAT.md §11)"))),
            None => {}
        }
        if !TOP.contains(&key.as_str()) && !tool_name(key) {
            return Err(tool(format!("top-level key {key:?} is neither a format field nor a valid tool key name (ASCII letters, digits, _, -, .; docs/FORMAT.md §11)")));
        }
        if key != "rowver" && !value.is_object() {
            return Err(if TOP.contains(&key.as_str()) {
                invalid(format!(
                    "{key} must be an object (docs/FORMAT.md §2, §11): {MEND}"
                ))
            } else {
                tool(format!("{key} must be an object (docs/FORMAT.md §2, §11)"))
            });
        }
    }
    let data = object(header, "", "data")?;
    let made = object(header, "", "made")?;
    exactly(
        data,
        "data",
        &[
            "rows",
            "chunk_rows",
            "samples",
            "files",
            "sample",
            "entry",
            "cols",
            "sha256",
            "sample_cols",
        ],
        &[],
    )?;
    let (fewest, most) = rvr_recipe::CHUNK_BOUNDS;
    if !(fewest..=most).contains(&count(data, "data", "chunk_rows")?) {
        return Err(invalid(format!("data.chunk_rows is {}, and a chunk holds from 1,024 to 16,777,216 rows (docs/FORMAT.md §3): {MEND}", data["chunk_rows"])));
    }
    snapshot::validate(made)?;
    identity::records(data, made)?;
    columns::records(data, made)?;
    let end = arrays::layout(data)?;
    samples::columns(data, made)?;
    if let Some(derived) = header.get("derived") {
        derived::validate(derived, data)?;
    }
    if data_checksum(data).map_err(|place| invalid(format!("{place} has no sha256: {MEND}")))?
        != checksum(data, "data")?
    {
        return Err(invalid(format!("data.sha256 is not the SHA-256 of the arrays' sha256s joined in record order (docs/FORMAT.md §8): {MEND}")));
    }
    crate::sign::verify(header)?;
    Ok(end)
}

/// Per-column accumulator used while streaming chunks during full validation.
enum Body {
    /// Recomputed statistics for a flat column.
    Flat(crate::write::facts::Facts),
    /// Stitched chunk lengths for a jagged column's offsets array.
    Lists(reader::Stitched),
}

/// Streams and verifies every array chunk (docs/FORMAT.md §12): chunk tables, sample/entry
/// ordering, jagged offsets, `b1` bounds, canonical NaNs on computed columns, and flat column stats.
fn read_body(file: &Reader, reads: &identity::Reads, worked: &[bool]) -> Result<()> {
    let header = file.header();
    let data = &header["data"];
    let rows = file.chunks()?;
    let per = Reader::rows_of(&rows);
    let more: Vec<usize> = per.iter().map(|n| n + 1).collect();
    let mut check = identity::Rows::new(header, reads)?;
    let row = |key: &str, kind| (&data[key], kind, format!("data.{key}"), (&per[..]).into());
    let mut arrays: Vec<reader::Whole> = vec![row("sample", "i4"), row("entry", "i8")];
    // Map each column to its index in `arrays`; jagged columns sharing an offsets array check it once.
    let mut columns = Vec::new();
    let mut bodies: Vec<(usize, Body)> = Vec::new();
    for (c, record) in list(data, "data", "cols")?.iter().enumerate() {
        let name = text(record, "data.cols", "name")?;
        let place = format!("data.cols[{name:?}]");
        let kind = text(record, &place, "kind")?;
        let array = reader::by_row(&mut arrays, (record, &place, kind), &per, &more);
        if array == bodies.len() + 2 {
            let body = match kind {
                "jagged" => Body::Lists(reader::Stitched::new(false)),
                kind => Body::Flat(crate::write::facts::Facts::new(kind)),
            };
            bodies.push((c, body));
        }
        columns.push((record, place, kind, array));
    }
    file.each_chunks(&arrays, None, &mut |a, k, values, _| match a {
        0 => check.sample(rows[k].0, rows[k].1, &values),
        1 => check.entry(rows[k].1, &values),
        a => match &mut bodies[a - 2] {
            (c, Body::Flat(facts)) => {
                let (_, place, kind, _) = &columns[*c];
                truth(&values, kind, place)?;
                if worked[*c] {
                    quiet(&values, kind, place)?;
                }
                facts.add(&values)
            }
            (_, Body::Lists(stitched)) => stitched.add(&values, &arrays[a].2),
        },
    })?;
    let (mut contents, mut quieted): (Vec<reader::Whole>, Vec<bool>) = (Vec::new(), Vec::new());
    for (c, (record, place, kind, array)) in columns.iter().enumerate() {
        match &bodies[array - 2].1 {
            Body::Flat(facts) => facts::agree(record, &facts.finish(), kind, place)?,
            Body::Lists(stitched) => {
                let content = &record["content"];
                reader::ends(stitched.end, content, place)?;
                contents.push((
                    content,
                    text(content, place, "kind")?,
                    format!("{place}.content"),
                    stitched.members.clone().into(),
                ));
                quieted.push(worked[c]);
            }
        }
    }
    file.each_chunks(&contents, None, &mut |a, _, values, _| {
        let (_, kind, place, _) = &contents[a];
        truth(&values, kind, place)?;
        if quieted[a] {
            quiet(&values, kind, place)
        } else {
            Ok(())
        }
    })
}

/// Rejects any non-canonical NaN bit pattern in a computed floating-point column.
fn quiet(values: &[u8], kind: &str, place: &str) -> Result<()> {
    let Some((w, one)) = crate::numeric::quiet_nan(kind) else {
        return Ok(());
    };
    let other = match w {
        8 => values
            .as_chunks::<8>()
            .0
            .iter()
            .map(|v| u64::from_le_bytes(*v))
            .find(|&b| f64::from_bits(b).is_nan() && b != one),
        _ => values
            .as_chunks::<4>()
            .0
            .iter()
            .map(|v| u64::from(u32::from_le_bytes(*v)))
            .find(|&b| f32::from_bits(b as u32).is_nan() && b != one),
    };
    match other {
        Some(bits) => Err(invalid(format!("{place}: a NaN it holds has the bits {bits:#0width$x}, and a NaN a column works out is {one:#0width$x}, the one quiet NaN (docs/FORMAT.md §4): {MEND}", width = 2 + 2 * w))),
        None => Ok(()),
    }
}

/// Rejects any `b1` byte value other than `0` or `1`.
fn truth(values: &[u8], kind: &str, place: &str) -> Result<()> {
    match crate::numeric::untrue(kind, values) {
        Some(byte) => Err(invalid(format!(
            "{place}: a b1 value is {byte}, and a b1 value is 0 or 1 (docs/FORMAT.md §4): {MEND}"
        ))),
        None => Ok(()),
    }
}

/// Returns required field `key` from object `value` at diagnostic path `place`.
fn field<'a>(value: &'a Value, place: &str, key: &str) -> Result<&'a Value> {
    value.get(key).ok_or_else(|| missing(place, key))
}

/// Builds a missing-field error for `place.key`.
fn missing(place: &str, key: &str) -> Error {
    invalid(format!(
        "{} is missing (docs/FORMAT.md): {MEND}",
        at(place, key)
    ))
}

/// Returns the elements of a JSON array, or an empty slice if `value` is not an array.
#[doc(hidden)]
pub fn items(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

/// Iterates over the `"name"` strings of objects in a JSON array, in order.
#[doc(hidden)]
pub fn names(list: &Value) -> impl Iterator<Item = &str> {
    items(list)
        .iter()
        .filter_map(|record| record["name"].as_str())
}

/// Formats `place.key`, or bare `key` at the top level.
fn at(place: &str, key: &str) -> String {
    match place {
        "" => key.into(),
        _ => format!("{place}.{key}"),
    }
}

/// Returns required JSON object field `key` under `place`.
fn object<'a>(value: &'a Value, place: &str, key: &str) -> Result<&'a Value> {
    let member = field(value, place, key)?;
    if member.is_object() {
        Ok(member)
    } else {
        Err(invalid(format!(
            "{} must be an object: {MEND}",
            at(place, key)
        )))
    }
}

/// Returns required JSON array field `key` under `place`.
fn list<'a>(value: &'a Value, place: &str, key: &str) -> Result<&'a Vec<Value>> {
    field(value, place, key)?
        .as_array()
        .ok_or_else(|| invalid(format!("{} must be a list: {MEND}", at(place, key))))
}

/// Returns required JSON string field `key` under `place`.
fn text<'a>(value: &'a Value, place: &str, key: &str) -> Result<&'a str> {
    field(value, place, key)?
        .as_str()
        .ok_or_else(|| invalid(format!("{} must be text: {MEND}", at(place, key))))
}

/// Returns required non-empty JSON string field `key` under `place`.
fn nonempty<'a>(value: &'a Value, place: &str, key: &str) -> Result<&'a str> {
    match text(value, place, key)? {
        "" => Err(invalid(format!(
            "{} must be nonempty text: {MEND}",
            at(place, key)
        ))),
        held => Ok(held),
    }
}

/// Extracts an integer count in `0..=i64::MAX`, written without decimal point or exponent.
fn whole_count(value: &Value) -> Option<u64> {
    crate::json::natural(value).filter(|n| *n <= i64::MAX as u64)
}

/// Returns required integer count field `key` under `place`.
fn count(value: &Value, place: &str, key: &str) -> Result<usize> {
    whole_count(field(value, place, key)?)
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| invalid(format!("{} must be a whole number from 0 to 2^63 − 1, written without a fraction or an exponent (docs/FORMAT.md §1): {MEND}", at(place, key))))
}

/// Validates and returns the 64-character lowercase hex `sha256` field of `value`.
fn checksum<'a>(value: &'a Value, place: &str) -> Result<&'a str> {
    let hash = text(value, place, "sha256")?;
    if crate::study::hex(hash, 64) {
        Ok(hash)
    } else {
        Err(invalid(format!(
            "{} must be 64 lowercase hexadecimal characters (docs/FORMAT.md §8): {MEND}",
            at(place, "sha256")
        )))
    }
}

/// Validates that JSON object `value` has no unknown keys and contains every non-optional key in `keys`.
fn exactly(value: &Value, place: &str, keys: &[&str], optional: &[&str]) -> Result<()> {
    let held = value
        .as_object()
        .ok_or_else(|| invalid(format!("{place} must be an object: {MEND}")))?;
    if let Some(key) = held.keys().find(|key| !keys.contains(&key.as_str())) {
        return Err(invalid(format!(
            "{place} has a field {key:?}, which the format does not give it ({}): {MEND}",
            keys.join(", ")
        )));
    }
    match keys
        .iter()
        .find(|key| !held.contains_key(**key) && !optional.contains(key))
    {
        Some(key) => Err(missing(place, key)),
        None => Ok(()),
    }
}

/// Hash the unchanged byte representation.
pub(crate) fn digest(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

/// Encode bytes as lowercase hexadecimal.
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    /// What `headed`'s reads of the file at `path` agree on, the file holding `versions[0]` when
    /// opened and each next one written over it after each read, its length and time kept.
    fn read_as_changed(path: &Path, versions: &[&[u8]]) -> crate::Result<Vec<u8>> {
        std::fs::write(path, versions[0]).unwrap();
        let time = std::fs::metadata(path).unwrap().modified().unwrap();
        let (file, size, seen) = super::opened(path).unwrap();
        let mut next = versions[1..].iter();
        super::agreed(path, &file, &seen, || {
            let read = super::framed_text(&file, size);
            if let Some(version) = next.next() {
                std::fs::write(path, version).unwrap();
                std::fs::File::options()
                    .write(true)
                    .open(path)
                    .unwrap()
                    .set_modified(time)
                    .unwrap();
                assert_eq!(
                    super::reader::stamp(&file).unwrap(),
                    seen,
                    "the same length and time"
                );
            }
            read
        })
    }

    // SPEC 1.5, 8.12; FORMAT 12
    #[test]
    fn a_change_of_the_header_alone_its_length_and_time_kept_made_between_two_reads_is_never_taken_for_the_file(
    ) {
        let fixture = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/conformance/rvr/valid/fixture.rvr"
        ))
        .unwrap();
        let path =
            std::env::temp_dir().join(format!("rowver-unit-{}-agreed.rvr", std::process::id()));
        let start = fixture.len()
            - 12
            - u32::from_le_bytes(
                fixture[fixture.len() - 12..fixture.len() - 8]
                    .try_into()
                    .unwrap(),
            ) as usize;
        let header = |bytes: &[u8]| bytes[start..bytes.len() - 12].to_vec();
        let (mut torn, mut cut) = (fixture.clone(), fixture.clone());
        torn[start] = b'x';
        let last = cut.len() - 1;
        cut[last] = b'x';
        // Read alone, each is what it is: the file, or damaged.
        assert_eq!(
            read_as_changed(&path, &[&fixture]).unwrap(),
            header(&fixture)
        );
        assert_eq!(read_as_changed(&path, &[&torn]).unwrap(), header(&torn));
        assert!(read_as_changed(&path, &[&cut])
            .unwrap_err()
            .to_string()
            .contains("missing trailing .rvr magic bytes"));
        // A first read torn, or cut short, by a change made before the second is never the file's.
        assert_eq!(
            read_as_changed(&path, &[&torn, &fixture]).unwrap(),
            header(&fixture)
        );
        assert_eq!(
            read_as_changed(&path, &[&cut, &fixture]).unwrap(),
            header(&fixture)
        );
        assert_eq!(
            read_as_changed(&path, &[&fixture, &torn]).unwrap(),
            header(&torn)
        );
        // A file changed after every read: no two reads in a row agree.
        for versions in [[&fixture[..], &torn, &fixture], [&torn, &fixture, &cut]] {
            let said = crate::plain(&path, &read_as_changed(&path, &versions).unwrap_err());
            assert!(
                said.contains(
                    "ended unexpectedly (truncated or modified while being read): reopen or re-copy the file"
                ),
                "{said}"
            );
        }
        std::fs::remove_file(&path).unwrap();
    }

    // SPEC 8.12; FORMAT 12
    #[test]
    fn a_reader_that_loses_the_race_to_a_writer_is_told_so() {
        let fixture = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/conformance/rvr/valid/fixture.rvr"
        ))
        .unwrap();
        let path =
            std::env::temp_dir().join(format!("rowver-unit-{}-raced.rvr", std::process::id()));
        let journal = crate::change::journal(&path);
        std::fs::write(&path, &fixture).unwrap();
        // A reader opens the file and finds no journal; a writer then locks it, journals it and cuts
        // its tail short before the reader reads its header.
        let (file, size, seen) = super::opened(&path).unwrap();
        let held = std::fs::File::options().write(true).open(&path).unwrap();
        held.lock().unwrap();
        std::fs::write(&journal, b"a journal").unwrap();
        held.set_len(fixture.len() as u64 - 100).unwrap();
        let said = super::headed(&path, &file, size, &seen)
            .unwrap_err()
            .to_string();
        assert!(
            said.contains("is locked by another writer: wait for it to finish, then reopen it"),
            "{said}"
        );
        // The change finished before the reader looked again: the file changed since it was opened.
        std::fs::remove_file(&journal).unwrap();
        drop(held);
        let said = crate::plain(
            &path,
            &super::headed(&path, &file, size, &seen).unwrap_err(),
        );
        assert!(
            said.contains("ended unexpectedly (truncated or modified while being read): reopen or re-copy the file"),
            "{said}"
        );
        std::fs::remove_file(&path).unwrap();
    }
}
