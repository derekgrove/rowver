//! Row-aligned column chunking (`docs/FORMAT.md` §7) and hierarchical SHA-256 digests (§8):
//! every array is partitioned at the same row boundaries, byte-shuffled into per-lane zstd frames,
//! and followed by its trailing chunk table.

use crate::rvr::{hex, items};
use crate::{invalid, Result};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// Minimum valid zstd frame size with a content checksum: 4-byte magic, 1-byte descriptor,
/// 1-byte window/content size, 3-byte empty last block, and 4-byte xxHash32 checksum.
pub(crate) const FRAME: usize = 13;

/// Row bounds for one chunk: `(sample_index, first_row, end_row)`.
pub(crate) type Rows = (usize, usize, usize);

/// Compute prefix sums of row counts (`[0, r0, r0 + r1, ...]`), returning `None` on overflow.
pub(crate) fn edges(rows: impl IntoIterator<Item = u64>) -> Option<Vec<usize>> {
    let mut edges = vec![0_usize];
    for rows in rows {
        let end = edges[edges.len() - 1].checked_add(usize::try_from(rows).ok()?)?;
        edges.push(end);
    }
    Some(edges)
}

/// Partition each sample span in `edges` into chunks of at most `r` rows (empty samples yield no chunks).
pub(crate) fn rows(edges: &[usize], r: usize) -> Vec<Rows> {
    let mut out = Vec::new();
    for (sample, pair) in edges.windows(2).enumerate() {
        let mut at = pair[0];
        while at < pair[1] {
            let to = at.saturating_add(r.max(1)).min(pair[1]);
            out.push((sample, at, to));
            at = to;
        }
    }
    out
}

/// Read `data.chunk_rows`, falling back to the default `CHUNK_ROWS` (65,536) if absent or invalid.
fn chunk_rows(data: &Value) -> usize {
    data["chunk_rows"]
        .as_u64()
        .filter(|r| *r > 0)
        .map_or(rvr_recipe::CHUNK_ROWS, |r| r as usize)
}

/// Compute total chunk count across `data.samples` without allocating, returning `None` on overflow.
pub(crate) fn count(data: &Value) -> Option<u64> {
    let r = chunk_rows(data) as u64;
    items(&data["samples"])
        .iter()
        .try_fold(0_u64, |sum, sample| {
            sum.checked_add(sample["rows"].as_u64().unwrap_or(0).div_ceil(r))
        })
}

/// Build the chunk row layout for `data.samples`, returning an error if row counts overflow `usize`.
pub(crate) fn of(data: &Value) -> Result<Vec<Rows>> {
    let samples = items(&data["samples"]).iter();
    let edges = edges(samples.map(|sample| sample["rows"].as_u64().unwrap_or(0)))
        .ok_or_else(|| invalid("data.samples row counts overflow 2^64: the file is corrupt; re-copy or re-press it"))?;
    Ok(rows(&edges, chunk_rows(data)))
}

/// Byte size of one chunk table entry for `w`-byte elements (`w` 8-byte lane sizes + 32-byte SHA-256).
pub(crate) fn entry(w: usize) -> usize {
    8 * w + 32
}

/// Compute the SHA-256 of concatenated lowercase hex digests (`sha256` or one `by_sample` entry).
pub(crate) fn joined<'a>(sums: impl IntoIterator<Item = &'a [u8; 32]>) -> String {
    let mut hash = Sha256::new();
    for sum in sums {
        hash.update(hex(sum).as_bytes());
    }
    hex(&hash.finalize())
}

/// Compute an array's overall `sha256` and per-sample `by_sample` digests from its per-chunk hashes.
pub(crate) fn sums(chunks: &[Rows], hashes: &[[u8; 32]], samples: usize) -> (String, Vec<String>) {
    let mut by_sample = vec![Sha256::new(); samples];
    for (chunk, hash) in chunks.iter().zip(hashes) {
        if let Some(sample) = by_sample.get_mut(chunk.0) {
            sample.update(hex(hash).as_bytes());
        }
    }
    (
        joined(hashes),
        by_sample
            .into_iter()
            .map(|hash| hex(&hash.finalize()))
            .collect(),
    )
}

/// Byte-shuffle one chunk of `w`-byte values into `w` lanes and compress each lane as a zstd frame.
pub(crate) fn frames(values: &[u8], w: usize) -> Vec<Vec<u8>> {
    let n = values.len() / w;
    let lanes = crate::codec::shuffle(values, w);
    (0..w)
        .map(|lane| crate::codec::pack(&lanes[lane * n..(lane + 1) * n]))
        .collect()
}

/// Parsed trailing chunk table for a `w`-byte-wide column array.
#[derive(Debug)]
pub(crate) struct Table {
    w: usize,
    lanes: Vec<u64>,
    sums: Vec<[u8; 32]>,
    starts: Vec<u64>,
}

impl Table {
    /// Byte range `(start, end)` of chunk `k`'s concatenated lane frames within the array.
    pub fn span(&self, k: usize) -> (u64, u64) {
        (self.starts[k], self.starts[k + 1])
    }

    /// Expected SHA-256 digest of chunk `k`'s uncompressed bytes.
    pub fn sum(&self, k: usize) -> [u8; 32] {
        self.sums[k]
    }

    /// Compressed frame byte sizes for each of chunk `k`'s `w` lanes.
    pub fn sizes(&self, k: usize) -> &[u64] {
        &self.lanes[k * self.w..(k + 1) * self.w]
    }
}

/// Compressed lane frames for one chunk, either separate buffers or already concatenated with sizes.
pub(crate) enum Frames {
    Apart(Vec<Vec<u8>>),
    Together(Vec<u8>, Vec<u64>),
}

/// Build a chunk-table format error for `place`.
fn misfit(place: &str, what: &str) -> crate::Error {
    invalid(format!("{place}: its chunk table {what} (docs/FORMAT.md §7): the file is damaged; copy it again, or press its study again"))
}

/// Parse and validate a trailing chunk table of `chunks` entries for a `size`-byte array of `w`-byte elements.
pub(crate) fn table(
    bytes: &[u8],
    size: u64,
    w: usize,
    chunks: usize,
    place: &str,
) -> Result<Table> {
    if bytes.len() != chunks * entry(w) {
        return Err(misfit(
            place,
            &format!(
                "is {} bytes, and its {chunks} chunks take {}",
                bytes.len(),
                chunks * entry(w)
            ),
        ));
    }
    let mut table = Table {
        w,
        lanes: Vec::with_capacity(chunks * w),
        sums: Vec::with_capacity(chunks),
        starts: Vec::with_capacity(chunks + 1),
    };
    table.starts.push(0);
    for e in bytes.chunks_exact(entry(w)) {
        let lanes = e[..8 * w]
            .chunks_exact(8)
            .map(|b| u64::from_le_bytes(b.try_into().unwrap_or_default()));
        let size = lanes.clone().fold(0_u64, u64::saturating_add);
        table.lanes.extend(lanes);
        table.sums.push(e[8 * w..].try_into().unwrap_or_default());
        table
            .starts
            .push(table.starts[table.starts.len() - 1].saturating_add(size));
    }
    let frames = table.starts[chunks];
    if frames.checked_add(bytes.len() as u64) != Some(size) {
        return Err(misfit(place, &format!("gives its frames {frames} bytes, and with the table's own {} they do not fill the array's {size}", bytes.len())));
    }
    Ok(table)
}

/// Verify that an array record's `sha256` and optional `by_sample` digests match `table`.
pub(crate) fn agree(
    record: &Value,
    table: &Table,
    chunks: &[Rows],
    samples: usize,
    place: &str,
) -> Result<()> {
    let (sha256, by_sample) = sums(chunks, &table.sums, samples);
    if record["sha256"].as_str() != Some(sha256.as_str()) {
        return Err(misfit(place, "does not give the array's sha256 (the SHA-256 of its chunks' SHA-256s joined, docs/FORMAT.md §8)"));
    }
    if let Some(recorded) = record.get("by_sample").and_then(Value::as_array) {
        if let Some(at) = recorded
            .iter()
            .zip(&by_sample)
            .position(|(have, want)| have.as_str() != Some(want.as_str()))
        {
            return Err(misfit(place, &format!("does not give by_sample[{at}] (the SHA-256 of that sample's chunks' SHA-256s joined, docs/FORMAT.md §8)")));
        }
    }
    Ok(())
}

/// Decode chunk `k`'s `n` values from `frames`, unshuffle lanes, and optionally verify its SHA-256 (`check`).
pub(crate) fn decode(
    frames: &[u8],
    table: &Table,
    k: usize,
    n: usize,
    place: &str,
    check: bool,
) -> Result<Vec<u8>> {
    let w = table.w;
    let mut lanes = Vec::with_capacity(w);
    let mut at = 0_usize;
    for size in table.sizes(k) {
        let size = usize::try_from(*size)
            .map_err(|_| misfit(place, "gives a frame more bytes than this computer holds"))?;
        let frame = frames
            .get(at..at.saturating_add(size))
            .ok_or_else(|| misfit(place, "gives its frames more bytes than the array holds"))?;
        lanes.push(crate::codec::unpack(frame, n, place, "its chunk's lane")?);
        at += size;
    }
    let values = match w {
        1 => lanes.pop().unwrap_or_default(),
        _ => crate::codec::merge(&lanes, w, n),
    };
    if check && Sha256::digest(&values)[..] != table.sums[k] {
        return Err(invalid(format!("{place}: chunk data SHA-256 mismatch against chunk table (docs/FORMAT.md §8): the file is corrupt; re-copy or re-press it")));
    }
    Ok(values)
}

/// Estimate decoded byte count for chunks `wanted` (`n(k)` elements in chunk `k`), capped by
/// each chunk's maximum plausible zstd expansion so corrupt headers cannot trigger huge preallocations.
pub(crate) fn decoded(
    table: &Table,
    wanted: std::ops::Range<usize>,
    n: &dyn Fn(usize) -> usize,
) -> usize {
    let most = |k: usize| {
        table
            .sizes(k)
            .iter()
            .map(|lane| crate::codec::most(*lane as usize))
            .min()
            .unwrap_or(0)
    };
    wanted.fold(0_usize, |sum, k| {
        sum.saturating_add(n(k).min(most(k)).saturating_mul(table.w))
    })
}

/// Decode and validate a jagged column's chunk offsets (`rows + 1` non-decreasing `i64`s starting at 0);
/// returns `(offsets, element_count)`.
pub(crate) fn offsets(bytes: &[u8], place: &str) -> Result<(Vec<usize>, usize)> {
    let mut held = Vec::with_capacity(bytes.len() / 8);
    for (at, step) in bytes.chunks_exact(8).enumerate() {
        let offset = i64::from_le_bytes(step.try_into().unwrap_or_default());
        let fits = usize::try_from(offset).ok().filter(|offset| {
            held.last().is_none_or(|last| last <= offset) && (at > 0 || *offset == 0)
        });
        held.push(fits.ok_or_else(|| invalid(format!("{place}: chunk offsets must start at 0 and be non-decreasing (docs/FORMAT.md §4, §7), but found {offset} at index {at}: the file is corrupt; re-copy or re-press it")))?);
    }
    let members = *held.last().unwrap_or(&0);
    Ok((held, members))
}
