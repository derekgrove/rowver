//! Final assembly stage of a press: joins per-file outputs in `samples.lock` order, packs stored
//! columns from the spool (or copies reused columns), evaluates derived columns, signs the header,
//! and installs the finished `.rvr` file atomically (docs/SPEC.md §7.5.1, §7.7.3, §7.8).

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

/// Completed input data and writer hooks handed from `crate::core` to final assembly.
pub(crate) struct Done<'a> {
    /// Per-input summaries matching `plan.work` order.
    pub taken: Vec<Taken>,
    /// On-disk spool containing buffered kept column chunks.
    pub spool: &'a write::Spool,
    /// Press start timestamp for elapsed-time reporting.
    pub started: std::time::Instant,
    /// When true, fsync the finished file before renaming it into place.
    pub worth: bool,
    /// Wraps post-read write errors with resume instructions preserving the staging folder.
    pub stuck: &'a dyn Fn(String) -> String,
    /// Active press journal, notified immediately before atomic rename into place.
    pub journal: &'a crate::journal::Journal,
}

/// Aggregate entry, hole, and cutflow counts across all inputs in a press.
struct Tally {
    read: u64,
    /// Recorded holes paired with their owning sample name.
    holes: Vec<(String, Value)>,
    cutflow: Vec<u64>,
}

/// Aggregates row counts, `made.files` records, and missing entries for one sample while appending
/// its `data.files` entries to `listed`.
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

/// Aggregated sample metadata, file tables, and tallies ready for header construction.
struct Joined {
    /// Sample row counts for `data.samples`.
    samples: Vec<write::Sample>,
    /// Ordered file row counts for `data.files`.
    listed: Vec<Value>,
    /// Per-sample provenance map for `made.files`.
    files: Map<String, Value>,
    tally: Tally,
    /// Missing chosen entries per sample (in lock order).
    missing: Vec<u64>,
}

/// Joins all per-input `Taken` results into sample-level summaries, totals, and tallies.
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
        // Sum each sample's `[totals]` in file order starting from 0.0.
        for total in &plan.recipe.totals {
            let sum = records
                .values()
                .filter_map(|record| record["totals"][&total.name].as_f64())
                .fold(0.0, |sum, more| sum + more);
            if !sum.is_finite() {
                // Non-finite sample sum requires editing the recipe before re-pressing.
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
    // Emit `events_missing` on every sample iff the file has at least one hole.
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

/// Builds the ordered column `Source` list: copied from the earlier file when reused, otherwise
/// taken from the spool (or an empty typed column if zero rows were kept).
fn columns<'a>(
    plan: &'a Plan,
    spool: &'a write::Spool,
) -> Result<Vec<(String, write::Source<'a>)>, rowver::Error> {
    // Non-reused columns appear in the spool in recipe order.
    let mut spooled_index = 0;
    let mut out = Vec::with_capacity(plan.recipe.columns.len());
    for (index, ((name, _), (kind, listed))) in
        plan.recipe.columns.iter().zip(&plan.kinds).enumerate()
    {
        let source = match &plan.from {
            Base::Columns(earlier) if earlier.reused[index] => {
                write::Source::Copied(earlier.file(), name.clone())
            }
            _ => {
                let piece = spool.take(spooled_index)?;
                spooled_index += 1;
                piece.map_or_else(|| none(*kind, *listed), write::Source::Spooled)
            }
        };
        out.push((name.clone(), source));
    }
    Ok(out)
}

/// Builds an empty `write::Source` of type `kind` (flat or jagged according to `listed`).
fn none(kind: rvr_recipe::Kind, listed: bool) -> write::Source<'static> {
    let content = NumericBuffer {
        kind: kind.name().into(),
        count: 0,
        bytes: Vec::new(),
    };
    write::Source::Values(if listed {
        write::Values::Jagged {
            counts: Vec::new(),
            content,
        }
    } else {
        write::Values::Flat(content)
    })
}

/// Formats a write error for `path` without recovery instructions (which `Done::stuck` appends).
fn what(path: &Path, error: rowver::Error) -> String {
    match error {
        e @ (rowver::Error::Io(_) | rowver::Error::File(..)) => rowver::plain_what(path, &e),
        e => e.to_string(),
    }
}

/// Destination handle for written arrays: either a newly streamed file or an in-place edit (SPEC §8.12).
enum Target<'p> {
    New(write::Laid),
    InPlace(Box<rowver::change::Change<'p>>),
}

impl Target<'_> {
    /// Evaluates derived column metadata against the arrays written to this target.
    fn derived(&self, header: &Value, derived: &[(String, String)]) -> Result<Vec<Value>, String> {
        match self {
            Target::New(laid) => laid.derived(header, derived),
            Target::InPlace(change) => change.derived(header, derived),
        }
        .map_err(|e| e.to_string())
    }
}

/// Appends newly computed columns in place via `change`, returning the updated and sealed `data` section (SPEC §8.2, §8.12).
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

/// Debug-only fault-injection hook: replaces spooled entries with an empty array when `RVR_OTHER_ROWS` is set.
fn unlike(entry: write::Source) -> write::Source {
    #[cfg(debug_assertions)]
    if std::env::var_os("RVR_OTHER_ROWS").is_some() {
        return write::Source::Values(write::Values::Flat(write::array::<i64>(&[])));
    }
    entry
}

/// Collects previously kept entry slices in `data.files` order for verifying in-place row alignment.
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

/// Returns the spooled entry-index column (stored after the data columns in the spool), or empty if none.
fn entry<'a>(plan: &Plan, done: &Done<'a>, at: &Path) -> Result<write::Source<'a>, String> {
    let spooled = done.spool.take(plan.reading.len());
    Ok(match spooled.map_err(|e| (done.stuck)(what(at, e)))? {
        Some(spooled) => write::Source::Spooled(spooled),
        None => write::Source::Values(write::Values::Flat(write::array::<i64>(&[]))),
    })
}

/// Writes all column arrays (either streaming a new file to `staged` or appending in place), returning `data` and the `Target`.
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
            // Remove any leftover staged file from an earlier crash under the staging lock.
            let _ = std::fs::remove_file(staged);
            let (data, laid) =
                write::stream(rows, columns, plan.workers, staged).map_err(failed)?;
            return Ok((data, Target::New(laid)));
        }
    };
    let failed = |e| stuck(what(target, e));
    // Target file lock was acquired before reading and remains held (SPEC §8.12).
    let locked = plan.locked.as_ref().ok_or_else(|| {
        stuck("a press in place holds no lock on its file (a bug in rvr: please report it)".into())
    })?;
    // Reuse the header already validated under lock when building the plan.
    let mut change = rowver::change::Change::of(locked, earlier.file()).map_err(failed)?;
    // Verify newly computed rows match the existing file's sample and entry layout before modifying it.
    let data = &change.header()["data"];
    let read = kept_entries(plan, earlier, data);
    write::rows_agree(&samples, unlike(entry(plan, done, target)?), data, &read).map_err(|e| stuck(format!("{}: the rows read are not the file's rows: {e} (a bug in rvr; the file is as it was); please report it", target.display())))?;
    let data = added(plan, done.spool, &mut change).map_err(failed)?;
    Ok((data, Target::InPlace(Box::new(change))))
}

/// Builds the `made` provenance header section (excluding `made.sha256`, computed after `sample_cols`).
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
    // Insert keys in canonical `.rvr` header order.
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

/// Details of derived columns omitted after a late evaluation failure so stored work is still saved.
struct Underived {
    why: String,
    gone: Vec<String>,
}

/// Evaluates `[derived]` columns and writes their metadata into `header`. If evaluation fails after
/// reading inputs, omits the failing derived columns (preserving already-existing ones when `adding`)
/// so the newly pressed stored columns are not lost.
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
    // When adding columns with no new derived columns, a failure here is unexpected — preserve staged work.
    if adding && gone.is_empty() {
        return Err(stuck(format!("{target} could not be written: {why}")));
    }
    // If no input files were read, leave the existing target file untouched rather than dropping derived columns.
    if !matches!(plan.from, Base::Nothing) && plan.reads().is_empty() {
        return Err(format!(
            "{why}. {target} is as it was: put right what is said above and press again."
        ));
    }
    header["derived"] = json!({ "columns": held });
    crate::derive::without(header, &gone).map_err(|e| stuck(format!("{target} could not be written: {why}; and its [derived] lines could not be taken out of the recipe it carries, to write it without them: {e}")))?;
    Ok(Some(Underived { why, gone }))
}

/// Seals `header` onto `staged`, verifies no concurrent writer replaced `target`, and atomically renames it into place.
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
    // Refuse to overwrite a file created or swapped at `target` by another process since the press began (SPEC §8.12).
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
    // Sync before renaming whenever replacing an existing file or after a long press worth preserving.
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

/// Assembles, seals, signs, and writes the final `.rvr` file, returning the number of holes recorded.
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
    // Track signature transition text when modifying a file in place.
    let mut signed = None;
    match into {
        // Commit in-place header update under lock and rollback journal.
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

/// Prints the read-entry count and per-cut surviving counts (skipped for column-only reuse or zero new samples).
fn cutflow(plan: &Plan, tally: &Tally, missing: &[u64]) {
    // For incremental sample reuse, report totals over the newly pressed samples only.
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
    if plan.recipe.keep.is_empty() {
        println!("Read {read}; with no cuts, every one is kept.");
    } else {
        println!("Read {read}; kept after each cut:");
    }
    for (cut, kept) in plan.recipe.keep.iter().zip(&tally.cutflow) {
        println!("  {:30} {:>13}", cut.name, count(*kept));
    }
}

/// Prints the final summary line for the written `.rvr` file and lists any holes recorded.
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
