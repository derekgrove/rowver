//! `rvr status`: checks whether a study's `.rvr` file is current and complete, and reports what
//! `rvr press` would read, using only the study texts and `.rvr` header (no input ROOT files read).

use crate::options::Options;
use crate::plan::{Asked, At, Base, Choose, On, Place, Plan};
use crate::reuse;
use crate::samples::{some, Choice};
use crate::texts::Texts;
use rowver::rvr::{names, Hole};
use rvr_recipe::Recipe;
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::PathBuf;

/// Usage text for `rvr status`.
pub const USAGE: &str = "usage:
  rvr status [DIR] [--out FILE] [--events N|all] [--random] [--seed S] [--holes]
                                           whether DIR/<its name>.rvr (or FILE) holds the study
                                           in DIR as it is now, how much of what it chose it
                                           holds (--holes: every hole), and what rvr press would
                                           read; exit status 0 when it is current and complete";

/// Entry point for `rvr status`; returns exit code `0` if current and complete, `1` otherwise.
pub fn main(options: &Options) -> u8 {
    let choice = match Choice::read(options) {
        Ok(choice) => choice,
        Err(why) => return crate::wrong("status", &why),
    };
    let dir = options.words.first().map(PathBuf::from);
    let out = options.value("--out").map(PathBuf::from);
    let current = run(dir, out, choice, options.has("--holes"));
    crate::report("status", current.map(|current| u8::from(!current)))
}

fn run(
    dir: Option<PathBuf>,
    out: Option<PathBuf>,
    choice: Choice,
    every: bool,
) -> Result<bool, String> {
    let (dir, study, target) = crate::texts::study(dir, out)?;
    crate::plan::a_file_or_none(&target)?;
    // Follow symlinks so status inspects the same file and staging folder that `rvr press` targets.
    let target = rowver::change::resolved(&target);
    let texts = crate::texts::read(&dir)?;
    let lock = rowver::study::lock::Lock::read(&texts.lock).ok();
    let names: Vec<String> = lock
        .iter()
        .flat_map(|lock| lock.samples.iter().map(|s| s.name.clone()))
        .collect();
    // Only warn about staleness if `samples.lock` parsed cleanly; invalid locks are reported under refusals.
    let stale = lock
        .as_ref()
        .is_some_and(|lock| crate::agree::stale(&texts.samples, lock));
    if stale {
        println!("samples.toml has changed since samples.lock was written: run rvr samples resolve samples.toml and review the new lock.");
    }
    let stopped = crate::journal::folder(&target);
    if crate::journal::under_way(&stopped) {
        println!("{}: a press is under way there now.", stopped.display());
    }
    // Recover any interrupted in-place edit first, matching `rvr press`.
    crate::restored(&target)?;
    // Open the existing file once for both status output and `Plan` construction.
    let at = At::read(&target);
    let header = match &at {
        At::Opened(file, _) => file.header().clone(),
        // Propagate I/O errors or an active/leftover in-place change journal, just as `rvr press` does.
        At::Unopened(e)
            if matches!(e, rowver::Error::Io(_)) || rowver::change::journal(&target).exists() =>
        {
            return Err(rowver::plain(&target, e))
        }
        // Missing or unreadable target: report what a fresh press would do (SPEC §8.12).
        _ => return anew(Place::unlocked(dir, study, target, at), texts, choice),
    };
    let place = Place::unlocked(dir, study, target.clone(), at);
    let plan = planned(place, texts.clone(), choice.clone());
    let pressing = matches!(&plan, Ok(plan) if !matches!(plan.from, Base::Current(_)));
    let current = match &plan {
        Ok(plan) if matches!(plan.from, Base::Current(0)) => Some(&plan.identity),
        _ => None,
    };
    if let Some(note) = stopped_note(&stopped, &target, current, pressing) {
        println!("{note}");
    }
    let made = &header["made"];
    let held = |key: &str| made[key]["text"].as_str().unwrap_or_default();
    println!(
        "{}: pressed {} by {}",
        target.display(),
        made["built"].as_str().unwrap_or("?"),
        made["by"].as_str().unwrap_or("?")
    );
    let events = match &plan {
        Ok(plan) => Some(plan.asked.clone()),
        Err(_) => lock
            .and_then(|lock| crate::agree::planned(lock, &Choose::Options(choice)).ok())
            .map(|(_, asked)| asked),
    };
    // Ignore samples absent from the file (those reflect `samples.toml` edits, not event-option changes).
    let chosen = events.as_ref().is_none_or(|events| {
        names.iter().zip(events).all(|(name, want)| {
            made["files"][name].is_null() || made["files"][name]["events"] == want.record()
        })
    });
    let same = [
        held("recipe") == texts.recipe,
        held("samples") == texts.samples,
        held("lock") == texts.lock,
        chosen,
    ];
    let as_held = "as the file holds it";
    let recipe_said = if same[0] {
        as_held.to_string()
    } else {
        changes(held("recipe"), &texts.recipe)
    };
    println!("  recipe.toml   {recipe_said}");
    let said = [
        ("samples.toml", "edited since"),
        ("samples.lock", "resolved again since"),
        (
            "events",
            "the file read others (another --events, --random or --seed)",
        ),
    ];
    for ((what, other), same) in said.iter().zip(&same[1..]) {
        println!("  {what:13} {}", if *same { as_held } else { other });
    }
    let plan = match plan {
        Ok(plan) => plan,
        Err(why) => {
            refused(&why);
            return Ok(false);
        }
    };
    let said = match (&plan.from, &plan.why) {
        (Base::Samples(fill), _) => {
            let added = fill.added.clone().unwrap_or_default();
            let files: usize = plan.lock.samples.iter().filter(|s| added.contains(&s.name)).map(|s| s.files.iter().filter(|f| f.stop != Some(0)).count()).sum();
            if added.is_empty() {
                "rvr press would read nothing: the rows of every sample are copied from it into a file that holds the study as it is now.".into()
            } else {
                format!("rvr press would read only the new {} ({}), and copy the rows of every other sample from it.", crate::core::named(&added), some(files, "file", "files"))
            }
        }
        (Base::Current(0), _) => "It is current: rvr press has nothing to read.".to_string(),
        (Base::Current(_), _) => "It holds the study as it is, but for its holes: rvr press --fill reads them.".to_string(),
        (Base::Columns(earlier), _) if plan.reading.is_empty() && earlier.in_place => "rvr press would read nothing: it would add the new derived columns to the file in place.".into(),
        (Base::Columns(_), _) if plan.reading.is_empty() => "rvr press would read nothing: every column is copied from it into a file that holds the study as it is now.".into(),
        (Base::Columns(earlier), _) => {
            let reading: Vec<&str> = plan.reading.iter().map(|at| plan.recipe.columns[*at].0.as_str()).collect();
            if earlier.in_place {
                format!("rvr press would read only {}, for the events the file kept, and add them to the file in place.", reading.join(", "))
            } else {
                format!("rvr press would read only {}, for the events the file kept, and copy every other column from it.", reading.join(", "))
            }
        }
        (_, Some(both)) if plan.other_build => format!("{both} rvr press would ask whether to press every column again, as a file is built on only by the build that made it (rvr press --full presses them without asking)."),
        (_, Some(why)) if same.iter().all(|s| *s) => format!("It holds the study as it is now, but rvr press would press every column again, as {why}."),
        (_, Some(why)) => format!("rvr press would press every column, as {why}."),
        (_, None) => "rvr press would press every column.".into(),
    };
    println!("{said}");
    match (&plan.refused, &plan.anew) {
        (Some(why), _) => println!("{why}."),
        (None, Some(why)) => crate::told_anew(&target, why, true),
        (None, None) => {}
    }
    // Check whether `--fill` is applicable so completeness only suggests it when it would succeed.
    let kinds = crate::fill::kinds(None);
    let fillable = crate::fill::fits(
        &header,
        &target.display().to_string(),
        &plan.texts,
        &plan.lock,
        &plan.asked,
        &kinds,
    )
    .map(drop);
    completeness(&header, every, fillable);
    // Current and complete iff `Plan` determined zero work and zero holes.
    Ok(matches!(plan.from, Base::Current(0)))
}

/// Builds the dry-run `Plan` that `rvr press` would execute for `place` and `choice`.
fn planned(place: Place, texts: Texts, choice: Choice) -> Result<Plan, String> {
    let asked = Asked {
        choose: Choose::Options(choice),
        on: On::Earlier,
        workers: 1,
        sign: true,
    };
    crate::plan::build(place, texts, asked)
}

/// Reports status when no target `.rvr` file exists yet (or it failed to open); always returns `Ok(false)`.
fn anew(place: Place, texts: Texts, choice: Choice) -> Result<bool, String> {
    let target = place.target.clone();
    let unopened = matches!(place.at, At::Unopened(_));
    let there = match &place.at {
        At::Unopened(e) => format!("{} does not open: {e}", target.display()),
        _ => format!(
            "{} does not exist yet: run `rvr press` to create it.",
            target.display()
        ),
    };
    let stopped = crate::journal::folder(&target);
    // Check target parent directory up front, matching `rvr press` staging behavior.
    if !rowver::change::folder(&target).is_dir() {
        refused(&crate::journal::no_folder(&target));
        return Ok(false);
    }
    match planned(place, texts, choice) {
        Ok(plan) => {
            match crate::journal::read(&stopped, &plan.identity) {
                // Report remaining work if an interrupted journal matches this press plan.
                crate::journal::Found::Same(done) if !done.inputs.is_empty() => {
                    let inputs = plan.reads().iter().enumerate();
                    let left = inputs.filter(|(at, _)| !done.inputs.contains_key(at));
                    let left: Vec<u64> = left
                        .map(|(_, input)| crate::take::chosen_of(input))
                        .collect();
                    println!(
                        "{}: a press stopped there with {} of {} done (journal from {}); rvr press carries it on, reading the {} left, {}.",
                        stopped.display(),
                        done.inputs.len(),
                        some(plan.reads().len(), "file", "files"),
                        done.when,
                        some(left.len(), "file", "files"),
                        some(left.iter().sum::<u64>() as usize, "entry", "entries")
                    );
                }
                _ => {
                    if let Some(note) = stopped_note(&stopped, &target, None, true) {
                        println!("{note}");
                    }
                    println!(
                        "rvr press would press every column: {}.",
                        crate::core::pressed(&plan)
                    );
                }
            }
            if let Some(why) = &plan.refused {
                println!("{why}.");
            }
        }
        Err(why) => {
            if let Some(note) = stopped_note(&stopped, &target, None, false) {
                println!("{note}");
            }
            refused(&why);
            // Avoid printing the unopened-file line twice when the refusal already reported it.
            if unopened && why.contains(&format!("{} does not open", target.display())) {
                return Ok(false);
            }
        }
    }
    println!("{there}");
    Ok(false)
}

/// Prints the list of reasons `rvr press` would refuse to run, indented one per line.
fn refused(why: &str) {
    println!("rvr press would refuse:");
    for line in why.lines() {
        println!("  {line}");
    }
}

/// Summarizes an interrupted press in `stopped` (if any and not currently running).
fn stopped_note(
    stopped: &std::path::Path,
    target: &std::path::Path,
    current: Option<&serde_json::Value>,
    pressing: bool,
) -> Option<String> {
    if crate::journal::under_way(stopped) {
        return None;
    }
    if let Some(why) = crate::journal::left(stopped, target, current) {
        return Some(format!(
            "{}: {why}; rvr press removes it.",
            stopped.display()
        ));
    }
    let (press, done) = crate::journal::unfinished(stopped)?;
    if done.inputs.is_empty() {
        let what = match done.named {
            0 => "before it finished a file",
            _ => "with no finished file saved",
        };
        let then = if pressing {
            "; rvr press starts it over."
        } else {
            "."
        };
        return Some(format!(
            "{}: a press stopped there {what} (journal from {}){then}",
            stopped.display(),
            done.when
        ));
    }
    let inputs = press["inputs"].as_u64().unwrap_or(0) as usize;
    Some(format!(
        "{}: a press stopped there with {} of {} done (journal from {}). rvr press carries on from there when the study and the press are the same, and --restart starts over.",
        stopped.display(),
        done.inputs.len(),
        some(inputs, "file", "files"),
        done.when
    ))
}

/// Prints per-sample completeness bars, hole summaries (or every hole when `every` is true), and `--fill` status.
fn completeness(header: &Value, every: bool, fillable: Result<(), String>) {
    let made = &header["made"];
    let holes = rowver::rvr::holes(header);
    let names: Vec<&str> = names(&header["data"]["samples"]).collect();
    let width = names.iter().map(|n| n.chars().count()).max().unwrap_or(0);
    println!();
    for name in &names {
        let sample = &made["files"][*name];
        let read = sample["metadata"]["events_read"].as_u64().unwrap_or(0);
        let missing = sample["metadata"]["events_missing"].as_u64().unwrap_or(0);
        let (bar, percent) = crate::progress::cells(read, read + missing, 24);
        // Exclude files with `stop == 0` or `take == 0` to match `rvr samples plan`.
        let files = sample["files"]
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(_, f)| f["stop"] != 0 && f["take"] != 0)
            .count();
        let holed = holes.iter().filter(|h| h.sample == *name).count();
        let holed = match holed {
            0 => String::new(),
            n => format!(", {}", some(n, "hole", "holes")),
        };
        println!(
            "  {name:width$}  {bar} {percent:>3.0}%   {}{holed}",
            some(files, "file", "files")
        );
    }
    if holes.is_empty() {
        return;
    }
    let chosen = match rowver::rvr::chosen_in_holes(header) {
        Ok(chosen) if chosen.len() == holes.len() => chosen,
        _ => {
            println!(
                "\nIts holes cannot be counted: the file is not valid (rvr validate says why)."
            );
            return;
        }
    };
    if every {
        println!("\nHoles:");
        for (hole, n) in holes.iter().zip(&chosen) {
            println!(
                "  {}  {}  {} ({n} chosen)  {}: {}",
                hole.sample,
                hole.file,
                rowver::rvr::span(hole.first, hole.last),
                hole.kind,
                hole.why
            );
        }
    } else {
        by_reason(&holes, &chosen);
    }
    match fillable {
        Ok(()) => println!(
            "rvr press --fill would read {} of {}.",
            some(chosen.iter().sum::<u64>() as usize, "entry", "entries"),
            some(files_of(holes.iter()), "file", "files")
        ),
        Err(why) => println!("rvr press --fill would not: {why}"),
    }
}

/// Counts distinct `(sample, file)` pairs covered by `holes`.
fn files_of<'a>(holes: impl Iterator<Item = &'a Hole>) -> usize {
    let files: BTreeSet<_> = holes.map(|hole| (&hole.sample, &hole.file)).collect();
    files.len()
}

/// Prints holes grouped by kind, including file count, entry count, affected samples, and the first error message.
fn by_reason(holes: &[Hole], chosen: &[u64]) {
    println!("\nHoles by reason:");
    for kind in rowver::rvr::HOLE_KINDS {
        let these = holes.iter().zip(chosen);
        let these: Vec<(&Hole, &u64)> = these.filter(|(hole, _)| hole.kind == kind).collect();
        let Some((first, _)) = these.first() else {
            continue;
        };
        let samples: BTreeSet<&str> = these.iter().map(|(h, _)| h.sample.as_str()).collect();
        let entries: u64 = these.iter().map(|(_, chosen)| *chosen).sum();
        let files = files_of(these.iter().map(|(hole, _)| *hole));
        let runs = if these.len() == files {
            some(files, "file", "files")
        } else {
            format!(
                "{} in {}",
                some(these.len(), "hole", "holes"),
                some(files, "file", "files")
            )
        };
        println!(
            "  {kind:12} {runs}, {}   {}",
            some(entries as usize, "entry", "entries"),
            Vec::from_iter(samples).join(", ")
        );
        println!("      {}", first.why);
    }
    println!("(rvr status --holes lists every hole.)");
}

/// Formats `new`, `changed`, and `dropped` summary clauses comparing `before` and `after` names.
fn moved(
    what: &str,
    before: &[String],
    after: &[String],
    same: impl Fn(&String) -> bool,
) -> Vec<String> {
    let mut said = Vec::new();
    let mut say = |how: &str, names: Vec<&str>| {
        if !names.is_empty() {
            said.push(format!("{how}{what}: {}", names.join(", ")));
        }
    };
    let new = after.iter().filter(|name| !before.contains(name));
    say("new", new.map(String::as_str).collect());
    let held = after.iter().filter(|name| before.contains(name));
    let changed = held.filter(|name| !same(name));
    say("changed", changed.map(String::as_str).collect());
    let dropped = before.iter().filter(|name| !after.contains(name));
    say("dropped", dropped.map(String::as_str).collect());
    said
}

/// Summarizes semantic differences between two `recipe.toml` texts (stored columns, cuts, totals, derived columns).
fn changes(old: &str, now: &str) -> String {
    let (Ok(old), Ok(now)) = (Recipe::read(old), Recipe::read(now)) else {
        return "changed since (one of the two cannot be read as a recipe)".into();
    };
    let columns = |recipe: &Recipe| -> Vec<String> {
        recipe.columns.iter().map(|(n, _)| n.clone()).collect()
    };
    let mut said = moved("", &columns(&old), &columns(&now), |name| {
        reuse::only(&old, &[name]) == reuse::only(&now, &[name])
    });
    if reuse::cuts(&old) != reuse::cuts(&now) {
        said.push("the cuts under [keep] changed".into());
    }
    if reuse::totaled(&old) != reuse::totaled(&now) {
        said.push("the totals under [totals] changed".into());
    }
    // Compare derived columns by exact `(name, expression)` equality.
    let derived = |recipe: &Recipe| -> Vec<String> {
        recipe.derived.iter().map(|(n, _)| n.clone()).collect()
    };
    said.extend(moved(" derived", &derived(&old), &derived(&now), |name| {
        let is = |(column, _): &&(String, String)| column == name;
        old.derived.iter().find(is) == now.derived.iter().find(is)
    }));
    if said.is_empty() {
        "edited since, with every cut and column the same".into()
    } else {
        format!("changed since: {}", said.join("; "))
    }
}
