use super::{checksum, count, exactly, MEND};
use crate::numeric::width;
use crate::{invalid, Result};
use serde_json::Value;

/// Diagnostic location of an array record in the header, formatted only on error.
pub(crate) enum Place<'a> {
    Named(&'static str),
    /// Column by name or index, plus `"offsets"` or `"content"` for jagged columns.
    Column(Option<&'a str>, usize, Option<&'static str>),
}

impl std::fmt::Display for Place<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Place::Named(name) => f.write_str(name),
            Place::Column(name, index, part) => {
                match name {
                    Some(name) => write!(f, "data.cols[{name:?}]")?,
                    None => write!(f, "data.cols[{index}]")?,
                }
                part.map_or(Ok(()), |part| write!(f, ".{part}"))
            }
        }
    }
}

/// Lists all array records in `data` in record order (`sample`, `entry`, then each column's arrays)
/// along with their diagnostic location and scalar value type.
pub(crate) fn records(data: &Value) -> Vec<(&Value, Place<'_>, &str)> {
    let mut out = vec![
        (&data["sample"], Place::Named("data.sample"), "i4"),
        (&data["entry"], Place::Named("data.entry"), "i8"),
    ];
    for (index, column) in super::items(&data["cols"]).iter().enumerate() {
        let name = column["name"].as_str();
        if column["kind"] == "jagged" {
            let content = column["content"]["kind"].as_str().unwrap_or("u1");
            out.extend([
                (
                    &column["offsets"],
                    Place::Column(name, index, Some("offsets")),
                    "i8",
                ),
                (
                    &column["content"],
                    Place::Column(name, index, Some("content")),
                    content,
                ),
            ]);
        } else {
            out.push((
                column,
                Place::Column(name, index, None),
                column["kind"].as_str().unwrap_or("u1"),
            ));
        }
    }
    out
}

/// Verifies that array byte spans partition `[0, end)` without gaps or overlaps (deduplicating
/// shared jagged offsets arrays) and meet minimum chunk-table/frame sizes (docs/FORMAT.md §7, §12).
pub(super) fn layout(data: &Value) -> Result<u64> {
    exactly(
        &data["sample"],
        "data.sample",
        &["at", "size", "sha256"],
        &[],
    )?;
    exactly(
        &data["entry"],
        "data.entry",
        &["at", "size", "sha256", "by_sample"],
        &[],
    )?;
    let chunks = crate::chunks::count(data).ok_or_else(|| {
        invalid(format!(
            "data.samples' rows add up past what a count holds (2^64): {MEND}"
        ))
    })?;
    let mut placed = Vec::new();
    // Track seen offsets spans so jagged columns sharing one offsets array count its bytes once (§7).
    let mut offsets: std::collections::HashMap<(u64, u64), &Value> =
        std::collections::HashMap::new();
    let mut alike: std::collections::HashMap<&str, (u64, String)> =
        std::collections::HashMap::new();
    for (record, place, kind) in records(data) {
        let listed = matches!(place, Place::Column(_, _, Some("offsets")));
        let place = place.to_string();
        checksum(record, &place)?;
        let (at, size) = (
            count(record, &place, "at")? as u64,
            count(record, &place, "size")? as u64,
        );
        let w = width(kind).unwrap_or(1) as u64;
        let least = chunks.saturating_mul(8 * w + 32 + w * crate::chunks::FRAME as u64);
        if chunks == 0 && size != 0 {
            return Err(invalid(format!("{place}.size is {size}, and an array of no chunks (a file of no rows) holds no bytes: size 0 (docs/FORMAT.md §7): {MEND}")));
        }
        if size < least {
            return Err(invalid(format!("{place}.size is {size}, and its {chunks} chunks take at least {least} bytes: a chunk table of {} bytes, and a frame of 13 bytes or more a lane per chunk (docs/FORMAT.md §7): {MEND}", chunks.saturating_mul(8 * w + 32))));
        }
        // Identical offsets arrays shared across jagged columns occupy a single span on disk.
        if listed && size > 0 {
            // Two offsets arrays with the same SHA-256 must point to the same byte offset (§4).
            let (first, column) = alike
                .entry(record["sha256"].as_str().unwrap_or_default())
                .or_insert_with(|| (at, place.clone()));
            if *first != at {
                return Err(invalid(format!("{place} holds the offsets {column} holds (their sha256 is one) as an array of its own at {at}: list columns of the same lists share one offsets array, recorded alike by each (docs/FORMAT.md §4): {MEND}")));
            }
            match offsets.get(&(at, size)) {
                Some(first) if *first == record => continue,
                Some(_) => {}
                None => drop(offsets.insert((at, size), record)),
            }
        }
        placed.push((at, size, place));
    }
    // Sort by file offset and verify arrays are contiguous from 0 with no gaps or overlaps.
    placed.sort_by_key(|(at, _, _)| *at);
    let mut end = 0_u64;
    for (at, size, place) in placed {
        if at != end {
            return Err(invalid(format!("{place}.at is {at}, but the arrays before it end at {end}: the arrays fill the bytes from 8 to the header with no gap and no overlap, in any order (docs/FORMAT.md §7): {MEND}")));
        }
        end = end
            .checked_add(size)
            .ok_or_else(|| invalid(format!("{place}: the arrays end past 2^64 bytes: {MEND}")))?;
    }
    Ok(end)
}

/// Checks that the layout end matches the file's array section length (unless the file is emptied).
pub(super) fn fill(end: u64, length: usize) -> Result<()> {
    if length != 0 && end != length as u64 {
        return Err(invalid(format!("array records end at byte {end} after byte 8, whereas the file has {length} bytes before the header (docs/FORMAT.md §1, §7): the file is truncated or corrupt; re-copy or re-press it")));
    }
    Ok(())
}

/// Returns the maximum `at + size` across all array records in `data`, or `None` on overflow.
pub(crate) fn end(data: &Value) -> Option<u64> {
    records(data).iter().try_fold(0_u64, |end, (record, _, _)| {
        Some(
            end.max(
                record["at"]
                    .as_u64()
                    .unwrap_or(0)
                    .checked_add(record["size"].as_u64().unwrap_or(0))?,
            ),
        )
    })
}
