//! Validation of sample, file, hole, total, and event-selection metadata (docs/FORMAT.md §3, §5, §6),
//! plus row-by-row `sample` and `entry` array verification during full validation.

use super::{count, exactly, items, list, nonempty, object, text, whole_count, MEND};
use crate::choice::{per_file, Events};
use crate::study::lock::{self, uuid};
use crate::{invalid, Result};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};

/// Entries selected from one source file: either a prefix `0..n` or sorted random indices.
pub(super) enum Read {
    Below(u64),
    Chosen(Vec<u64>),
}

impl Read {
    /// Counts how many selected entries fall in `[first, last)`.
    fn within(&self, first: u64, last: u64) -> u64 {
        match self {
            Read::Below(read) => last.min(*read).saturating_sub(first),
            Read::Chosen(chosen) => {
                (chosen.partition_point(|e| *e < last) - chosen.partition_point(|e| *e < first))
                    as u64
            }
        }
    }

    /// Returns whether `entry` is among the selected entries.
    fn holds(&self, entry: u64) -> bool {
        match self {
            Read::Below(read) => entry < *read,
            Read::Chosen(chosen) => chosen.binary_search(&entry).is_ok(),
        }
    }
}

/// Returns whether a source file with `read` entries and `holes` was actually read (contributes totals).
pub(super) fn read_file(read: &Read, holes: &[(u64, u64)]) -> bool {
    let lost = holes
        .iter()
        .map(|(first, last)| read.within(*first, *last))
        .sum();
    super::read_file(
        read.within(0, u64::MAX),
        lost,
        matches!(read, Read::Chosen(_)),
    )
}

/// Map from `(sample, file_path)` to its selected entries and hole ranges.
pub(super) type Reads<'a> = HashMap<(&'a str, &'a str), (Read, Vec<(u64, u64)>)>;

/// Validates a file record's optional `holes` list (docs/FORMAT.md §6.2) and returns its sorted disjoint ranges.
fn holes(record: &Value, place: &str, limit: u64) -> Result<Vec<(u64, u64)>> {
    let Some(held) = record.get("holes") else {
        return Ok(Vec::new());
    };
    let held = held.as_array().filter(|held| !held.is_empty()).ok_or_else(|| {
        invalid(format!("{place}.holes must be a list of one hole or more, and a file with no hole has no holes key (docs/FORMAT.md §6.2): {MEND}"))
    })?;
    let mut out: Vec<(u64, u64)> = Vec::new();
    for (index, hole) in held.iter().enumerate() {
        let place = format!("{place}.holes[{index}]");
        exactly(hole, &place, &["entries", "kind", "why"], &[])?;
        let range = hole["entries"]
            .as_array()
            .map(|r| r.iter().map(whole_count).collect::<Vec<_>>());
        let Some([Some(first), Some(last)]) =
            range.as_deref().and_then(|r| <[_; 2]>::try_from(r).ok())
        else {
            return Err(invalid(format!("{place}.entries must be [first, last], two whole numbers from 0 to 2^63 − 1 (docs/FORMAT.md §6.2): {MEND}")));
        };
        let kind = text(hole, &place, "kind")?;
        if !super::HOLE_KINDS.contains(&kind) {
            return Err(invalid(format!(
                "{place}.kind is {kind:?}, not one of {} (docs/FORMAT.md §6.2): {MEND}",
                super::HOLE_KINDS.join(", ")
            )));
        }
        if text(hole, &place, "why")?.trim().is_empty() {
            return Err(invalid(format!("{place}.why must say what failed, as text that is not blank (docs/FORMAT.md §6.2): {MEND}")));
        }
        if first >= last || last > limit || out.last().is_some_and(|(_, end)| *end > first) {
            return Err(invalid(format!("{place}.entries is [{first}, {last}], and holes are ranges first < last, in entry order and apart, within what the file's choice read ({limit} entries) (docs/FORMAT.md §6.2): {MEND}")));
        }
        out.push((first, last));
    }
    Ok(out)
}

/// Returns a sample's `(path, made_file_record)` pairs in `data.files` order.
fn ordered<'a>(data: &'a Value, made: &'a Value, sample: &'a str) -> Vec<(&'a str, &'a Value)> {
    let records = &made["files"][sample]["files"];
    entries(data, sample)
        .map(|file| {
            let path = file["path"].as_str().unwrap_or_default();
            (path, &records[path])
        })
        .collect()
}

/// Iterates over `data.files` entries belonging to `sample`, in order.
fn entries<'a>(data: &'a Value, sample: &'a str) -> impl Iterator<Item = &'a Value> {
    items(&data["files"])
        .iter()
        .filter(move |file| file["sample"] == sample)
}

/// Validated per-file entry selection plan for a sample: either prefix counts or random selection parameters.
enum Counted {
    Below(Vec<u64>),
    Random(u64, u64, Vec<u64>, Vec<u64>),
}

/// Builds an error reporting that file `path`'s `stop` or `take` disagrees with `sample.events`.
fn wrong(place: &str, path: &str, what: &str) -> crate::Error {
    invalid(format!(
        "{place}: the file {path}'s {what} is not what {place} gives (docs/FORMAT.md §6.1): {MEND}"
    ))
}

/// Checks `made.files[sample].events` against per-file `entries`, `stop`, and `take` fields.
fn counted(files: &[(&str, &Value)], made: &Value, sample: &str) -> Result<Counted> {
    let place = &events_of(sample);
    let entries: Vec<u64> = files
        .iter()
        .map(|(_, record)| whole_count(&record["entries"]).unwrap_or(0))
        .collect();
    let total = lock::entries_in_all(&entries, "the sample's").map_err(|_| invalid(format!("{place}: the sample's files hold more than 2^40 entries, more than a sample of a .rvr file may (docs/FORMAT.md §6.1): {MEND}")))?;
    let field = |record: &Value, key: &str| record.get(key).and_then(whole_count);
    let choice = Events::read(&made["files"][sample]["events"])
        .map_err(|e| invalid(format!("{place}: {e} (docs/FORMAT.md §6.1): {MEND}")))?;
    match choice {
        Events::All => files.iter().zip(&entries).map(|((path, record), &n)| match (field(record, "stop"), field(record, "take")) {
            (None, None) => Ok(n),
            _ => Err(wrong(place, path, "stop or take")),
        }).collect::<Result<_>>().map(Counted::Below),
        Events::First(_) => files.iter().zip(lock::reads(&entries, choice)).map(|((path, record), planned)| {
            if planned.stop == Some(0) {
                return Err(invalid(format!("{place}: the file {path} is listed, and the first N never reach it (its stop would be 0), so it is left out of data.files and made.files (docs/FORMAT.md §3): {MEND}")));
            }
            if field(record, "stop") != planned.stop || field(record, "take").is_some() {
                Err(wrong(place, path, "stop"))
            } else {
                Ok(planned.read)
            }
        }).collect::<Result<_>>().map(Counted::Below),
        Events::Random { n, seed } => {
            let mut taken = Vec::new();
            for (path, record) in files {
                match (field(record, "stop"), field(record, "take")) {
                    (None, Some(take)) if Some(take) <= whole_count(&record["entries"]) => taken.push(take),
                    _ => return Err(wrong(place, path, "take")),
                }
            }
            if taken.iter().sum::<u64>() != n.min(total) {
                return Err(invalid(format!("{place}: the files' take adds up to {}, and a random choice of {n} takes {} (docs/FORMAT.md §6.1): {MEND}", taken.iter().sum::<u64>(), n.min(total))));
            }
            Ok(Counted::Random(n, seed, entries, taken))
        }
    }
}

/// Formats the diagnostic header path for a sample's `events` field.
fn events_of(sample: &str) -> String {
    format!("made.files[{sample:?}].events")
}

/// Materializes the selected entries for each file of `sample`, re-running random selection if needed.
fn reads(files: &[(&str, &Value)], made: &Value, sample: &str) -> Result<Vec<Read>> {
    let (n, seed, entries, taken) = match counted(files, made, sample)? {
        Counted::Below(read) => return Ok(read.into_iter().map(Read::Below).collect()),
        Counted::Random(n, seed, entries, taken) => (n, seed, entries, taken),
    };
    let chosen = per_file(&entries, n, seed);
    for ((path, _), (chosen, take)) in files.iter().zip(chosen.iter().zip(&taken)) {
        if chosen.len() as u64 != *take {
            return Err(wrong(&events_of(sample), path, "take"));
        }
    }
    Ok(chosen.into_iter().map(Read::Chosen).collect())
}

/// Builds an overflow error when summed counts exceed `u64::MAX`.
fn past(what: &str) -> crate::Error {
    invalid(format!("{what} add up past 2^64, and every count is from 0 to 2^63 − 1 (docs/FORMAT.md §1): {MEND}"))
}

/// Recursively validates that a sample metadata value contains only allowed JSON types and in-range numbers.
fn metadata_value(value: &Value, place: &str) -> Result<()> {
    match value {
        Value::Null => Err(invalid(format!("{place} is null, and metadata holds text, whole numbers, finite floats, true and false, and lists and objects of those (docs/FORMAT.md §6): {MEND}"))),
        Value::Number(n) if crate::json::whole(n) && n.as_i64().is_none() => Err(invalid(format!("{place} is {n}, and a whole number of metadata is from −2^63 to 2^63 − 1, as TOML's are (docs/FORMAT.md §5, §6): {MEND}"))),
        Value::Number(n) if !crate::json::whole(n) && !n.as_f64().is_some_and(f64::is_finite) => Err(invalid(format!("{place} is {n}, not a finite float (docs/FORMAT.md §6): {MEND}"))),
        Value::Array(values) => values.iter().enumerate().try_for_each(|(i, v)| metadata_value(v, &format!("{place}[{i}]"))),
        Value::Object(values) => values.iter().try_for_each(|(k, v)| metadata_value(v, &format!("{place}.{k}"))),
        _ => Ok(()),
    }
}

/// Validates a `[totals]` entry: a finite JSON float written with a decimal point or exponent.
pub(super) fn total(value: &Value, place: &str) -> Result<f64> {
    let number = value.as_number().filter(|n| !crate::json::whole(n));
    number.and_then(serde_json::Number::as_f64).filter(|v| v.is_finite()).ok_or_else(|| {
        invalid(format!("{place} is {value}, and a total is a finite double, written with a . or an exponent (docs/FORMAT.md §6): {MEND}"))
    })
}

/// Validates one file entry under `made.files[sample].files`, returning whether it has any holes.
fn file_record(record: &Value, place: &str) -> Result<bool> {
    let fields = ["tree", "uuid", "entries", "stop", "take", "holes", "totals"];
    exactly(record, place, &fields, &["stop", "take", "holes", "totals"])?;
    nonempty(record, place, "tree")?;
    let id = text(record, place, "uuid")?;
    if !uuid(id) {
        return Err(invalid(format!("{place}.uuid is {id:?}, and it is the UUID inside the ROOT file as the lock gives it: 36 characters, lowercase hexadecimal in groups of 8, 4, 4, 4 and 12 joined by - (docs/FORMAT.md §6): {MEND}")));
    }
    let entries = count(record, place, "entries")?;
    for key in ["stop", "take"]
        .iter()
        .filter(|key| record.get(**key).is_some())
    {
        count(record, place, key)?;
    }
    let limit = record
        .get("stop")
        .and_then(whole_count)
        .unwrap_or(entries as u64);
    let holed = !holes(record, place, limit)?.is_empty();
    if let Some(totals) = record.get("totals") {
        let totals = totals.as_object().filter(|t| !t.is_empty()).ok_or_else(|| {
            invalid(format!("{place}.totals must be an object of one total or more, and a file without totals has no totals key (docs/FORMAT.md §6): {MEND}"))
        })?;
        for (name, value) in totals {
            total(value, &format!("{place}.totals.{name}"))?;
        }
    }
    Ok(holed)
}

/// Cross-checks `data.samples`, `data.files`, and `made.files` during header validation (docs/FORMAT.md §12).
pub(super) fn records(data: &Value, made: &Value) -> Result<()> {
    let rows = count(data, "data", "rows")?;
    let (mut names, mut seen, mut sum) = (Vec::new(), HashSet::new(), 0_usize);
    for (index, record) in list(data, "data", "samples")?.iter().enumerate() {
        let name = nonempty(record, &format!("data.samples[{index}]"), "name")?;
        let place = format!("data.samples[{name:?}]");
        exactly(record, &place, &["name", "label", "rows"], &[])?;
        nonempty(record, &place, "label")?;
        sum = sum
            .checked_add(count(record, &place, "rows")?)
            .ok_or_else(|| past("data.samples' rows"))?;
        if !seen.insert(name) {
            return Err(invalid(format!("{place}: two samples have this name, and each has its own (docs/FORMAT.md §3): {MEND}")));
        }
        names.push((name, whole_count(&record["rows"]).unwrap_or(0) as usize));
    }
    if sum != rows {
        return Err(invalid(format!("data.rows is {rows}, and the samples' rows add up to {sum} (docs/FORMAT.md §3): {MEND}")));
    }
    let sources = object(made, "made", "files")?.as_object().unwrap();
    if let Some(name) = sources.keys().find(|name| !seen.contains(name.as_str())) {
        return Err(invalid(format!("made.files[{name:?}] is no sample of data.samples, and made.files holds exactly those (docs/FORMAT.md §6): {MEND}")));
    }
    let mut listed: HashMap<&str, Vec<(&str, usize)>> = HashMap::new();
    let mut paths = HashSet::new();
    let mut last = 0;
    for (index, file) in list(data, "data", "files")?.iter().enumerate() {
        let place = format!("data.files[{index}]");
        exactly(file, &place, &["sample", "path", "rows"], &[])?;
        let (sample, path, held) = (
            text(file, &place, "sample")?,
            nonempty(file, &place, "path")?,
            count(file, &place, "rows")?,
        );
        let Some(at) = names.iter().position(|(name, _)| *name == sample) else {
            return Err(invalid(format!("{place}.sample is {sample:?}, which data.samples does not hold (docs/FORMAT.md §3): {MEND}")));
        };
        if at < last {
            return Err(invalid(format!("{place}: data.files lists each sample's files in the order of data.samples, and {sample} comes after {} (docs/FORMAT.md §3): {MEND}", names[last].0)));
        }
        last = at;
        if !paths.insert((sample, path)) {
            return Err(invalid(format!(
                "{place}: data.files names {path} of {sample} twice (docs/FORMAT.md §3): {MEND}"
            )));
        }
        listed.entry(sample).or_default().push((path, held));
    }
    // Collect all total names appearing on any file record; every sample metadata must declare them.
    let totals: std::collections::BTreeSet<&str> = sources
        .values()
        .filter_map(|source| source["files"].as_object())
        .flat_map(|records| records.values())
        .filter_map(|record| record.get("totals").and_then(Value::as_object))
        .flat_map(|totals| totals.keys().map(String::as_str))
        .collect();
    let mut holed = false;
    for (name, rows) in &names {
        let place = format!("made.files[{name:?}]");
        let source = sources.get(*name).ok_or_else(|| invalid(format!("{place} is missing, and made.files holds every sample of data.samples (docs/FORMAT.md §6): {MEND}")))?;
        exactly(source, &place, &["events", "files", "metadata"], &[])?;
        let records = object(source, &place, "files")?.as_object().unwrap();
        let metadata = object(source, &place, "metadata")?.as_object().unwrap();
        metadata_value(&source["metadata"], &format!("{place}.metadata"))?;
        let files = listed.remove(name).unwrap_or_default();
        let held = files
            .iter()
            .try_fold(0_usize, |sum, (_, n)| sum.checked_add(*n))
            .ok_or_else(|| past(&format!("the rows of {place}'s files in data.files")))?;
        if held != *rows {
            return Err(invalid(format!("data.samples[{name:?}].rows is {rows}, and its files' rows in data.files add up to {held} (docs/FORMAT.md §3): {MEND}")));
        }
        let (keys, paths): (Vec<&str>, Vec<&str>) = (
            records.keys().map(String::as_str).collect(),
            files.iter().map(|(p, _)| *p).collect(),
        );
        if keys != paths {
            return Err(invalid(format!("{place}.files holds {keys:?}, and it holds the sample's files of data.files, in that order: {paths:?} (docs/FORMAT.md §6): {MEND}")));
        }
        for (path, record) in records {
            holed |= file_record(record, &format!("{place}.files[{path:?}]"))?;
        }
        counted(&ordered(data, made, name), made, name)?;
        sums(records, metadata, &paths, &totals, &place)?;
        for key in ["events_read", "events_total"] {
            if metadata.get(key).and_then(whole_count).is_none() {
                return Err(invalid(format!("{place}.metadata.{key} must be a whole number, which rvr press gives every sample (docs/FORMAT.md §5): {MEND}")));
            }
        }
    }
    for (name, _) in &names {
        let missing = made["files"][*name]["metadata"].get("events_missing");
        match (holed, missing.map(whole_count)) {
            (true, Some(Some(_))) | (false, None) => {}
            (true, _) => return Err(invalid(format!("made.files[{name:?}].metadata.events_missing must be a whole number, as the file has holes and so every sample says what it misses (docs/FORMAT.md §5): {MEND}"))),
            (false, Some(_)) => return Err(invalid(format!("made.files[{name:?}].metadata has events_missing, and only a file with holes has it (docs/FORMAT.md §5): {MEND}"))),
        }
    }
    Ok(())
}

/// Verifies each sample-level total equals the sum of its per-file totals in `data.files` order (starting from `+0.0`).
fn sums(
    records: &Map<String, Value>,
    metadata: &Map<String, Value>,
    paths: &[&str],
    totals: &std::collections::BTreeSet<&str>,
    place: &str,
) -> Result<()> {
    for name in totals {
        let sum = paths
            .iter()
            .filter_map(|path| records[*path].get("totals")?.get(*name)?.as_f64())
            .fold(0.0, |sum, value| sum + value);
        let held = metadata.get(*name).ok_or_else(|| invalid(format!("{place}.metadata is missing total {name}, which is required for every sample whenever any file records it (0.0 if absent from a sample's files) (docs/FORMAT.md §6): {MEND}")))?;
        if total(held, &format!("{place}.metadata.{name}"))? != sum {
            return Err(invalid(format!("{place}.metadata.{name} is {held}, whereas summing file totals for {name} from +0.0 in data.files order yields {sum:?} (docs/FORMAT.md §6): {MEND}")));
        }
    }
    Ok(())
}

/// Re-runs event selection for every sample and validates hole membership, `totals` presence,
/// `events_read`, `events_missing`, and per-file row upper bounds.
pub(super) fn choices(header: &Value) -> Result<Reads<'_>> {
    let (data, made) = (&header["data"], &header["made"]);
    let mut out = Reads::new();
    for sample in items(&data["samples"]) {
        let name = sample["name"].as_str().unwrap_or_default();
        let place = format!("made.files[{name:?}]");
        let files = ordered(data, made, name);
        // Check each file's row count does not exceed selected non-hole entries (including for empty files).
        let rows = entries(data, name).map(|file| file["rows"].as_u64().unwrap_or(0));
        let (mut chosen, mut missing) = (0_u64, 0_u64);
        let read = reads(&files, made, name)?;
        for (((path, record), read), rows) in files.iter().zip(read).zip(rows) {
            let at = format!("{place}.files[{path:?}]");
            let holes = holes(record, &at, u64::MAX)?;
            let all = read.within(0, u64::MAX);
            let mut lost = 0;
            for (index, &(first, last)) in holes.iter().enumerate() {
                match read.within(first, last) {
                    0 => return Err(invalid(format!("{at}.holes[{index}] holds {}, none of which the event choice chose, and a hole holds at least one (docs/FORMAT.md §6.2): {MEND}", super::span(first, last)))),
                    n => lost += n,
                }
            }
            if record.get("totals").is_some() && !read_file(&read, &holes) {
                return Err(invalid(format!("{at} has totals, and the press did not read the file (it took none of its entries, or every one it chose lies in a hole), so it has none (docs/FORMAT.md §6): {MEND}")));
            }
            if rows > all.saturating_sub(lost) {
                return Err(invalid(format!("data.files' {path:?} of sample {name:?} has {rows} rows, and the press read {} of its entries ({all} chosen, {lost} of them in holes), each a row at most (docs/FORMAT.md §3): {MEND}", all.saturating_sub(lost))));
            }
            chosen += all;
            missing += lost;
            out.insert((name, *path), (read, holes));
        }
        let metadata = &made["files"][name]["metadata"];
        let said = |key: &str| whole_count(&metadata[key]);
        if said("events_read") != Some(chosen - missing) {
            return Err(invalid(format!("{place}.metadata.events_read is {}, and the sample's event choice chose {chosen} entries, {missing} of them in holes, so it is {} (docs/FORMAT.md §5): {MEND}", metadata["events_read"], chosen - missing)));
        }
        if metadata.get("events_missing").is_some() && said("events_missing") != Some(missing) {
            return Err(invalid(format!("{place}.metadata.events_missing is {}, and {missing} entries the sample's event choice chose lie in its holes (docs/FORMAT.md §5): {MEND}", metadata["events_missing"])));
        }
    }
    Ok(out)
}

/// Returns the number of selected entries falling inside each hole returned by `rvr::holes(header)`.
pub fn chosen_in_holes(header: &Value) -> Result<Vec<u64>> {
    let (data, made) = (&header["data"], &header["made"]);
    let mut out = Vec::new();
    let samples = items(&data["samples"])
        .iter()
        .filter_map(|s| s["name"].as_str());
    for name in samples {
        let files = ordered(data, made, name);
        let holed = |(_, record): &(&str, &Value)| record.get("holes").is_some();
        if !files.iter().any(holed) {
            continue;
        }
        for ((path, record), read) in files.iter().zip(reads(&files, made, name)?) {
            let place = format!("made.files[{name:?}].files[{path:?}]");
            let holes = holes(record, &place, u64::MAX)?;
            out.extend(holes.iter().map(|(first, last)| read.within(*first, *last)));
        }
    }
    Ok(out)
}

/// Streaming validator for `data.sample` and `data.entry` chunks in row order: verifies sample
/// indices match chunk boundaries and per-file entries are strictly increasing, selected, and non-hole.
pub(super) struct Rows<'h, 'r> {
    /// Source files from `data.files` in row order.
    files: Vec<FileRows<'h, 'r>>,
    /// Index of the current file and the last entry seen within it.
    file: usize,
    previous: Option<i64>,
}

/// Row range and selection state for a single entry in `data.files`.
struct FileRows<'h, 'r> {
    /// Exclusive ending row index for this file.
    end: usize,
    path: &'h str,
    /// Selected entries and hole ranges for this file.
    read: &'r Read,
    holes: &'r [(u64, u64)],
}

impl<'h, 'r> Rows<'h, 'r> {
    pub(super) fn new(header: &'h Value, reads: &'r Reads<'h>) -> Result<Self> {
        let data = &header["data"];
        let (mut files, mut end) = (Vec::new(), 0_usize);
        for record in items(&data["files"]) {
            end = end
                .checked_add(whole_count(&record["rows"]).unwrap_or(0) as usize)
                .ok_or_else(|| past("data.files' rows"))?;
            let sample = record["sample"].as_str().unwrap_or_default();
            let path = record["path"].as_str().unwrap_or_default();
            let (read, holes) = &reads[&(sample, path)];
            files.push(FileRows {
                end,
                path,
                read,
                holes,
            });
        }
        Ok(Self {
            files,
            file: 0,
            previous: None,
        })
    }

    /// Checks that all `i4` values in a `data.sample` chunk equal sample index `at`.
    pub(super) fn sample(&self, at: usize, first: usize, values: &[u8]) -> Result<()> {
        for (offset, value) in values.chunks_exact(4).enumerate() {
            let held = i32::from_le_bytes(value.try_into().unwrap_or_default()) as i64;
            if held != at as i64 {
                return Err(invalid(format!("data.sample: row {} holds {held}, and the rows of data.samples[{at}] hold {at} (docs/FORMAT.md §3): {MEND}", first + offset)));
            }
        }
        Ok(())
    }

    /// Checks that all `i8` values in a `data.entry` chunk are strictly increasing per file, selected, and outside holes.
    pub(super) fn entry(&mut self, first: usize, values: &[u8]) -> Result<()> {
        for (offset, value) in values.chunks_exact(8).enumerate() {
            let (row, held) = (
                first + offset,
                i64::from_le_bytes(value.try_into().unwrap_or_default()),
            );
            while self.files.get(self.file).is_some_and(|f| row >= f.end) {
                (self.file, self.previous) = (self.file + 1, None);
            }
            let at = self.file;
            let Some(file) = self.files.get(at) else {
                continue;
            };
            if self.previous.is_some_and(|previous| held <= previous) {
                return Err(invalid(format!("data.entry: row {row} holds entry {held} of data.files[{at}] after entry {}, and within a file rows are in strictly increasing order of their entries (docs/FORMAT.md §3): {MEND}", self.previous.unwrap_or_default())));
            }
            self.previous = Some(held);
            let inside = u64::try_from(held).is_ok_and(|e| {
                let hole = file.holes.partition_point(|(_, last)| *last <= e);
                file.read.holds(e) && file.holes.get(hole).is_none_or(|(first, _)| *first > e)
            });
            if !inside {
                return Err(invalid(format!("data.entry: row {row} holds entry {held} of data.files[{at}] ({}), which the event choice did not choose or a hole holds (docs/FORMAT.md §3, §6.1, §6.2): {MEND}", file.path)));
            }
        }
        Ok(())
    }
}
