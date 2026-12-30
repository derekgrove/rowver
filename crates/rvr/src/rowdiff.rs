//! `rvr diff A B --rows` (SPEC §9.4.1): the two files' events joined by identity, sample by
//! sample, then compared value by value, one column at a time.
//!
//! What it holds: each file's key columns (by default its entries, and a rank of its files' ROOT
//! UUIDs, 12 bytes a row), read whole, as every array is; the join, two row numbers (u32) and a
//! flag per event both hold; and, while the values are compared, one column of each file (a derived
//! one worked out alone, a chunk of its inputs at a time).

use crate::samples::some;
use rowver::rvr::{derived, grouped as count, items, Held, Reader};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

/// A column read, with the width of its values.
struct Col {
    held: Held,
    w: usize,
}

impl Col {
    fn new(held: Held, path: &str) -> Result<Col, String> {
        let w = rowver::rvr::width(&held.kind).map_err(|e| rowver::plain(path, &e))?;
        Ok(Col { held, w })
    }

    /// The bytes of row `r`: its value, or its list's values.
    fn value(&self, r: usize) -> &[u8] {
        let (from, to) = match &self.held.offsets {
            Some(offsets) => (offsets[r], offsets[r + 1]),
            None => (r, r + 1),
        };
        &self.held.bytes[from * self.w..to * self.w]
    }

    /// Row `r` in words, as `rvr dump --all` prints it.
    fn shown(&self, r: usize) -> String {
        let mut out = String::new();
        crate::dump::push_row(&self.held, r, &mut out);
        out
    }

    /// Row `r`'s values as the hex of their bits, for two whose words are alike (as `b1` bytes past 1).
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

/// What an event is known by in one file: its file's ROOT UUID and which of its sample's files with
/// that UUID it is (as one rank over both files), and its entry; or the values of the key columns.
enum Keys {
    Entry { file: Vec<u32>, entry: Vec<i64> },
    Columns(Vec<Col>),
}

impl Keys {
    /// How row `r` of these keys compares with row `s` of `other`'s.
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

    /// Row `r`'s key in words.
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

/// What a file read is known by in both: its sample, its ROOT UUID, and which of its sample's files
/// with that UUID it is (copies of one file share a UUID).
type Identity = (String, String, usize);

/// One file read.
struct Read {
    rows: Range<usize>,
    path: String,
    identity: Identity,
}

/// One of the two files, opened, with each sample's rows and each file read.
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

    /// The rows of the sample of this name.
    fn sample(&self, name: &str) -> Option<&Range<usize>> {
        let mut samples = self.samples.iter();
        samples.find(|(n, _)| n == name).map(|(_, rows)| rows)
    }

    /// The names of its columns: the stored ones, then the derived ones.
    fn columns(&self) -> Vec<String> {
        let header = self.reader.header();
        let stored = items(&header["data"]["cols"]).iter();
        let stored = stored.filter_map(|c| c["name"].as_str().map(str::to_owned));
        let derived = derived::listed(header).into_iter().map(|(name, _)| name);
        stored.chain(derived).collect()
    }

    /// The column `name`, one it holds.
    fn column(&self, name: &str) -> Result<Col, String> {
        let held = self.reader.column(name);
        let held = held.map_err(|e| rowver::plain(self.path, &e))?;
        Col::new(held.expect("a listed column reads"), self.path)
    }

    /// The keys of its events: by default its rows' files (ranked in `ranks`) and entries; else
    /// the columns named, each a stored flat column.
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

/// The rows of one sample, ordered by key, or a row that shares its key with another.
fn ordered(keys: &Keys, rows: &Range<usize>) -> Result<Vec<u32>, usize> {
    let mut rows: Vec<u32> = (rows.start as u32..rows.end as u32).collect();
    rows.sort_by(|&r, &s| keys.cmp(r as usize, keys, s as usize));
    let mut pairs = rows.windows(2);
    match pairs.find(|w| keys.cmp(w[0] as usize, keys, w[1] as usize).is_eq()) {
        Some(pair) => Err(pair[0] as usize),
        None => Ok(rows),
    }
}

/// A sample both files hold.
struct Joined {
    name: String,
    /// The events both hold: the row in A and the row in B, in A's row order.
    pairs: Vec<(u32, u32)>,
    /// How many events only A holds, and only B.
    only: [usize; 2],
    /// Whether each of `pairs` differs in some column.
    differs: Vec<bool>,
    first: Option<Difference>,
}

/// The first value found that differs in a sample.
struct Difference {
    /// Which of the sample's pairs it is in.
    pair: usize,
    column: String,
    /// Its value in A and in B, in words.
    values: (String, String),
}

/// Join the rows `a` and `b` that A and B hold of the sample `name`, by key.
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

/// Compare two files' events; the exit status (SPEC §9.4.1).
pub fn main(a: &str, b: &str, key: Option<&str>, sample: Option<&str>) -> u8 {
    match compare(a, b, key, sample) {
        Ok(same) => u8::from(!same),
        Err(why) => {
            eprintln!("rvr diff: {why}");
            2
        }
    }
}

/// Whether the two files hold the same events with the same values, said event by event: those of
/// the sample `only`, when it is given.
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
    // What is said of the two after the events of each sample.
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
    // Every column both hold, one at a time: a derived one worked out alone, a chunk of its inputs at a time.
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
    let by = match names.is_empty() {
        true => {
            "their file (its ROOT UUID, and which of the sample's files with it) and entry".into()
        }
        false => names.join(", "),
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

/// The keys of the events of both files, alike in both.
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

/// Compare column `name` of A (`x`) and B (`y`) over the events both hold, flagging each that differs
/// and keeping each sample's first; of another kind in each, it is not compared, which is said.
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
