//! Per-file event reading during a press (docs/SPEC.md §4.2, §7.2): verifies each ROOT file
//! against `samples.lock`, reads chosen entries in chunks, evaluates cuts, totals, and stored
//! columns, and spools kept rows. Unreadable files become holes; recipe data errors abort the press.

use crate::gather::{
    add_to, derived_tried, gather, held_lengths, kept, put_back, spooled, stored, summed, Gathered,
};
use crate::held::{spans, Held};
use crate::holes::{fault_of, Failed, Fault};
use crate::open::{entries as located, hint, mentioned, open, Branches, Reach};
use crate::plan::{Input, Output, Shape};
use crate::samples::remote::STOPPED;
use crate::samples::resolve;
use hep_root::{RootFile, Tree};
use rowver::parallel::lock;
use rowver::rvr::items;
use rowver::study::lock::Branch;
use rowver::write;
use rvr_recipe::{Columns, Constant, Picked, Recipe, Scope};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Range;
use std::sync::atomic::Ordering;
use std::sync::Mutex;

/// Default number of entries processed per chunk.
pub(crate) const CHUNK: u64 = 50_000;

/// Returns `CHUNK`, or `RVR_RUN` in debug builds (logged once) so tests can exercise custom chunk sizes.
fn chunk() -> u64 {
    #[cfg(debug_assertions)]
    if let Some(n) = std::env::var("RVR_RUN")
        .ok()
        .and_then(|n| n.parse().ok())
        .filter(|n| *n > 0)
    {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| eprintln!("rvr (a debug build): RVR_RUN: runs of {n} entries"));
        return n;
    }
    CHUNK
}

/// Memory threshold (16 MiB) before flushing buffered kept column values to the on-disk spool.
const SPOOLED: usize = 16 << 20;

/// Maximum entry gap bridged within one local read chunk for sparse random sampling.
/// Remote files bridge up to a full `CHUNK` because an extra HTTP request costs ~10 MB of baskets
/// (measured on CMS Open Data, 2026-10-18).
const GAP: u64 = 2_000;

/// Immutable context and shared handles passed to every worker reading input files.
pub(crate) struct Shared<'a> {
    /// Recipe evaluated by this press.
    pub recipe: &'a Recipe,
    /// Stored columns to evaluate, each paired with its resolved shape.
    pub outputs: Vec<Output<'a>>,
    /// Resolved shapes of derived columns for trial evaluation.
    pub derived: &'a [Shape],
    /// Local/remote file-opening context and counters.
    pub reach: Reach<'a>,
    /// All identifiers mentioned by the recipe, used for remote basket prefetching.
    pub mentions: &'a BTreeSet<String>,
    /// Per-sample map of branches whose types must match `samples.lock` on open.
    pub checked: &'a [HashMap<String, Branch>],
    /// Shared on-disk spool receiving kept column chunks.
    pub spool: &'a write::Spool,
    /// Checkpoint journal for resumable presses.
    pub journal: &'a crate::journal::Journal,
    /// Whether completed inputs are recorded in the journal.
    pub carries: bool,
    /// Shared progress bar counters.
    pub counts: &'a crate::progress::Counts,
    /// Sample indices whose derived columns have already been trial-evaluated on kept rows.
    pub tried: Mutex<BTreeSet<usize>>,
    /// Debug-only crash-injection hook: abort after checkpointing this many inputs.
    #[cfg(debug_assertions)]
    pub stop_after: Option<usize>,
}

/// Summary of one processed input file (its kept values have already been flushed to the spool).
pub(crate) struct Taken {
    /// Number of kept rows.
    pub(crate) rows: usize,
    /// File entry recorded under `made.files` (including totals and any holes).
    pub(crate) record: Value,
    /// Number of chosen entries actually read (excluding holes).
    pub(crate) entries: u64,
    /// Number of chosen entries skipped due to holes.
    pub(crate) missing: u64,
    /// Cumulative surviving event counts after each cut.
    pub(crate) cutflow: Vec<u64>,
}

/// Splits entry range `[from, to)` into `[first, last)` chunks of at most `chunk` entries, breaking
/// sparse `chosen` lists wherever consecutive entries are at least `gap` apart.
fn runs(from: u64, to: u64, chosen: Option<&[u64]>, gap: u64, chunk: u64) -> Vec<(u64, u64)> {
    let Some(chosen) = chosen else {
        let starts = (from..to).step_by(chunk as usize);
        return starts.map(|first| (first, to.min(first + chunk))).collect();
    };
    let mut runs: Vec<(u64, u64)> = Vec::new();
    for &e in chosen {
        match runs.last_mut() {
            Some((first, last)) if e - *last < gap && e + 1 - *first <= chunk => *last = e + 1,
            _ => runs.push((e, e + 1)),
        }
    }
    runs
}

/// Returns whether processing `input` should also sum secondary-tree `[totals]` (true on full reads
/// or unsummed fills, never when adding columns to an earlier file).
pub(crate) fn whole(input: &Input, entries: u64) -> bool {
    input.kept.is_none()
        && (input.unsummed
            || input
                .ranges
                .as_ref()
                .is_none_or(|r| matches!(r[..], [(0, to, _)] if to >= entries)))
}

/// Returns the subslice of sorted `entries` falling within `[first, last)`.
fn within(entries: &[u64], first: u64, last: u64) -> &[u64] {
    let from = entries.partition_point(|entry| *entry < first);
    let to = entries.partition_point(|entry| *entry < last);
    &entries[from..to.max(from)]
}

/// Counts how many selected entries of `input` fall within `[first, last)`.
pub(crate) fn chosen_in(input: &Input, first: u64, last: u64) -> u64 {
    match &input.chosen {
        Some(chosen) => within(chosen, first, last).len() as u64,
        None => last.saturating_sub(first),
    }
}

/// Counts how many selected entries of `input` fall within the given `[first, last)` `holes`.
pub(crate) fn missed(input: &Input, holes: &[(u64, u64)]) -> u64 {
    holes
        .iter()
        .map(|(first, last)| chosen_in(input, *first, *last))
        .sum()
}

/// Returns the exclusive entry limit for `input` (`stop` if set, otherwise total entries).
fn limit(input: &Input) -> u64 {
    input.file.stop.unwrap_or(input.file.entries)
}

/// Counts total selected entries `input` is scheduled to read (either its fill ranges or `0..limit`).
pub(crate) fn chosen_of(input: &Input) -> u64 {
    match &input.ranges {
        Some(ranges) => ranges
            .iter()
            .map(|(first, last, _)| chosen_in(input, *first, *last))
            .sum(),
        None => chosen_in(input, 0, limit(input)),
    }
}

/// Builds the base `made.files` JSON object for `input` from its lock metadata and event selection.
fn planned(input: &Input) -> Value {
    let mut record =
        json!({"tree": input.tree, "uuid": input.file.uuid, "entries": input.file.entries});
    if let Some(stop) = input.file.stop {
        record["stop"] = stop.into();
    }
    if let Some(chosen) = &input.chosen {
        record["take"] = chosen.len().into();
    }
    record
}

/// Classifies `failed` as a recordable hole (`Ok`) or a fatal press error (`Err`).
/// When adding columns to an earlier file, any read error is fatal so no new holes are introduced.
fn hole_or_end(mut failed: Failed, input: &Input) -> Result<Failed, Failed> {
    if failed.fault.kind().is_some() && input.kept.is_some() {
        failed.why += " Building on the earlier file, a file that cannot be read stops the press (rvr press --full starts over, and makes holes of it).";
        return Err(failed);
    }
    match failed.fault.kind() {
        Some(_) => Ok(failed),
        None => Err(failed),
    }
}

/// Serializes one `(first, last, failed)` hole into its `.rvr` header JSON representation.
fn hole((first, last, failed): &(u64, u64, Failed)) -> Value {
    json!({"entries": [first, last], "kind": failed.fault.kind(), "why": failed.why})
}

/// Extracts `(first, last)` entry bounds from a serialized hole object.
pub(crate) fn range(hole: &Value) -> (u64, u64) {
    let entry = |at: usize| hole["entries"][at].as_u64().unwrap_or(0);
    (entry(0), entry(1))
}

/// Extracts all `(first, last)` hole ranges from a `made.files` file record.
pub(crate) fn ranges(record: &Value) -> Vec<(u64, u64)> {
    items(&record["holes"]).iter().map(range).collect()
}

/// Appends a trailing period to `text` unless it already ends with sentence punctuation.
pub(crate) fn sentence(text: &str) -> String {
    if text.ends_with(['.', '?', '!']) {
        text.to_string()
    } else {
        format!("{text}.")
    }
}

/// Constructs an empty `Taken` summary for an unread or zero-kept file.
fn nothing(recipe: &Recipe, record: Value, missing: u64) -> Taken {
    Taken {
        rows: 0,
        record,
        entries: 0,
        missing,
        cutflow: vec![0; recipe.keep.len()],
    }
}

/// Turns an open/totals failure into file-level holes, or aborts with `Fault::Needed` if a
/// zero-entry file required for `[totals]` cannot be represented as a hole.
fn unread(
    shared: &Shared,
    input: &Input,
    to_read: &[(u64, u64, usize)],
    failed: Failed,
) -> Result<Taken, Failed> {
    let (at, chosen) = (&input.file.at, chosen_of(input));
    let failed = hole_or_end(failed, input)?;
    if !shared.recipe.totals.is_empty()
        && rowver::rvr::read_file(chosen, chosen, input.chosen.is_some())
    {
        let why = match failed.fault {
            Fault::Gone => format!("{at} no longer exists: put it back (if it moved, run rvr samples resolve samples.toml again)"),
            _ if failed.why.contains(at.as_str()) => failed.why,
            _ => format!("{at}: {}", failed.why),
        };
        return Err(Failed::new(Fault::Needed, format!("{} The press reads it for the recipe's [totals] (each file it reads holds them, as a total over another of its trees holds that tree's sum), and as samples.lock gives it no entries, there is none to make a hole of: it cannot be left out.", sentence(&why))));
    }
    let ranges = to_read
        .iter()
        .filter(|(from, to, _)| chosen_in(input, *from, *to) > 0);
    let holes: Vec<Value> = ranges
        .map(|&(from, to, _)| hole(&(from, to, failed.clone())))
        .collect();
    let mut record = planned(input);
    if !holes.is_empty() {
        record["holes"] = holes.into();
    }
    Ok(nothing(shared.recipe, record, chosen))
}

/// Opens `input`, resolves its tree, and verifies its entry count and referenced branch schemas against `samples.lock`.
fn opened(shared: &Shared, input: &Input) -> Result<(RootFile<Held>, Tree, u64), Failed> {
    let at = &input.file.at;
    let then = if input.kept.is_some() {
        "press again"
    } else {
        "run rvr press --fill"
    };
    let file = open(
        &shared.reach,
        &input.file,
        &input.read_at,
        (then, "rvr press"),
    )?;
    let tree = file.tree_at(&input.tree).map_err(|e| match e {
        hep_root::Error::KeyNotFound(_) => Failed::new(Fault::Changed, format!("{at}: it has no tree {:?}, which samples.lock recorded. Run rvr samples resolve samples.toml and review the new lock.", input.tree)),
        e => Failed::new(fault_of(&e, file.source().inner().seen()), format!("{at}: its tree {:?}: {e}", input.tree)),
    })?;
    let total = tree.entries.max(0) as u64;
    if input.file.entries != total {
        return Err(Failed::new(Fault::Changed, format!("{at}: its tree {} has {total} entries, not the {} samples.lock recorded. Run rvr samples resolve samples.toml and review the new lock.", input.tree, input.file.entries)));
    }
    // Verify only the branches this recipe reads; unreferenced branches (e.g. run-specific HLT triggers) may vary.
    let want = &shared.checked[input.sample];
    let have = if want.is_empty() {
        Vec::new()
    } else {
        resolve::branches_named(&tree, |name| want.contains_key(name))
    };
    let differ = resolve::differ(want.values(), have.iter());
    if !differ.is_empty() {
        return Err(Failed::new(Fault::Changed, format!("{at}: of the branches the recipe reads, its tree is not as its sample's first file is ({differ}). Name the files that differ in a sample of their own, run rvr samples resolve samples.toml, then rvr press.")));
    }
    let entries = input.file.stop.map_or(total, |stop| stop.min(total));
    Ok((file, tree, entries))
}

/// Evaluates `[totals]` defined over secondary trees in `file`. Missing trees/branches or
/// unsupported branch types abort the press (`Fault::Data`); byte-read failures become holes.
fn other_totals(
    shared: &Shared,
    input: &Input,
    file: &RootFile<Held>,
    sample: &BTreeMap<String, Constant>,
) -> Result<Vec<(String, f64)>, Failed> {
    let at = &input.file.at;
    let seen = || file.source().inner().seen();
    let mut sums = Vec::new();
    for total in &shared.recipe.totals {
        let Some(name) = &total.tree else { continue };
        let place = format!("{at}: [totals] {}", total.name);
        let other = file.tree_at(name).map_err(|e| match e {
            hep_root::Error::KeyNotFound(_) => Failed::new(Fault::Data, format!("{place} sums the tree {name:?}, which this file does not have: total a tree every file of its samples has, or name the files that have it in a sample of their own")),
            e => Failed::new(fault_of(&e, seen()), format!("{place}: its tree {name:?}: {e}")),
        })?;
        let n = other.entries.max(0) as usize;
        let (defines, branches) = (BTreeMap::new(), Branches::over(file, &other, 0, n as i64));
        let mut sum = 0.0;
        let mut work = |run: &dyn Columns, from: usize, to: usize| {
            let array = Scope::new(run, sample, &defines)
                .evaluate(&total.value)
                .and_then(|v| rvr_recipe::per_event(v, to - from));
            add_to(&mut sum, &total.name, array)
        };
        if let Err((why, part)) = rvr_recipe::over_runs(&branches, n, &mut work) {
            let failure = branches.failure();
            let missing = why.missing().map(str::to_owned);
            return Err(match (failure, missing, why.1) {
                (Some(hep_root::Error::Unsupported(e)), ..) => Failed::new(Fault::Data, format!("{place}: a branch of its tree {name:?} is of a type rvr cannot read here ({e}): total a branch rvr reads in every file")),
                (Some(e), ..) => Failed::new(fault_of(&e, seen()), format!("{at}: tree {name:?}, {}: {}", located(&why, 0, &part), why.0)),
                (None, Some(branch), _) => Failed::new(Fault::Data, format!("{place}: its tree {name:?} has no branch {branch}: total a branch every file has, or name the files that have it in a sample of their own")),
                (None, None, Some(_)) => Failed::new(Fault::Data, format!("{at}: tree {name:?}, {}: {}", located(&why, 0, &part), why.0)),
                // Secondary trees are not recorded in `samples.lock`, so type mismatches surface here.
                (None, None, None) => Failed::new(Fault::Data, format!("{at}: tree {name:?}: {}. A total over another tree is evaluated as each file is read: change it to return one number per entry of that tree", why.0.trim_end_matches('.'))),
            });
        }
        sums.push((total.name.clone(), sum));
    }
    Ok(sums)
}

/// Evaluates and gathers all scheduled stored columns for `scope`, rolling back all buffers if any fails.
fn columns(
    shared: &Shared,
    scope: &Scope,
    events: usize,
    gathered: &mut [Gathered],
) -> rvr_recipe::Result<()> {
    let before = held_lengths(gathered);
    let mut outputs = shared.outputs.iter().zip(gathered.iter_mut());
    let done = outputs.try_for_each(|((column, _), gathered)| {
        let array = stored(shared.recipe, scope, column, events)?;
        gather(gathered, array).map_err(rvr_recipe::problem)
    });
    if done.is_err() {
        put_back(gathered, &before);
    }
    done
}

/// Translates a recipe error and sub-range from picked-row coordinates back to chunk-row coordinates.
pub(crate) fn unpicked(
    positions: &[usize],
) -> impl Fn((rvr_recipe::Error, Range<usize>)) -> (rvr_recipe::Error, Range<usize>) + '_ {
    move |(error, part)| {
        let event = error.1.map(|row| positions[row]);
        let error = error.of_event(event);
        let part = if part.is_empty() {
            0..0
        } else {
            positions[part.start]..positions[part.end - 1] + 1
        };
        (error, part)
    }
}

/// Accumulated row count, holes, cutflow, and main-tree totals from reading one input file.
struct Read {
    rows: usize,
    holes: Vec<(u64, u64, Failed)>,
    cutflow: Vec<u64>,
    totals: Vec<f64>,
}

/// Stateful per-file reader accumulating buffered stored columns and entry indices between spool flushes.
struct Reading<'a> {
    shared: &'a Shared<'a>,
    input: &'a Input,
    /// Sample metadata constants (including `file`).
    sample: &'a BTreeMap<String, Constant>,
    file: &'a RootFile<Held>,
    tree: &'a Tree,
    /// Branches to prefetch per chunk for remote files (`None` for local files).
    ahead: Option<Vec<&'a hep_root::Branch>>,
    /// Buffered stored columns and source entry numbers awaiting the next spool flush.
    gathered: Vec<Gathered>,
    entry: Vec<i64>,
    read: Read,
}

impl<'a> Reading<'a> {
    /// Initializes an empty `Reading` state for `input`'s open `file` and `tree`.
    fn new(
        shared: &'a Shared<'a>,
        input: &'a Input,
        sample: &'a BTreeMap<String, Constant>,
        file: &'a RootFile<Held>,
        tree: &'a Tree,
    ) -> Self {
        let recipe = shared.recipe;
        let ahead = input.file.at.contains("://").then(|| {
            let branches = tree.walk().into_iter().map(|(_, branch)| branch);
            branches
                .filter(|branch| {
                    hep_root::columns::Kind::of(branch).is_ok()
                        && mentioned(shared.mentions, sample, &branch.name)
                })
                .collect()
        });
        let columns = shared.outputs.iter();
        Reading {
            shared,
            input,
            sample,
            file,
            tree,
            ahead,
            gathered: columns
                .map(|((name, _), kind)| Gathered::new(name, *kind))
                .collect(),
            entry: Vec::new(),
            read: Read {
                rows: 0,
                holes: Vec::new(),
                cutflow: vec![0; recipe.keep.len()],
                totals: vec![0.0; recipe.totals.iter().filter(|t| t.tree.is_none()).count()],
            },
        }
    }

    /// Processes each `(from, to, order)` range in chunks, spooling kept rows and advancing `progressed`.
    fn ranges(
        mut self,
        entries: u64,
        to_read: &[(u64, u64, usize)],
        progressed: &mut u64,
    ) -> Result<Read, Failed> {
        let input = self.input;
        let gap = if self.ahead.is_some() { chunk() } else { GAP };
        // When adding columns to an earlier file, read only its previously kept entries directly.
        let picks = input.kept.as_deref().or(input.chosen.as_deref());
        'ranges: for (at, &(from, to, order)) in to_read.iter().enumerate() {
            let (to, mut piece) = (to.min(entries), 0);
            let here = picks.map(|picks| within(picks, from, to));
            for (first, last) in runs(from, to, here, gap, chunk()) {
                if self.shared.reach.watch.stop.load(Ordering::Acquire) {
                    return Err(Failed::new(Fault::Stopped, STOPPED));
                }
                let kept = match self.run(first, last, picks) {
                    Ok(kept) => kept,
                    Err(failed) => {
                        let failed = hole_or_end(failed, input)?;
                        // Continue with subsequent chunks only for localized basket corruption.
                        if failed.fault.local() {
                            self.read.holes.push((first, last, failed));
                            continue;
                        }
                        // Non-local failure turns the remainder of this range and all later ranges into holes.
                        self.read.holes.push((first, to, failed.clone()));
                        for &(from, to, _) in &to_read[at + 1..] {
                            let to = to.min(entries);
                            if chosen_in(input, from, to) > 0 {
                                self.read.holes.push((from, to, failed.clone()));
                            }
                        }
                        self.spool((order, piece))?;
                        break 'ranges;
                    }
                };
                let in_run = chosen_in(input, first, last);
                self.shared.counts.ran(input.sample, in_run, kept as u64);
                *progressed += in_run;
                if self.held() >= SPOOLED {
                    self.spool((order, piece))?;
                    piece += 1;
                }
            }
            self.spool((order, piece))?;
        }
        match &input.kept {
            Some(kept) if kept.len() != self.read.rows => Err(Failed::new(
                Fault::Bug,
                format!(
                    "{}: {} events were read again of the {} the earlier file kept",
                    input.file.at,
                    self.read.rows,
                    kept.len()
                ),
            )),
            _ => Ok(self.read),
        }
    }

    /// Evaluates one chunk `[first, last)` (restricted to `picks` if any), returning the number of kept rows.
    /// Rolls back gathered columns if the chunk fails.
    fn run(&mut self, first: u64, last: u64, picks: Option<&[u64]>) -> Result<usize, Failed> {
        let count = (last - first) as usize;
        let chosen: Vec<usize> = match picks {
            Some(picks) => within(picks, first, last)
                .iter()
                .map(|entry| (entry - first) as usize)
                .collect(),
            None => (0..count).collect(),
        };
        if chosen.is_empty() {
            return Ok(0);
        }
        if let Some(ahead) = &self.ahead {
            // Prefetch is best-effort; ignore prefetch errors so actual reads report failures cleanly,
            // and clear stale remote failure state before evaluating the chunk.
            let source = self.file.source().inner();
            let _ = source.hold(spans(ahead, first as i64, last as i64));
            if let Some(seen) = source.seen() {
                seen.clear();
            }
        }
        let before = held_lengths(&self.gathered);
        let branches = Branches::over(self.file, self.tree, first as i64, last as i64);
        let kept_rows = match self.evaluated(&branches, count, &chosen) {
            Ok(kept_rows) => kept_rows,
            Err((error, part)) => {
                put_back(&mut self.gathered, &before);
                return Err(self.failed(branches.failure(), &error, first, &part));
            }
        };
        // Trial-evaluate derived columns on the first non-empty kept chunk per sample to fail fast on bad data.
        let (shared, input) = (self.shared, self.input);
        if !shared.recipe.derived.is_empty()
            && !kept_rows.is_empty()
            && lock(&shared.tried).insert(input.sample)
        {
            let entries: Vec<u64> = kept_rows.iter().map(|row| first + *row as u64).collect();
            derived_tried(
                shared.recipe,
                shared.derived,
                &self.gathered,
                &before,
                self.sample,
                &entries,
            )
            .map_err(|failed| {
                let why = format!("{}, tree {}, {}", input.file.at, input.tree, failed.why);
                Failed::new(failed.fault, why)
            })?;
        }
        let entries = kept_rows.iter().map(|row| (first + *row as u64) as i64);
        self.entry.extend(entries);
        Ok(kept_rows.len())
    }

    /// Classifies and formats a chunk evaluation error (combining any underlying `hep-root` read error).
    fn failed(
        &self,
        unread: Option<hep_root::Error>,
        error: &rvr_recipe::Error,
        first: u64,
        part: &Range<usize>,
    ) -> Failed {
        let at = &self.input.file.at;
        // Distinguish underlying file read failures from per-event data errors and internal bugs.
        let mut fault = match unread {
            Some(e) => fault_of(&e, self.file.source().inner().seen()),
            None if error.1.is_some() => Fault::Data,
            None => Fault::Bug,
        };
        // For local files, probe reopening to distinguish a dropped mount (`Save`) from file corruption (`Damaged`).
        if self.ahead.is_none() && matches!(fault, Fault::Damaged | Fault::Save) {
            let opens = resolve::local(at, self.shared.reach.dir)
                .is_ok_and(|path| std::fs::File::open(path).is_ok());
            fault = if opens { Fault::Damaged } else { Fault::Save };
        }
        let branches = self.tree.walk().into_iter();
        let names: Vec<String> = branches.map(|(_, branch)| branch.name.clone()).collect();
        let why = format!(
            "{at}, tree {}, {}: {}{}",
            self.input.tree,
            located(error, first, part),
            error.0,
            hint(error, &names, self.shared.recipe)
        );
        Failed::new(fault, why)
    }

    /// Evaluates totals, cuts, and stored columns over `chosen` rows in `branches`, returning kept chunk-row indices.
    fn evaluated(
        &mut self,
        branches: &dyn Columns,
        rows: usize,
        chosen: &[usize],
    ) -> Result<Vec<usize>, (rvr_recipe::Error, Range<usize>)> {
        let (shared, sample, recipe) = (self.shared, self.sample, self.shared.recipe);
        let (gathered, read) = (&mut self.gathered, &mut self.read);
        let mut sums = read.totals.clone();
        let picked = Picked::new(branches, chosen, rows);
        // Without cuts, every chosen row is kept so totals and stored columns run in a single pass.
        if recipe.keep.is_empty() {
            let mut work = |run: &dyn Columns, from: usize, to: usize| {
                let scope = Scope::new(run, sample, &recipe.defines);
                let mut more = sums.clone();
                summed(recipe, &scope, to - from, &mut more)?;
                columns(shared, &scope, to - from, gathered)?;
                sums = more;
                Ok(())
            };
            rvr_recipe::over_runs(&picked, chosen.len(), &mut work).map_err(unpicked(chosen))?;
            read.totals = sums;
            return Ok(chosen.to_vec());
        }
        let mut counted = vec![0_u64; recipe.keep.len()];
        // Cache `[define]` values evaluated over all chosen rows during cuts so stored columns can reuse them.
        let mut known = Vec::new();
        let mut work = |run: &dyn Columns, from: usize, to: usize| {
            let scope = Scope::new(run, sample, &recipe.defines);
            let (mut more, mut cut) = (sums.clone(), vec![0_u64; recipe.keep.len()]);
            summed(recipe, &scope, to - from, &mut more)?;
            let keep = kept(recipe, &scope, vec![true; to - from], &mut cut)?;
            sums = more;
            add(&mut counted, &cut);
            if (from, to) == (0, chosen.len()) {
                known = scope.worked_out();
            }
            Ok(keep)
        };
        let keep = rvr_recipe::over_runs(&picked, chosen.len(), &mut work)
            .map_err(unpicked(chosen))?
            .concat();
        // Gather indices of surviving rows and slice cached `[define]` values down to them to avoid recomputation.
        let kept_at: Vec<usize> = (0..keep.len()).filter(|at| keep[*at]).collect();
        let kept_rows: Vec<usize> = kept_at.iter().map(|at| chosen[*at]).collect();
        if !kept_rows.is_empty() {
            let known: Vec<(String, rvr_recipe::Array)> = known
                .into_iter()
                .map(|(name, array)| (name, array.picked(&kept_at)))
                .collect();
            let view = Picked::new(&picked, &kept_at, chosen.len());
            let mut work = |run: &dyn Columns, from: usize, to: usize| {
                let whole = (from, to) == (0, kept_at.len());
                let seeded = known.iter().map(|(name, array)| {
                    let array = if whole {
                        array.clone()
                    } else {
                        array.rows(from, to)
                    };
                    (name.clone(), array)
                });
                let scope = Scope::new(run, sample, &recipe.defines).knowing(seeded);
                columns(shared, &scope, to - from, gathered)
            };
            rvr_recipe::over_runs(&view, kept_rows.len(), &mut work)
                .map_err(unpicked(&kept_rows))?;
        }
        read.totals = sums;
        add(&mut read.cutflow, &counted);
        Ok(kept_rows)
    }

    /// Returns the total buffered byte size awaiting flush to the spool.
    fn held(&self) -> usize {
        let columns = self.gathered.iter();
        let bytes: usize = columns
            .map(|g| g.bytes.len() + g.counts.as_ref().map_or(0, |c| c.len() * 8))
            .sum();
        bytes + self.entry.len() * 8
    }

    /// Flushes buffered kept columns to the spool at `order`, verifying entry alignment when adding columns.
    fn spool(&mut self, order: write::Order) -> Result<(), Failed> {
        let (at, rows) = (&self.input.file.at, self.entry.len());
        if rows == 0 {
            return Ok(());
        }
        if let Some(kept) = &self.input.kept {
            let same = kept
                .get(self.read.rows..self.read.rows + rows)
                .is_some_and(|kept| kept.iter().zip(&self.entry).all(|(k, e)| *k as i64 == *e));
            if !same {
                return Err(Failed::new(
                    Fault::Bug,
                    format!("{at}: the events read again are not the ones the earlier file kept"),
                ));
            }
        }
        self.read.rows += rows;
        spooled(
            self.shared.spool,
            &mut self.gathered,
            &mut self.entry,
            order,
        )
        .map_err(|e| Failed::new(Fault::Save, format!("{at}: {e}")))
    }
}

/// Elementwise adds `more` into `totals`.
pub(crate) fn add(totals: &mut [u64], more: &[u64]) {
    for (total, more) in totals.iter_mut().zip(more) {
        *total += more;
    }
}

/// Reads and evaluates one `input` file in chunks, returning its `Taken` summary (including holes)
/// or a fatal `Failed` error that aborts the press.
pub(crate) fn take(
    shared: &Shared,
    sample: &BTreeMap<String, Constant>,
    input: &Input,
    progressed: &mut u64,
) -> Result<Taken, Failed> {
    let recipe = shared.recipe;
    // Skip opening files from which random sampling selected zero entries.
    if input.chosen.as_ref().is_some_and(Vec::is_empty) {
        return Ok(nothing(recipe, planned(input), 0));
    }
    // Inherit holes from the earlier file when performing incremental column addition.
    let limit = limit(input);
    let carried = input.before.as_ref().map(ranges).unwrap_or_default();
    // Skip reopening files that had zero kept rows or were completely covered by holes in the earlier file.
    let none_kept = input.kept.as_ref().is_some_and(Vec::is_empty);
    let carried_missed = missed(input, &carried);
    if let (Some(before), true) = (
        &input.before,
        none_kept || carried_missed == chosen_in(input, 0, limit),
    ) {
        return Ok(Taken {
            entries: chosen_in(input, 0, limit) - carried_missed,
            ..nothing(recipe, before.clone(), carried_missed)
        });
    }
    let to_read = input
        .ranges
        .clone()
        .unwrap_or_else(|| vec![(0, limit, input.order)]);
    let (file, tree, entries) = match opened(shared, input) {
        Ok(opened) => opened,
        Err(failed) => return unread(shared, input, &to_read, failed),
    };
    let mut sample = sample.clone();
    sample.insert("file".into(), Constant::Text(input.file.at.clone()));
    // Sum secondary-tree totals before reading events so any read failure marks the entire file as a hole.
    let others = if whole(input, entries) {
        match other_totals(shared, input, &file, &sample) {
            Ok(others) => others,
            Err(failed) => return unread(shared, input, &to_read, failed),
        }
    } else {
        Vec::new()
    };
    let read =
        Reading::new(shared, input, &sample, &file, &tree).ranges(entries, &to_read, progressed)?;
    let mut record = planned(input);
    let chosen = chosen_of(input);
    // Preserve carried holes when adding columns to an earlier file; otherwise record new holes from this read.
    let missing = match input.before.as_ref().filter(|_| !carried.is_empty()) {
        Some(before) => {
            record["holes"] = before["holes"].clone();
            carried_missed
        }
        None => {
            if !read.holes.is_empty() {
                record["holes"] = read.holes.iter().map(hole).collect();
            }
            read.holes
                .iter()
                .map(|(first, last, _)| chosen_in(input, *first, *last))
                .sum()
        }
    };
    // Preserve totals from the earlier file when only adding columns; otherwise record newly summed totals.
    let earlier = input
        .before
        .as_ref()
        .filter(|_| input.kept.is_some())
        .map(|before| before["totals"].clone());
    if let Some(totals) = earlier.filter(|totals| !totals.is_null()) {
        record["totals"] = totals;
    } else if !recipe.totals.is_empty()
        && input.kept.is_none()
        && rowver::rvr::read_file(chosen, missing, input.chosen.is_some())
    {
        let mut sums = Map::new();
        let mut events = read.totals.iter();
        for total in &recipe.totals {
            let sum = match &total.tree {
                None => events.next().copied(),
                Some(_) => others
                    .iter()
                    .find(|(name, _)| *name == total.name)
                    .map(|(_, sum)| *sum),
            };
            if let Some(sum) = sum {
                sums.insert(total.name.clone(), sum.into());
            }
        }
        record["totals"] = Value::Object(sums);
    }
    Ok(Taken {
        rows: read.rows,
        record,
        entries: chosen - missing,
        missing,
        cutflow: read.cutflow,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // SPEC 4.2.1
    #[test]
    fn runs_are_every_chunk_or_the_chosen_entries_cut_at_gaps() {
        assert_eq!(
            runs(0, 120_000, None, GAP, CHUNK),
            [(0, 50_000), (50_000, 100_000), (100_000, 120_000)]
        );
        assert_eq!(runs(0, 0, None, GAP, CHUNK), []);
        assert_eq!(
            runs(70_000, 125_000, None, GAP, CHUNK),
            [(70_000, 120_000), (120_000, 125_000)]
        );
        let chosen = [3, 10, 5_000, 5_001, 60_000];
        assert_eq!(
            runs(0, 70_000, Some(&chosen), GAP, CHUNK),
            [(3, 11), (5_000, 5_002), (60_000, 60_001)]
        );
        assert_eq!(
            runs(0, 70_000, Some(&chosen), CHUNK, CHUNK),
            [(3, 5_002), (60_000, 60_001)]
        );
        let dense: Vec<u64> = (0..120_000).step_by(10).collect();
        assert_eq!(
            runs(0, 120_000, Some(&dense), GAP, CHUNK),
            [(0, 49_991), (50_000, 99_991), (100_000, 119_991)]
        );
    }
}
