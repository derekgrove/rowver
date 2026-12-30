//! `rvr samples`: samples.toml in, samples.lock out, and what a press reads of each sample.
//! samples.toml and samples.lock are rowver's (`rowver::study`); see docs/SPEC.md §6.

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

/// How many of a thing, singular or plural as the count asks: `1 file`, `3 files`.
pub fn some(n: usize, one: &str, many: &str) -> String {
    format!("{} {}", count(n as u64), if n == 1 { one } else { many })
}

/// "all 1,234 events", or "50,000 of 1,234,567 events (random)".
fn reading(sample: &Sample) -> String {
    let (read, total) = (count(sample.events_read), count(sample.events_total));
    let random = match sample.events {
        Events::Random { .. } => " (random)",
        _ => "",
    };
    match sample.events_read == sample.events_total {
        true => format!("all {total} events"),
        false => format!("{read} of {total} events{random}"),
    }
}

fn size(bytes: u64) -> String {
    match bytes {
        b if b >= 1_000_000_000 => format!("{:.1} GB", b as f64 / 1e9),
        b => format!("{:.1} MB", b as f64 / 1e6),
    }
}

/// Values made once a run, each by the first to ask for it while the others wait (a folder's listing).
pub(crate) struct Once<K, V>(Mutex<HashMap<K, Arc<OnceLock<V>>>>);

impl<K, V> Default for Once<K, V> {
    fn default() -> Self {
        Once(Default::default())
    }
}

impl<K: Eq + std::hash::Hash, V: Clone> Once<K, V> {
    /// The value for `key`, made by `make` when no one has made it yet.
    pub fn get(&self, key: K, make: impl FnOnce() -> V) -> V {
        let slot = lock(&self.0).entry(key).or_default().clone();
        slot.get_or_init(make).clone()
    }
}

impl Proxy {
    /// Say what is to be said before remote work (`said`, and `trust`), once however often it is asked.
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

    /// That the certificate folder adds no authority, when it adds none, and what to do.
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

/// The grid proxy to present, and what to say of it.
pub(crate) struct Proxy {
    pub path: Option<String>,
    /// What to say of it before remote work: that it ends soon, or its attributes have ended.
    pub said: Option<String>,
    /// A folder of extra certificate authorities, when one is named.
    pub ca: Option<String>,
}

/// Find the grid proxy to present.
pub(crate) fn proxy() -> Proxy {
    let credentials = voms_proxy::Credentials::found(None, None, &voms_proxy::Places::here());
    let status = voms_proxy::status(&credentials);
    // Extra certificate authorities, when a folder of them is named; grid-trust already trusts the
    // public roots and CERN's grid authorities, which FNAL and CERN EOS are signed by.
    // voms-proxy takes X509_CERT_DIR trimmed, else the usual folder when it is there.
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

/// What resolving needs in the folder `base`, for files of these paths and URLs: the grid proxy is
/// found, and what there is to say of it said when one is remote.
fn context<'a>(base: &Path, mut files: impl Iterator<Item = &'a str>) -> Context {
    let proxy = proxy();
    if files.any(|at| at.contains("://")) {
        proxy.say();
    }
    Context::new(base.to_path_buf(), proxy.path, proxy.ca)
}

/// The samples samples.toml at `path` makes, or every problem with it; at a terminal, what it
/// leaves out (its header lines and tables) is offered first, and written in on a yes.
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

/// At a terminal, offer to write into samples.toml (`source`, at `path`) what it leaves out: its
/// header lines first, its tables in their places. Whether it did.
fn offer(path: &Path, source: &str, missing: &[&'static str]) -> Result<bool, String> {
    if missing.is_empty() || !crate::at_terminal() {
        return Ok(false);
    }
    // Placed before asking, so that a yes is not refused after.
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

/// The name in a table's heading, `[NAME]`; none for a line that is no heading.
fn unbracketed(heading: &str) -> Option<&str> {
    heading.strip_prefix('[')?.strip_suffix(']')
}

/// samples.toml (`source`) with what it leaves out written in: the header lines first (after a
/// byte-order mark), the tables in their places; refused unless it reads as before with only
/// these added.
fn mended(source: &str, missing: &[&str]) -> Result<String, String> {
    let root: toml::Table = source
        .parse()
        .map_err(|e| format!("samples.toml is not TOML: {e}"))?;
    let tables: Vec<&str> = missing.iter().filter_map(|m| unbracketed(m)).collect();
    let mut heads = missing.to_vec();
    heads.retain(|m| !m.starts_with('['));
    let heads = heads.join("\n");
    // The tables in their order, then the samples.
    let names = samples::TABLES.iter().filter_map(|t| unbracketed(t));
    let order: Vec<&str> = names.chain(["sample"]).collect();
    let body = crate::tables::written(source, &root, &tables, &order, "samples.toml")?;
    let (mark, body) = body
        .strip_prefix('\u{feff}')
        .map_or(("", body.as_str()), |rest| ("\u{feff}", rest));
    let text = match heads.is_empty() {
        true => format!("{mark}{body}"),
        false => format!("{mark}{heads}\n\n{body}"),
    };
    let mut expected = root.clone();
    expected.extend(heads.parse::<toml::Table>().unwrap_or_default());
    let empty = || toml::Value::Table(Default::default());
    expected.extend(tables.iter().map(|name| (name.to_string(), empty())));
    match text.parse::<toml::Table>().ok() == Some(expected) {
        true => Ok(text),
        false => Err(format!(
            "{} could not be written into samples.toml, so it is as it was.",
            missing.join(", ")
        )),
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

/// The sample `named` (the first when none is) of samples.toml at `path`, its first file found as
/// resolve finds it and opened, nothing else asked (no adler32, no digest): the sample, its first
/// file and that file's branch list. Nothing is written.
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
    // A sample resolves only with a branch list, which `first` is given before resolve returns.
    match first.into_inner() {
        Some((at, list)) => Ok((sample, at, list)),
        None => Err(format!(
            "{}: {}",
            sample.name,
            resolved.err().unwrap_or_default()
        )),
    }
}

/// The recipe.toml beside samples.toml at `path`, as text and as its validator reads it; at a
/// terminal, the tables it leaves out are offered first. resolve writes no lock a recipe cannot be
/// pressed from.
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

/// A sample as its first file makes it, and its branch list.
type First = (Sample, Branches);

/// The recipe checked against each sample as its first file makes it, once every sample has one
/// (or failed first), so that a recipe that does not fit stops resolve before every other file is asked.
struct Early<'a> {
    recipe: &'a rvr_recipe::Recipe,
    /// Each sample's report: none yet, or its first (`None` when it failed before one).
    firsts: Mutex<Vec<Option<Option<First>>>>,
    refused: OnceLock<String>,
}

impl Early<'_> {
    /// Sample `i` as its first file makes it, or `None` when it failed before; once a sample.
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

/// What resolve says when the recipe does not fit the samples (`said`, one problem a line).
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
        // One that fails does not stop the others.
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
            // A sample stopped because the recipe does not fit says nothing of its own.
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
    // What resolve writes is what every reader checks: a lock that does not read back is a bug.
    let read = Lock::read(&body).map_err(|p| {
        format!("the lock resolve made does not check out (a bug in rvr: please report it): {p}")
    })?;
    // The agreement check a press makes, but for its options and the file it builds on.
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

/// Every file these samples name, once each, by its path or URL.
fn files_of(samples: &[Sample]) -> BTreeMap<&str, &File> {
    let files = samples.iter().flat_map(|sample| &sample.files);
    files.map(|file| (file.at.as_str(), file)).collect()
}

/// Say which `.root` files the folders of the files `read` hold that no sample reads, as a check
/// that none was forgotten (not a failure).
fn unread(ctx: &Context, read: Vec<&str>) {
    let folders: BTreeSet<&str> = read.iter().map(|at| resolve::split(at).0).collect();
    // Each file once, however its folder is written.
    let mut seen: BTreeSet<_> = read.iter().map(|at| ctx.which(at)).collect();
    let mut unread = Vec::new();
    for folder in folders {
        // A folder that cannot be listed now is passed over.
        let names: Vec<String> = match folder.contains("://") {
            true => {
                let listed = ctx.storage.as_ref().and_then(|s| s.list(folder).ok());
                let listed = listed.into_iter().flatten();
                listed.map(|entry| entry.name).collect()
            }
            false => resolve::local(folder, &ctx.base)
                .and_then(|dir| ctx.listed(&dir))
                .map_or(Vec::new(), |names| names.to_vec()),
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

/// The lock at `path`, read on rails.
pub(crate) fn read_lock(path: &Path) -> Result<Lock, String> {
    let text = std::fs::read_to_string(path).map_err(|e| rowver::plain_io(path, &e))?;
    crate::texts::lock_of(&text, &path.display().to_string())
}

/// What a file of a lock is found to be now.
enum Now {
    /// Its size and its adler32, each when its storage gives it.
    There(Option<u64>, Option<String>),
    /// No longer there, as this says.
    Gone(String),
    /// It could not be asked: why.
    Unasked(String),
}

/// Ask what the file `at` of a lock is now: a local one is read for its adler32.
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
        // Its folder is not there either: it may be on a disk not mounted.
        Err(_) => Now::Unasked(format!(
            "{at}: parent directory not found (check mount or path)"
        )),
    }
}

/// How each file a lock names differs from what it recorded, one line each: a local file (its
/// path relative to `base`) by its size and adler32, a storage file by its digest; and the files
/// that could not be asked, with why. Both empty when every file is as recorded.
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
        // The lock is checked against the samples.toml beside it (SPEC §6.3.1), which a press needs too.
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

/// What `--events N|all`, `--random` and `--seed S` ask of every sample, as the options validator read them.
#[derive(Clone, Debug, Default)]
pub struct Choice {
    /// `--events N` (the first N) or `all`.
    pub events: Option<Events>,
    /// `--random`.
    pub random: bool,
    /// `--seed S`.
    pub seed: Option<u64>,
}

impl Choice {
    /// The choice the options give, refused when a value is not of its form or `--events all --random`.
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

    /// The options in words.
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

    /// What a sample reads: its samples.toml choice as the options change it (a `--random` without a number refused).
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

    /// Refuse options that would change nothing: a `--seed` when no sample is chosen at random.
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

/// What a press would read of each sample, from the lock alone, with the overrides a press takes:
/// `--events N` (every sample at most N), `--events all` (every sample whole, whatever
/// samples.toml says), `--random` (chosen at random rather than the first) and `--seed S`.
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
        let mut stopped = sample
            .files
            .iter()
            .filter(|f| f.stop.is_some_and(|n| n > 0));
        let cut = match stopped.next() {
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

/// `rvr samples …` (`name`, as `samples plan`) with its options read: the exit status.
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
        // The file's first comment stays first; the tables go before the era's.
        assert!(text.starts_with("\u{feff}format = \"rvr-samples\"\nversion = 1\n\n# my study\n\n[places]\n\n[defaults]\n\n[eras.UL18]"), "{text:?}");
        assert!(
            samples::read(text.trim_start_matches('\u{feff}')).is_ok(),
            "{text}"
        );
    }
}
