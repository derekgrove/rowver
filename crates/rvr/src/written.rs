//! The last of a press: every file read, the rows joined in the lock's order, the file's header
//! made, its columns packed from the spool (or copied from the earlier file), its derived columns
//! worked out, signed, and put in place whole (docs/SPEC.md §7.5.1, §7.7.3, §7.8).

use crate::plan::{Base, Plan};
use crate::samples::some;
use crate::take::{add, Taken};
use rowver::rvr::{grouped as count, items};
use rowver::study::lock::Sample;
use rowver::write;
use rowver::write::NumericBuffer;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::Path;

/// What the core hands over once every file is read.
pub(crate) struct Done<'a> {
    /// What each file of the Plan's `work` gave, in order.
    pub taken: Vec<Taken>,
    /// Where their kept values are.
    pub spool: &'a write::Spool,
    /// When the press began.
    pub started: std::time::Instant,
    /// Whether the file is made durable before it is put in place.
    pub worth: bool,
    /// What a failure that keeps what was read says.
    pub stuck: &'a dyn Fn(String) -> String,
    /// The press's journal, told when its file is about to be put in place.
    pub journal: &'a crate::journal::Journal,
}

/// What a press counts over every file.
struct Tally {
    read: u64,
    /// Every hole, with its sample.
    holes: Vec<(String, Value)>,
    cutflow: Vec<u64>,
}

/// How many events one sample kept, its file records, and the entries chosen in its holes; its
/// files added to `listed`, the `data.files` records.
fn joined(
    sample: &Sample,
    plan: &Plan,
    index: usize,
    taken: &mut impl Iterator<Item = Taken>,
    tally: &mut Tally,
    listed: &mut Vec<Value>,
) -> Result<(usize, Map<String, Value>, u64), String> {
    let (mut rows, mut records, mut missing) = (0, Map::new(), 0);
    for input in plan.work.iter().filter(|i| i.sample == index) {
        let taken = taken
            .next()
            .ok_or("a file was left unread (a bug in rvr: please report it)")?;
        add(&mut tally.cutflow, &taken.cutflow);
        tally.read += taken.entries;
        missing += taken.missing;
        for hole in items(&taken.record["holes"]) {
            tally.holes.push((sample.name.clone(), hole.clone()));
        }
        listed.push(json!({"sample": sample.name, "path": input.file.at, "rows": taken.rows}));
        records.insert(input.file.at.clone(), taken.record);
        rows += taken.rows;
    }
    Ok((rows, records, missing))
}

/// Every sample joined.
struct Joined {
    /// Each sample, with its rows.
    samples: Vec<write::Sample>,
    /// The `data.files` records, in order.
    listed: Vec<Value>,
    /// The `made.files` records, by sample.
    files: Map<String, Value>,
    tally: Tally,
    /// The entries chosen that each sample misses.
    missing: Vec<u64>,
}

/// The study's samples, and the records and the tally of their files, from what each file gave.
fn samples(plan: &Plan, taken: Vec<Taken>) -> Result<Joined, String> {
    let mut tally = Tally {
        read: 0,
        holes: Vec::new(),
        cutflow: vec![0; plan.recipe.keep.len()],
    };
    let (mut samples, mut listed) = (Vec::new(), Vec::new());
    let (mut files, mut missing) = (Map::new(), Vec::new());
    let mut taken = taken.into_iter();
    for (index, sample) in plan.lock.samples.iter().enumerate() {
        let (rows, records, lacks) =
            joined(sample, plan, index, &mut taken, &mut tally, &mut listed)?;
        samples.push(write::Sample {
            name: sample.name.clone(),
            label: sample.label.clone(),
            rows,
        });
        let mut metadata = sample.metadata.clone();
        metadata.insert("events_read".into(), (sample.events_read - lacks).into());
        metadata.insert("events_total".into(), sample.events_total.into());
        // A sample's totals are its files' totals summed, in their order, from 0.
        for total in &plan.recipe.totals {
            let sum = records
                .values()
                .filter_map(|record| record["totals"][&total.name].as_f64())
                .fold(0.0, |sum, more| sum + more);
            if !sum.is_finite() {
                // Pressed again, it would stop here again: the recipe is mended, and the press starts over.
                return Err(format!("[totals] {}: its sum over sample {} is not a finite number, as its files' totals add up past what a double holds: mend [totals] {} so that its events give smaller values, then press again, which starts over", total.name, sample.name, total.name));
            }
            metadata.insert(total.name.clone(), sum.into());
        }
        missing.push(lacks);
        files.insert(
            sample.name.clone(),
            json!({"events": plan.asked[index].record(), "files": records, "metadata": metadata}),
        );
    }
    // What each sample misses is said only in a file with holes, and then on every sample.
    if !tally.holes.is_empty() {
        for (sample, lacks) in plan.lock.samples.iter().zip(&missing) {
            files[&sample.name]["metadata"]["events_missing"] = (*lacks).into();
        }
    }
    Ok(Joined {
        samples,
        listed,
        files,
        tally,
        missing,
    })
}

/// Each stored column, copied from the earlier file or packed from the spool, of the Plan's kind
/// when no file kept an event of it.
fn columns<'a>(
    plan: &'a Plan,
    spool: &'a write::Spool,
) -> Result<Vec<(String, write::Source<'a>)>, rowver::Error> {
    // The columns read are in the spool in their order.
    let mut read = 0..;
    let sources = plan.recipe.columns.iter().zip(&plan.kinds).enumerate();
    sources
        .map(|(index, ((name, _), (kind, listed)))| {
            let source = match &plan.from {
                Base::Columns(earlier) if earlier.reused[index] => {
                    write::Source::Copied(earlier.file(), name.clone())
                }
                _ => spool
                    .take(read.next().unwrap_or_default())?
                    .map_or_else(|| none(*kind, *listed), write::Source::Spooled),
            };
            Ok((name.clone(), source))
        })
        .collect()
}

/// A column of no rows, of this kind, `listed` when each event has a list of them.
fn none(kind: rvr_recipe::Kind, listed: bool) -> write::Source<'static> {
    let content = NumericBuffer {
        kind: kind.name().into(),
        count: 0,
        bytes: Vec::new(),
    };
    write::Source::Values(match listed {
        true => write::Values::Jagged {
            counts: Vec::new(),
            content,
        },
        false => write::Values::Flat(content),
    })
}

/// What failed writing the file at `path`, or the file the failure names, without what to do:
/// a press says that (`Done::stuck`).
fn what(path: &Path, error: rowver::Error) -> String {
    match error {
        e @ (rowver::Error::Io(_) | rowver::Error::File(..)) => rowver::plain_what(path, &e),
        e => e.to_string(),
    }
}

/// Where a press writes its arrays: a new file, or the file it builds on, in place (SPEC §8.12).
enum Target<'p> {
    New(write::Laid),
    InPlace(Box<rowver::change::Change<'p>>),
}

impl Target<'_> {
    /// The records of `derived` under `header`, worked out from the arrays written.
    fn derived(&self, header: &Value, derived: &[(String, String)]) -> Result<Vec<Value>, String> {
        match self {
            Target::New(laid) => laid.derived(header, derived),
            Target::InPlace(change) => change.derived(header, derived),
        }
        .map_err(|e| e.to_string())
    }
}

/// The data section of a press that only adds columns to the file `change` changes, their arrays
/// written after the file's own (SPEC §8.2, §8.12): its records in the recipe's order.
fn added(
    plan: &Plan,
    spool: &write::Spool,
    change: &mut rowver::change::Change,
) -> Result<Value, rowver::Error> {
    let new = columns(plan, spool)?
        .into_iter()
        .filter(|(_, source)| !matches!(source, write::Source::Copied(..)))
        .collect();
    let packed = change.pack(new, plan.workers)?;
    let mut data = change.header()["data"].clone();
    let held = items(&data["cols"]).iter().chain(&packed);
    let records: HashMap<&str, &Value> = held
        .filter_map(|record| Some((record["name"].as_str()?, record)))
        .collect();
    let columns = plan.recipe.columns.iter();
    data["cols"] = columns
        .map(|(name, _)| records.get(name.as_str()).copied().cloned())
        .collect();
    write::data_sealed(&mut data)?;
    Ok(data)
}

/// The entries read, or, in a debug build as `RVR_OTHER_ROWS` asks, none: so that a test sees what
/// rows unlike the file's do.
fn unlike(entry: write::Source) -> write::Source {
    #[cfg(debug_assertions)]
    if std::env::var_os("RVR_OTHER_ROWS").is_some() {
        return write::Source::Values(write::Values::Flat(write::array::<i64>(&[])));
    }
    entry
}

/// The entries of each of the files `data` lists, in order, as the press building on `earlier` read
/// them from it (each file's with its input, or left with `earlier` when it is read no more).
fn kept_entries<'p>(
    plan: &'p Plan,
    earlier: &'p crate::reuse::Earlier,
    data: &Value,
) -> Vec<&'p [u64]> {
    let inputs = plan.work.iter();
    let inputs: HashMap<(String, String), &[u64]> = inputs
        .filter_map(|input| Some((input.key(&plan.lock), input.kept.as_deref()?)))
        .collect();
    items(&data["files"])
        .iter()
        .map(|file| {
            let key = (
                file["sample"].as_str().unwrap_or_default().to_owned(),
                file["path"].as_str().unwrap_or_default().to_owned(),
            );
            inputs
                .get(&key)
                .copied()
                .or_else(|| earlier.kept.get(&key).map(Vec::as_slice))
                .unwrap_or_default()
        })
        .collect()
}

/// The entries the press read, which the spool holds after its columns; what fails is of `at`.
fn entry<'a>(plan: &Plan, done: &Done<'a>, at: &Path) -> Result<write::Source<'a>, String> {
    let spooled = done.spool.take(plan.reading.len());
    Ok(match spooled.map_err(|e| (done.stuck)(what(at, e)))? {
        Some(spooled) => write::Source::Spooled(spooled),
        None => write::Source::Values(write::Values::Flat(write::array::<i64>(&[]))),
    })
}

/// Write the arrays of the file: its `data` section, and where they were written. `samples` and
/// `listed` are the rows of each sample and of each file.
fn arrays<'p>(
    plan: &'p Plan,
    done: &Done,
    staged: &Path,
    samples: Vec<write::Sample>,
    listed: Vec<Value>,
) -> Result<(Value, Target<'p>), String> {
    let (target, stuck) = (&plan.target, done.stuck);
    let earlier = match &plan.from {
        Base::Columns(earlier) if earlier.in_place => earlier,
        _ => {
            let failed = |e| stuck(what(staged, e));
            let rows = write::Rows {
                samples,
                files: listed,
                entry: entry(plan, done, staged)?,
                chunk_rows: plan.recipe.chunk_rows(),
            };
            let columns = columns(plan, done.spool).map_err(failed)?;
            // One left by a crash, perhaps with the file's permissions (0444), is rvr's own, under the staging lock.
            let _ = std::fs::remove_file(staged);
            let (data, laid) =
                write::stream(rows, columns, plan.workers, staged).map_err(failed)?;
            return Ok((data, Target::New(laid)));
        }
    };
    let failed = |e| stuck(what(target, e));
    // The file was locked before it was read, and is held still (SPEC §8.12).
    let locked = plan.locked.as_ref().ok_or_else(|| {
        stuck("a press in place holds no lock on its file (a bug in rvr: please report it)".into())
    })?;
    // Begun from the header the plan read under the lock, not read again.
    let mut change = rowver::change::Change::of(locked, earlier.file()).map_err(failed)?;
    // The rows read are the file's, in order, checked before anything is written: their
    // entries against the file's, read and checked against its record as the plan was made.
    let data = &change.header()["data"];
    let read = kept_entries(plan, earlier, data);
    write::rows_agree(&samples, unlike(entry(plan, done, target)?), data, &read).map_err(|e| stuck(format!("{}: the rows read are not the file's rows: {e} (a bug in rvr; the file is as it was); please report it", target.display())))?;
    let data = added(plan, done.spool, &mut change).map_err(failed)?;
    Ok((data, Target::InPlace(Box::new(change))))
}

/// The file's `made` section, but for its checksum: what the press was given, and `files`, the
/// records of what it read.
fn made(plan: &Plan, files: Map<String, Value>) -> Value {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let text = |text: &str| json!({"sha256": write::text_checksum(text), "text": text});
    let mut recipe = text(&plan.texts.recipe);
    recipe["format"] = "rvr-recipe".into();
    recipe["columns"] = plan
        .recipe
        .columns
        .iter()
        .map(|(n, _)| n.as_str())
        .collect();
    // The keys are written in the order they are put in.
    let mut made = json!({ "study": plan.study });
    if let Some(title) = &plan.recipe.title {
        made["title"] = title.as_str().into();
    }
    made["built"] = voms_proxy::utc(now).into();
    made["by"] = concat!("rvr ", env!("CARGO_PKG_VERSION")).into();
    made["toolchain"] = plan.toolchain.clone();
    made["recipe"] = recipe;
    made["samples"] = text(&plan.texts.samples);
    made["lock"] = text(&plan.texts.lock);
    made["files"] = files.into();
    made
}

/// Derived columns that could not be worked out: why, and those the file is written without.
struct Underived {
    why: String,
    gone: Vec<String>,
}

/// Put the records of the recipe's derived columns in `header`, worked out once, from the arrays
/// laid for the file. When one fails, the file is written without them, so that what was read is
/// kept; a press that only adds columns (`adding`) keeps those the file held, of the same
/// expressions.
fn derive(
    plan: &Plan,
    into: &Target,
    adding: bool,
    header: &mut Value,
    stuck: &dyn Fn(String) -> String,
) -> Result<Option<Underived>, String> {
    let wanted = &plan.recipe.derived;
    if wanted.is_empty() {
        return Ok(None);
    }
    let worked = into.derived(header, wanted).and_then(|records| {
        header["derived"] = json!({ "columns": records });
        crate::derive::sealed(header, None)
    });
    let Err(why) = worked else {
        return Ok(None);
    };
    let target = plan.target.display();
    let old = match &plan.from {
        Base::Columns(earlier) if adding => items(&earlier.file().header()["derived"]["columns"]),
        _ => &[],
    };
    let (mut held, mut gone) = (Vec::new(), Vec::new());
    for (name, expression) in wanted {
        let same =
            |r: &&Value| r["name"] == name.as_str() && r["expression"] == expression.as_str();
        match old.iter().find(same) {
            Some(record) => held.push(record.clone()),
            None => gone.push(name.clone()),
        }
    }
    // Adding, every derived column it held is the recipe's (SPEC §8.2): with none new, what
    // failed is not one of them, and the press keeps what it read.
    if adding && gone.is_empty() {
        return Err(stuck(format!("{target} could not be written: {why}")));
    }
    // Built on the file with nothing read, writing would keep nothing: it is left as it was.
    if !matches!(plan.from, Base::Nothing) && plan.reads().is_empty() {
        return Err(format!(
            "{why}. {target} is as it was: put right what is said above and press again."
        ));
    }
    header["derived"] = json!({ "columns": held });
    crate::derive::without(header, &gone).map_err(|e| stuck(format!("{target} could not be written: {why}; and its [derived] lines could not be taken out of the recipe it carries, to write it without them: {e}")))?;
    Ok(Some(Underived { why, gone }))
}

/// Seal the file `staged`, whose arrays are `laid`, with `header`, and put it at the target.
fn put(
    plan: &Plan,
    done: &Done,
    staged: &Path,
    header: &mut Value,
    laid: write::Laid,
) -> Result<(), String> {
    let target = &plan.target;
    let write = || {
        crate::derive::sealed(header, plan.signer.as_ref())
            .map_err(|why| format!("{} could not be written: {why}", target.display()))?;
        write::write_laid(header, laid).map_err(|e| what(staged, e))
    };
    // Not over a file another program moved there since the press locked the one it read,
    // nor, where it holds no lock, over anything the path leads to, or anything else another
    // program put there since the press began (SPEC §8.12).
    let placed_at = std::cell::Cell::new(None);
    let ready = || {
        match &plan.locked {
            Some(locked) => locked.there().map_err(|e| e.to_string())?,
            None if std::fs::metadata(target).is_ok() || crate::plan::standing(target).is_some_and(|now| plan.found != Some(now)) => return Err(format!("{} was put there by another program while rvr pressed it, and is left as it is: move it away", target.display())),
            None => {}
        }
        placed_at.set(done.journal.placing(staged));
        Ok(())
    };
    // A press of more than a few seconds is on disk before what would carry it on goes. A file it
    // replaces may have taken hours to press: the new one is on disk before it goes.
    let sync = done.worth || plan.locked.is_some();
    let put = crate::files::in_place(staged, target, sync, write, ready, |at, e| {
        what(at, e.into())
    });
    if let (Err(_), Some(at)) = (&put, placed_at.get()) {
        done.journal.unplaced(at);
    }
    put.map_err(done.stuck)?;
    if sync {
        let _ = std::fs::File::open(rowver::change::folder(target)).and_then(|f| f.sync_all());
    }
    Ok(())
}

/// Write the file the Plan presses, from what every file gave: the number of holes it has.
pub(crate) fn write(plan: &Plan, mut done: Done) -> Result<usize, String> {
    let (target, stuck, signer) = (&plan.target, done.stuck, plan.signer.as_ref());
    let staged = plan.staging.join("pressed.rvr");
    let joined = samples(plan, std::mem::take(&mut done.taken))?;
    let (mut data, into) = arrays(plan, &done, &staged, joined.samples, joined.listed)?;
    let failed = |e: rowver::Error| e.to_string();
    let mut made = made(plan, joined.files);
    let names: Vec<&str> = plan.lock.samples.iter().map(|s| s.name.as_str()).collect();
    let columns = plan.recipe.columns.iter();
    let columns: Vec<&str> = columns.map(|(name, _)| name.as_str()).collect();
    data["sample_cols"] = write::sample_cols(&names, &made["files"], &columns)
        .map_err(failed)?
        .into();
    made["sha256"] = write::made_checksum(&made).map_err(failed)?.into();
    let rows = data["rows"].as_u64().unwrap_or(0);
    let mut header = json!({"rowver": rowver::VERSION, "data": data, "made": made});
    let in_place = matches!(into, Target::InPlace(_));
    let adding = in_place || (plan.anew.is_some() && matches!(plan.from, Base::Columns(_)));
    let underived = derive(plan, &into, adding, &mut header, stuck)?;
    if let Some(root) = header.as_object_mut() {
        root.extend(plan.tools.clone());
    }
    // In place, whose signature it replaces is said, when it had one or has one now.
    let mut signed = None;
    match into {
        // Made in the file itself, under its lock and journal: put back as it was if cut short (or its header refused).
        Target::InPlace(change) => {
            let was = change.header().get("signature");
            let was = was.map(|s| s["key"].as_str().unwrap_or_default().to_owned());
            if signer.is_some() || was.is_some() {
                signed = Some(crate::key::resigned(signer, was.as_deref()));
            }
            crate::derive::signed(&mut header, signer).map_err(|why| {
                stuck(format!("{} could not be written: {why}", target.display()))
            })?;
            change.finish(&header).map_err(|e| stuck(what(target, e)))?;
        }
        Target::New(laid) => put(plan, &done, &staged, &mut header, laid)?,
    }
    match underived {
        Some(Underived { why, gone }) if adding => {
            let signature = signed.map_or_else(String::new, |signed| format!(" It is {signed}."));
            return Err(format!("{why}. {} is written without the new derived columns {}, keeping those it held and what was read: put right what is said above and press again, which adds them and reads no input.{signature}", target.display(), gone.join(", ")));
        }
        Some(Underived { why, .. }) => return Err(format!("{why}. {} is written without its derived columns, so that what was read is kept: put right what is said above and press again, which, by the same rvr, adds them and reads no input.", target.display())),
        None => {}
    }
    cutflow(plan, &joined.tally, &joined.missing);
    match (&signed, signer) {
        (Some(signed), _) => println!("{}{}.", signed[..1].to_uppercase(), &signed[1..]),
        (None, Some(secret)) => println!(
            "Signed with your key {}",
            crate::key::short(&rowver::sign::public_key(secret))
        ),
        (None, None) => {}
    }
    said(plan, &joined.tally.holes, rows, in_place, done.started);
    Ok(joined.tally.holes.len())
}

/// Say how many entries a press that wrote its file read, and how many each cut kept; nothing when
/// it built on a file's columns, or read no sample.
fn cutflow(plan: &Plan, tally: &Tally, missing: &[u64]) {
    // Building on a file of other samples, what was read is the new samples'.
    let added = match &plan.from {
        Base::Columns(_) => return,
        Base::Samples(fill) => fill.added.as_deref(),
        _ => None,
    };
    if added.is_some_and(<[String]>::is_empty) {
        return;
    }
    let read_now = |name: &String| added.is_none_or(|added| added.contains(name));
    let samples = plan.lock.samples.iter().zip(missing);
    let lacks: u64 = samples
        .filter(|(sample, _)| read_now(&sample.name))
        .map(|(_, missing)| missing)
        .sum();
    let entries = |n: u64| some(n as usize, "entry", "entries");
    let read = match lacks {
        _ if matches!(plan.from, Base::Holes(_)) => format!("{} in the holes", entries(tally.read)),
        0 => entries(tally.read),
        lacks => format!("{} of {}", count(tally.read), entries(tally.read + lacks)),
    };
    let read = match added {
        Some(added) => format!("{read} of the new {}", crate::core::named(added)),
        None => read,
    };
    match plan.recipe.keep.is_empty() {
        true => println!("Read {read}; with no cuts, every one is kept."),
        false => println!("Read {read}; kept after each cut:"),
    }
    for (cut, kept) in plan.recipe.keep.iter().zip(&tally.cutflow) {
        println!("  {:30} {:>13}", cut.name, count(*kept));
    }
}

/// Say the file a press wrote, `in_place` or anew, and its holes, each with its sample.
fn said(
    plan: &Plan,
    holes: &[(String, Value)],
    rows: u64,
    in_place: bool,
    started: std::time::Instant,
) {
    let target = &plan.target;
    let with = match holes.len() {
        0 => ".".to_string(),
        n => format!(", with {}:", some(n, "hole", "holes")),
    };
    let derived = match plan.recipe.derived.len() {
        0 => String::new(),
        n => format!(" and {n} derived"),
    };
    if let Some(why) = &plan.anew {
        crate::told_anew(target, why, false);
    }
    let bytes = std::fs::metadata(target).map_or(0, |m| m.len());
    println!(
        "Wrote {}{} ({}, {}{derived}, {:.1} MB) in {:.1} s{with}",
        target.display(),
        if in_place { " in place" } else { "" },
        some(rows as usize, "row", "rows"),
        some(plan.recipe.columns.len(), "column", "columns"),
        bytes as f64 / 1e6,
        started.elapsed().as_secs_f64()
    );
    for (sample, hole) in holes {
        let kind = hole["kind"].as_str().unwrap_or("");
        println!(
            "  {kind:11} {sample}  {}",
            hole["why"].as_str().unwrap_or("")
        );
    }
    if !holes.is_empty() {
        println!("rvr press --fill reads them again once they can be read.");
    }
}
