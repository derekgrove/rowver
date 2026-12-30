//! Full-validation cross-checks of embedded study texts (`recipe.toml`, `samples.toml`,
//! `samples.lock`; docs/FORMAT.md §6, §6.3) against the header's samples, files, columns, and types.

use super::columns::{form, form_shown};
use super::facts::{same, Numbers};
use super::identity::Reads;
use super::{items, MEND};
use crate::choice::Events;
use crate::study::lock::{self, Lock};
use crate::{invalid, Result};
use rvr_recipe::{per_event, Array, Columns, Constant, Kind, Recipe, Scope, Values};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;

/// Parses and cross-checks the embedded study texts against the file header.
/// Returns a per-column mask indicating computed columns that must only contain canonical quiet NaNs.
pub(super) fn validate(header: &Value, reads: &Reads) -> Result<Vec<bool>> {
    let (data, made) = (&header["data"], &header["made"]);
    let source = made["recipe"]["text"].as_str().unwrap_or_default();
    let recipe = Recipe::read(source).map_err(|e| {
        invalid(format!(
            "made.recipe.text cannot be read as a recipe the recipe reference accepts ({}). {}",
            e.line(),
            super::derived::remedy(header)
        ))
    })?;
    let stored: Vec<&str> = recipe
        .columns
        .iter()
        .map(|(name, _)| name.as_str())
        .collect();
    if stored != super::snapshot::pressed(made) {
        return Err(invalid(format!("made.recipe.columns is {}, and the recipe's [columns] stores {stored:?}, in that order (docs/FORMAT.md §6): {MEND}", made["recipe"]["columns"])));
    }
    if recipe.derived != super::derived::listed(header) {
        return Err(invalid(format!("the [derived] table of made.recipe.text does not list the derived columns its header records, by the same names and expressions in the same order (docs/FORMAT.md §10): one of the two was edited after it was written. {}", super::derived::remedy(header))));
    }
    if data["chunk_rows"].as_u64() != Some(recipe.chunk_rows() as u64) {
        return Err(invalid(format!("data.chunk_rows is {}, and it is the recipe's chunk_rows, {} (65,536 when the recipe gives none; docs/FORMAT.md §3, §7): {MEND}", data["chunk_rows"], crate::rvr::grouped(recipe.chunk_rows() as u64))));
    }
    if recipe.title.as_deref() != made.get("title").and_then(Value::as_str) {
        return Err(invalid(format!("made.title is {}, and it is the recipe's title, there exactly when the recipe sets one (docs/FORMAT.md §6): {MEND}", made.get("title").unwrap_or(&Value::Null))));
    }
    let refused = |what: &str, p: crate::study::Problems| {
        invalid(format!(
            "{what}: {}. {MEND}",
            p.to_string().replace('\n', "; ")
        ))
    };
    let toml_text = made["samples"]["text"].as_str().unwrap_or_default();
    crate::study::samples::read(toml_text).map_err(|p| {
        refused(
            "made.samples.text is not a samples.toml docs/SPEC.md §3 accepts",
            p,
        )
    })?;
    let lock_text = made["lock"]["text"].as_str().unwrap_or_default();
    let lock = Lock::read(lock_text).map_err(|p| {
        refused(
            "made.lock.text is not a samples.lock docs/FORMAT.md §6.3 accepts",
            p,
        )
    })?;
    lock::agree(toml_text, &lock)
        .map_err(|p| refused("made.lock.text was not resolved from made.samples.text", p))?;
    samples(header, &lock, &recipe, reads)?;
    columns(data, &lock, &recipe)?;
    Ok(recipe
        .columns
        .iter()
        .map(|(name, expression)| !recipe.keeps_bits(name, expression))
        .collect())
}

/// Cross-checks `data` and `made.files` against `lock` and `recipe`, sample by sample.
fn samples(header: &Value, lock: &Lock, recipe: &Recipe, reads: &Reads) -> Result<()> {
    let (data, made) = (&header["data"], &header["made"]);
    let held = items(&data["samples"]);
    let names = |samples: Vec<(&str, &str)>| {
        samples
            .iter()
            .map(|(n, l)| format!("{n} ({l})"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let file_samples: Vec<(&str, &str)> = held
        .iter()
        .map(|s| {
            (
                s["name"].as_str().unwrap_or_default(),
                s["label"].as_str().unwrap_or_default(),
            )
        })
        .collect();
    let lock_samples: Vec<(&str, &str)> = lock
        .samples
        .iter()
        .map(|s| (s.name.as_str(), s.label.as_str()))
        .collect();
    if file_samples != lock_samples {
        return Err(invalid(format!("data.samples holds {}, and it holds the lock's samples, in its order, with their names and labels: {} (docs/FORMAT.md §3): {MEND}", names(file_samples), names(lock_samples))));
    }
    let totals: Vec<&str> = recipe.totals.iter().map(|t| t.name.as_str()).collect();
    let file_has = |sample: &Value, key: &str| {
        let files = sample["files"].as_object();
        files.is_some_and(|files| files.values().any(|file| file.get(key).is_some()))
    };
    let sources = made["files"].as_object();
    let holed = sources.is_some_and(|s| s.values().any(|sample| file_has(sample, "holes")));
    for locked in &lock.samples {
        let name = locked.name.as_str();
        if let Some(total) = totals.iter().find(|t| locked.metadata.contains_key(**t)) {
            return Err(invalid(format!("recipe total {total} collides with metadata key on sample {name} (docs/FORMAT.md §5): rename either the total or the metadata key, resolve, and re-press")));
        }
        let place = format!("made.files[{name:?}]");
        let source = &made["files"][name];
        // First-N selection omits non-empty files that receive zero entries.
        let events = Events::read(&source["events"])?;
        let want: Vec<&lock::File> = match events {
            Events::First(_) => {
                let entries: Vec<u64> = locked.files.iter().map(|f| f.entries).collect();
                locked
                    .files
                    .iter()
                    .zip(lock::reads(&entries, events))
                    .filter(|(f, planned)| planned.read > 0 || f.entries == 0)
                    .map(|(f, _)| f)
                    .collect()
            }
            _ => locked.files.iter().collect(),
        };
        let paths: Vec<&str> = items(&data["files"])
            .iter()
            .filter(|f| f["sample"] == name)
            .filter_map(|f| f["path"].as_str())
            .collect();
        let wanted: Vec<&str> = want.iter().map(|f| f.at.as_str()).collect();
        if paths != wanted {
            return Err(invalid(format!("data.files lists of sample {name} {paths:?}, and it lists the lock's files of the sample in its order, leaving out each one the first N never reached (its stop would be 0): {wanted:?} (docs/FORMAT.md §3): {MEND}")));
        }
        // Verify per-file random `take` counts against `reads` if unchanged, else re-run selection.
        if let Events::Random { n, seed } = locked.events {
            let counts = if events == locked.events {
                locked.files.iter().map(|f| match reads.get(&(name, f.at.as_str())) {
                    Some((super::identity::Read::Chosen(chosen), _)) => Ok(chosen.len() as u64),
                    _ => Err(invalid(format!("a bug in rowver: the random choice of sample {name} was made again without {} (data.files lists it): please report it", f.at))),
                }).collect::<Result<Vec<u64>>>()?
            } else {
                crate::choice::counts(
                    &locked.files.iter().map(|f| f.entries).collect::<Vec<_>>(),
                    n,
                    seed,
                )
            };
            locked
                .takes(&counts)
                .map_err(|why| invalid(format!("made.lock.text: {why}")))?;
        }
        for file in want {
            let at = format!("{place}.files[{:?}]", file.at);
            let record = &source["files"][file.at.as_str()];
            if record["tree"] != locked.tree.as_str() {
                return Err(invalid(format!("{at}.tree is {}, and it is the lock's tree for the sample, {:?} (docs/FORMAT.md §6): {MEND}", record["tree"], locked.tree)));
            }
            if record["uuid"] != file.uuid.as_str() {
                return Err(invalid(format!("{at}.uuid is {}, and it is the UUID the lock gives the file, {:?} (docs/FORMAT.md §6): {MEND}", record["uuid"], file.uuid)));
            }
            if super::whole_count(&record["entries"]) != Some(file.entries) {
                return Err(invalid(format!("{at}.entries is {}, and it is the entries the lock gives the file, {} (docs/FORMAT.md §6): {MEND}", record["entries"], file.entries)));
            }
            let (read, holes) = &reads[&(name, file.at.as_str())];
            let some = super::identity::read_file(read, holes);
            let mut held: Vec<&str> = record
                .get("totals")
                .and_then(Value::as_object)
                .map(|t| t.keys().map(String::as_str).collect())
                .unwrap_or_default();
            let mut want_totals = if some { totals.clone() } else { Vec::new() };
            held.sort_unstable();
            want_totals.sort_unstable();
            if held != want_totals {
                return Err(invalid(format!("{at}.totals holds {held:?}, and a file the press read holds each total of the recipe's [totals], and one it did not read none: {want_totals:?} (docs/FORMAT.md §6): {MEND}")));
            }
        }
        let metadata = source["metadata"].as_object().cloned().unwrap_or_default();
        let mut keys: Vec<&str> = locked
            .metadata
            .keys()
            .map(String::as_str)
            .chain(["events_read", "events_total"])
            .collect();
        keys.extend(holed.then_some("events_missing"));
        keys.extend(&totals);
        let mut have: Vec<&str> = metadata.keys().map(String::as_str).collect();
        have.sort_unstable();
        keys.sort_unstable();
        if have != keys {
            return Err(invalid(format!("{place}.metadata holds the keys {have:?}, and it holds the lock's metadata of the sample, events_read, events_total, events_missing when the file has holes, and each total: {keys:?} (docs/FORMAT.md §6): {MEND}")));
        }
        if let Some((key, value)) = locked
            .metadata
            .iter()
            .find(|(key, value)| !same(value, &metadata[key.as_str()], Numbers::Written))
        {
            return Err(invalid(format!("{place}.metadata.{key} is {}, and it is the lock's value, {value} (docs/FORMAT.md §6): {MEND}", metadata[key.as_str()])));
        }
        if super::whole_count(&metadata["events_total"]) != Some(locked.events_total) {
            return Err(invalid(format!("{place}.metadata.events_total is {}, and it is the entries of all the sample's files in the lock, {} (docs/FORMAT.md §5): {MEND}", metadata["events_total"], locked.events_total)));
        }
        let read_any = file_has(source, "totals");
        for total in totals.iter().filter(|_| !read_any) {
            let at = format!("{place}.metadata.{total}");
            if super::identity::total(&metadata[*total], &at)? != 0.0 {
                return Err(invalid(format!("{at} is {}, and no file of the sample holds that total (the press read none of them), so it is 0.0 (docs/FORMAT.md §6): {MEND}", metadata[*total])));
            }
        }
    }
    Ok(())
}

/// Zero-row `Columns` adapter backed by a sample's lock branch list, used for static type inference.
struct Branches<'a>(BTreeMap<&'a str, (Kind, bool)>);

impl Columns for Branches<'_> {
    fn column(&self, name: &str) -> rvr_recipe::Result<Option<Array>> {
        Ok(self.0.get(name).map(|&(kind, listed)| {
            let values = Values::from_bytes(kind, &[]);
            if listed {
                Array::Object {
                    offsets: Arc::new(vec![0]),
                    values,
                }
            } else {
                Array::Event(values)
            }
        }))
    }

    fn has(&self, name: &str) -> bool {
        self.0.contains_key(name)
    }
}

/// First observed column `(kind, is_jagged)` together with its `(sample_name, file_path)`.
type Where<'a> = ((Kind, bool), &'a str, &'a str);

/// Aggregates inferred column types and deduplicated per-sample diagnostics across a lockfile.
struct Findings<'a> {
    /// Global or cross-sample error messages emitted verbatim.
    said: Vec<String>,
    /// Identical per-sample errors grouped with the samples where they occurred.
    shared: Vec<(String, Vec<String>)>,
    /// First observed type per column and whether a mismatch has already been reported.
    seen: Vec<(Option<Where<'a>>, bool)>,
}

impl<'a> Findings<'a> {
    /// Creates a new accumulator for `columns` columns, seeded with initial global errors `said`.
    fn new(columns: usize, said: Vec<String>) -> Self {
        Findings {
            said,
            shared: Vec::new(),
            seen: vec![(None, false); columns],
        }
    }

    /// Records a diagnostic `problem` for `sample`, deduplicating identical messages across samples.
    fn say(&mut self, problem: String, sample: &str) {
        match self.shared.iter_mut().find(|(was, _)| *was == problem) {
            Some((_, samples)) if samples.iter().any(|s| s == sample) => {}
            Some((_, samples)) => samples.push(sample.to_owned()),
            None => self.shared.push((problem, vec![sample.to_owned()])),
        }
    }

    /// Records an observed `(kind, is_jagged)` for column `at`, returning the first observation on the first mismatch.
    fn found(
        &mut self,
        at: usize,
        kind: (Kind, bool),
        sample: &'a str,
        path: &'a str,
    ) -> Option<Where<'a>> {
        match &mut self.seen[at] {
            (held @ None, _) => *held = Some((kind, sample, path)),
            (Some(first), mixed) if first.0 != kind && !*mixed => {
                *mixed = true;
                return Some(*first);
            }
            _ => {}
        }
        None
    }

    /// Returns inferred column types (defaulting unseen columns to flat `f8`), or all collected errors.
    fn finish(mut self, one: &str, many: &str) -> Result<Vec<(Kind, bool)>> {
        for (problem, samples) in &self.shared {
            let names = samples.join(", ");
            self.said.push(match samples.len() {
                1 => format!("{problem} (sample {names}, over {one})"),
                _ => format!("{problem} (samples {names}, over {many})"),
            });
        }
        if !self.said.is_empty() {
            return Err(invalid(self.said.join("\n")));
        }
        let first = |(held, _): (Option<Where>, bool)| held.map_or((Kind::F8, false), |w| w.0);
        Ok(self.seen.into_iter().map(first).collect())
    }
}

/// Ensures `text` ends with terminal punctuation (`.` or `?`).
fn sentence(text: &str) -> String {
    if text.ends_with(['.', '?']) {
        text.to_owned()
    } else {
        format!("{text}.")
    }
}

/// Returns whether any expression in `recipe` references `sample.file`.
fn reads_file(recipe: &Recipe) -> bool {
    let mut fields = std::collections::BTreeSet::new();
    let parsed: Vec<rvr_recipe::Expression> = recipe
        .derived
        .iter()
        .filter_map(|(_, e)| rvr_recipe::parse(e).ok())
        .collect();
    let cuts = recipe.keep.iter().flat_map(rvr_recipe::Cut::expressions);
    let all = recipe
        .defines
        .values()
        .chain(cuts)
        .chain(recipe.columns.iter().map(|(_, e)| e))
        .chain(recipe.totals.iter().map(|t| &t.value))
        .chain(&parsed);
    all.for_each(|expression| rvr_recipe::fields_of(expression, &mut fields));
    fields.contains("file")
}

/// Returns the `sample.file` paths to type-check: all files if `every` is true, else just the first (or `""`).
fn paths(sample: &lock::Sample, every: bool) -> Vec<&str> {
    let all: Vec<&str> = sample.files.iter().map(|f| f.at.as_str()).collect();
    match (every, all.first()) {
        (true, Some(_)) => all,
        (false, Some(first)) => vec![first],
        (_, None) => vec![""],
    }
}

/// Formats `(kind, is_jagged)` for diagnostics (`"f4"` or `"a list of f4"`).
fn shape((kind, listed): (Kind, bool)) -> String {
    if listed {
        format!("a list of {}", kind.name())
    } else {
        kind.name().to_owned()
    }
}

/// Type-checks `recipe` against every sample's branch list in `lock`, returning each `[columns]` `(Kind, is_jagged)`.
pub fn kinds(recipe: &Recipe, lock: &Lock) -> Result<Vec<(Kind, bool)>> {
    let clashing = defines_apart(recipe, lock);
    let clashes = !clashing.is_empty();
    let every = reads_file(recipe);
    let mut findings = Findings::new(recipe.columns.len(), clashing);
    for sample in &lock.samples {
        let Some(list) = lock.branches_of(sample) else {
            findings.said.push(format!(
                "samples.lock sample {:?} names a branch list it does not hold: resolve again",
                sample.name
            ));
            continue;
        };
        let branches = Branches(
            list.list
                .iter()
                .filter_map(|b| {
                    Some((
                        b.name.as_str(),
                        (Kind::named(&b.kind).ok()?, b.shape != lock::Shape::Flat),
                    ))
                })
                .collect(),
        );
        for path in paths(sample, every) {
            let mut metadata: BTreeMap<String, Constant> = super::derived::fields(&sample.metadata);
            metadata.insert("file".into(), Constant::Text(path.to_owned()));
            let scope = Scope::new(&branches, &metadata, &recipe.defines);
            let mut problems = Vec::new();
            let mut fails = |what: String, e: rvr_recipe::Error| {
                // Suppress repeated define/branch clash errors already reported globally above.
                if clashes && e.clash() {
                    return;
                }
                // Report unreadable ROOT branches explicitly instead of as missing columns.
                if let Some(b) = e
                    .missing()
                    .and_then(|name| list.list.iter().find(|b| b.name == name && b.why.is_some()))
                {
                    let why = b.why.as_deref().unwrap_or_default();
                    return problems.push(format!("{what}: {} is a branch of a type rvr cannot read ({why}): leave it out of the recipe.", b.name));
                }
                let near = e.missing().map(|name| {
                    rvr_recipe::meant(
                        name,
                        list.list
                            .iter()
                            .filter(|b| b.why.is_none())
                            .map(|b| b.name.as_str()),
                    )
                });
                let (text, near) = (sentence(&e.0), near.unwrap_or_default());
                problems.push(format!("{what}: {text}{near}"));
            };
            for cut in &recipe.keep {
                let place = format!("[keep] {}", cut.name);
                // Skip evaluating `pass` when the cut's `when` predicate excludes this sample.
                let applies = match cut.when.as_ref().map(|when| scope.evaluate(when)) {
                    None => Ok(true),
                    Some(Ok(Array::Constant(Constant::Truth(false) | Constant::Missing(_)))) => {
                        Ok(false)
                    }
                    Some(Ok(value)) => Scope::condition(value, 0).map(|_| true),
                    Some(Err(e)) => Err(e),
                };
                let passes = match applies {
                    Ok(true) => scope.mask(&cut.pass, 0).map(drop),
                    Ok(false) => Ok(()),
                    Err(e) => Err(e),
                };
                if let Err(e) = passes {
                    fails(place, e);
                }
            }
            for total in recipe.totals.iter().filter(|total| total.tree.is_none()) {
                match scope.evaluate(&total.value).and_then(|v| per_event(v, 0)) {
                    Err(e) => fails(format!("[totals] {}", total.name), e),
                    // Totals must evaluate to a single scalar per event, not a jagged list.
                    Ok(Array::Object { .. }) => {
                        let sum = match &total.value {
                            rvr_recipe::Expression::Name(name) => format!("sum({name})"),
                            _ => "sum(…)".into(),
                        };
                        fails(format!("[totals] {}", total.name), rvr_recipe::problem(format!("a total sums one number per event, and this gives a list for each: sum the list, as {} = \"{sum}\"", total.name)));
                    }
                    Ok(_) => {}
                }
            }
            for (at, (name, expression)) in recipe.columns.iter().enumerate() {
                let array = match scope.evaluate(expression).and_then(|v| per_event(v, 0)) {
                    Ok(array) => array,
                    Err(e) => {
                        fails(format!("[columns] {name}"), e);
                        continue;
                    }
                };
                let (kind, listed) = array.shape().expect("per_event gives one value per event");
                let now = (recipe.stored.get(name).copied().unwrap_or(kind), listed);
                if let Some((was, before, there)) = findings.found(at, now, &sample.name, path) {
                    findings.said.push(if before == sample.name {
                        // Within one sample, differing column types come from `sample.file` branches.
                        format!("[columns] {name} is {} in file {there} and {} in file {path} of sample {before}, as sample.file gives them, and a column has one kind in every file: give each value it takes there one kind, or store it as one, as {name} = {{ value = \"…\", stored = \"f8\" }}", shape(was), shape(now))
                    } else {
                        format!("[columns] {name} is {} in sample {before} and {} in sample {}, as their branch lists in samples.lock give, and a column has one kind in every file: name the samples' branches apart, or convert it in the recipe, as {name} = {{ value = \"…\", stored = \"f8\" }}", shape(was), shape(now), sample.name)
                    });
                }
            }
            for problem in problems {
                findings.say(problem, &sample.name);
            }
        }
    }
    findings.finish(
        "the branches samples.lock lists for it",
        "the branches samples.lock lists for each",
    )
}

/// Type-checks `[derived]` expressions against inferred stored column `kinds` and metadata across all samples.
pub fn derived_kinds(
    recipe: &Recipe,
    lock: &Lock,
    kinds: &[(Kind, bool)],
) -> Result<Vec<(Kind, bool)>> {
    let mut findings = Findings::new(recipe.derived.len(), Vec::new());
    let parsed: Vec<Option<rvr_recipe::Expression>> = recipe
        .derived
        .iter()
        .map(|(_, e)| rvr_recipe::parse(e).ok())
        .collect();
    let stored: BTreeMap<&str, (Kind, bool)> = recipe
        .columns
        .iter()
        .map(|(n, _)| n.as_str())
        .zip(kinds.iter().copied())
        .collect();
    let defines = BTreeMap::new();
    let every = reads_file(recipe);
    for sample in &lock.samples {
        for path in paths(sample, every) {
            let mut columns = Branches(stored.clone());
            let mut metadata: BTreeMap<String, Constant> = super::derived::fields(&sample.metadata);
            super::derived::standing_in(&mut metadata, recipe);
            metadata.insert("file".into(), Constant::Text(path.to_owned()));
            let mut failed = std::collections::BTreeSet::new();
            for (at, ((name, _), expression)) in recipe.derived.iter().zip(&parsed).enumerate() {
                let Some(expression) = expression else {
                    continue;
                };
                let mut used = std::collections::BTreeSet::new();
                rvr_recipe::reads(expression, &mut used);
                if used.iter().any(|u| failed.contains(u)) {
                    failed.insert(name.clone());
                    continue;
                }
                let array = Scope::new(&columns, &metadata, &defines)
                    .evaluate(expression)
                    .and_then(|v| per_event(v, 0));
                let now = match &array {
                    Ok(array) => array.shape().expect("per_event gives one value per row"),
                    Err(e) => {
                        let problem = format!("[derived] {name}: {}", sentence(&e.0));
                        findings.say(problem, &sample.name);
                        failed.insert(name.clone());
                        continue;
                    }
                };
                columns.0.insert(name.as_str(), now);
                if let Some((was, before, there)) = findings.found(at, now, &sample.name, path) {
                    findings.said.push(if before == sample.name {
                        format!("[derived] {name} is {} in file {there} and {} in file {path} of sample {before}, as sample.file gives them, and a derived column has one kind in every file: give each value it takes there one kind, as stored(…, \"f8\")", shape(was), shape(now))
                    } else {
                        format!("[derived] {name} is {} in sample {before} and {} in sample {}, and a derived column has one kind in every sample: give each sample's value the same kind, as stored(…, \"f8\")", shape(was), shape(now), sample.name)
                    });
                }
            }
        }
    }
    findings.finish(
        "its stored columns and metadata",
        "their stored columns and metadata",
    )
}

/// Checks for `[define]` names that collide with branch names in any sample (docs/SPEC.md §2.3).
fn defines_apart(recipe: &Recipe, lock: &Lock) -> Vec<String> {
    let names: Vec<(&str, std::collections::HashSet<&str>)> = lock
        .samples
        .iter()
        .map(|s| {
            let list = lock
                .branches_of(s)
                .map(|list| list.list.iter().map(|b| b.name.as_str()).collect())
                .unwrap_or_default();
            (s.name.as_str(), list)
        })
        .collect();
    let mut said = Vec::new();
    for name in recipe.defines.keys() {
        let samples: Vec<&str> = names
            .iter()
            .filter(|(_, list)| list.contains(name.as_str()))
            .map(|(sample, _)| *sample)
            .collect();
        if !samples.is_empty() {
            said.push(format!("[define] {name} is also the name of a branch of sample {} in samples.lock, and a name means one thing: rename the defined name, as {name}_sel, where the recipe uses it", samples.join(", ")));
        }
    }
    said
}

/// Verifies that every stored column record's type matches what `recipe` infers over `lock`.
fn columns(data: &Value, lock: &Lock, recipe: &Recipe) -> Result<()> {
    let wanted = kinds(recipe, lock).map_err(|e| {
        invalid(format!(
            "made.recipe.text, over made.lock.text's branch lists: {}",
            e.to_string().replace('\n', "; ")
        ))
    })?;
    // Derived columns must have a uniform type across all samples, even those keeping 0 rows (§10).
    derived_kinds(recipe, lock, &wanted).map_err(|e| {
        invalid(format!(
            "made.recipe.text's [derived], over made.lock.text: {}. {}",
            e.to_string().replace('\n', "; ").trim_end_matches('.'),
            super::DERIVED_MEND
        ))
    })?;
    let records = items(&data["cols"]);
    for (((name, _), &(kind, listed)), record) in recipe.columns.iter().zip(&wanted).zip(records) {
        let (have, want) = (form(record), (kind.name(), listed));
        if have != want {
            return Err(invalid(format!("data.cols[{name:?}] is {}, and the recipe makes it {} from the branches the lock lists: a copied branch keeps its kind, a computed column has its expression's, unless the recipe stores it as another (docs/FORMAT.md §4): {MEND}", form_shown(have), form_shown(want))));
        }
    }
    Ok(())
}
