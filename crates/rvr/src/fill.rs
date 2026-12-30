//! Incremental hole filling (`rvr press --fill`, SPEC §8.7) and sample-addition merging:
//! re-reads only selected holes or newly added samples and splices their rows by entry order
//! with existing rows copied from the prior `.rvr` file.

use crate::plan::Input;
use crate::take::{missed, ranges, Taken};
use rowver::choice::Events;
use rowver::rvr::{items, Reader, HOLE_KINDS};
use rowver::study::lock::Lock;
use rowver::write;
use rowver::write::NumericBuffer;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Range;

/// Per-file reuse and re-read plan for a hole fill or sample addition.
pub struct Plan {
    /// Existing row range in the prior `.rvr` file.
    pub rows: Range<usize>,
    /// Hole entry ranges `[first, last)` to re-read.
    pub read: Vec<(u64, u64)>,
    /// Unselected hole records carried forward unchanged.
    pub kept: Vec<Value>,
    /// Prior file metadata record from `made.files`.
    pub record: Value,
    /// True if every chosen entry in this file was previously lost in holes.
    pub unread: bool,
}

/// Incremental fill context built from an existing `.rvr` file.
pub struct Fill {
    /// Prior `.rvr` file supplying retained rows.
    pub file: Reader,
    /// Per-`(sample, path)` plan covering all retained and newly added files.
    pub files: HashMap<(String, String), Plan>,
    /// Entry number for every row in `file`.
    pub entries: Vec<i64>,
    /// Newly added sample names when performing an incremental sample-addition press (`None` for `--fill`).
    pub added: Option<Vec<String>>,
}

/// Parses comma-separated hole kinds from `--fill`, or returns all `HOLE_KINDS` if omitted.
pub fn kinds(given: Option<&str>) -> Vec<String> {
    match given {
        Some(given) => given.split(',').map(str::to_owned).collect(),
        None => HOLE_KINDS.iter().map(|k| k.to_string()).collect(),
    }
}

/// Checks whether a prior `.rvr` header is compatible with `--fill` for `kinds`, returning the set
/// of completely unread files if computed during UUID validation.
pub fn fits(
    header: &Value,
    shown: &str,
    texts: &crate::texts::Texts,
    lock: &Lock,
    asked: &[Events],
    kinds: &[String],
) -> Result<Option<HashSet<(String, String)>>, String> {
    // Lazily computed only when a file's UUID changed in `samples.lock`.
    let mut unread = None;
    let made = &header["made"];
    let text = |key: &str| made[key]["text"].as_str().unwrap_or_default();
    let holes = rowver::rvr::holes(header);
    if holes.is_empty() {
        return Err(format!("{shown} has no holes: there is nothing to fill"));
    }
    let not = |why: &str| {
        Err(format!(
            "{shown} cannot be filled, as {why}: rvr press presses it again"
        ))
    };
    if let Err(why) = crate::reuse::pressed_alike(header, texts, lock) {
        return not(&why);
    }
    if text("recipe") != texts.recipe {
        return not("recipe.toml has changed since");
    }
    // Only files with holes being re-read may have changed in `samples.lock`; files with retained rows
    // must keep the same ROOT UUID. Unselected holes are carried over untouched.
    let (read, kept): (Vec<_>, Vec<_>) = holes.iter().partition(|h| kinds.contains(&h.kind));
    if read.is_empty() {
        let has: BTreeSet<&str> = holes.iter().map(|h| h.kind.as_str()).collect();
        return Err(format!(
            "{shown} has no holes of kind {}: its holes are {}",
            kinds.join(", "),
            Vec::from_iter(has).join(", ")
        ));
    }
    let of = |holes: &[&rowver::rvr::Hole], sample: &str, at: &str| {
        holes.iter().any(|h| h.sample == sample && h.file == at)
    };
    let old = Lock::read(text("lock")).map_err(|p| format!("{shown} cannot be filled, as the samples.lock it carries does not check out ({p}): rvr press --full presses it again"))?;
    if old.samples.len() != lock.samples.len() {
        return not("samples.lock has other samples now");
    }
    for (was, now) in old.samples.iter().zip(&lock.samples) {
        if was.name != now.name || was.tree != now.tree || was.files.len() != now.files.len() {
            return not(&format!("samples.lock has other files of {} now", now.name));
        }
        // Retained rows were validated against the sample's prior branch schema.
        if was.branches != now.branches {
            return not(&format!(
                "{}'s branch list has changed in samples.lock",
                now.name
            ));
        }
        for (a, b) in was.files.iter().zip(&now.files) {
            if a.at != b.at {
                return not(&format!("{} is now {} in samples.lock", a.at, b.at));
            }
            if a.entries != b.entries {
                return not(&format!(
                    "{} has other entries now, which changes the events chosen",
                    b.at
                ));
            }
            if unplanned(a) == unplanned(b) {
                continue;
            }
            if !of(&read, &now.name, &b.at) {
                return not(&format!(
                    "{} has changed in samples.lock, and no hole of it is read",
                    b.at
                ));
            }
            if a.uuid == b.uuid {
                continue;
            }
            // Allow a replaced ROOT file (different UUID) only if the prior press read zero entries from it.
            let none = match &mut unread {
                Some(none) => none,
                unread => unread.insert(self::unread(header, shown)?),
            };
            let none = none.contains(&(now.name.clone(), b.at.clone()));
            if !none || of(&kept, &now.name, &b.at) {
                return not(&format!(
                    "{} is another ROOT file now (its UUID), of which the file holds rows or holes",
                    b.at
                ));
            }
        }
    }
    for (sample, want) in lock.samples.iter().zip(asked) {
        if made["files"][&sample.name]["events"] != want.record() {
            return Err(format!("{shown} chose other events of {} than this press would: fill it with the --events, --random and --seed it was pressed with", sample.name));
        }
    }
    Ok(unread)
}

/// Identifies `(sample, path)` files whose selected entries were 100% lost in holes.
fn unread(header: &Value, shown: &str) -> Result<HashSet<(String, String)>, String> {
    let holes = rowver::rvr::holes(header);
    let chosen = rowver::rvr::chosen_in_holes(header).map_err(|e| format!("{shown}: {e}"))?;
    let mut missing: HashMap<(&str, &str), u64> = HashMap::new();
    for (hole, n) in holes.iter().zip(&chosen) {
        *missing
            .entry((hole.sample.as_str(), hole.file.as_str()))
            .or_default() += n;
    }
    let files = &header["made"]["files"];
    let none = |(sample, at): &(&str, &str)| {
        let record = &files[*sample]["files"][*at];
        let chosen = record["take"]
            .as_u64()
            .or(record["stop"].as_u64())
            .or(record["entries"].as_u64());
        chosen.is_some_and(|n| missing.get(&(*sample, *at)) == Some(&n))
    };
    Ok(missing
        .keys()
        .filter(|file| none(file))
        .map(|(sample, at)| ((*sample).to_owned(), (*at).to_owned()))
        .collect())
}

/// Clones a lock file record with `stop` and `take` cleared for identity comparison across plans.
pub(crate) fn unplanned(file: &rowver::study::lock::File) -> rowver::study::lock::File {
    rowver::study::lock::File {
        stop: None,
        take: None,
        ..file.clone()
    }
}

/// Validates `--fill` eligibility and builds a `Fill` plan for `file`.
pub fn plan(
    file: Reader,
    texts: &crate::texts::Texts,
    lock: &Lock,
    asked: &[Events],
    kinds: &[String],
) -> Result<Fill, String> {
    let shown = file.path().display().to_string();
    let unread = match fits(file.header(), &shown, texts, lock, asked, kinds)? {
        Some(unread) => unread,
        None => unread(file.header(), &shown)?,
    };
    rows(file, kinds, &unread)
}

/// Partitions `file`'s rows by source file and records which holes of `kinds` should be re-read.
pub(crate) fn rows(
    file: Reader,
    kinds: &[String],
    unread: &HashSet<(String, String)>,
) -> Result<Fill, String> {
    let header = file.header();
    let made = &header["made"];
    let entries = file.entry().map_err(|e| rowver::plain(file.path(), &e))?;
    let short = || {
        format!("{}: its files hold more rows than it has: a bug in rvr, as the file was checked; please report it", file.path().display())
    };
    if entries.len() < header["data"]["rows"].as_u64().unwrap_or(0) as usize {
        return Err(short());
    }
    let mut files = HashMap::new();
    let mut at = 0;
    for listed in items(&header["data"]["files"]) {
        let n = listed["rows"].as_u64().unwrap_or(0) as usize;
        let (sample, path) = (
            listed["sample"].as_str().unwrap_or(""),
            listed["path"].as_str().unwrap_or(""),
        );
        let record = made["files"][sample]["files"][path].clone();
        let (asked, kept): (Vec<Value>, Vec<Value>) = items(&record["holes"])
            .iter()
            .cloned()
            .partition(|hole| kinds.iter().any(|k| hole["kind"] == k.as_str()));
        let read = asked.iter().map(crate::take::range).collect();
        let rows = at..at + n;
        if rows.end > entries.len() {
            return Err(short());
        }
        let unread = unread.contains(&(sample.to_owned(), path.to_owned()));
        let plan = Plan {
            rows,
            read,
            kept,
            record,
            unread,
        };
        files.insert((sample.to_owned(), path.to_owned()), plan);
        at += n;
    }
    Ok(Fill {
        file,
        files,
        entries,
        added: None,
    })
}

/// Spool layout for one input file during a fill: retained row slices and optional re-read index.
pub struct Laid {
    old: Vec<(usize, Range<usize>)>,
    read: Option<usize>,
}

/// Returns true if every re-read hole failed again with the exact same sequence of hole kinds.
pub(crate) fn same_kinds(filling: &Fill, lock: &Lock, reads: &[Input], read: &[Taken]) -> bool {
    reads.iter().zip(read).all(|(input, taken)| {
        let asked = |hole: &&Value| {
            let (first, last) = crate::take::range(hole);
            let mut ranges = input.ranges.iter().flatten();
            ranges.any(|range| (range.0, range.1) == (first, last))
        };
        let plan = filling.files.get(&input.key(lock));
        let was = plan.map_or(&[][..], |plan| items(&plan.record["holes"]));
        let was = was.iter().filter(asked).map(|hole| &hole["kind"]);
        was.eq(items(&taken.record["holes"])
            .iter()
            .map(|hole| &hole["kind"]))
    })
}

/// Assigns interleaved spool orders to retained row segments and hole ranges, returning `(inputs_to_read, layout)`.
pub(crate) fn laid(
    work: &[Input],
    lock: &Lock,
    plans: &HashMap<(String, String), Plan>,
    entries: &[i64],
) -> Result<(Vec<Input>, Vec<Laid>), String> {
    let (mut reads, mut all, mut order) = (Vec::new(), Vec::new(), 0);
    for input in work {
        let plan = plans.get(&input.key(lock)).ok_or_else(|| {
            format!("{} is not a file the press built on read (a bug in rvr: press with --full, and please report it)", input.file.at)
        })?;
        let (mut old, mut ranges, mut row) = (Vec::new(), Vec::new(), plan.rows.start);
        let here = &entries[plan.rows.clone()];
        let mut keep = |rows: Range<usize>, order: &mut usize| {
            old.push((*order, rows));
            *order += 1;
        };
        for &(first, last) in &plan.read {
            // Split retained rows around the hole's starting entry index.
            let before = plan.rows.start + here.partition_point(|e| (*e as u64) < first);
            if before > row {
                keep(row..before, &mut order);
            }
            ranges.push((first, last, order));
            order += 1;
            row = before;
        }
        if plan.rows.end > row {
            keep(row..plan.rows.end, &mut order);
        }
        let read = (!ranges.is_empty()).then(|| {
            let unsummed = plan.record.get("totals").is_none();
            reads.push(Input {
                ranges: Some(ranges),
                unsummed,
                ..input.clone()
            });
            reads.len() - 1
        });
        all.push(Laid { old, read });
    }
    Ok((reads, all))
}

/// Chunk-aligned retained segment: `(spool_order, row_range_in_old_file)`.
type Piece = ((usize, usize), Range<usize>);

/// Copies retained row segments for `columns` and `entry` from `fill.file` into `spool` in parallel,
/// decoding each intersecting chunk of the old file at most once per column (SPEC §7.6.2).
pub(crate) fn spool_old(
    spool: &write::Spool,
    fill: &Fill,
    columns: &[&str],
    laid: &[Laid],
    workers: usize,
) -> Result<(), String> {
    let file = &fill.file;
    let failed = |e: rowver::Error| rowver::plain(file.path(), &e);
    let old: Vec<&(usize, Range<usize>)> = laid
        .iter()
        .flat_map(|l| &l.old)
        .filter(|(_, rows)| !rows.is_empty())
        .collect();
    if old.is_empty() {
        return Ok(());
    }
    // Split each retained row segment at chunk boundaries and group pieces by chunk index.
    let spans = file.chunk_spans().map_err(failed)?;
    let mut chunks: BTreeMap<usize, Vec<Piece>> = BTreeMap::new();
    for (order, rows) in &old {
        let first = spans.partition_point(|(_, end)| *end <= rows.start);
        let held = spans[first..].iter();
        let held = held.take_while(|(start, _)| *start < rows.end);
        for (k, (start, end)) in held.enumerate() {
            let piece = *start.max(&rows.start)..*end.min(&rows.end);
            let pieces = chunks.entry(first + k).or_default();
            pieces.push(((*order, k), piece));
        }
    }
    let chunks: Vec<Vec<Piece>> = chunks.into_values().collect();
    rowver::parallel::map(&chunks, workers, |pieces| {
        pieces.iter().try_for_each(|(order, rows)| {
            let entries = write::array(&fill.entries[rows.clone()]);
            spool
                .add(columns.len(), *order, write::Values::Flat(entries))
                .map_err(failed)
        })
    })?;
    for (index, name) in columns.iter().enumerate() {
        rowver::parallel::map(&chunks, workers, |pieces| {
            // Decode the minimal contiguous row window needed for all pieces in this chunk once.
            let rows = || pieces.iter().map(|(_, rows)| rows);
            let from = rows().map(|rows| rows.start).min().unwrap_or_default();
            let to = rows().map(|rows| rows.end).max().unwrap_or_default();
            let held = file
                .slice(name, from, to)
                .map_err(failed)?
                .expect("the Plan copies only the columns the file has");
            let w = rvr_recipe::Kind::named(&held.kind)
                .expect("the file validator checked its kinds")
                .width();
            pieces.iter().try_for_each(|(order, rows)| {
                let piece = held
                    .rows(rows.start - from, rows.end - from)
                    .map_err(failed)?;
                let content = NumericBuffer {
                    count: piece.bytes.len() / w,
                    kind: piece.kind,
                    bytes: piece.bytes,
                };
                let values = match piece.offsets {
                    Some(offsets) => write::Values::Jagged {
                        counts: offsets.windows(2).map(|pair| pair[1] - pair[0]).collect(),
                        content,
                    },
                    None => write::Values::Flat(content),
                };
                spool.add(index, *order, values).map_err(failed)
            })
        })?;
    }
    Ok(())
}

/// Merges retained metadata and row counts with newly read hole/sample results for every input.
pub(crate) fn merged(
    work: &[Input],
    lock: &Lock,
    filling: &Fill,
    laid: &[Laid],
    read: Vec<Taken>,
    recipe: &rvr_recipe::Recipe,
) -> Result<Vec<Taken>, String> {
    let mut out = Vec::new();
    for (input, laid) in work.iter().zip(laid) {
        let plan = &filling.files[&input.key(lock)];
        let taken = laid.read.map(|at| &read[at]);
        // Newly added files use their freshly read record directly.
        let mut record = match (&plan.record, taken) {
            (Value::Null, Some(taken)) => taken.record.clone(),
            _ => plan.record.clone(),
        };
        let mut holes: Vec<Value> = plan.kept.clone();
        let old: usize = laid.old.iter().map(|(_, rows)| rows.len()).sum();
        let (mut rows, mut entries, mut cutflow) = (old, 0, Vec::new());
        if let Some(taken) = taken {
            (rows, entries, cutflow) = (old + taken.rows, taken.entries, taken.cutflow.clone());
            holes.extend_from_slice(items(&taken.record["holes"]));
            // Verify retained and re-read rows come from the same ROOT UUID (unless previously unread).
            match (&record["uuid"], &taken.record["uuid"]) {
                (Value::String(was), Value::String(now)) if was != now && !plan.unread => {
                    return Err(format!("{} is another ROOT file than the one the filled file read (its UUID was {was}, it is {now}): a bug in rvr, as the lock was checked against the file; please report it", input.file.at));
                }
                (_, now @ Value::String(_)) => record["uuid"] = now.clone(),
                _ => {}
            }
            // Accumulate per-file totals when adding newly read hole events to a previously read file.
            if !recipe.totals.is_empty() && !plan.record.is_null() {
                if let Some(now) = taken.record.get("totals") {
                    record["totals"] = summed(recipe, &input.file.at, &record["totals"], now)?;
                }
            }
        }
        holes.sort_by_key(|hole| hole["entries"][0].as_u64());
        let object = record
            .as_object_mut()
            .expect("a checked file record is an object");
        if holes.is_empty() {
            object.shift_remove("holes");
        } else {
            object.insert("holes".into(), holes.into());
        }
        let missing = missed(input, &ranges(&record));
        out.push(Taken {
            rows,
            record,
            entries,
            missing,
            cutflow,
        });
    }
    Ok(out)
}

/// Combines existing per-file totals `was` with newly read totals `now` (summing event totals and keeping auxiliary-tree totals).
fn summed(
    recipe: &rvr_recipe::Recipe,
    at: &str,
    was: &Value,
    now: &Value,
) -> Result<Value, String> {
    let mut sums = Map::new();
    for total in &recipe.totals {
        let name = &total.name;
        let (was, now) = (was[name].as_f64(), now[name].as_f64());
        let sum = match &total.tree {
            Some(_) => was.or(now).ok_or_else(|| format!("{at}: [totals] {name} is not in its record, and a fill of some of its entries does not read the tree it sums: press with --full"))?,
            None => was.unwrap_or(0.0) + now.unwrap_or(0.0),
        };
        if !sum.is_finite() {
            return Err(format!("{at}: [totals] {name}: its sum is not a finite number, as the total the file held and the one this fill read add up past what a double holds: mend [totals] {name} so that its events give smaller values, then press again, which presses every column"));
        }
        sums.insert(name.clone(), sum.into());
    }
    Ok(sums.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::Input;
    use rowver::study::lock::File;

    // SPEC 8.7; FORMAT 6
    #[test]
    fn a_fill_keeps_the_rows_around_each_hole_it_reads() {
        let pin = |at: &str| File {
            at: at.into(),
            bytes: 10,
            adler32: None,
            uuid: String::new(),
            entries: 10,
            stop: None,
            take: None,
        };
        let (file, other) = (pin("f.root"), pin("g.root"));
        let sample = rowver::study::lock::Sample {
            name: "s".into(),
            label: "s".into(),
            asked: Vec::new(),
            tree: "t".into(),
            branches: String::new(),
            events: Events::All,
            events_total: 20,
            events_read: 20,
            metadata: Default::default(),
            files: Vec::new(),
        };
        let lock = Lock {
            resolved: String::new(),
            samples_toml_sha256: String::new(),
            samples: vec![sample],
            branches: Vec::new(),
        };
        let input = |file: &File| Input {
            sample: 0,
            tree: "t".into(),
            file: file.clone(),
            read_at: file.at.clone(),
            chosen: None,
            kept: None,
            before: None,
            ranges: None,
            order: 0,
            unsummed: false,
        };
        let plan = |rows: std::ops::Range<usize>, read: Vec<(u64, u64)>| crate::fill::Plan {
            rows,
            read,
            kept: Vec::new(),
            record: Value::Null,
            unread: false,
        };
        let plans = HashMap::from([
            (
                ("s".to_string(), "f.root".to_string()),
                plan(0..5, vec![(3, 5), (6, 8)]),
            ),
            (("s".to_string(), "g.root".to_string()), plan(5..7, vec![])),
        ]);
        let entries = [0, 1, 2, 8, 9, 0, 1];
        let (reads, all) = laid(&[input(&file), input(&other)], &lock, &plans, &entries).unwrap();
        let old: Vec<Vec<String>> = all
            .iter()
            .map(|laid| {
                laid.old
                    .iter()
                    .map(|(order, rows)| {
                        format!("{order}: rows {rows:?} {:?}", &entries[rows.clone()])
                    })
                    .collect()
            })
            .collect();
        assert_eq!(
            old,
            [
                vec!["0: rows 0..3 [0, 1, 2]", "3: rows 3..5 [8, 9]"],
                vec!["4: rows 5..7 [0, 1]"]
            ]
        );
        assert_eq!(
            all.iter().map(|laid| laid.read).collect::<Vec<_>>(),
            [Some(0), None]
        );
        assert_eq!(
            reads.len(),
            1,
            "one input for f.root, reading both its holes"
        );
        assert_eq!(reads[0].ranges, Some(vec![(3, 5, 1), (6, 8, 2)]));
        // A file with no totals yet, all of whose chosen entries lay in holes, has its other
        // trees summed by the fill that first reads some of it, though it reads only some holes.
        assert!(reads[0].unsummed && crate::take::whole(&reads[0], 10));
        let mut summed = plans;
        summed
            .get_mut(&("s".to_string(), "f.root".to_string()))
            .unwrap()
            .record = serde_json::json!({"totals": {"w": 1.0}});
        let (reads, _) = laid(&[input(&file), input(&other)], &lock, &summed, &entries).unwrap();
        assert!(!reads[0].unsummed && !crate::take::whole(&reads[0], 10));
    }
}
