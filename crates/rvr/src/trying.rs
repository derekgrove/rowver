//! `rvr try`: evaluates one expression on the first events of a study sample and prints the
//! results event by event, using `[define]` aliases from `recipe.toml` (and `[keep]` cuts with `--kept`).

use crate::gather::kept;
use crate::open::{entries as located, first_readable, hint, sample_in, Branches};
use crate::options::Options;
use crate::plan::Choose;
use rowver::rvr::derived::fields;
use rvr_recipe::{per_event, Array, Columns, Constant, Picked, Scope, Store, Values};
use std::path::Path;

pub(crate) const USAGE: &str = "usage:
  rvr try \"EXPRESSION\" [DIR] [--events N] [--sample NAME] [--kept]
      what EXPRESSION gives on the first N events (10) of the first sample (or NAME) of the
      study in DIR (.); --kept shows only the events the recipe's [keep] cuts keep";

/// Chunk size scanned per iteration when filtering with `--kept`.
const RUN: u64 = 10_000;

/// Entry point for `rvr try`; returns the CLI exit status.
pub fn main(options: &Options) -> u8 {
    let wanted = match options
        .value("--events")
        .map(|n| crate::options::count("--events", n, i64::MAX as u64))
        .transpose()
    {
        Ok(wanted) => usize::try_from(wanted.unwrap_or(10)).unwrap_or(usize::MAX),
        Err(why) => return crate::wrong("try", &why),
    };
    crate::report("try", run(options, wanted).map(|()| 0))
}

fn run(options: &Options, wanted: usize) -> Result<(), String> {
    let words = options.plain();
    let (text, dir) = match words[..] {
        [text] => (text, "."),
        [text, dir, ..] => (text, dir),
        [] => return Err("try takes the expression to try".into()),
    };
    let only_kept = options.has("--kept");
    let dir = &crate::texts::folder(Path::new(dir))?;
    let mut texts = crate::texts::read(dir)?;
    if crate::tables::offer(dir, &texts.recipe, "try", "go on with the try")? {
        texts = crate::texts::read(dir)?;
    }
    // Validate study texts through the same agreement checks that `rvr press` uses.
    let checked = crate::plan::checked(&texts, &Choose::Options(Default::default()))?;
    let (recipe, lock) = (checked.recipe, checked.lock);
    let index = sample_in(&lock, options.value("--sample"))?;
    let expression = recipe.expression(text).map_err(|e| {
        format!(
            "the expression: {}",
            e.0.replace('\n', "\nthe expression: ")
        )
    })?;
    for note in crate::agree::notes(
        crate::agree::with_defines(&expression, &recipe).into_iter(),
        &recipe,
        &lock,
    ) {
        eprintln!("Note: the expression: {note}");
    }
    let sample = &lock.samples[index];
    let (root, file) = first_readable(&lock, index, dir)?;
    let at = &file.at;
    let tree = root
        .tree_at(&sample.tree)
        .map_err(|e| format!("{at}: its tree {:?}: {e}", sample.tree))?;
    let names: Vec<String> = tree
        .walk()
        .into_iter()
        .map(|(_, b)| b.name.clone())
        .collect();
    let mut metadata = fields(&sample.metadata);
    metadata.insert("file".into(), Constant::Text(at.clone()));
    // Totals are only finalized across all files, so substitute `1` here just as trial evaluation does.
    let mut read = std::collections::BTreeSet::new();
    rvr_recipe::fields_of(&expression, &mut read);
    for total in recipe
        .totals
        .iter()
        .filter(|total| read.contains(&total.name))
    {
        println!("sample.{} is a total of [totals], known once every event is read: it stands in as 1 here.", total.name);
    }
    rowver::rvr::derived::standing_in(&mut metadata, &recipe);
    let total = tree.entries.max(0) as u64;
    let shown_name = at.rsplit('/').next().unwrap_or(at);
    let (mut shown, mut first, mut kind) = (0, 0, None);
    while shown < wanted && first < total {
        let last = if only_kept {
            (first + RUN).min(total)
        } else {
            (first + (wanted - shown) as u64).min(total)
        };
        let entries = (last - first) as usize;
        let within = |(error, part): (rvr_recipe::Error, std::ops::Range<usize>)| {
            format!(
                "{shown_name}, {}: {}{}",
                located(&error, first, &part),
                error.0,
                hint(&error, &names, &recipe)
            )
        };
        // Evaluate in bounded sub-runs via `over_runs` when pair combinatorics grow large.
        let branches = Branches::over(&root, &tree, first as i64, last as i64);
        // Apply `[keep]` cuts first, then evaluate the expression only on surviving events, matching `rvr press`.
        let keep = if only_kept {
            let mut cuts = |run: &dyn Columns, from: usize, to: usize| {
                kept(
                    &recipe,
                    &Scope::new(run, &metadata, &recipe.defines),
                    vec![true; to - from],
                    &mut vec![0; recipe.keep.len()],
                )
            };
            rvr_recipe::over_runs(&branches, entries, &mut cuts)
                .map_err(within)?
                .concat()
        } else {
            vec![true; entries]
        };
        let at: Vec<usize> = keep
            .iter()
            .enumerate()
            .filter(|(_, keep)| **keep)
            .map(|(at, _)| at)
            .take(wanted - shown)
            .collect();
        if at.is_empty() {
            first = last;
            continue;
        }
        let mut work = |run: &dyn Columns, from: usize, to: usize| {
            Scope::new(run, &metadata, &recipe.defines)
                .evaluate(&expression)
                .and_then(|value| per_event(value, to - from))
        };
        let results = if at.len() == entries {
            rvr_recipe::over_runs(&branches, entries, &mut work).map_err(within)?
        } else {
            rvr_recipe::over_runs(&Picked::new(&branches, &at, entries), at.len(), &mut work)
                .map_err(crate::take::unpicked(&at))
                .map_err(within)?
        };
        let result = Array::joined(results)
            .map_err(|e| within(crate::take::unpicked(&at)((e, 0..at.len()))))?;
        // Canonicalize NaNs for computed expressions while preserving raw branch bits when referencing a branch alone.
        let result = if recipe.alone(&expression) {
            result
        } else {
            result.settled()
        };
        if kind.is_none() {
            let described = described(&result);
            println!(
                "{}: {shown_name}, tree {} ({described})",
                sample.name, sample.tree
            );
            kind = Some(described);
        }
        for (row, offset) in at.iter().enumerate() {
            println!(
                "  entry {:>8}   {}",
                first + *offset as u64,
                value(&result, row)
            );
            shown += 1;
        }
        first = last;
    }
    if shown < wanted {
        let why = if only_kept { " the cuts keep" } else { "" };
        println!(
            "The file has no more events{why}: {shown} shown of its {}.",
            crate::samples::some(total as usize, "entry", "entries")
        );
    }
    Ok(())
}

/// Formats an evaluated array's element kind and per-event shape for the header line.
fn described(array: &Array) -> String {
    match array {
        Array::Event(values) => format!("{}, one value per event", values.kind.name()),
        Array::Object { values, .. } => format!("{}, a list per event", values.kind.name()),
        Array::Constant(_) => "one value for every event".into(),
    }
}

/// Formats one event's evaluated value as text (scalar, boolean, or bracketed list).
fn value(array: &Array, event: usize) -> String {
    let one = |values: &Values, at: usize| {
        let single = match &values.store {
            Store::Whole(held) => Values::whole(values.kind, vec![held[at]]),
            Store::Float(held) => Values::float(values.kind, vec![held[at]]),
        };
        let mut out = String::new();
        let _ = rowver::rvr::push_shown(values.kind.name(), &single.to_bytes(), &mut out);
        out
    };
    match array {
        Array::Event(values) => one(values, event),
        Array::Object { offsets, values } => {
            let members: Vec<String> = (offsets[event]..offsets[event + 1])
                .map(|at| one(values, at))
                .collect();
            format!("[{}]", members.join(", "))
        }
        Array::Constant(constant) => format!("{constant:?}"),
    }
}
