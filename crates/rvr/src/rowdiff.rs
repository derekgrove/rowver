//! `rvr diff A B --rows` (SPEC §9.4.1): joins events from two `.rvr` files per sample by identity
//! key and compares shared columns value by value, one column at a time.
//!
//! Memory footprint: key columns (by default 12 bytes/row for file rank + entry), matched `(u32, u32)`
//! row index pairs plus a difference flag per pair, and one active column from each file at a time
//! (derived columns are evaluated chunk-by-chunk from their inputs).

use crate::samples::some;
use rowver::rvr::{derived, grouped as count, items, Held, Reader};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

/// Loaded column paired with its element byte width.
struct Col {
    held: Held,
    w: usize,
}

impl Col {
    fn new(held: Held, path: &str) -> Result<Col, String> {
        let w = rowver::rvr::width(&held.kind).map_err(|e| rowver::plain(path, &e))?;
        Ok(Col { held, w })
    }

    /// Returns the raw little-endian byte slice for row `r` (single element or full list).
    fn value(&self, r: usize) -> &[u8] {
        let (from, to) = match &self.held.offsets {
            Some(offsets) => (offsets[r], offsets[r + 1]),
            None => (r, r + 1),
        };
        &self.held.bytes[from * self.w..to * self.w]
    }

    /// Formats row `r` using the same display rules as `rvr dump --all`.
    fn shown(&self, r: usize) -> String {
        let mut out = String::new();
        crate::dump::push_row(&self.held, r, &mut out);
        out
    }

    /// Formats row `r` as big-endian hex bit patterns (used when two differing values format identically, e.g. non-canonical bool bytes).
    fn bits(&self, r: usize) -> String {
        let hex = |value: &[u8]| {
            let bytes: Vec<u8> = value.iter().rev().copied().collect();
            format!("0x{}", rowver::rvr::hex(&bytes))
        };
        let hex: Vec<String> = self.value(r).chunks(self.w).map(hex).collect();
        match self.held.offsets {
            Some(_) => format!("[{}]", hex.join(", ")),
            None => hex.concat(),
        }
    }
}

/// Per-row join keys for one file: either default `(file_rank, source_entry)` or explicit `--key` columns.
enum Keys {
    Entry { file: Vec<u32>, entry: Vec<i64> },
    Columns(Vec<Col>),
}

impl Keys {
    /// Compares key `r` in `self` against key `s` in `other`.
    fn cmp(&self, r: usize, other: &Keys, s: usize) -> Ordering {
        match (self, other) {
            (Keys::Entry { file, entry }, Keys::Entry { file: f, entry: e }) => {
                (file[r], entry[r]).cmp(&(f[s], e[s]))
            }
            (Keys::Columns(mine), Keys::Columns(theirs)) => mine
                .iter()
                .zip(theirs)
                .map(|(a, b)| a.value(r).cmp(b.value(s)))
                .find(|o| o.is_ne())
                .unwrap_or(Ordering::Equal),
            _ => unreachable!("both files are keyed alike"),
        }
    }

    /// Formats row `r`'s join key for human-readable diff output.
    fn said(&self, r: usize, names: &[String], files: &[Read]) -> String {
        match self {
            Keys::Entry { entry, .. } => {
                let path = files
                    .iter()
                    .find(|file| file.rows.contains(&r))
                    .map_or("?", |file| &file.path);
                format!("entry {} of {path}", entry[r])
            }
            Keys::Columns(columns) => names
                .iter()
                .zip(columns)
                .map(|(n, c)| format!("{n} {}", c.shown(r)))
                .collect::<Vec<_>>()
                .join(", "),
        }
    }
}

/// Cross-file input identity: `(sample_name, root_uuid, occurrence_index)` to disambiguate duplicate UUIDs.
type Identity = (String, String, usize);

/// Row slice and identity for one source ROOT file recorded in an `.rvr` header.
struct Read {
    rows: Range<usize>,
    path: String,
    identity: Identity,
}

/// Opened `.rvr` file with its sample row ranges and source file metadata.
struct Side<'a> {
    path: &'a str,
    reader: Reader,
    samples: Vec<(String, Range<usize>)>,
    files: Vec<Read>,
}

impl<'a> Side<'a> {
    fn open(path: &'a str) -> Result<Self, String> {
        let reader = Reader::open(path).map_err(|e| rowver::plain(path, &e))?;
        if reader.empty() {
            return Err(format!("{path} is empty: its arrays are gone, so its events cannot be compared; rvr refill {path} presses them again"));
        }
        let header = reader.header();
        let text = |value: &serde_json::Value| value.as_str().unwrap_or("").to_owned();
        let (mut samples, mut at) = (Vec::new(), 0);
        for sample in items(&header["data"]["samples"]) {
            let rows = at..at + sample["rows"].as_u64().unwrap_or(0) as usize;
            at = rows.end;
            samples.push((text(&sample["name"]), rows));
        }
        let (mut files, mut at) = (Vec::new(), 0);
        let mut seen: BTreeMap<(String, String), usize> = BTreeMap::new();
        for file in items(&header["data"]["files"]) {
            let rows = at..at + file["rows"].as_u64().unwrap_or(0) as usize;
            at = rows.end;
            let (sample, path) = (text(&file["sample"]), text(&file["path"]));
            let uuid = text(&header["made"]["files"][&sample]["files"][&path]["uuid"]);
            let copies = seen.entry((sample.clone(), uuid.clone())).or_default();
            files.push(Read {
                rows,
                path,
                identity: (sample, uuid, *copies),
            });
            *copies += 1;
        }
        if at > u32::MAX as usize {
            return Err(format!("{path} holds {} rows, more than the 4,294,967,295 (2^32 − 1) rvr diff --rows compares: rvr diff without --rows compares their headers", count(at as u64)));
        }
        Ok(Side {
            path,
            reader,
            samples,
            files,
        })
    }

    /// Returns the row range of sample `name`, if present.
    fn sample(&self, name: &str) -> Option<&Range<usize>> {
        let mut samples = self.samples.iter();
        samples.find(|(n, _)| n == name).map(|(_, rows)| rows)
    }

    /// Lists all column names in this file: stored columns followed by derived columns.
    fn columns(&self) -> Vec<String> {
        let header = self.reader.header();
        let stored = items(&header["data"]["cols"]).iter();
        let stored = stored.filter_map(|c| c["name"].as_str().map(str::to_owned));
        let derived = derived::listed(header).into_iter().map(|(name, _)| name);
        stored.chain(derived).collect()
    }

    /// Reads the named column (must exist in this file).
    fn column(&self, name: &str) -> Result<Col, String> {
        let held = self.reader.column(name);
        let held = held.map_err(|e| rowver::plain(self.path, &e))?;
        Col::new(held.expect("a listed column reads"), self.path)
    }

    /// Loads join keys: `(file_rank, entry)` when `names` is empty, otherwise the specified flat stored columns.
    fn keys(&self, names: &[String], ranks: &BTreeMap<&Identity, u32>) -> Result<Keys, String> {
        let path = self.path;
        if names.is_empty() {
            let entry = self.reader.entry().map_err(|e| rowver::plain(path, &e))?;
            let mut file = vec![0; entry.len()];
            for read in &self.files {
                file[read.rows.clone()].fill(ranks[&read.identity]);
            }
            return Ok(Keys::Entry { file, entry });
        }
        let header = self.reader.header();
        let mut columns = Vec::new();
        for name in names {
            let mut stored = items(&header["data"]["cols"]).iter();
            match stored.find(|c| c["name"] == name.as_str()) {
                None if derived::listed(header).iter().any(|(n, _)| n == name) => return Err(format!("--key {name}: {name} is a derived column of {path}, worked out when read, and a key is stored columns: name the stored columns it is worked out from, or others")),
                None => return Err(format!("{path} stores no column {name}, so --key cannot match events by it: name stored columns both files hold")),
                Some(c) if c["kind"] == "jagged" => return Err(format!("--key {name}: {name} is a list column in {path}, and a key is flat columns, one value per event")),
                Some(_) => columns.push(self.column(name)?),
            }
        }
        Ok(Keys::Columns(columns))
    }
}

/// Sorts row indices in `rows` by `keys`, returning `Err(dup_row)` if any two rows have equal keys.
fn ordered(keys: &Keys, rows: &Range<usize>) -> Result<Vec<u32>, usize> {
    let mut rows: Vec<u32> = (rows.start as u32..rows.end as u32).collect();
    rows.sort_by(|&r, &s| keys.cmp(r as usize, keys, s as usize));
    let mut pairs = rows.windows(2);
    match pairs.find(|w| keys.cmp(w[0] as usize, keys, w[1] as usize).is_eq()) {
        Some(pair) => Err(pair[0] as usize),
        None => Ok(rows),
    }
}

/// Matched event pairs and difference tracking for one shared sample.
struct Joined {
    name: String,
    /// Matched `(row_in_a, row_in_b)` pairs, sorted by `row_in_a`.
    pairs: Vec<(u32, u32)>,
    /// Count of unmatched events `[only_in_a, only_in_b]`.
    only: [usize; 2],
    /// Per-pair flag indicating whether any compared column differed.
    differs: Vec<bool>,
    first: Option<Difference>,
}

/// Earliest differing event/column recorded for a sample.
struct Difference {
    /// Index into `Joined::pairs`.
    pair: usize,
    column: String,
    /// Formatted values `(in_a, in_b)`.
    values: (String, String),
}

/// Merge-joins sorted row indices `a` and `b` for sample `name` using `keys`.
fn join(name: &str, keys: &[Keys; 2], a: &[u32], b: &[u32]) -> Joined {
    let (mut pairs, mut only, (mut i, mut j)) = (Vec::new(), [0, 0], (0, 0));
    while i < a.len() || j < b.len() {
        let order = match (a.get(i), b.get(j)) {
            (Some(&r), Some(&s)) => keys[0].cmp(r as usize, &keys[1], s as usize),
            (Some(_), None) => Ordering::Less,
            _ => Ordering::Greater,
        };
        match order {
            Ordering::Less => {
                only[0] += 1;
                i += 1;
            }
            Ordering::Greater => {
                only[1] += 1;
                j += 1;
            }
            Ordering::Equal => {
                pairs.push((a[i], b[j]));
                i += 1;
                j += 1;
            }
        }
    }
    pairs.sort_unstable();
    Joined {
        name: name.to_owned(),
        differs: vec![false; pairs.len()],
        pairs,
        only,
        first: None,
    }
}

/// Entry point for `rvr diff --rows`; returns `0` if identical, `1` if different, `2` on error (SPEC §9.4.1).
pub fn main(a: &str, b: &str, key: Option<&str>, sample: Option<&str>) -> u8 {
    match compare(a, b, key, sample) {
        Ok(same) => u8::from(!same),
        Err(why) => {
            eprintln!("rvr diff: {why}");
            2
        }
    }
}

/// Compares all matched events (or only sample `only`) between `a` and `b`, returning whether they match identically.
fn compare(a: &str, b: &str, key: Option<&str>, only: Option<&str>) -> Result<bool, String> {
    let sides = [Side::open(a)?, Side::open(b)?];
    let names: Vec<String> = match key {
        Some(key) => key.split(',').map(|name| name.trim().to_owned()).collect(),
        None => Vec::new(),
    };
    if names.iter().any(String::is_empty) {
        return Err(format!("--key {:?} names an empty column (two commas together, or one at an end): name the key columns with a comma between each two, as --key run,luminosityBlock,event", key.unwrap_or_default()));
    }
    let keys = keyed(&sides, &names)?;
    if let Some(name) = only {
        if sides.iter().all(|side| side.sample(name).is_none()) {
            let samples = sides.iter().flat_map(|side| &side.samples);
            let held: BTreeSet<&str> = samples.map(|(name, _)| name.as_str()).collect();
            return Err(format!(
                "neither {a} nor {b} holds a sample {name}: the samples they hold are {}",
                Vec::from_iter(held).join(", ")
            ));
        }
    }
    // Notes printed after per-sample summaries (unmatched samples, unshared columns, type mismatches).
    let mut said = Vec::new();
    let wanted = |(name, _): &&(String, Range<usize>)| only.is_none_or(|only| only == name);
    let [first, second] = &sides;
    for (side, other) in [(first, second), (second, first)] {
        for (name, rows) in side.samples.iter().filter(wanted) {
            if other.sample(name).is_none() {
                said.push(format!(
                    "sample {name}: only {} holds it ({})",
                    side.path,
                    some(rows.len(), "event", "events")
                ));
            }
        }
    }
    let describe = |side: usize, r: usize| keys[side].said(r, &names, &sides[side].files);
    let mut joined = Vec::new();
    for (name, rows) in first.samples.iter().filter(wanted) {
        let Some(theirs) = second.sample(name) else {
            continue;
        };
        let ordered = |side: usize, rows: &Range<usize>| {
            ordered(&keys[side], rows).map_err(|r| format!("sample {name} of {} holds two events of one key ({}): name key columns that tell its events apart", sides[side].path, describe(side, r)))
        };
        let (rows, theirs) = (ordered(0, rows)?, ordered(1, theirs)?);
        joined.push(join(name, &keys, &rows, &theirs));
    }
    // Compare shared columns one at a time (derived columns evaluate chunk-by-chunk from inputs).
    let (in_a, in_b) = (first.columns(), second.columns());
    for (path, mine, theirs) in [(a, &in_a, &in_b), (b, &in_b, &in_a)] {
        let alone = mine.iter().filter(|name| !theirs.contains(name));
        let alone: Vec<&str> = alone.map(String::as_str).collect();
        if !alone.is_empty() {
            said.push(format!(
                "columns only {path} holds, not compared: {}",
                alone.join(", ")
            ));
        }
    }
    for name in in_a.iter().filter(|name| in_b.contains(name)) {
        let (x, y) = (first.column(name)?, second.column(name)?);
        said.extend(compared(name, &x, &y, &mut joined));
    }
    let by = if names.is_empty() {
        "their file (its ROOT UUID, and which of the sample's files with it) and entry".into()
    } else {
        names.join(", ")
    };
    println!("Comparing the events of {a} (A) and {b} (B) by {by}:");
    let mut same = said.is_empty();
    for sample in &joined {
        let differ = sample.differs.iter().filter(|differs| **differs).count();
        println!(
            "sample {}: {} in both, {} only in A, {} only in B",
            sample.name,
            some(sample.pairs.len(), "event", "events"),
            count(sample.only[0] as u64),
            count(sample.only[1] as u64)
        );
        if let Some(first) = &sample.first {
            let event = describe(0, sample.pairs[first.pair].0 as usize);
            let (column, (x, y)) = (&first.column, &first.values);
            let differ = match differ {
                1 => "1 event differs".to_owned(),
                n => format!("{} events differ", count(n as u64)),
            };
            println!("  first difference: {event}, column {column}: {x} in A, {y} in B; {differ}");
        }
        same &= sample.only == [0, 0] && differ == 0;
    }
    for line in &said {
        println!("{line}");
    }
    if same {
        println!("The two hold the same events with the same values.");
    }
    Ok(same)
}

/// Builds compatible join keys for both sides and verifies matching column types when `--key` is used.
fn keyed(sides: &[Side; 2], names: &[String]) -> Result<[Keys; 2], String> {
    let files = sides.iter().flat_map(|side| &side.files);
    let identities: BTreeSet<&Identity> = files.map(|file| &file.identity).collect();
    let ranks = identities.into_iter().zip(0..).collect();
    let keys = [sides[0].keys(names, &ranks)?, sides[1].keys(names, &ranks)?];
    if let [Keys::Columns(x), Keys::Columns(y)] = &keys {
        for ((name, x), y) in names.iter().zip(x).zip(y) {
            if x.held.kind != y.held.kind {
                return Err(format!("--key {name}: {name} is {} in {} and {} in {}, and a key is a column both hold with one kind", x.held.kind, sides[0].path, y.held.kind, sides[1].path));
            }
        }
    }
    Ok(keys)
}

/// Compares column `name` across all matched event pairs, recording differences and returning a note on type mismatch.
fn compared(name: &str, x: &Col, y: &Col, joined: &mut [Joined]) -> Option<String> {
    let kind = |c: &Col| match c.held.offsets {
        Some(_) => format!("a list of {}", c.held.kind),
        None => c.held.kind.clone(),
    };
    let (in_a, in_b) = (kind(x), kind(y));
    if in_a != in_b {
        return Some(format!(
            "column {name} is {in_a} in A and {in_b} in B: not compared"
        ));
    }
    for sample in joined {
        for (pair, &(r, s)) in sample.pairs.iter().enumerate() {
            let (r, s) = (r as usize, s as usize);
            if x.value(r) == y.value(s) {
                continue;
            }
            sample.differs[pair] = true;
            if sample.first.as_ref().is_none_or(|first| pair < first.pair) {
                let (mut one, mut other) = (x.shown(r), y.shown(s));
                if one == other {
                    one = format!("{one} (bits {})", x.bits(r));
                    other = format!("{other} (bits {})", y.bits(s));
                }
                sample.first = Some(Difference {
                    pair,
                    column: name.to_owned(),
                    values: (one, other),
                });
            }
        }
    }
    None
}
