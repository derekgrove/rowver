//! `rvr status`: whether a study's `.rvr` file holds the study as it is now, and what `rvr press`
//! would read to bring it up to date, from the study's texts and the file (no input is read).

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

/// How `rvr status` is used.
pub const USAGE: &str = "usage:
  rvr status [DIR] [--out FILE] [--events N|all] [--random] [--seed S] [--holes]
                                           whether DIR/<its name>.rvr (or FILE) holds the study
                                           in DIR as it is now, how much of what it chose it
                                           holds (--holes: every hole), and what rvr press would
                                           read; exit status 0 when it is current and complete";

/// `rvr status` with its options: 0 when `rvr press` with them would have nothing to do.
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
    // Through a link, the file it names, and the press staged beside it, as rvr press finds them.
    let target = rowver::change::resolved(&target);
    let texts = crate::texts::read(&dir)?;
    let lock = rowver::study::lock::Lock::read(&texts.lock).ok();
    let names: Vec<String> = lock
        .iter()
        .flat_map(|lock| lock.samples.iter().map(|s| s.name.clone()))
        .collect();
    // Said only of a lock that reads: one that does not is among what rvr press would refuse.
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
    // A change to it cut short is put back first, or its journal refused, as rvr press does.
    crate::restored(&target)?;
    // The file there, opened once for what is said of it here and for the Plan.
    let at = At::read(&target);
    let header = match &at {
        At::Opened(file, _) => file.header().clone(),
        // One that cannot be read stops a press, as here; so does one a change to which is under
        // way, or was cut short since it was put back.
        At::Unopened(e)
            if matches!(e, rowver::Error::Io(_)) || rowver::change::journal(&target).exists() =>
        {
            return Err(rowver::plain(&target, e))
        }
        // None there, or one that does not open, which a press builds nothing on (SPEC §8.12).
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
    // A sample the file does not hold is a change of samples.toml, not of the events chosen.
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
    let recipe_said = match same[0] {
        true => as_held.to_string(),
        false => changes(held("recipe"), &texts.recipe),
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
            match added.is_empty() {
                true => "rvr press would read nothing: the rows of every sample are copied from it into a file that holds the study as it is now.".into(),
                false => format!("rvr press would read only the new {} ({}), and copy the rows of every other sample from it.", crate::core::named(&added), some(files, "file", "files")),
            }
        }
        (Base::Current(0), _) => "It is current: rvr press has nothing to read.".to_string(),
        (Base::Current(_), _) => "It holds the study as it is, but for its holes: rvr press --fill reads them.".to_string(),
        (Base::Columns(earlier), _) if plan.reading.is_empty() && earlier.in_place => "rvr press would read nothing: it would add the new derived columns to the file in place.".into(),
        (Base::Columns(_), _) if plan.reading.is_empty() => "rvr press would read nothing: every column is copied from it into a file that holds the study as it is now.".into(),
        (Base::Columns(earlier), _) => {
            let reading: Vec<&str> = plan.reading.iter().map(|at| plan.recipe.columns[*at].0.as_str()).collect();
            match earlier.in_place {
                true => format!("rvr press would read only {}, for the events the file kept, and add them to the file in place.", reading.join(", ")),
                false => format!("rvr press would read only {}, for the events the file kept, and copy every other column from it.", reading.join(", ")),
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
    // Whether --fill would fill it, to say so only when it would.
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
    // The Plan alone says whether rvr press would have nothing to do.
    Ok(matches!(plan.from, Base::Current(0)))
}

/// The Plan rvr press would make at `place` with the events `choice` asks, or why it would refuse.
fn planned(place: Place, texts: Texts, choice: Choice) -> Result<Plan, String> {
    let asked = Asked {
        choose: Choose::Options(choice),
        on: On::Earlier,
        workers: 1,
        sign: true,
    };
    crate::plan::build(place, texts, asked)
}

/// With no file at `place`, or one that does not open: what rvr press would read (the Plan's
/// reads), or why it would refuse, then that there is no file yet, or why it does not open.
/// Never current.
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
    // Only the staging folder is made, as press makes it: said before any plan is made.
    if !rowver::change::folder(&target).is_dir() {
        refused(&crate::journal::no_folder(&target));
        return Ok(false);
    }
    match planned(place, texts, choice) {
        Ok(plan) => {
            match crate::journal::read(&stopped, &plan.identity) {
                // The press stopped there is this one: what is left of it, in one statement.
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
            // A file there that does not open, when the refusal says it, is not said again.
            if unopened && why.contains(&format!("{} does not open", target.display())) {
                return Ok(false);
            }
        }
    }
    println!("{there}");
    Ok(false)
}

/// What rvr press would refuse with, one problem a line.
fn refused(why: &str) {
    println!("rvr press would refuse:");
    for line in why.lines() {
        println!("  {line}");
    }
}

/// A press stopped in `stopped` (its staging folder), said; none, nothing. One that left it for
/// nothing (`current`: the Plan of the file there, current) is said to be removed by the next
/// press; one that saved no finished file, to start over only when a press would read (`pressing`).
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
        let then = match pressing {
            true => "; rvr press starts it over.",
            false => ".",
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

/// How much of what it chose the file holds, from its header: one bar per sample with the files its
/// choice read, then its holes by kind, or (with `every`) one a line, and what `--fill` would read.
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
        // A file the choice took no entry of (`stop` or `take` 0) is not counted, as rvr samples plan counts.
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

/// How many files these holes are in.
fn files_of<'a>(holes: impl Iterator<Item = &'a Hole>) -> usize {
    let files: BTreeSet<_> = holes.map(|hole| (&hole.sample, &hole.file)).collect();
    files.len()
}

/// Say, for each kind of hole, how many there are, their files, entries `chosen` and samples, and
/// why the first is one.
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
        let runs = match these.len() == files {
            true => some(files, "file", "files"),
            false => format!(
                "{} in {}",
                some(these.len(), "hole", "holes"),
                some(files, "file", "files")
            ),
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

/// The names new in `after`, those of `before` changed (not the `same`), and those dropped: a piece
/// of text for each of the three that has any, `what` after its first word.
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

/// What changed from one recipe to another, in the columns and cuts it stores and keeps.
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
    // A derived column is its name and expression: one with another expression is changed.
    let derived = |recipe: &Recipe| -> Vec<String> {
        recipe.derived.iter().map(|(n, _)| n.clone()).collect()
    };
    said.extend(moved(" derived", &derived(&old), &derived(&now), |name| {
        let is = |(column, _): &&(String, String)| column == name;
        old.derived.iter().find(is) == now.derived.iter().find(is)
    }));
    match said.is_empty() {
        true => "edited since, with every cut and column the same".into(),
        false => format!("changed since: {}", said.join("; ")),
    }
}
