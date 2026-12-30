//! `rvr press`: parses options, loads study texts, builds a validated `Plan`, and runs the
//! pressing core (`crate::core`) and per-file reader (`crate::take`) (docs/SPEC.md §2, §7, §8).

use crate::options::Options;
use crate::plan::{Asked, At, Base, Choose, On, Place, Plan};
use crate::samples::{some, Choice};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// Usage text for `rvr press`.
pub const USAGE: &str = "usage:
  rvr press [DIR] [--events N|all] [--random] [--seed S] [--out FILE] [--workers N] [--full]
            [--fill [KINDS]] [--restart]
                                           press DIR/samples.lock through DIR/recipe.toml into
                                           DIR/<DIR's name>.rvr (DIR is . when not given); when
                                           only stored columns changed since that file was
                                           pressed, read just those, and when only samples were
                                           added, just those (--full reads everything);
                                           --fill reads only the file's holes (of KINDS, such as
                                           refused,unreachable) and writes it again with them; a
                                           press that stopped part way is picked up where it
                                           stopped (--restart starts it over)";

/// Parsed CLI arguments for `rvr press`.
struct Pressing {
    dir: Option<PathBuf>,
    out: Option<PathBuf>,
    choice: Choice,
    workers: usize,
    on: On,
    restart: bool,
}

/// Entry point for `rvr press`; returns exit code `0`, `2` (declined), `3` (completed with holes), or `1` (error).
pub fn main(options: &Options) -> u8 {
    let pressing = match read(options) {
        Ok(pressing) => pressing,
        Err(why) => return crate::wrong("press", &why),
    };
    crate::report("press", run(pressing))
}

/// Parses and validates options for `rvr press`.
fn read(options: &Options) -> Result<Pressing, String> {
    let choice = Choice::read(options)?;
    let workers = crate::options::workers(options)?;
    let dir = options.words.first().map(PathBuf::from);
    let fill = options
        .has("--fill")
        .then(|| crate::fill::kinds(options.value("--fill")));
    let on = match (fill, options.has("--full")) {
        (Some(_), true) => {
            return Err("--fill reads only a file's holes, --full every entry: give one".into())
        }
        (Some(kinds), false) => On::Holes(kinds),
        (None, true) => On::Full,
        (None, false) => On::Earlier,
    };
    let out = options.value("--out").map(PathBuf::from);
    Ok(Pressing {
        dir,
        out,
        choice,
        workers,
        on,
        restart: options.has("--restart"),
    })
}

/// Executes `rvr press`; returns exit status (`3` if the resulting file has holes).
fn run(pressing: Pressing) -> Result<u8, String> {
    let (dir, study, target) = crate::texts::study(pressing.dir, pressing.out)?;
    crate::plan::a_file_or_none(&target)?;
    // Resolve symlinks so staging and atomic replacement operate beside the real target file.
    let target = rowver::change::resolved(&target);
    let mut texts = crate::texts::read(&dir)?;
    // Validate event choices against `samples.lock` before prompting to embed referenced tables.
    if crate::at_terminal() {
        if let Ok(lock) = rowver::study::lock::Lock::read(&texts.lock) {
            let (_, _, said) =
                crate::agree::choices(lock, &Choose::Options(pressing.choice.clone()));
            if !said.is_empty() {
                return Err(said.join("\n"));
            }
        }
    }
    // `--fill` uses the existing file's recipe as-is, so skip prompting to embed external tables.
    if !matches!(pressing.on, On::Holes(_))
        && crate::tables::offer(&dir, &texts.recipe, "press", "continue pressing")?
    {
        texts = crate::texts::read(&dir)?;
    }
    // Re-check target after interactive prompts, record its identity, and acquire the target lock
    // before the staging lock (SPEC §8.12). Missing files and dangling symlinks have no lock.
    crate::plan::a_file_or_none(&target)?;
    let found = crate::plan::standing(&target);
    let locked = match std::fs::metadata(&target) {
        Ok(there) if there.is_file() => Some(target_locked(&target)?),
        _ => None,
    };
    crate::hold();
    if pressing.restart {
        // Reject read-only filesystems before creating the staging directory.
        let unwritable = match &locked {
            Some(locked) => locked.unwritable(),
            None => rowver::change::probe(&target).0,
        };
        if let Some(why) = crate::plan::read_only(&target, unwritable) {
            return Err(why);
        }
    }
    crate::journal::tidy(&target, None);
    if pressing.restart {
        let stopped = crate::journal::Staged::lock(&target)?;
        if stopped.keep.get() {
            println!(
                "Starting over: removed the press that stopped in {}.",
                stopped.folder.display()
            );
        }
        stopped.keep.set(false);
    }
    let at = match &locked {
        Some(locked) => At::held(locked),
        None => At::open(&target),
    };
    // Total entries read by the existing target file, if it opened cleanly.
    let held = match &at {
        At::Opened(file, Ok(())) => crate::entries_read(&file.header()["made"]).0,
        _ => 0,
    };
    let place = Place {
        base: dir,
        study,
        at,
        target: target.clone(),
        locked,
        found,
    };
    let asked = Asked {
        choose: Choose::Options(pressing.choice),
        on: pressing.on,
        workers: pressing.workers,
        sign: true,
    };
    let plan = crate::plan::build(place, texts, asked)?;
    if let Some(why) = &plan.refused {
        return Err(why.clone());
    }
    if !agreed(&plan, held)? {
        return Ok(2);
    }
    let holes = match plan.from {
        Base::Current(0) => {
            println!("{} is current: nothing to press.", target.display());
            crate::journal::tidy(&target, Some(&plan.identity));
            0
        }
        Base::Current(holes) => {
            println!("{} holds this study as it is, with {}: rvr press --fill reads them again (rvr press --full presses everything again).", target.display(), some(holes, "hole", "holes"));
            holes
        }
        _ => {
            for note in crate::agree::notes(
                crate::agree::expressions(&plan.recipe).iter(),
                &plan.recipe,
                &plan.lock,
            ) {
                eprintln!("Note: recipe.toml: {note}");
            }
            crate::core::press(plan)?
        }
    };
    Ok(if holes == 0 { 0 } else { 3 })
}

/// Confirms with the user before pressing from scratch over an incompatible build or replacing a
/// target file with more read entries (`held`). Returns `Ok(false)` in non-interactive mode.
fn agreed(plan: &Plan, held: u64) -> Result<bool, String> {
    let Some(why) = &plan.why else {
        return Ok(true);
    };
    let (what, or, question) = if plan.other_build {
        // Prompt before full re-press when only the toolchain build differs (SPEC §8.6).
        println!("{why}\nA file is built on only by the build that made it, so pressing with this build presses every column again.");
        (
            "press every column",
            "Give --full to press every column without asking.",
            "Press every column? [y/N] ",
        )
    } else {
        println!(
            "Pressing every column: {} cannot be built on, as {why}.",
            plan.target.display()
        );
        // Prompt before replacing a target file that read more entries (SPEC §8.5).
        let read: u64 = plan.lock.samples.iter().map(|s| s.events_read).sum();
        if held <= read {
            return Ok(true);
        }
        let (held, read) = (rowver::rvr::grouped(held), rowver::rvr::grouped(read));
        println!("It read {held} entries, and this press reads {read}: the file it writes takes its place.");
        (
            "replace a file of more events",
            "Give --full to replace it without asking, or --out FILE to press into another file.",
            "Replace it? [y/N] ",
        )
    };
    if !crate::at_terminal() {
        eprintln!("rvr press: nothing was pressed: no one is at a terminal to answer whether to {what}. {or}");
        return Ok(false);
    }
    if crate::yes(question)? {
        Ok(true)
    } else {
        Err(format!(
            "{} is as it was: nothing was pressed.",
            plan.target.display()
        ))
    }
}

/// Acquires an exclusive lock on an existing target `.rvr` file, aborting if unreadable so tool keys are not lost.
fn target_locked(target: &Path) -> Result<rowver::change::Locked, String> {
    let locked = rowver::change::Locked::take(target).map_err(|e| match &e {
        rowver::Error::Io(io) | rowver::Error::File(_, io) if io.kind() == std::io::ErrorKind::PermissionDenied => {
            let shown = target.display();
            format!("{}, and a press carries over what it holds (its tool keys), so it stops: chmod u+rw {shown}, or remove it", rowver::plain_what(target, &e))
        }
        _ => rowver::plain(target, &e),
    })?;
    crate::told(target, locked.restored());
    Ok(locked)
}

/// Returns the git commit SHA for this build (docs/SPEC.md §12.2).
/// In debug builds without a compile-time commit, falls back to a 40-hex-char `RVR_TEST_COMMIT` for tests.
pub fn commit() -> &'static str {
    static GIVEN: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    let built = env!("RVR_COMMIT");
    if !cfg!(debug_assertions) || built != "unknown" {
        return built;
    }
    let hex =
        |c: &String| c.len() == 40 && c.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    let given = GIVEN.get_or_init(|| std::env::var("RVR_TEST_COMMIT").ok().filter(hex));
    given.as_deref().unwrap_or(built)
}

/// Builds the JSON provenance object recorded under `made.toolchain`.
pub fn toolchain() -> Value {
    json!({
        "program": "rvr",
        "version": env!("CARGO_PKG_VERSION"),
        "rowver": rowver::VERSION.to_string(),
        "commit": commit(),
        "compiler": env!("RVR_RUSTC"),
        "target": env!("RVR_TARGET"),
    })
}
