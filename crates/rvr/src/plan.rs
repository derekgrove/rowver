//! Press `Plan` construction (docs/SPEC.md §2.4): validates inputs, runs cross-file agreement
//! checks, and bundles everything the pressing core needs so execution cannot fail on schema errors.

use crate::fill::{Fill, Laid};
use crate::reuse::Earlier;
use crate::samples::Choice;
use crate::texts::Texts;
use rowver::choice::Events;
use rowver::study::lock::{Branch, File, Lock, Sample};
use rowver::write;
use rvr_recipe::{Expression, Kind, Recipe};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;

/// Column element kind paired with whether the column holds a per-event list (jagged).
pub type Shape = (Kind, bool);

/// Stored column specification `(name, expression)` paired with its resolved `Shape`.
pub type Output<'a> = (&'a (String, Expression), Shape);

/// Per-sample branch schemas to verify on open, paired with all names mentioned by the recipe.
type Compared = (Vec<HashMap<String, Branch>>, BTreeSet<String>);

/// Target paths, study identity, and optional lock state for a press.
pub struct Place {
    /// Study directory used to resolve relative paths in `samples.lock`.
    pub base: PathBuf,
    /// Study name recorded in the output `.rvr` header.
    pub study: String,
    /// Output `.rvr` file path.
    pub target: PathBuf,
    /// Existing file state at `target`, opened once for plan inspection.
    pub at: At,
    /// Exclusive lock on the existing target file, if present (SPEC §8.12).
    pub locked: Option<rowver::change::Locked>,
    /// Pre-lock filesystem identity at `target` when no regular file existed to lock.
    pub found: Option<Standing>,
}

impl Place {
    /// Creates an unlocked `Place` for inspecting or planning a study at `target`.
    pub fn unlocked(base: PathBuf, study: String, target: PathBuf, at: At) -> Self {
        Place {
            base,
            study,
            target,
            at,
            locked: None,
            found: None,
        }
    }
}

/// Inspection state of an existing `.rvr` file at the press target.
pub enum At {
    /// No target file exists (or none is consulted).
    Missing,
    /// A file exists at `target` but failed to open.
    Unopened(rowver::Error),
    /// A file exists and opened; carries the reader and header validation result.
    Opened(Box<rowver::rvr::Reader>, rowver::Result<()>),
}

impl At {
    /// Opens `target` after first rolling back any interrupted in-place edit.
    pub fn open(target: &std::path::Path) -> At {
        if let Err(why) = crate::restored(target) {
            return At::Unopened(rowver::Error::Invalid(why));
        }
        At::read(target)
    }

    /// Inspects `target` read-only without recovering any interrupted in-place edit.
    pub fn read(target: &std::path::Path) -> At {
        match rowver::rvr::Reader::inspect(target) {
            Ok((file, checked)) => At::Opened(Box::new(file), checked),
            Err(rowver::Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => At::Missing,
            Err(e) => At::Unopened(e),
        }
    }

    /// Inspects a locked target file through its locked file descriptor.
    pub fn held(locked: &rowver::change::Locked) -> At {
        match locked.inspect() {
            Ok((file, checked)) => At::Opened(Box::new(file), checked),
            Err(e) => At::Unopened(e),
        }
    }

    /// Converts `At` into an optional `Reader` result (`None` when missing, `Some(Err)` if invalid).
    pub fn file(self) -> Option<rowver::Result<rowver::rvr::Reader>> {
        match self {
            At::Missing => None,
            At::Unopened(e) | At::Opened(_, Err(e)) => Some(Err(e)),
            At::Opened(file, Ok(())) => Some(Ok(*file)),
        }
    }
}

/// Source of per-sample event selection rules.
pub enum Choose {
    /// Derived from `samples.toml` and CLI flags.
    Options(Choice),
    /// Read from an existing `.rvr` file's `made.files` provenance (for `reproduce`).
    Recorded(Value),
}

impl Choose {
    /// Returns the `Events` selection for `sample`.
    pub fn of(&self, sample: &Sample) -> Result<Events, String> {
        match self {
            Choose::Options(choice) => choice.of(sample),
            Choose::Recorded(files) => Events::read(&files[&sample.name]["events"])
                .map_err(|e| format!("{}: {e}", sample.name)),
        }
    }
}

/// Incremental reuse mode requested for a press.
#[derive(Clone, PartialEq, Eq)]
pub enum On {
    /// Press every column from scratch (`--full`).
    Full,
    /// Reuse matching columns or samples from an existing target file when possible.
    Earlier,
    /// Refill only holes matching these hole kinds (`--fill`).
    Holes(Vec<String>),
    /// Full one-shot press with no resumable journal (`reproduce`).
    Once,
}

/// User-level parameters passed to [`build`].
pub struct Asked {
    /// Event selection source.
    pub choose: Choose,
    /// Incremental reuse mode.
    pub on: On,
    /// Maximum concurrent input-file workers.
    pub workers: usize,
    /// Whether to sign the output file if the user has an Ed25519 key.
    pub sign: bool,
}

/// One input ROOT file scheduled by the plan, in `samples.lock` order.
#[derive(Clone)]
pub struct Input {
    /// Index of the owning sample in `lock.samples`.
    pub sample: usize,
    /// Name of the ROOT tree to read.
    pub tree: String,
    /// Lock entry pinning this file's size, checksum, UUID, and entry count.
    pub file: File,
    /// Effective read location: local path or WebDAV door HTTPS URL (SPEC §2.4).
    pub read_at: String,
    /// Sorted entry indices selected by random sampling, if applicable.
    pub chosen: Option<Vec<u64>>,
    /// Sorted entry indices previously kept when adding columns to an earlier file.
    pub kept: Option<Vec<u64>>,
    /// Prior `made.files` record for this input when reusing an earlier file.
    pub before: Option<Value>,
    /// Hole ranges `[first, last)` paired with their spool piece index (for `--fill`).
    pub ranges: Option<Vec<(u64, u64, usize)>>,
    /// Spool piece index when reading the file as a whole.
    pub order: usize,
    /// True during `--fill` when this file has no recorded totals yet and needs secondary trees summed.
    pub unsummed: bool,
}

impl Input {
    /// Returns the `(sample_name, file_at)` header key identifying this input.
    pub fn key(&self, lock: &Lock) -> (String, String) {
        let sample = &lock.samples[self.sample];
        (sample.name.clone(), self.file.at.clone())
    }
}

/// Reusable data inherited from an existing target `.rvr` file.
pub enum Base {
    /// No reuse (missing target, `--full`, or incompatible target; see `Plan::why`).
    Nothing,
    /// Reuse kept rows and unchanged columns from an earlier file.
    Columns(Earlier),
    /// Reuse rows for unchanged samples while pressing newly added samples.
    Samples(Fill),
    /// Reuse all non-hole rows while refilling selected holes.
    Holes(Fill),
    /// Target file is already up to date, carrying this many existing holes.
    Current(usize),
}

/// Complete, validated execution plan for the pressing core.
pub struct Plan {
    /// Destination `.rvr` path.
    pub target: PathBuf,
    /// Staging directory (`<target>.partial`).
    pub staging: PathBuf,
    /// Study name recorded in the output header.
    pub study: String,
    /// Study base directory for relative paths in `samples.lock`.
    pub base: PathBuf,
    /// Study source texts (`samples.toml`, `recipe.toml`, `samples.lock`).
    pub texts: Texts,
    /// Lock file with per-sample event selection applied.
    pub lock: Lock,
    /// Per-sample event selection choices.
    pub asked: Vec<Events>,
    /// Full validated recipe.
    pub recipe: Recipe,
    /// Subset of `recipe` evaluated by workers (full recipe, or only newly added columns).
    pub reader: Recipe,
    /// Resolved `(Kind, is_jagged)` shape for each stored column in recipe order.
    pub kinds: Vec<Shape>,
    /// Resolved `(Kind, is_jagged)` shape for each derived column in recipe order.
    pub derived: Vec<Shape>,
    /// Indices into `recipe.columns` of stored columns to compute (others are copied from `from`).
    pub reading: Vec<usize>,
    /// Per-sample map of branches whose types must match `samples.lock` when opening files.
    pub checked: Vec<HashMap<String, Branch>>,
    /// All identifier names mentioned by `reader`, used to guide basket prefetching.
    pub mentions: BTreeSet<String>,
    /// All lock inputs in order.
    pub work: Vec<Input>,
    /// Subset of inputs actually read (for `--fill`, sample reuse, or no-op); accessed via [`Self::reads`].
    own_reads: Option<Vec<Input>>,
    /// Interleaving layout mapping `work` pieces onto existing rows (for `--fill` and sample reuse).
    pub laid: Vec<Laid>,
    /// Reusable base state from the existing target file.
    pub from: Base,
    /// Explanation if an existing target file could not be reused.
    pub why: Option<String>,
    /// True if reuse was blocked solely by a toolchain build mismatch (`why` names both builds).
    pub other_build: bool,
    /// Maximum concurrent worker threads.
    pub workers: usize,
    /// Build provenance object recorded in `made.toolchain`.
    pub toolchain: Value,
    /// Whether this press maintains a resumable checkpoint journal.
    pub carries: bool,
    /// Ed25519 secret key used to sign the output file, if enabled and available.
    pub signer: Option<[u8; 32]>,
    /// Press identity object written to the journal header line.
    pub identity: Value,
    /// Tool keys preserved from an existing target file.
    pub tools: serde_json::Map<String, Value>,
    /// Exclusive lock held on the target file until the press completes (SPEC §8.12).
    pub locked: Option<rowver::change::Locked>,
    /// Pre-lock filesystem identity at `target` when no regular file existed to lock.
    pub found: Option<Standing>,
    /// Explanation if an eligible in-place column addition must fall back to writing a new file.
    pub anew: Option<String>,
    /// Error message if `target` is on a read-only filesystem and cannot be written.
    pub refused: Option<String>,
}

impl Plan {
    /// Returns the inputs that workers will actually read.
    pub fn reads(&self) -> &[Input] {
        self.own_reads.as_deref().unwrap_or(&self.work)
    }

    /// Returns the stored columns to evaluate paired with their resolved shapes.
    pub fn outputs(&self) -> Vec<Output<'_>> {
        self.reading
            .iter()
            .map(|&at| (&self.recipe.columns[at], self.kinds[at]))
            .collect()
    }
}

/// Validated study inputs shared by commands that read events.
pub struct Checked {
    /// Validated recipe.
    pub recipe: Recipe,
    /// Lock file with per-sample event limits applied.
    pub lock: Lock,
    /// Per-sample event selections.
    pub asked: Vec<Events>,
    /// Resolved shapes for stored columns.
    pub kinds: Vec<Shape>,
    /// Resolved shapes for derived columns.
    pub derived: Vec<Shape>,
    /// Resolved read path or WebDAV HTTPS URL per sample and file (`agree::doors`).
    pub read_at: Vec<Vec<String>>,
}

/// Prefixes each line of a validator error with `file:` unless already prefixed.
fn named(file: &str, lines: &str) -> Vec<String> {
    lines
        .lines()
        .map(|line| {
            if line.starts_with(file) {
                line.to_owned()
            } else {
                format!("{file}: {line}")
            }
        })
        .collect()
}

/// Runs all study file validators and cross-file agreement checks, collecting every error.
pub fn checked(texts: &Texts, choose: &Choose) -> Result<Checked, String> {
    let mut said: Vec<String> = Vec::new();
    let samples = rowver::study::samples::read(&texts.samples)
        .map_err(|p| said.extend(named("samples.toml", &p.to_string())))
        .is_ok();
    let recipe = crate::texts::read_recipe(&texts.recipe)
        .map_err(|e| said.extend(e.lines().map(str::to_owned)))
        .ok();
    let lock = match Lock::read(&texts.lock) {
        Ok(lock) => Some(lock),
        Err(p) => {
            said.extend(p.to_string().lines().map(|p| format!("samples.lock does not check out: {p}. Run rvr samples resolve samples.toml again.")));
            None
        }
    };
    agreed(texts, samples, recipe, lock, said, choose)
}

/// Runs the agreement checks (docs/SPEC.md §2.3) on validated study inputs, combining all errors.
pub fn agreed(
    texts: &Texts,
    samples: bool,
    recipe: Option<Recipe>,
    lock: Option<Lock>,
    mut said: Vec<String>,
    choose: &Choose,
) -> Result<Checked, String> {
    let mut planned = None;
    if let Some(lock) = lock {
        if samples {
            said.extend(crate::agree::lock(texts, &lock));
        }
        let read_at = crate::agree::doors(&lock).map_err(|e| said.extend(e)).ok();
        let (lock, asked, problems) = crate::agree::choices(lock, choose);
        said.extend(problems);
        // Continue checking the recipe against the lock even if a remote host lacked a WebDAV door.
        planned = Some((lock, asked, read_at));
    }
    let mut kinds = None;
    if let (Some(recipe), Some((lock, asked, _))) = (&recipe, &planned) {
        kinds = crate::agree::recipe(recipe, lock, asked)
            .map_err(|e| said.extend(e))
            .ok();
    }
    match (recipe, planned, kinds) {
        (Some(recipe), Some((lock, asked, Some(read_at))), Some([kinds, derived]))
            if said.is_empty() =>
        {
            Ok(Checked {
                recipe,
                lock,
                asked,
                kinds,
                derived,
                read_at,
            })
        }
        _ => Err(said.join("\n")),
    }
}

/// Builds the ordered list of input files to read, attaching random entry subsets when requested.
fn inputs(lock: &Lock, asked: &[Events], read_at: &[Vec<String>]) -> Vec<Input> {
    let mut work = Vec::new();
    for (sample, s) in lock.samples.iter().enumerate() {
        let entries: Vec<u64> = s.files.iter().map(|f| f.entries).collect();
        let chosen: Vec<Option<Vec<u64>>> = match asked[sample] {
            Events::Random { n, seed } => rowver::choice::per_file(&entries, n, seed)
                .into_iter()
                .map(Some)
                .collect(),
            _ => vec![None; entries.len()],
        };
        for ((file, chosen), read_at) in s
            .files
            .iter()
            .zip(chosen)
            .zip(&read_at[sample])
            .filter(|((f, _), _)| f.stop != Some(0))
        {
            let order = work.len();
            work.push(Input {
                sample,
                tree: s.tree.clone(),
                file: file.clone(),
                read_at: read_at.clone(),
                chosen,
                kept: None,
                before: None,
                ranges: None,
                order,
                unsummed: false,
            });
        }
    }
    work
}

/// Populates each input with previously kept entry indices and file records from `earlier`,
/// failing if any kept entry falls outside this press's event selection or inside a recorded hole.
fn built_on(work: &mut [Input], lock: &Lock, earlier: &mut Earlier) -> Result<(), String> {
    for input in work.iter_mut() {
        let key = input.key(lock);
        let kept = earlier.kept.remove(&key).unwrap_or_default();
        let record = &earlier.file().header()["made"]["files"][&key.0]["files"][&key.1];
        let mut holes = crate::take::ranges(record);
        holes.sort_unstable();
        input.before = Some(record.clone()).filter(|r| !r.is_null());
        if !among(
            &kept,
            input.file.stop.unwrap_or(input.file.entries),
            input.chosen.as_deref(),
            &holes,
        ) {
            return Err(format!(
                "its rows of {} are not among the entries this press chooses of it",
                input.file.at
            ));
        }
        input.kept = Some(kept);
    }
    Ok(())
}

/// Checks in a single linear pass that every ascending entry in `kept` is `< limit`, present in
/// ascending `chosen` (if any), and outside all `holes` (sorted by start entry).
fn among(kept: &[u64], limit: u64, chosen: Option<&[u64]>, holes: &[(u64, u64)]) -> bool {
    let (mut c, mut h) = (0, 0);
    for &entry in kept {
        if entry >= limit {
            return false;
        }
        if let Some(chosen) = chosen {
            while chosen.get(c).is_some_and(|e| *e < entry) {
                c += 1;
            }
            if chosen.get(c) != Some(&entry) {
                return false;
            }
        }
        while holes.get(h).is_some_and(|(_, last)| *last <= entry) {
            h += 1;
        }
        if holes[h..]
            .iter()
            .take_while(|(first, _)| *first <= entry)
            .any(|(_, last)| entry < *last)
        {
            return false;
        }
    }
    true
}

/// Verifies that the named stored columns in `file` match the types and shapes in `kinds`.
pub(crate) fn same_kinds(
    file: &rowver::rvr::Reader,
    recipe: &Recipe,
    kinds: &[(Kind, bool)],
    names: &[&str],
) -> Result<(), String> {
    for ((name, _), (kind, listed)) in recipe
        .columns
        .iter()
        .zip(kinds)
        .filter(|((n, _), _)| names.contains(&n.as_str()))
    {
        let Some(record) = file.record(name) else {
            continue;
        };
        let jagged = record["kind"] == "jagged";
        let held = if jagged {
            &record["content"]["kind"]
        } else {
            &record["kind"]
        };
        if held.as_str() != Some(kind.name()) || jagged != *listed {
            return Err(format!(
                "its column {name} is of another kind than this press makes it ({}{})",
                if *listed { "a list of " } else { "" },
                kind.name()
            ));
        }
    }
    Ok(())
}

/// Determines how much of an existing target file can be reused, plus an optional reason and
/// `other_build` flag when reuse is skipped.
fn base(
    place: &Place,
    at: At,
    texts: &Texts,
    checked: &Checked,
    on: &On,
) -> Result<(Base, Option<(String, bool)>), String> {
    let Checked {
        recipe,
        lock,
        asked,
        kinds,
        ..
    } = checked;
    let all: Vec<&str> = recipe.columns.iter().map(|(n, _)| n.as_str()).collect();
    match on {
        On::Full | On::Once => Ok((Base::Nothing, None)),
        On::Holes(holes) => {
            let file = match at.file() {
                None => {
                    return Err(format!(
                        "{} does not exist yet: run `rvr press` to create it first, then use --fill for holes",
                        place.target.display()
                    ))
                }
                Some(file) => file.map_err(|e| rowver::plain(&place.target, &e))?,
            };
            let fill = crate::fill::plan(file, texts, lock, asked, holes)?;
            same_kinds(&fill.file, recipe, kinds, &all).map_err(|why| {
                format!(
                    "{} cannot be filled, as {why}: rvr press presses it again",
                    place.target.display()
                )
            })?;
            Ok((Base::Holes(fill), None))
        }
        On::Earlier => match at
            .file()
            .map(|file| crate::reuse::read(file, texts, recipe, lock, asked, kinds))
        {
            None => Ok((Base::Nothing, None)),
            Some(Err(crate::reuse::Unbuilt::Build(said))) => {
                Ok((Base::Nothing, Some((said, true))))
            }
            Some(Err(crate::reuse::Unbuilt::Why(why))) => Ok((Base::Nothing, Some((why, false)))),
            Some(Ok(base)) => Ok((base, None)),
        },
    }
}

/// Extracts tool keys to preserve from an existing target file (docs/FORMAT.md §11), aborting if
/// invalid tool keys are the sole reason the target cannot open (SPEC §8.12).
fn tools(place: &Place) -> Result<serde_json::Map<String, Value>, String> {
    let unopened = match &place.at {
        At::Missing => return Ok(serde_json::Map::new()),
        At::Opened(file, Ok(())) => return Ok(rowver::rvr::tool_keys(file.header())),
        At::Unopened(e) | At::Opened(_, Err(e)) => e,
    };
    let text = match &place.locked {
        Some(locked) => locked.header_text(),
        None => rowver::rvr::header_text(&place.target),
    };
    let Ok(text) = text else {
        return Ok(serde_json::Map::new());
    };
    if let Ok(header) = rowver::rvr::checked_header(&text) {
        return Ok(rowver::rvr::tool_keys(&header));
    }
    if !rowver::change::shut_by_tools(&text) {
        return Ok(serde_json::Map::new());
    }
    let shown = place.target.display();
    let named = rowver::shell(&shown.to_string());
    let why = match unopened {
        rowver::Error::Tool { fact, .. } | rowver::Error::Breaks { fact, .. } => fact.clone(),
        rowver::Error::Json(json) => {
            format!("its header is not JSON as docs/FORMAT.md §1 reads it ({json})")
        }
        e => e.to_string(),
    };
    Err(format!("{shown} does not open: {why}. A press carries over the tool keys of the file it replaces, so it stops: drop the tool keys that break it (rvr tool {named} names them), or remove the file, then press again."))
}

/// Validates inputs and constructs a complete execution `Plan`, or returns all errors newline-joined.
pub fn build(mut place: Place, texts: Texts, asked: Asked) -> Result<Plan, String> {
    let toolchain = crate::press::toolchain();
    rowver::rvr::toolchain(&toolchain).map_err(|e| format!("unable to record build provenance ({e}): rebuild from a git checkout or install a released rvr binary"))?;
    let checked = checked(&texts, &asked.choose)?;
    let signer = if asked.sign {
        crate::key::secret()?
    } else {
        None
    };
    // Re-verify magic bytes through the locked handle so a non-.rvr file swapped in cannot be overwritten.
    if let (Some(locked), At::Unopened(_)) = (&place.locked, &place.at) {
        let shown = place.target.display();
        let head = locked.head().map_err(|e| format!("{shown}: failed to read file header ({e}), so rvr press cannot verify it is an .rvr file before overwriting: fix permissions or move the file aside, then re-press"))?;
        an_rvr(&place.target, &head)?;
    }
    let tools = tools(&place)?;
    let at = std::mem::replace(&mut place.at, At::Missing);
    let (mut from, why) = base(&place, at, &texts, &checked, &asked.on)?;
    let (mut why, other_build) = match why {
        Some((why, build)) => (Some(why), build),
        None => (None, false),
    };
    let Checked {
        recipe,
        lock,
        asked: events,
        kinds,
        derived,
        read_at,
    } = checked;
    let mut work = inputs(&lock, &events, &read_at);
    if let Base::Columns(earlier) = &mut from {
        if let Err(not) = built_on(&mut work, &lock, earlier) {
            (from, why) = (Base::Nothing, Some(not));
            for input in &mut work {
                (input.kept, input.before) = (None, None);
            }
        }
    }
    let reading: Vec<usize> = match &from {
        Base::Columns(earlier) => (0..recipe.columns.len())
            .filter(|at| !earlier.reused[*at])
            .collect(),
        Base::Current(_) => Vec::new(),
        _ => (0..recipe.columns.len()).collect(),
    };
    // If no columns need reading and the recipe text is identical, the target file is already up to date.
    if let Base::Columns(earlier) = &from {
        if reading.is_empty()
            && earlier.file().header()["made"]["recipe"]["text"] == texts.recipe.as_str()
        {
            from = Base::Current(rowver::rvr::holes(earlier.file().header()).len());
        }
    }
    // Check writability and whether in-place editing is supported (probing once if unlocked, e.g. for `rvr status`).
    let (unwritable, anew_why) = match (&from, &place.locked) {
        (Base::Current(_), _) => (None, None),
        (_, Some(locked)) => (locked.unwritable(), locked.anew()),
        (_, None) => rowver::change::probe(&place.target),
    };
    // Fall back from in-place editing to rewriting a new file before reading any inputs (SPEC §8.12).
    let anew = match &mut from {
        Base::Columns(earlier) if earlier.in_place => {
            earlier.in_place = anew_why.is_none();
            anew_why
        }
        _ => None,
    };
    // Reject targets on read-only filesystems before creating staging directories (SPEC §8.12).
    let refused = read_only(&place.target, unwritable);
    let reader = match &from {
        Base::Columns(_) => {
            let names: Vec<&String> = reading.iter().map(|at| &recipe.columns[*at].0).collect();
            crate::reuse::only(&recipe, &names)
        }
        _ => recipe.clone(),
    };
    let (own_reads, laid) = match &from {
        Base::Samples(fill) | Base::Holes(fill) => {
            let (reads, laid) = crate::fill::laid(&work, &lock, &fill.files, &fill.entries)?;
            (Some(reads), laid)
        }
        Base::Columns(_) if reading.is_empty() => (Some(Vec::new()), Vec::new()),
        Base::Current(_) => (Some(Vec::new()), Vec::new()),
        _ => (None, Vec::new()),
    };
    let reads = own_reads.as_ref().map_or(work.len(), Vec::len);
    let read = reading.iter().map(|at| &recipe.columns[*at]);
    let (names, values): (Vec<&str>, Vec<&Expression>) =
        read.map(|(name, value)| (name.as_str(), value)).unzip();
    let (checked_branches, mentions) = compared(&lock, &reader, &values);
    let identity = json!({
        "recipe": write::text_checksum(&texts.recipe),
        "samples": write::text_checksum(&texts.samples),
        "lock": write::text_checksum(&texts.lock),
        "events": events.iter().map(|e| e.record()).collect::<Vec<_>>(),
        "reading": names,
        "on": match (&from, &asked.on) {
            (Base::Holes(fill), On::Holes(kinds)) => json!({"fill": fill.file.header()["data"]["sha256"], "kinds": kinds}),
            (Base::Samples(fill), _) => json!({"samples": fill.file.header()["data"]["sha256"]}),
            (Base::Columns(earlier), _) => json!({"earlier": earlier.file().header()["data"]["sha256"]}),
            _ => Value::Null,
        },
        "toolchain": toolchain,
        "inputs": reads,
    });
    let carries = asked.on != On::Once && crate::reuse::identified().is_ok();
    Ok(Plan {
        staging: crate::journal::folder(&place.target),
        target: place.target,
        study: place.study,
        base: place.base,
        texts,
        lock,
        asked: events,
        recipe,
        reader,
        kinds,
        derived,
        reading,
        checked: checked_branches,
        mentions,
        work,
        own_reads,
        laid,
        from,
        why,
        other_build,
        workers: asked.workers,
        toolchain,
        carries,
        signer,
        identity,
        tools,
        found: place.found,
        locked: place.locked,
        anew,
        refused,
    })
}

/// Refuses targets resolving to directories, special files, or non-`.rvr` regular files (SPEC §8.12).
pub fn a_file_or_none(target: &std::path::Path) -> Result<(), String> {
    let what = match std::fs::metadata(target) {
        Ok(there) if there.is_dir() => "a folder",
        Ok(there) if !there.is_file() => "a pipe, socket or device",
        Ok(_) => {
            // Leave unreadable files for the subsequent open/lock step to diagnose.
            let mut head = Vec::new();
            return match std::fs::File::open(target).map(|file| {
                std::io::Read::read_to_end(&mut std::io::Read::take(file, 8), &mut head)
            }) {
                Ok(Ok(_)) => an_rvr(target, &head),
                Ok(Err(_)) | Err(_) => Ok(()),
            };
        }
        Err(_) => return Ok(()),
    };
    Err(format!(
        "{} is {what}, not a file: move it away, or name a file with --out",
        target.display()
    ))
}

/// Checks that `head` (up to the first 8 bytes of `target`) is empty or matches the `.rvr` magic bytes.
fn an_rvr(target: &std::path::Path, head: &[u8]) -> Result<(), String> {
    let why = match head {
        _ if head.is_empty() || head == rowver::rvr::MAGIC => return Ok(()),
        _ if head.len() < 8 => "it is shorter than one's first bytes",
        _ => "it does not begin as one does",
    };
    Err(format!("{} is not an .rvr file ({why}), and rvr press writes only over an .rvr file: move it away, or name another file with --out", target.display()))
}

/// Non-following filesystem identity `(file_type, dev, ino)` (`0, 0` on non-Unix platforms).
pub type Standing = (std::fs::FileType, u64, u64);

/// Returns the non-following `(file_type, dev, ino)` identity of `path`, if it exists.
pub fn standing(path: &std::path::Path) -> Option<Standing> {
    let there = std::fs::symlink_metadata(path).ok()?;
    #[cfg(unix)]
    return Some((
        there.file_type(),
        std::os::unix::fs::MetadataExt::dev(&there),
        std::os::unix::fs::MetadataExt::ino(&there),
    ));
    #[cfg(not(unix))]
    Some((there.file_type(), 0, 0))
}

/// Formats an error message if `kind` indicates `target` lies on a read-only filesystem.
pub(crate) fn read_only(
    target: &std::path::Path,
    kind: Option<std::io::ErrorKind>,
) -> Option<String> {
    (kind == Some(std::io::ErrorKind::ReadOnlyFilesystem)).then(|| format!("{} lies on a read-only filesystem: rvr press cannot write it or a new file beside it; copy the study to a disk you may write", target.display()))
}

/// Collects per-sample branch schemas that must match `samples.lock` (referenced directly, by
/// literal string, or via `sample.FIELD`), plus all identifiers mentioned for basket prefetching.
fn compared(lock: &Lock, reader: &Recipe, columns: &[&Expression]) -> Compared {
    let roots: Vec<&Expression> = reader
        .keep
        .iter()
        .flat_map(rvr_recipe::Cut::expressions)
        .chain(columns.iter().copied())
        .chain(
            reader
                .totals
                .iter()
                .filter(|total| total.tree.is_none())
                .map(|total| &total.value),
        )
        .collect();
    let defined = crate::reuse::reached(reader, &roots);
    let mut mentions = BTreeSet::new();
    let (mut by_name, mut fields, mut by_text) =
        (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
    for expression in roots
        .iter()
        .copied()
        .chain(defined.iter().map(|d| &reader.defines[d]))
    {
        rvr_recipe::names(expression, &mut mentions);
        rvr_recipe::reads(expression, &mut by_name);
        rvr_recipe::branch_names(expression, &mut fields, &mut by_text);
    }
    by_name.retain(|name| !reader.defines.contains_key(name));
    by_name.extend(by_text);
    let mut checked = Vec::new();
    for s in &lock.samples {
        let list = lock
            .branches_of(s)
            .expect("the lock validator checks every sample names a branch list it holds");
        let named = |b: &&Branch| {
            by_name.contains(&b.name)
                || fields
                    .iter()
                    .any(|f| s.metadata.get(f).and_then(Value::as_str) == Some(b.name.as_str()))
        };
        checked.push(
            list.list
                .iter()
                .filter(named)
                .map(|b| (b.name.clone(), b.clone()))
                .collect(),
        );
    }
    (checked, mentions)
}

#[cfg(test)]
mod tests {
    // SPEC 2.3; FORMAT 3
    #[test]
    fn kept_entries_are_among_the_chosen_and_out_of_every_hole() {
        let among = super::among;
        assert!(among(&[0, 2, 9], 10, None, &[(3, 5)]));
        assert!(!among(&[0, 10], 10, None, &[]), "past the limit");
        assert!(!among(&[4], 10, None, &[(3, 5)]), "in a hole");
        assert!(!among(&[7], 10, None, &[(0, 2), (6, 8)]), "in a later hole");
        assert!(among(&[1, 5], 10, Some(&[1, 3, 5]), &[]));
        assert!(!among(&[1, 4], 10, Some(&[1, 3, 5]), &[]), "not chosen");
    }

    // SPEC 2.4, 3.8.1
    #[test]
    fn the_plan_reads_a_storage_file_from_its_doors_https_url() {
        use rowver::study::lock::File;
        let file = |at: &str| File {
            at: at.into(),
            bytes: 1,
            adler32: None,
            uuid: "u".into(),
            entries: 3,
            stop: None,
            take: None,
        };
        let list = rowver::study::lock::Branches::new(Vec::new()).sha256;
        let mut lock = rowver::study::lock::Lock::read(&LOCK.replace("BR", &list)).unwrap();
        lock.samples[0].files = vec![
            file("root://eospublic.cern.ch//eos/opendata/x.root"),
            file("davs://h.org:1094/d/y.root"),
            file("./z.root"),
        ];
        let read_at = crate::agree::doors(&lock).unwrap();
        let urls: Vec<String> = super::inputs(&lock, &[rowver::choice::Events::All], &read_at)
            .into_iter()
            .map(|i| i.read_at)
            .collect();
        assert_eq!(
            urls,
            [
                "https://eospublic.cern.ch:443/eos/opendata/x.root",
                "https://h.org:1094/d/y.root",
                "./z.root"
            ]
        );
        lock.samples[0]
            .files
            .push(file("root://no-door.invalid//d/w.root"));
        assert!(crate::agree::doors(&lock).unwrap_err()[0]
            .contains("no-door.invalid has no WebDAV door"));
    }

    const LOCK: &str = "format = \"rvr-samples-lock\"\nversion = 1\nresolved = \"2026-11-03T12:00:00Z\"\nsamples_toml_sha256 = \"0000000000000000000000000000000000000000000000000000000000000000\"\n\n[[sample]]\nname = \"a\"\nlabel = \"a\"\nasked = [\"./z.root\"]\ntree = \"T\"\nbranches = \"BR\"\nevents = \"all\"\nevents_total = 3\nevents_read = 3\nmetadata = {}\n\n[[sample.file]]\nat = \"./z.root\"\nbytes = 1\nadler32 = \"00000001\"\nuuid = \"31e851e4-b994-11f1-ba5c-1a45bb13c76a\"\nentries = 3\n\n[[branches]]\nsha256 = \"BR\"\nlist = []\n";
}
