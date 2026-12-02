//! Pressing again on the file an earlier press wrote (SPEC §8): only the columns that changed, or
//! only the samples added, are read; the rest is the file's. The result is what a full press writes.

use crate::fill::{unplanned, Plan};
use crate::plan::Base;
use rowver::choice::Events;
use rowver::rvr::Reader;
use rowver::study::lock::Lock;
use rvr_recipe::{uses, Cut, Expression, Recipe};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap, HashSet};

/// What an earlier press gives a new one.
pub struct Earlier {
    file: Reader,
    /// Per output column, in the recipe's order: whether it is copied from the earlier file.
    pub reused: Vec<bool>,
    /// The kept entries of each file read, by sample and the file's `at`.
    pub kept: HashMap<(String, String), Vec<u64>>,
    /// Whether the recipe only adds columns, stored or derived, so they go in place (SPEC §8.2, §8.12).
    pub in_place: bool,
}

/// The names the recipe defines that `roots` reach, directly or through others: the ones a press
/// evaluates.
pub(crate) fn reached(recipe: &Recipe, roots: &[&Expression]) -> Vec<String> {
    let mut found = BTreeSet::new();
    let mut todo: Vec<&Expression> = roots.to_vec();
    while let Some(expression) = todo.pop() {
        let mut named = BTreeSet::new();
        uses(expression, &mut named);
        for name in named {
            if let Some(defined) = recipe.defines.get(&name) {
                if found.insert(name) {
                    todo.push(defined);
                }
            }
        }
    }
    found.into_iter().collect()
}

/// The recipe cut down to the names it defines that `roots` reach.
fn reaching(recipe: &Recipe, roots: &[&Expression]) -> Recipe {
    let defines = reached(recipe, roots).into_iter().map(|name| {
        let defined = recipe.defines[&name].clone();
        (name, defined)
    });
    Recipe {
        defines: defines.collect(),
        ..Recipe::default()
    }
}

/// The recipe cut down to reading `columns`: no cuts, and only the defined names they reach.
pub fn only(recipe: &Recipe, columns: &[&String]) -> Recipe {
    let picked: Vec<(String, Expression)> = recipe
        .columns
        .iter()
        .filter(|(n, _)| columns.contains(&n))
        .cloned()
        .collect();
    let roots: Vec<&Expression> = picked.iter().map(|(_, e)| e).collect();
    let reached = reaching(recipe, &roots);
    Recipe {
        stored: recipe
            .stored
            .iter()
            .filter(|(n, _)| columns.contains(n))
            .map(|(n, k)| (n.clone(), *k))
            .collect(),
        columns: picked,
        ..reached
    }
}

/// The recipe cut down to its cuts and what they reach.
pub fn cuts(recipe: &Recipe) -> Recipe {
    let roots: Vec<&Expression> = recipe.keep.iter().flat_map(Cut::expressions).collect();
    Recipe {
        keep: recipe.keep.clone(),
        ..reaching(recipe, &roots)
    }
}

/// The recipe cut down to its totals and the defined names they reach.
pub fn totaled(recipe: &Recipe) -> Recipe {
    let roots: Vec<&Expression> = recipe.totals.iter().map(|total| &total.value).collect();
    Recipe {
        totals: recipe.totals.clone(),
        ..reaching(recipe, &roots)
    }
}

impl Earlier {
    /// The earlier file, which the columns it gives are copied from.
    pub fn file(&self) -> &Reader {
        &self.file
    }
}

/// Whether a file's header is a press of this study's samples by this build of rvr, or why not.
pub fn pressed_alike(
    header: &Value,
    texts: &crate::texts::Texts,
    lock: &Lock,
) -> Result<(), String> {
    if header["made"]["samples"]["text"].as_str() != Some(texts.samples.as_str()) {
        return Err("samples.toml has changed since".into());
    }
    same_samples(header, lock)?;
    same_build(&header["made"])
}

/// Whether a file holds the lock's samples, by name and in order.
fn same_samples(header: &Value, lock: &Lock) -> Result<(), String> {
    let samples = header["data"]["samples"]
        .as_array()
        .ok_or("it has no samples")?;
    let names: Vec<&str> = samples.iter().filter_map(|s| s["name"].as_str()).collect();
    match names
        == lock
            .samples
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>()
    {
        true => Ok(()),
        false => Err("its samples are not the lock's".into()),
    }
}

/// Whether this build of rvr names one build (a known commit, its changes recorded: SPEC §12.3), or why not.
pub fn identified() -> Result<(), String> {
    match crate::press::commit() {
        "unknown" => Err("this rvr was built from no known commit (its commit is unknown), so what it made cannot be told from another build's: build it from a git checkout, or install a released rvr".into()),
        commit if commit.ends_with("-dirty") => Err(format!("this rvr was built from changed code that left no record of the changes (its commit is {commit}): build it from a clean checkout, or install a released rvr")),
        _ => Ok(()),
    }
}

/// Whether this build of rvr made a file (its `made`), or why not.
// Columns computed by another build (another version, commit or compiler) are not copied: the
// new file names this build.
pub fn same_build(made: &Value) -> Result<(), String> {
    identified()?;
    by_rvr(made)?;
    let made = &made["toolchain"];
    if !one_build(made, &crate::press::toolchain()) {
        return Err(format!(
            "it was made by another build of rvr ({} at {})",
            made["version"].as_str().unwrap_or("?"),
            made["commit"].as_str().unwrap_or("?")
        ));
    }
    Ok(())
}

/// Whether two `made.toolchain`s name one build: by the fields `builds` names, and rowver ("15" in every file that opens).
fn one_build(made: &Value, this: &Value) -> bool {
    [
        "program", "version", "commit", "compiler", "target", "rowver",
    ]
    .iter()
    .all(|key| made[key] == this[key])
}

/// Refuse a file (its `made`) that another program made: `it was made by PROGRAM VERSION, not rvr`.
fn by_rvr(made: &Value) -> Result<(), String> {
    let text = |key: &str| made["toolchain"][key].as_str().unwrap_or("?");
    match text("program") {
        "rvr" => Ok(()),
        program => Err(format!(
            "it was made by {program} {}, not rvr",
            text("version")
        )),
    }
}

/// Why a file at the target cannot be built on: for what it holds, or only for its build (SPEC §8.6).
pub enum Unbuilt {
    /// What it holds: why.
    Why(String),
    /// Only the build that made it, said as `builds` says it.
    Build(String),
}

/// What a file at the target gives a press of columns of `kinds`, or why it cannot (SPEC §8.6).
// For its build only when all else would let it be built on. Its header is judged first: its
// arrays are read only once it will be built on.
pub fn read(
    file: rowver::Result<Reader>,
    texts: &crate::texts::Texts,
    recipe: &Recipe,
    lock: &Lock,
    asked: &[Events],
    kinds: &[(rvr_recipe::Kind, bool)],
) -> Result<Base, Unbuilt> {
    let file = file.map_err(|e| match e {
        rowver::Error::Io(e) => format!("it could not be read: {}", rowver::plain_it(&e)),
        e => format!("it could not be read ({e})"),
    });
    let file = file.map_err(Unbuilt::Why)?;
    let made = &file.header()["made"];
    let judged = judged(&file, texts, recipe, lock, asked).map_err(Unbuilt::Why)?;
    // The columns it gives are of this press's kinds, which no build would change.
    let given: Vec<&str> = match &judged {
        Judged::Columns(reused, _) => recipe
            .columns
            .iter()
            .zip(reused)
            .filter(|(_, r)| **r)
            .map(|((n, _), _)| n.as_str())
            .collect(),
        Judged::Samples(..) => recipe.columns.iter().map(|(n, _)| n.as_str()).collect(),
    };
    crate::plan::same_kinds(&file, recipe, kinds, &given).map_err(Unbuilt::Why)?;
    if same_build(made).is_err() {
        return Err(Unbuilt::Build(builds(
            &file.path().display().to_string(),
            &made["toolchain"],
            &crate::press::toolchain(),
        )));
    }
    filled(file, judged).map_err(Unbuilt::Why)
}

/// `FILE was made by BUILD; this is BUILD.`, each build named for what differs, or what keeps
/// this build from building on any file (SPEC §8.6).
fn builds(path: &str, made: &Value, this: &Value) -> String {
    let text = |build: &Value, key: &str| build[key].as_str().unwrap_or("?").to_owned();
    let named = |build: &Value, more: bool| match more {
        true => format!(
            "{} {} (commit {}, {}, {})",
            text(build, "program"),
            text(build, "version"),
            text(build, "commit"),
            text(build, "compiler"),
            text(build, "target")
        ),
        false => format!(
            "{} {} (commit {})",
            text(build, "program"),
            text(build, "version"),
            text(build, "commit")
        ),
    };
    let commit = text(this, "commit");
    let alike = ["program", "version", "commit"]
        .iter()
        .all(|key| made[key] == this[key]);
    match commit.as_str() {
        "unknown" => format!("{path} was made by {}; this rvr's commit is unknown (it was not built from a git checkout), and such a build builds on no file.", named(made, false)),
        dirty if dirty.ends_with("-dirty") => format!("{path} was made by {}; this rvr has uncommitted changes (its commit is {dirty}), and such a build builds on no file.", named(made, false)),
        _ => format!("{path} was made by {}; this is {}.", named(made, alike), named(this, alike)),
    }
}

/// What a file gives a press, judged from its header alone.
enum Judged {
    /// Its rows, with these of its columns copied (`reused`), and whether it is only added to.
    Columns(Vec<bool>, bool),
    /// Its rows of the samples the lock holds as it did, and the samples added, read whole.
    Samples(Vec<((String, String), Plan)>, Vec<String>),
}

/// What a file at the target gives this press, its build aside, or why it cannot: from its header.
fn judged(
    file: &Reader,
    texts: &crate::texts::Texts,
    recipe: &Recipe,
    lock: &Lock,
    asked: &[Events],
) -> Result<Judged, String> {
    if file.empty() {
        return Err(
            "it is empty (rvr refill gives its columns back, checked against its checksums)".into(),
        );
    }
    let header = file.header();
    let made = &header["made"];
    let text = |key: &str| made[key]["text"].as_str();
    let old = Recipe::read(text("recipe").unwrap_or_default())
        .map_err(|e| format!("its recipe cannot be read ({})", e.line()))?;
    if cuts(&old) != cuts(recipe) {
        return Err("the cuts under [keep], or what they use, have changed".into());
    }
    if totaled(&old) != totaled(recipe) {
        return Err("the totals under [totals] have changed, which count every event read".into());
    }
    if old.chunk_rows() != recipe.chunk_rows() {
        let grouped = |n: usize| rowver::rvr::grouped(n as u64);
        return Err(format!("the recipe's chunk_rows has changed ({} to {}), and a column is copied in its file's chunks", grouped(old.chunk_rows()), grouped(recipe.chunk_rows())));
    }
    let reused: Vec<bool> = recipe
        .columns
        .iter()
        .map(|(name, _)| {
            file.record(name).is_some() && only(&old, &[name]) == only(recipe, &[name])
        })
        .collect();
    if text("samples") != Some(texts.samples.as_str()) || text("lock") != Some(texts.lock.as_str())
    {
        return samples(file, recipe, &reused, lock, asked);
    }
    same_samples(header, lock)?;
    let files = made["files"].as_object().ok_or("it records no files")?;
    for (sample, want) in lock.samples.iter().zip(asked) {
        if files.get(&sample.name).map(|s| &s["events"]) != Some(&want.record()) {
            return Err(format!(
                "it chose other events of {} (another --events, --random or --seed)",
                sample.name
            ));
        }
    }
    let in_place = only_added(header, recipe, &reused);
    Ok(Judged::Columns(reused, in_place))
}

/// What a file judged to be built on gives this press, its rows read.
fn filled(file: Reader, judged: Judged) -> Result<Base, String> {
    match judged {
        Judged::Columns(reused, in_place) => {
            let rows = crate::fill::rows(file, &[], &HashSet::new())
                .map_err(|e| format!("it could not be read ({e})"))?;
            let kept = rows
                .files
                .iter()
                .map(|(key, plan)| {
                    (
                        key.clone(),
                        rows.entries[plan.rows.clone()]
                            .iter()
                            .map(|&e| e as u64)
                            .collect(),
                    )
                })
                .collect();
            Ok(Base::Columns(Earlier {
                file: rows.file,
                reused,
                kept,
                in_place,
            }))
        }
        Judged::Samples(plans, added) => {
            let mut fill = crate::fill::rows(file, &[], &HashSet::new())?;
            fill.files.extend(plans);
            fill.added = Some(added);
            Ok(Base::Samples(fill))
        }
    }
}

/// Whether `recipe` only adds columns to the file of this header, stored or derived: every column
/// it has kept as it is (`reused`) and in its order, every derived column with its expression, and
/// one more at least.
fn only_added(header: &Value, recipe: &Recipe, reused: &[bool]) -> bool {
    let names = |list: &Value| -> Vec<String> {
        list.as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| c["name"].as_str().map(str::to_owned))
            .collect()
    };
    let kept: Vec<String> = recipe
        .columns
        .iter()
        .zip(reused)
        .filter(|(_, same)| **same)
        .map(|((name, _), _)| name.clone())
        .collect();
    let derived = header["derived"]["columns"]
        .as_array()
        .into_iter()
        .flatten();
    let derived_kept = derived.into_iter().all(|record| {
        recipe.derived.iter().any(|(name, expression)| {
            record["name"] == name.as_str() && record["expression"] == expression.as_str()
        })
    });
    let more = kept.len() < recipe.columns.len()
        || header["derived"]["columns"].as_array().map_or(0, Vec::len) < recipe.derived.len();
    names(&header["data"]["cols"]) == kept && derived_kept && more
}

/// When the lock's samples changed since the file was pressed, its rows of the samples the lock
/// holds as it did (the same files, tree, metadata and event choice); the others are read whole.
/// Its columns must be the recipe's.
fn samples(
    file: &Reader,
    recipe: &Recipe,
    reused: &[bool],
    lock: &Lock,
    asked: &[Events],
) -> Result<Judged, String> {
    let changed: Vec<&str> = recipe
        .columns
        .iter()
        .zip(reused)
        .filter(|(_, same)| !**same)
        .map(|((n, _), _)| n.as_str())
        .collect();
    if !changed.is_empty() {
        return Err(format!("samples.lock has changed since, and so have the columns ({} new or changed): a press builds on a file for a change of either, not of both", changed.join(", ")));
    }
    let made = &file.header()["made"];
    let old = Lock::read(made["lock"]["text"].as_str().unwrap_or_default())
        .map_err(|p| format!("its samples.lock does not check out ({p})"))?;
    let names = |samples: &Value| -> Vec<String> {
        samples
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| s["name"].as_str().map(str::to_owned))
            .collect()
    };
    if names(&file.header()["data"]["samples"])
        != old
            .samples
            .iter()
            .map(|s| s.name.clone())
            .collect::<Vec<_>>()
    {
        return Err("its samples are not its own lock's".into());
    }
    let (mut added, mut plans) = (Vec::new(), Vec::new());
    for (sample, want) in lock.samples.iter().zip(asked) {
        let Some(was) = old.samples.iter().find(|s| s.name == sample.name) else {
            for f in &sample.files {
                let read = vec![(0, f.stop.unwrap_or(f.entries))];
                let plan = Plan {
                    rows: 0..0,
                    read,
                    kept: Vec::new(),
                    record: Value::Null,
                    unread: true,
                };
                plans.push(((sample.name.clone(), f.at.clone()), plan));
            }
            added.push(sample.name.clone());
            continue;
        };
        let files =
            |s: &rowver::study::lock::Sample| s.files.iter().map(unplanned).collect::<Vec<_>>();
        if was.tree != sample.tree || was.metadata != sample.metadata || files(was) != files(sample)
        {
            return Err(format!(
                "{} is another sample in samples.lock now (its files, tree or metadata)",
                sample.name
            ));
        }
        if made["files"][&sample.name]["events"] != want.record() {
            return Err(format!(
                "it chose other events of {} (another --events, --random or --seed)",
                sample.name
            ));
        }
    }
    Ok(Judged::Samples(plans, added))
}

#[cfg(test)]
mod tests {
    use super::*;

    // SPEC 8.6
    #[test]
    fn another_build_is_named_for_what_differs() {
        let build = |version: &str, commit: &str, compiler: &str, target: &str| serde_json::json!({"program": "rvr", "version": version, "rowver": "15", "commit": commit, "compiler": compiler, "target": target});
        let made = build("15.0.0", "aaa", "rustc 1.91.0", "aarch64-apple-darwin");
        let said = |this: Value| builds("f.rvr", &made, &this);
        assert_eq!(
            said(build(
                "15.0.1",
                "bbb",
                "rustc 1.91.0",
                "aarch64-apple-darwin"
            )),
            "f.rvr was made by rvr 15.0.0 (commit aaa); this is rvr 15.0.1 (commit bbb)."
        );
        assert_eq!(
            said(build("15.0.0", "aaa", "rustc 1.92.0", "x86_64-unknown-linux-gnu")),
            "f.rvr was made by rvr 15.0.0 (commit aaa, rustc 1.91.0, aarch64-apple-darwin); this is rvr 15.0.0 (commit aaa, rustc 1.92.0, x86_64-unknown-linux-gnu)."
        );
        assert_eq!(said(build("15.0.0", "unknown", "rustc 1.91.0", "aarch64-apple-darwin")), "f.rvr was made by rvr 15.0.0 (commit aaa); this rvr's commit is unknown (it was not built from a git checkout), and such a build builds on no file.");
        assert_eq!(said(build("15.0.0", "aaa-dirty", "rustc 1.91.0", "aarch64-apple-darwin")), "f.rvr was made by rvr 15.0.0 (commit aaa); this rvr has uncommitted changes (its commit is aaa-dirty), and such a build builds on no file.");
    }

    // SPEC 8.6
    #[test]
    fn two_builds_told_apart_are_never_named_alike() {
        let build = |version: &str, commit: &str, compiler: &str, target: &str| serde_json::json!({"program": "rvr", "version": version, "rowver": "15", "commit": commit, "compiler": compiler, "target": target});
        let this = build("15.0.0", "aaa", "rustc 1.91.0", "aarch64-apple-darwin");
        let mut alike = this.clone();
        alike["more"] = "a field no build is named by".into();
        assert!(one_build(&alike, &this));
        for (key, other) in [
            ("version", "15.0.1"),
            ("commit", "bbb"),
            ("compiler", "rustc 1.92.0"),
            ("target", "x86_64-unknown-linux-gnu"),
        ] {
            let mut made = this.clone();
            made[key] = other.into();
            assert!(!one_build(&made, &this), "{key}");
            let said = builds("f.rvr", &made, &this);
            let (was, now) = said.trim_end_matches('.').split_once("; this is ").unwrap();
            assert_ne!(
                was.trim_start_matches("f.rvr was made by "),
                now,
                "{key}: {said}"
            );
        }
    }

    const BASE: &str = r#"
format = "rvr-recipe"
version = 1

[define]
good_jet = "Jet_pt > 30"
hard_jet = "Jet_pt > 80"

[keep]
two_jets = "count(good_jet) >= 2"
one_hard = "count(Jet_pt > 50) >= 1"

[columns]
MET = "MET_pt"
n_jet = "count(good_jet)"
n_hard = "count(hard_jet)"

[totals]

[derived]
"#;

    fn same(old: &str, new: &str, column: &str) -> bool {
        let (old, new) = (Recipe::read(old).unwrap(), Recipe::read(new).unwrap());
        let name = column.to_string();
        only(&old, &[&name]) == only(&new, &[&name])
    }

    fn same_cuts(old: &str, new: &str) -> bool {
        cuts(&Recipe::read(old).unwrap()) == cuts(&Recipe::read(new).unwrap())
    }

    // SPEC 8.2, 8.5
    #[test]
    fn a_column_or_a_cut_is_the_same_only_with_everything_it_reaches() {
        let added = BASE.replace("[columns]", "[columns]\nht = \"sum(Jet_pt[good_jet])\"");
        for column in ["MET", "n_jet", "n_hard"] {
            assert!(same(BASE, &added, column), "{column}");
        }
        assert!(!same(BASE, &added, "ht"), "a new column is read");
        assert!(same_cuts(BASE, &added));
        // A changed defined name changes what reaches it, and only that.
        let tighter = BASE.replace("Jet_pt > 30", "Jet_pt > 40");
        assert!(!same(BASE, &tighter, "n_jet"));
        assert!(same(BASE, &tighter, "MET"), "MET reaches no defined name");
        assert!(
            same(BASE, &tighter, "n_hard"),
            "n_hard reaches hard_jet, not good_jet"
        );
        assert!(!same_cuts(BASE, &tighter));
        let harder = BASE.replace("Jet_pt > 80", "Jet_pt >= 80");
        assert!(!same(BASE, &harder, "n_hard"));
        assert!(same(BASE, &harder, "n_jet"));
        assert!(same_cuts(BASE, &harder), "no cut reaches hard_jet");
        // A column stored as another kind is changed.
        let stored = BASE.replace(
            "n_jet = \"count(good_jet)\"",
            "n_jet = { value = \"count(good_jet)\", stored = \"i2\" }",
        );
        assert!(!same(BASE, &stored, "n_jet"));
        // Reading a column needs only what it reaches.
        let hard = String::from("n_hard");
        let read = only(&Recipe::read(BASE).unwrap(), &[&hard]);
        assert!(read.keep.is_empty());
        assert_eq!(read.defines.keys().collect::<Vec<_>>(), ["hard_jet"]);
    }
}
