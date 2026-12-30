//! `rvr samples`: expands, resolves, checks, and plans study sample manifests (`samples.toml` and
//! `samples.lock`, parsed by `rowver::study`; see docs/SPEC.md §6).

pub(crate) mod remote;
pub(crate) mod resolve;

use resolve::Context;
use rowver::choice::Events;
use rowver::parallel::lock;
use rowver::rvr::grouped as count;
use rowver::study::lock::{Branches, File, Lock, Sample};
use rowver::study::samples;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

/// Formats a comma-grouped count with singular `one` or plural `many` (e.g. `1 file`, `3 files`).
pub fn some(n: usize, one: &str, many: &str) -> String {
    format!("{} {}", count(n as u64), if n == 1 { one } else { many })
}

/// Formats a sample's selected event summary (e.g. `"all 1,234 events"` or `"50,000 of 1,234,567 events (random)"`).
fn reading(sample: &Sample) -> String {
    let (read, total) = (count(sample.events_read), count(sample.events_total));
    let random = match sample.events {
        Events::Random { .. } => " (random)",
        _ => "",
    };
    if sample.events_read == sample.events_total {
        format!("all {total} events")
    } else {
        format!("{read} of {total} events{random}")
    }
}

fn size(bytes: u64) -> String {
    match bytes {
        b if b >= 1_000_000_000 => format!("{:.1} GB", b as f64 / 1e9),
        b => format!("{:.1} MB", b as f64 / 1e6),
    }
}

/// Thread-safe memoization table where concurrent callers for the same key wait on the first computation.
pub(crate) struct Once<K, V>(Mutex<HashMap<K, Arc<OnceLock<V>>>>);

impl<K, V> Default for Once<K, V> {
    fn default() -> Self {
        Once(Default::default())
    }
}

impl<K: Eq + std::hash::Hash, V: Clone> Once<K, V> {
    /// Returns the cached value for `key`, computing it once via `make` on first access.
    pub fn get(&self, key: K, make: impl FnOnce() -> V) -> V {
        let slot = lock(&self.0).entry(key).or_default().clone();
        slot.get_or_init(make).clone()
    }
}

impl Proxy {
    /// Prints any proxy/CA warnings to stderr at most once per process before remote I/O.
    pub fn say(&self) {
        use std::sync::atomic::{AtomicBool, Ordering};
        static SAID: AtomicBool = AtomicBool::new(false);
        if SAID.swap(true, Ordering::Relaxed) {
            return;
        }
        for said in self.said.iter().chain(&self.trust()) {
            eprintln!("rvr: {said}");
        }
    }

    /// Returns a warning if the configured extra CA directory is missing, unreadable, or loads zero roots.
    pub fn trust(&self) -> Option<String> {
        let ca = self.ca.as_ref()?;
        let named = std::env::var("X509_CERT_DIR").is_ok_and(|ca| !ca.trim().is_empty());
        let (what, mend) = match std::fs::read_dir(ca) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (
                "does not exist".to_owned(),
                "set X509_CERT_DIR to an existing certificate directory",
            ),
            Err(e) => (
                format!("cannot be read ({})", rowver::described(&e)),
                "make it readable, or name another in X509_CERT_DIR",
            ),
            Ok(_) if grid_trust::roots(Some(ca)).1.added == 0 => (
                "holds no certificate authority rvr can read (.pem or hash.0 files)".to_owned(),
                "name the folder that does in X509_CERT_DIR",
            ),
            Ok(_) => return None,
        };
        let unset = if named { ", or unset it" } else { "" };
        Some(format!("the certificate folder {ca} {what}, so rvr trusts only the authorities it carries: {mend}{unset}."))
    }
}

/// Discovered X.509/VOMS grid proxy path, warning text, and optional extra CA directory.
pub(crate) struct Proxy {
    pub path: Option<String>,
    /// Optional warning to print before remote work (e.g., proxy expiring soon or expired VOMS attributes).
    pub said: Option<String>,
    /// Extra certificate authority directory, if configured.
    pub ca: Option<String>,
}

/// Discovers the active grid proxy and CA directory from the environment.
pub(crate) fn proxy() -> Proxy {
    let credentials = voms_proxy::Credentials::found(None, None, &voms_proxy::Places::here());
    let status = voms_proxy::status(&credentials);
    // Optional extra CA directory (`X509_CERT_DIR` or default grid dir); `grid-trust` already bundles
    // public roots and CERN grid CAs (covering FNAL and CERN EOS).
    let ca = credentials.authorities.clone();
    let usable = status.usable();
    let said = match crate::proxy::left_of(&status) {
        _ if !usable => None,
        _ if status.renew => Some(
            "your grid proxy's VOMS attributes have ended, and storage that asks for them will refuse \
             it; run rvr proxy init for a new one."
                .to_owned(),
        ),
        Some(left @ 0..crate::proxy::SHORT) => Some(format!(
            "your grid proxy (or its VOMS attributes) ends in {}; run rvr proxy init for a new one before a long press.",
            crate::proxy::left(left)
        )),
        _ => None,
    };
    let path = status.path.filter(|_| usable);
    Proxy { path, said, ca }
}

/// Builds a resolve `Context` for `base`, emitting proxy warnings if any input in `files` is remote.
fn context<'a>(base: &Path, mut files: impl Iterator<Item = &'a str>) -> Context {
    let proxy = proxy();
    if files.any(|at| at.contains("://")) {
        proxy.say();
    }
    Context::new(base.to_path_buf(), proxy.path, proxy.ca)
}

/// Reads and parses `samples.toml` at `path`, optionally offering to insert missing boilerplate headers/tables interactively.
fn read_samples(path: &Path, offering: bool) -> Result<(String, Vec<samples::Sample>), String> {
    let read = || std::fs::read_to_string(path).map_err(|e| rowver::plain_io(path, &e));
    let text = read()?;
    match samples::read(&text) {
        Ok(made) => Ok((text, made)),
        Err(problems)
            if offering && problems.said.is_empty() && offer(path, &text, &problems.missing)? =>
        {
            let text = read()?;
            let made = samples::read(&text).map_err(|p| format!("{}: {p}", path.display()))?;
            Ok((text, made))
        }
        Err(problems) => Err(format!("{}: {problems}", path.display())),
    }
}

/// Prompts interactively to insert missing boilerplate headers and empty tables into `samples.toml`, returning whether it was updated.
fn offer(path: &Path, source: &str, missing: &[&'static str]) -> Result<bool, String> {
    if missing.is_empty() || !crate::at_terminal() {
        return Ok(false);
    }
    // Verify rewritten TOML before asking so confirmation cannot fail placement.
    let text = match mended(source, missing) {
        Ok(text) => text,
        Err(why) => {
            eprintln!("{why}");
            return Ok(false);
        }
    };
    let names: Vec<&str> = samples::TABLES
        .iter()
        .filter_map(|t| unbracketed(t))
        .collect();
    let named = missing.join(", ");
    let (what, places) = match missing.len() {
        1 => ("it", "its place"),
        _ => ("them", "their places"),
    };
    let question = format!(
        "samples.toml leaves out {named}: every samples.toml starts with {} and {}, and writes {}, each even when empty.\nWrite {} in, in {}, then go on resolving? [y/N] ",
        samples::FORMAT,
        samples::VERSION,
        crate::tables::listed(&names, "and"),
        what,
        places
    );
    crate::tables::ask_and_write(
        path,
        source,
        &text,
        &question,
        &format!("write {named} into it"),
        "resolve",
    )?;
    eprintln!("Wrote {named} into samples.toml.");
    Ok(true)
}

/// Strips `[` and `]` around a TOML table heading, returning `None` for non-table lines.
fn unbracketed(heading: &str) -> Option<&str> {
    heading.strip_prefix('[')?.strip_suffix(']')
}

/// Inserts missing header keys (after any UTF-8 BOM) and empty tables into `samples.toml`,
/// refusing the edit unless the parsed TOML equals the original plus only those additions.
fn mended(source: &str, missing: &[&str]) -> Result<String, String> {
    let root: toml::Table = source
        .parse()
        .map_err(|e| format!("samples.toml is not TOML: {e}"))?;
    let tables: Vec<&str> = missing.iter().filter_map(|m| unbracketed(m)).collect();
    let mut heads = missing.to_vec();
    heads.retain(|m| !m.starts_with('['));
    let heads = heads.join("\n");
    // Canonical table order followed by `[[sample]]`.
    let names = samples::TABLES.iter().filter_map(|t| unbracketed(t));
    let order: Vec<&str> = names.chain(["sample"]).collect();
    let body = crate::tables::written(source, &root, &tables, &order, "samples.toml")?;
    let (mark, body) = body
        .strip_prefix('\u{feff}')
        .map_or(("", body.as_str()), |rest| ("\u{feff}", rest));
    let text = if heads.is_empty() {
        format!("{mark}{body}")
    } else {
        format!("{mark}{heads}\n\n{body}")
    };
    let mut expected = root.clone();
    expected.extend(heads.parse::<toml::Table>().unwrap_or_default());
    let empty = || toml::Value::Table(Default::default());
    expected.extend(tables.iter().map(|name| (name.to_string(), empty())));
    if text.parse::<toml::Table>().ok() == Some(expected) {
        Ok(text)
    } else {
        Err(format!(
            "{} could not be written into samples.toml, so it is as it was.",
            missing.join(", ")
        ))
    }
}

fn expand(path: &Path, json: bool) -> Result<(), String> {
    let (_, made) = read_samples(path, false)?;
    if json {
        let list: Vec<_> = made
            .iter()
            .map(|s| serde_json::json!({"name": s.name, "label": s.label, "tree": s.tree, "files": s.files, "events": s.events.record(), "metadata": s.metadata}))
            .collect();
        println!("{}", serde_json::to_string_pretty(&list).unwrap());
        return Ok(());
    }
    let entries: BTreeSet<usize> = made.iter().map(|s| s.entry).collect();
    println!(
        "{} describes {} from {}:",
        path.display(),
        some(made.len(), "sample", "samples"),
        some(entries.len(), "[[sample]] entry", "[[sample]] entries")
    );
    let choice = |events: Events| match events {
        Events::All => "all".to_string(),
        Events::First(n) => format!("first {n}"),
        Events::Random { n, seed } => format!("random {n}, seed {seed}"),
    };
    println!(
        "  {:34} {:40} {:18} {:22} reads",
        "name", "label", "tree", "events"
    );
    for s in &made {
        println!(
            "  {:34} {:40} {:18} {:22} {}",
            s.name,
            s.label,
            s.tree,
            choice(s.events),
            s.files.join(" + ")
        );
    }
    Ok(())
}

/// Resolves only the first file of sample `named` (or the first sample) in `samples.toml` without
/// computing checksums or writing `samples.lock`, returning `(sample, first_file_at, branches)`.
pub(crate) fn first_file(
    path: &Path,
    named: Option<&str>,
) -> Result<(samples::Sample, String, Branches), String> {
    let (_, made) = read_samples(path, false)?;
    let names: Vec<&str> = made.iter().map(|s| s.name.as_str()).collect();
    let sample = made[crate::open::sample_at(&names, named, "samples.toml")?].clone();
    let base = path.parent().unwrap_or(Path::new(""));
    let mut ctx = context(base, sample.files.iter().map(String::as_str));
    ctx.pins = false;
    let first = OnceLock::new();
    let resolved = resolve::resolve(&ctx, &sample, &|locked, list| {
        let _ = first.set((locked.files[0].at.clone(), list.clone()));
        ctx.stop();
    });
    // `resolve` invokes the callback with the first file's branch list before returning.
    match first.into_inner() {
        Some((at, list)) => Ok((sample, at, list)),
        None => Err(format!(
            "{}: {}",
            sample.name,
            resolved.err().unwrap_or_default()
        )),
    }
}

/// Reads and validates `recipe.toml` beside `samples.toml` (offering missing tables interactively)
/// so `resolve` never writes a lock incompatible with the recipe.
fn recipe_beside(path: &Path) -> Result<(String, rvr_recipe::Recipe), String> {
    let dir = rowver::change::folder(path);
    let text = crate::texts::recipe_file(dir)?;
    match crate::texts::read_recipe(&text) {
        Ok(recipe) => Ok((text, recipe)),
        Err(_) if crate::tables::offer(dir, &text, "resolve", "go on resolving")? => {
            let text = crate::texts::recipe_file(dir)?;
            crate::texts::read_recipe(&text).map(|recipe| (text, recipe))
        }
        Err(said) => Err(said),
    }
}

/// First-file sample metadata paired with its branch list.
type First = (Sample, Branches);

/// Early recipe-compatibility gate: once every sample reports its first file (or fails), checks
/// the recipe against those branch lists and aborts remaining resolution on mismatch.
struct Early<'a> {
    recipe: &'a rvr_recipe::Recipe,
    /// Per-sample first-file slot: `None` while pending, `Some(None)` if failed before first file.
    firsts: Mutex<Vec<Option<Option<First>>>>,
    refused: OnceLock<String>,
}

impl Early<'_> {
    /// Records sample `i`'s first file (or early failure) and runs the recipe check once all samples report.
    fn tell(&self, ctx: &Context, i: usize, first: Option<First>) {
        let mut held = lock(&self.firsts);
        if held[i].is_some() {
            return;
        }
        held[i] = Some(first);
        if held.iter().any(Option::is_none) {
            return;
        }
        let (samples, branches): (Vec<Sample>, Vec<Branches>) =
            held.iter().flatten().flatten().cloned().unzip();
        let asked: Vec<Events> = samples.iter().map(|s| s.events).collect();
        let lock = Lock {
            resolved: String::new(),
            samples_toml_sha256: String::new(),
            samples,
            branches,
        };
        if let Err(said) = crate::agree::recipe(self.recipe, &lock, &asked) {
            let _ = self.refused.set(said.join("\n"));
            ctx.stop();
        }
    }
}

/// Prints each recipe-incompatibility line prefixed with `FAIL` and returns the refusal error.
fn unfit(said: &str) -> String {
    for line in said.lines() {
        println!("  FAIL  {line}");
    }
    "the recipe does not fit the samples as the lines marked FAIL say, so samples.lock was not written (a press would refuse them): fix them, then run resolve again.".into()
}

fn resolve_all(path: &Path) -> Result<(), String> {
    let (text, made) = read_samples(path, true)?;
    let (recipe_text, recipe) = recipe_beside(path)?;
    let files = made.iter().flat_map(|sample| &sample.files);
    let ctx = context(
        path.parent().unwrap_or(Path::new("")),
        files.map(String::as_str),
    );
    let started = std::time::Instant::now();
    let early = Early {
        recipe: &recipe,
        firsts: Mutex::new(vec![None; made.len()]),
        refused: Default::default(),
    };
    let numbered: Vec<(usize, &samples::Sample)> = made.iter().enumerate().collect();
    let results = rowver::parallel::map(&numbered, 12, |(i, sample)| {
        let resolved = resolve::resolve(&ctx, sample, &|first, list| {
            early.tell(&ctx, *i, Some((first, list.clone())))
        });
        early.tell(&ctx, *i, None);
        // Keep resolving remaining samples even if one sample fails.
        Ok::<_, String>(resolved)
    })?;
    let refused = early.refused.get().cloned();
    let mut locked: Vec<Sample> = Vec::new();
    let mut lists: Vec<Branches> = Vec::new();
    let mut failed = 0;
    for (sample, result) in made.iter().zip(results) {
        match result {
            Ok((sample, list)) => {
                let files = match sample.files.len() {
                    1 => "1 file ".to_string(),
                    n => format!("{n} files"),
                };
                println!(
                    "  ok    {:40} {files:>9} {:>10}   {}",
                    sample.name,
                    size(sample.files.iter().map(|f| f.bytes).sum()),
                    reading(&sample)
                );
                if !lists.iter().any(|b| b.sha256 == list.sha256) {
                    lists.push(list);
                }
                locked.push(sample);
            }
            // Suppress cancellation noise for samples stopped by an early recipe mismatch.
            Err(why) if refused.is_some() && why.ends_with(remote::STOPPED) => {}
            Err(why) => {
                println!("  FAIL  {}: {why}", sample.name);
                failed += 1;
            }
        }
    }
    let distinct = files_of(&locked);
    println!(
        "\n{}, {}, {} in {:.1} s.",
        some(locked.len(), "sample", "samples"),
        some(distinct.len(), "distinct file", "distinct files"),
        size(distinct.values().map(|file| file.bytes).sum()),
        started.elapsed().as_secs_f64()
    );
    if let Some(said) = refused {
        return Err(unfit(&said));
    }
    unread(&ctx, distinct.into_keys().collect());
    if failed > 0 {
        return Err(format!("{failed} of {} samples could not be resolved; samples.lock was not written. Fix the lines marked FAIL and run resolve again.", made.len()));
    }
    let lock = Lock {
        resolved: voms_proxy::utc(voms_proxy::now()),
        samples_toml_sha256: rowver::write::text_checksum(&text),
        samples: locked,
        branches: lists,
    };
    let body = lock.write()?;
    // Round-trip validate the generated lock text before writing it to disk.
    let read = Lock::read(&body).map_err(|p| {
        format!("the lock resolve made does not check out (a bug in rvr: please report it): {p}")
    })?;
    // Run full agreement checks against `recipe.toml` and `samples.toml` before writing `samples.lock`.
    let texts = crate::texts::Texts {
        recipe: recipe_text,
        samples: text,
        lock: body.clone(),
    };
    let choose = crate::plan::Choose::Options(Choice::default());
    if let Err(said) =
        crate::plan::agreed(&texts, true, Some(recipe), Some(read), Vec::new(), &choose)
    {
        return Err(unfit(&said));
    }
    let out = path.with_file_name("samples.lock");
    crate::tables::put(&out, &body).map_err(|e| format!("{} cannot be written ({}): make the file and directory writable, then run resolve again.", out.display(), rowver::described(&e)))?;
    println!("Wrote {} ({}).", out.display(), size(body.len() as u64));
    Ok(())
}

/// Deduplicates all files referenced across `samples`, keyed by their `at` path or URL.
fn files_of(samples: &[Sample]) -> BTreeMap<&str, &File> {
    let files = samples.iter().flat_map(|sample| &sample.files);
    files.map(|file| (file.at.as_str(), file)).collect()
}

/// Prints an informational notice listing `.root` files in referenced directories not matched by any sample.
fn unread(ctx: &Context, read: Vec<&str>) {
    let folders: BTreeSet<&str> = read.iter().map(|at| resolve::split(at).0).collect();
    // Deduplicate canonical identities so equivalent paths are not reported as unread.
    let mut seen: BTreeSet<_> = read.iter().map(|at| ctx.which(at)).collect();
    let mut unread = Vec::new();
    for folder in folders {
        // Ignore directories that cannot be listed during this advisory check.
        let names: Vec<String> = if folder.contains("://") {
            let listed = ctx.storage.as_ref().and_then(|s| s.list(folder).ok());
            let listed = listed.into_iter().flatten();
            listed.map(|entry| entry.name).collect()
        } else {
            resolve::local(folder, &ctx.base)
                .and_then(|dir| ctx.listed(&dir))
                .map_or(Vec::new(), |names| names.to_vec())
        };
        for name in names.into_iter().filter(|n| n.ends_with(".root")) {
            let at = resolve::join(folder, &name);
            if seen.insert(ctx.which(&at)) {
                unread.push(at);
            }
        }
    }
    if !unread.is_empty() {
        unread.sort();
        println!(
            "The folders read also hold {} no sample reads (not an error; check none was meant):",
            some(unread.len(), ".root file", ".root files")
        );
        for at in unread.iter().take(3) {
            println!("  {at}");
        }
        if unread.len() > 3 {
            println!("  … and {} more", unread.len() - 3);
        }
    }
}

/// Reads and validates a `samples.lock` file at `path`.
pub(crate) fn read_lock(path: &Path) -> Result<Lock, String> {
    let text = std::fs::read_to_string(path).map_err(|e| rowver::plain_io(path, &e))?;
    crate::texts::lock_of(&text, &path.display().to_string())
}

/// Current on-disk or remote verification result for one locked file.
enum Now {
    /// File exists with optional size and Adler-32 checksum.
    There(Option<u64>, Option<String>),
    /// File no longer exists, with explanation.
    Gone(String),
    /// File could not be queried, with explanation.
    Unasked(String),
}

/// Queries current size and Adler-32 checksum for `at` (scanning local files or issuing a remote HEAD).
fn now(ctx: &Context, at: &str) -> Now {
    if at.contains("://") {
        return match ctx.storage.as_ref().map(|storage| storage.digest(at)) {
            None => Now::Unasked(ctx.offline.clone()),
            Some(Ok((bytes, adler32))) => Now::There(bytes, adler32),
            Some(Err(failed)) if failed.fault == crate::holes::Fault::Gone => Now::Gone(failed.why),
            Some(Err(failed)) => Now::Unasked(failed.why),
        };
    }
    let path = match resolve::local(at, &ctx.base) {
        Ok(path) => path,
        Err(why) => return Now::Unasked(why),
    };
    let read =
        std::fs::metadata(&path).and_then(|meta| Ok((meta.len(), resolve::adler32_file(&path)?)));
    match read {
        Ok((bytes, adler32)) => Now::There(Some(bytes), Some(adler32)),
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Now::Unasked(format!(
            "{at} could not be read ({})",
            rowver::described(&e)
        )),
        Err(_) if path.parent().is_none_or(Path::exists) => {
            Now::Gone(format!("{at} no longer exists"))
        }
        // Missing parent directory indicates an unmounted volume rather than a deleted file.
        Err(_) => Now::Unasked(format!(
            "{at}: parent directory not found (check mount or path)"
        )),
    }
}

/// Checks every file in `lock` against current disk/storage state, returning `(changed_or_gone, unasked)`.
pub(crate) fn differing(lock: &Lock, base: &Path) -> (Vec<String>, Vec<String>) {
    let files = files_of(&lock.samples);
    let ctx = context(base, files.keys().copied());
    let (mut changed, mut unasked) = (Vec::new(), Vec::new());
    for (at, file) in &files {
        match now(&ctx, at) {
            Now::There(bytes, adler32) => {
                changed.extend(resolve::differs(file, bytes, adler32.as_deref()))
            }
            Now::Gone(said) => changed.push(said),
            Now::Unasked(why) => unasked.push(why),
        }
    }
    (changed, unasked)
}

fn check(path: &Path) -> Result<bool, String> {
    let lock = read_lock(path)?;
    let mut same = true;
    match std::fs::read_to_string(path.with_file_name("samples.toml")) {
        Ok(now) if crate::agree::stale(&now, &lock) => {
            println!("samples.toml has changed since the lock was written ({}): run rvr samples resolve to see what it now asks for.", lock.resolved);
            same = false;
        }
        Ok(_) => {}
        // Verify the adjacent `samples.toml` exists and matches the lock hash (SPEC §6.3.1).
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            println!("There is no samples.toml beside the lock: a press needs both, so put it back (git checkout samples.toml).");
            same = false;
        }
        Err(e) => {
            println!(
                "samples.toml beside the lock could not be read: {}.",
                rowver::plain_it(&e)
            );
            same = false;
        }
    }
    let (changed, unasked) = differing(&lock, path.parent().unwrap_or(Path::new("")));
    if changed.is_empty() && unasked.is_empty() {
        println!(
            "Every one of the {} is as the lock recorded it ({}).",
            some(files_of(&lock.samples).len(), "file", "files"),
            lock.resolved
        );
    }
    if !changed.is_empty() {
        same = false;
        match changed.len() {
            1 => println!("1 file differs from the lock:"),
            n => println!("{n} files differ from the lock:"),
        }
        for c in &changed {
            println!("  {c}");
        }
        println!("A press from this lock makes a changed (or gone) hole of each; if the change is wanted, run rvr samples resolve again and review the new lock.");
    }
    if !unasked.is_empty() {
        same = false;
        println!(
            "{} could not be asked:",
            some(unasked.len(), "file", "files")
        );
        for u in &unasked {
            println!("  {u}");
        }
    }
    Ok(same)
}

/// CLI event-selection overrides (`--events`, `--random`, `--seed`).
#[derive(Clone, Debug, Default)]
pub struct Choice {
    /// `--events N` (first N) or `--events all`.
    pub events: Option<Events>,
    /// Whether `--random` was passed.
    pub random: bool,
    /// Optional `--seed S` value.
    pub seed: Option<u64>,
}

impl Choice {
    /// Parses event-selection flags from `options`, rejecting `--events all --random`.
    pub fn read(options: &crate::options::Options) -> Result<Choice, String> {
        let events = options.value("--events").map(crate::options::events);
        let seed = options.value("--seed").map(crate::options::seed);
        let choice = Choice {
            events: events.transpose()?,
            random: options.has("--random"),
            seed: seed.transpose()?,
        };
        if choice.random && choice.events == Some(Events::All) {
            return Err(
                "--random chooses N events at random: give it with --events N, not --events all"
                    .into(),
            );
        }
        Ok(choice)
    }

    /// Formats the active event-selection options for human-readable output.
    pub fn said(&self) -> String {
        let seed = match self.seed {
            Some(seed) => format!(" --seed {seed}"),
            None => String::new(),
        };
        match (self.events, self.random) {
            (None, false) if self.seed.is_some() => format!(
                "{}: as samples.toml asks, with that seed for a random choice",
                seed.trim_start()
            ),
            (None, false) => "as samples.toml asks".to_string(),
            (Some(Events::First(n)), r) => {
                format!("--events {n}{}{seed}", if r { " --random" } else { "" })
            }
            (Some(_), _) => "--events all: every sample whole".to_string(),
            (None, true) => format!("--random{seed}: each sample's own number, chosen at random"),
        }
    }

    /// Resolves the effective `Events` selection for `sample`, rejecting `--random` on an `all` sample without `--events N`.
    pub fn of(&self, sample: &Sample) -> Result<Events, String> {
        use Events::{All, First, Random};
        let own = sample.events;
        let seed = |s| self.seed.unwrap_or(s);
        Ok(match (self.events, self.random) {
            (None, true) if own == All => {
                return Err(format!("{}: --random needs a number of events to choose, and samples.toml reads all of this sample: give --events N", sample.name))
            }
            (None, _) => match own {
                First(n) if self.random => Random { n, seed: seed(1) },
                Random { n, seed: s } => Random { n, seed: seed(s) },
                own => own,
            },
            (Some(First(n)), true) => Random { n, seed: seed(1) },
            (Some(events), _) => events,
        })
    }

    /// Rejects `--seed` when no sample uses random event selection.
    pub fn check(&self, samples: &[Sample]) -> Result<(), String> {
        let random = |s| matches!(self.of(s), Ok(Events::Random { .. }));
        if self.seed.is_some() && !samples.iter().any(random) {
            return Err(
                "--seed is for a random choice, and no sample is chosen at random: add --random"
                    .into(),
            );
        }
        Ok(())
    }
}

/// Prints the exact per-sample file and event plan computed solely from `samples.lock` and `choice`.
fn plan_all(path: &Path, choice: &Choice) -> Result<(), String> {
    let lock = read_lock(path)?;
    let started = std::time::Instant::now();
    let (lock, _) = crate::agree::planned(lock, &crate::plan::Choose::Options(choice.clone()))
        .map_err(|said| said.join("\n"))?;
    println!(
        "What a press would read ({}), planned from the lock in {:.1} ms:",
        choice.said(),
        started.elapsed().as_secs_f64() * 1e3
    );
    for sample in &lock.samples {
        let files = sample.files.iter();
        let read = files.filter(|f| f.stop != Some(0) && f.take != Some(0));
        let files = format!("{} of {} files", read.count(), sample.files.len());
        let cut = match sample.files.iter().find(|f| f.stop.is_some_and(|n| n > 0)) {
            Some(file) => format!(
                "; stops at entry {} of {}",
                count(file.stop.unwrap_or_default()),
                file.at.rsplit('/').next().unwrap_or(&file.at)
            ),
            None => String::new(),
        };
        println!(
            "  {:40} {:>34}   {files}{cut}",
            sample.name,
            reading(sample)
        );
    }
    let read = lock.samples.iter().map(|sample| sample.events_read).sum();
    let total = lock.samples.iter().map(|sample| sample.events_total).sum();
    println!("{} of {} events in all.", count(read), count(total));
    Ok(())
}

/// Dispatches `rvr samples expand|resolve|check|plan` and returns the CLI exit status.
pub fn main(name: &str, options: &crate::options::Options) -> u8 {
    let file = Path::new(&options.words[0]);
    let result = match name {
        "samples expand" => expand(file, options.has("--json")).map(|_| true),
        "samples resolve" => resolve_all(file).map(|_| true),
        "samples check" => check(file),
        _ => match Choice::read(options) {
            Ok(choice) => plan_all(file, &choice).map(|_| true),
            Err(why) => return crate::wrong(name, &why),
        },
    };
    crate::report(name, result.map(|good| u8::from(!good)))
}

pub const USAGE: &str = "usage:
  rvr samples expand  samples.toml [--json]   the samples it describes, looked up nowhere
  rvr samples resolve samples.toml            ask every source; write samples.lock beside it
  rvr samples check   samples.lock            ask again; say what changed since the lock
  rvr samples plan    samples.lock [--events N|all] [--random] [--seed S]
                                              what a press would read of each sample";

#[cfg(test)]
mod tests {
    use super::*;

    // SPEC 1.4, 3.1.4
    #[test]
    fn what_samples_toml_leaves_out_is_written_in_its_place() {
        let missing = [
            samples::FORMAT,
            samples::VERSION,
            samples::TABLES[0],
            samples::TABLES[1],
        ];
        let source = "\u{feff}# my study\n[eras.UL18]\nera = 3\n\n[[sample]]\nname = \"a\"\nfiles = \"x\"\ntree = \"T\"\n";
        let text = mended(source, &missing).unwrap();
        // Leading file comment stays before the inserted tables, which go before `[eras.UL18]`.
        assert!(text.starts_with("\u{feff}format = \"rvr-samples\"\nversion = 1\n\n# my study\n\n[places]\n\n[defaults]\n\n[eras.UL18]"), "{text:?}");
        assert!(
            samples::read(text.trim_start_matches('\u{feff}')).is_ok(),
            "{text}"
        );
    }
}
