//! Resumable press journal in `<target>.partial/` beside the spool (SPEC §7.5).
//! Stores a header line describing the press followed by per-input completion records, trusted
//! only up to the last durable checkpoint marker.

use crate::take::Taken;
use rowver::change::folder as parent;
use rowver::parallel::lock;
use rowver::write::Spool;
use serde_json::{json, Value};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Checkpoint sync interval (each checkpoint performs two ~4 ms fsyncs, too costly per file).
pub const EVERY: Duration = Duration::from_secs(2);

/// Journal and spool filenames inside `<target>.partial/`.
const JOURNAL: &str = "journal.jsonl";
const SPOOL: &str = "spool";

/// Returns the staging directory path (`<target>.partial`) for `target`.
pub fn folder(target: &Path) -> PathBuf {
    rowver::write::beside(target, ".partial")
}

/// Computes Unix permissions for the staging directory: owner-writable only, and no more
/// world/group-readable than `target` itself so staged copies cannot leak restricted files.
#[cfg(unix)]
fn folder_mode(target: &Path) -> u32 {
    match std::fs::metadata(target) {
        Ok(there) => {
            let read = std::os::unix::fs::PermissionsExt::mode(&there.permissions()) & 0o444;
            read | read >> 2 | 0o700
        }
        Err(_) => 0o755,
    }
}

/// Creates the staging directory `folder` with permissions derived from `target`.
fn private_folder(folder: &Path, target: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), folder_mode(target))
            .create(folder)
    }
    #[cfg(not(unix))]
    {
        let _ = target;
        std::fs::create_dir(folder)
    }
}

/// Restricts `folder`'s permission bits to at most `folder_mode(target)`, preserving special bits.
fn narrow(folder: &Path, target: &Path, there: &std::fs::Metadata) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = there.permissions().mode() & 0o7777;
        let wide = mode & 0o777 & !folder_mode(target);
        if wide != 0 {
            std::fs::set_permissions(folder, std::fs::Permissions::from_mode(mode & !wide))?;
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (folder, target, there);
    }
    Ok(())
}

/// Verifies an existing staging directory is a real directory (not a symlink or file) and narrows
/// its permissions if needed; returns `Ok` if it disappeared concurrently (handled on open).
fn own(folder: &Path, target: &Path) -> Result<(), String> {
    let Ok(there) = std::fs::symlink_metadata(folder) else {
        return Ok(());
    };
    // Refuse symlinks or plain files because staging deletes contents inside this directory.
    if !there.is_dir() {
        let (folder, target) = (folder.display(), target.display());
        return Err(format!("{folder} is a link or a file, not a folder, and rvr stages {target} only in a folder of its own, as it removes what that holds: remove {folder}, then try again."));
    }
    // Narrow overly permissive directories so staged copies remain no more readable than `target`.
    match narrow(folder, target, &there) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            let (shown, file) = (folder.display(), target.display());
            Err(format!("{shown} is open wider than rvr stages {file} in (written by its owner alone, read by those who may read the file), and it cannot be narrowed ({}): remove {shown}, or ask its owner to, then try again.", rowver::described(&e)))
        }
        _ => Ok(()),
    }
}

/// Formats the error message when `target`'s parent directory does not exist.
pub fn no_folder(target: &Path) -> String {
    format!("{} cannot be written: directory {} does not exist. Create it or pass --out pointing to an existing directory.", target.display(), parent(target).display())
}

/// Removes `path` (whether directory, file, or symlink), ignoring `NotFound`.
fn remove(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Returns whether a press currently holds an exclusive lock on `folder`'s journal.
pub fn under_way(folder: &Path) -> bool {
    let Ok(file) = File::open(folder.join(JOURNAL)) else {
        return false;
    };
    matches!(
        file.try_lock_shared(),
        Err(std::fs::TryLockError::WouldBlock)
    )
}

/// Exclusive lock on a press's staging directory via its journal file; removes the directory on
/// drop unless `keep` is set.
// All reads and writes share this single locked descriptor so closing another fd cannot release
// POSIX fcntl locks on filesystems like Linux NFS.
pub struct Staged {
    /// Staging directory path.
    pub folder: PathBuf,
    journal: Arc<File>,
    /// When true, preserves the staging directory on drop so a later press can resume from it.
    pub keep: Cell<bool>,
    // Declared after `journal` so Rust drops it after closing the journal file handle.
    emptied: Emptied,
}

/// Removes an empty staging directory on drop, after the journal file handle has been closed.
// On NFS/AFS, unlinking an open file creates a silly-renamed placeholder until close, so the
// staging directory only becomes empty and removable once `journal` is closed.
struct Emptied(Option<PathBuf>);

impl Drop for Emptied {
    fn drop(&mut self) {
        if let Some(folder) = &self.0 {
            let _ = std::fs::remove_dir(folder);
        }
    }
}

/// Formats a staging failure for `target` in `folder`, tailoring advice for full-disk errors.
fn unstaged(target: &Path, folder: &Path, e: &std::io::Error) -> String {
    use std::io::ErrorKind::{QuotaExceeded, StorageFull};
    let (target, folder) = (target.display(), folder.display());
    let fix = match e.kind() {
        StorageFull | QuotaExceeded => "Free some space on its disk, then try again.".to_owned(),
        _ => format!("Make its folder writable, or remove {folder} if it is there."),
    };
    let said = rowver::described(e);
    format!("{target} could not be staged in {folder}: {said}. {fix}")
}

impl Staged {
    /// Creates (if needed) and exclusively locks the staging directory for `target`.
    pub fn lock(target: &Path) -> Result<Staged, String> {
        let folder = folder(target);
        let failed = |e: std::io::Error| unstaged(target, &folder, &e);
        // Retry briefly in case `rvr status` holds a transient shared lock or a finishing press is
        // removing the staging directory concurrently.
        for _ in 0..5 {
            // Create only `<target>.partial`, never missing parent directories; restrict permissions to match `target`.
            match private_folder(&folder, target) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Err(no_folder(target))
                }
                Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(failed(e)),
                Ok(()) => {}
                Err(_) => own(&folder, target)?,
            }
            let at = folder.join(JOURNAL);
            if std::fs::symlink_metadata(&at).is_ok_and(|there| !there.is_file()) {
                let (at, target, folder) = (at.display(), target.display(), folder.display());
                return Err(format!("{at} is a link or a folder, not a plain file, and rvr writes the journal of a press of {target} there: remove {folder}, then try again."));
            }
            let mut options = File::options();
            let journal = options.read(true).write(true).create(true).truncate(false);
            let journal = match journal.open(&at) {
                // Retry if a finishing press deleted the directory right before open.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                opened => opened.map_err(failed)?,
            };
            // Proceed without locking if the filesystem does not support file locks.
            let locked = !matches!(journal.try_lock(), Err(std::fs::TryLockError::WouldBlock));
            if locked && still_there(&journal, &at) {
                // Preserve an existing non-empty journal if we exit before staging; clean up empty folders we just created.
                let keep = journal.metadata().map_err(failed)?.len() > 0;
                return Ok(Staged {
                    folder,
                    journal: Arc::new(journal),
                    keep: Cell::new(keep),
                    emptied: Emptied(None),
                });
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Err(format!(
            "another rvr press of {} is under way (it holds {}): let it finish, or stop it, then press again.",
            target.display(),
            folder.display()
        ))
    }
}

/// Returns whether the open `file` descriptor still refers to the same inode currently at `path`.
fn still_there(file: &File, path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let (Ok(open), Ok(there)) = (file.metadata(), std::fs::symlink_metadata(path)) else {
            return false;
        };
        open.dev() == there.dev() && open.ino() == there.ino()
    }
    #[cfg(not(unix))]
    {
        let _ = (file, path);
        true
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        // Still holding the lock here. If removal fails (e.g. NFS open-file placeholder), `emptied`
        // retries `remove_dir` right after `journal` is closed (all `Journal` clones drop first).
        if !self.keep.get() && remove(&self.folder).is_err() {
            self.emptied.0 = Some(self.folder.clone());
        }
    }
}

/// Resumable state recovered from a previous interrupted press.
pub struct Picked {
    done: Done,
    /// Completed input summaries indexed by input position.
    pub taken: BTreeMap<usize, Taken>,
    spool: Spool,
}

/// Attempts to resume an interrupted matching press from `staged`, printing a message and
/// returning `None` if starting over (or if `carries` is false).
pub fn pick_up(staged: &Staged, press: &Value, carries: bool) -> Option<Picked> {
    let folder = &staged.folder;
    let over = |why: &str| {
        println!(
            "Starting over: the press that stopped in {} {why}.",
            folder.display()
        )
    };
    let done = match found(unfinished_in(&staged.journal), press) {
        Found::Nothing => return None,
        Found::Same(done) if done.inputs.is_empty() => return None,
        Found::Same(_) if !carries => {
            over("is not carried on: this press keeps no journal (rvr refill and rvr reproduce keep none, nor does a build of rvr whose commit is unknown or -dirty)");
            return None;
        }
        Found::Same(done) => done,
        Found::Other(why) => {
            over(&format!("was another press: {why}"));
            return None;
        }
    };
    let inputs = press["inputs"].as_u64().unwrap_or(0) as usize;
    let taken: Option<BTreeMap<usize, Taken>> = done
        .inputs
        .iter()
        .map(|(at, line)| Some((*at, taken(line).filter(|_| *at < inputs)?)))
        .collect();
    let Some(taken) = taken else {
        over("cannot be picked up: its journal and its spool do not agree");
        return None;
    };
    let held: Vec<&Value> = done.inputs.values().map(|line| &line["held"]).collect();
    match Spool::reopen(&folder.join(SPOOL), &held) {
        Ok(spool) => Some(Picked { done, taken, spool }),
        Err(why) => {
            over(&format!(
                "cannot be picked up: its spool is not as its journal says ({why})"
            ));
            None
        }
    }
}

/// Initializes (or resumes from `picked`) the spool and journal inside `staged` for `target`.
pub fn stage(
    target: &Path,
    staged: &Staged,
    press: &Value,
    picked: Option<Picked>,
) -> Result<(Spool, Journal), String> {
    let folder = &staged.folder;
    let failed = |e: rowver::Error| {
        let why = match e {
            rowver::Error::Io(e) => rowver::described(&e),
            e => e.to_string(),
        };
        format!(
            "{} could not be staged in {}: {why}. Make it writable, or free disk space there.",
            target.display(),
            folder.display()
        )
    };
    let unwritten = |e: std::io::Error| failed(e.into());
    let file = staged.journal.clone();
    // Remove everything in the staging directory except the locked journal (and resumed spool).
    let clear = |keep: &[&str]| -> Result<(), String> {
        for entry in std::fs::read_dir(folder).map_err(unwritten)? {
            let path = entry.map_err(unwritten)?.path();
            if !keep
                .iter()
                .any(|name| path.file_name() == Some(name.as_ref()))
            {
                remove(&path).map_err(unwritten)?;
            }
        }
        Ok(())
    };
    if let Some(Picked { done, spool, .. }) = picked {
        clear(&[JOURNAL, SPOOL])?;
        let journal =
            Journal::on(file, folder.join(JOURNAL), press, Some(&done)).map_err(unwritten)?;
        staged.keep.set(false);
        let inputs = press["inputs"].as_u64().unwrap_or(0) as usize;
        println!(
            "Picking up {} where it stopped: {} of {} done (journal from {}).",
            target.display(),
            done.inputs.len(),
            crate::samples::some(inputs, "file", "files"),
            done.when
        );
        return Ok((spool, journal));
    }
    // Truncate and sync the old journal before removing the old spool so stale checkpoints cannot match new data.
    if staged.keep.get() {
        file.set_len(0)
            .and_then(|()| file.sync_data())
            .map_err(unwritten)?;
    }
    clear(&[JOURNAL])?;
    let spool = Spool::create(&folder.join(SPOOL)).map_err(failed)?;
    let journal = Journal::on(file, folder.join(JOURNAL), press, None).map_err(unwritten)?;
    staged.keep.set(false);
    Ok((spool, journal))
}

/// Checkpointed progress recovered from an earlier press of the same study.
pub struct Done {
    /// Completed input records covered by checkpoints, keyed by input index.
    pub inputs: BTreeMap<usize, Value>,
    /// Last modification timestamp of the journal file in UTC.
    pub when: String,
    /// Total number of input lines present in the journal (with or without a trailing checkpoint).
    pub named: usize,
    /// Byte offset immediately after the last checkpoint line; trailing bytes are truncated on resume.
    end: u64,
}

/// Result of comparing an existing staging journal against the current press identity.
pub enum Found {
    /// No readable journal exists.
    Nothing,
    /// Journal matches the current press.
    Same(Done),
    /// Journal belongs to a different press, with a human-readable explanation of what differs.
    Other(String),
}

/// Parses complete newline-terminated JSON lines from `file`, returning `(value, end_offset)` pairs
/// and the file's UTC modification time, stopping at any truncated trailing line.
fn lines(mut file: &File) -> Option<(Vec<(Value, u64)>, String)> {
    let mut bytes = Vec::new();
    file.seek(SeekFrom::Start(0))
        .and_then(|_| file.read_to_end(&mut bytes))
        .ok()?;
    let when = file
        .metadata()
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or("?".into(), |d| voms_proxy::utc(d.as_secs() as i64));
    let (mut lines, mut at) = (Vec::new(), 0);
    for line in bytes.split_inclusive(|b| *b == b'\n') {
        at += line.len() as u64;
        match serde_json::from_slice::<Value>(line) {
            Ok(value) if line.ends_with(b"\n") => lines.push((value, at)),
            _ => break,
        }
    }
    Some((lines, when))
}

/// Collects all input lines confirmed by a subsequent `checkpoint` marker (after the header ending at `end`).
fn covered(lines: impl Iterator<Item = (Value, u64)>, when: String, mut end: u64) -> Done {
    let (mut inputs, mut held, mut named) = (BTreeMap::new(), Vec::new(), 0);
    for (line, at) in lines {
        if line.get("checkpoint").is_some() {
            inputs.extend(held.drain(..));
            end = at;
        } else if let Some(input) = line["input"].as_u64() {
            held.push((input as usize, line));
            named += 1;
        }
    }
    Done {
        inputs,
        when,
        named,
        end,
    }
}

/// Reads the journal in `folder` and compares its press header against `press`.
pub fn read(folder: &Path, press: &Value) -> Found {
    found(unfinished(folder), press)
}

/// Compares a parsed unfinished journal against `press`.
fn found(unfinished: Option<(Value, Done)>, press: &Value) -> Found {
    match unfinished {
        None => Found::Nothing,
        Some((was, done)) if was == *press => Found::Same(done),
        Some((was, _)) => Found::Other(differs(&was, press)),
    }
}

/// Reads any unfinished journal in `folder`, returning its press header and checkpointed state.
pub fn unfinished(folder: &Path) -> Option<(Value, Done)> {
    unfinished_in(&File::open(folder.join(JOURNAL)).ok()?)
}

/// Checks whether the journal in `file` is obsolete because its output was already renamed into
/// `target` or because `target` is already up to date with the same press plan (`current`).
fn left_in(file: &File, target: &Path, current: Option<&Value>) -> Option<String> {
    let shown = target.display();
    let placed = last_line(file).and_then(|line| line.get("placed").cloned());
    if placed.is_some() && placed == identity(target) {
        return Some(format!(
            "a press left it, stopped after it put {shown} in place"
        ));
    }
    let (now, (was, _)) = (current?, unfinished_in(file)?);
    let makes = ["recipe", "samples", "lock", "events", "toolchain"]
        .iter()
        .all(|key| was.get(key) == now.get(key));
    makes.then(|| format!("the press stopped there would make {shown} as it is"))
}

/// Opens the journal in `folder` and checks whether it is obsolete via [`left_in`].
pub fn left(folder: &Path, target: &Path, current: Option<&Value>) -> Option<String> {
    left_in(&File::open(folder.join(JOURNAL)).ok()?, target, current)
}

/// Parses the final complete JSON line from the last 4 KiB of `file` (used for short `placed` notes).
fn last_line(mut file: &File) -> Option<Value> {
    let len = file.metadata().ok()?.len();
    let mut tail = Vec::new();
    file.seek(SeekFrom::Start(len.saturating_sub(4096)))
        .and_then(|_| file.read_to_end(&mut tail))
        .ok()?;
    let line = tail.strip_suffix(b"\n")?.rsplit(|b| *b == b'\n').next()?;
    serde_json::from_slice(line).ok()
}

/// Returns `[dev, ino, size, mtime, mtime_nsec]` for `path` on Unix to identify a file across renames.
fn identity(path: &Path) -> Option<Value> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(path)
            .ok()
            .map(|m| json!([m.dev(), m.ino(), m.len(), m.mtime(), m.mtime_nsec()]))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// Removes an obsolete staging directory for `target` and prints why it was removed (SPEC §7.5.7).
pub fn tidy(target: &Path, current: Option<&Value>) {
    let folder = folder(target);
    // Leave directories without a journal or owned by an active press untouched.
    if !folder.join(JOURNAL).is_file() || under_way(&folder) {
        return;
    }
    let Ok(staged) = Staged::lock(target) else {
        return;
    };
    let why = left_in(&staged.journal, target, current);
    staged.keep.set(why.is_none());
    drop(staged);
    if let Some(why) = why.filter(|_| !folder.exists()) {
        println!("Removed {}: {why}.", folder.display());
    }
}

/// Parses the press header and checkpointed inputs from an open journal `file`.
fn unfinished_in(file: &File) -> Option<(Value, Done)> {
    let (lines, when) = lines(file)?;
    let mut lines = lines.into_iter();
    let (first, end) = lines.next()?;
    let press = first.get("press")?.clone();
    Some((press, covered(lines, when, end)))
}

/// Describes which fields differ between two press headers.
fn differs(was: &Value, now: &Value) -> String {
    let said = [
        ("recipe", "recipe.toml changed"),
        ("samples", "samples.toml changed"),
        ("lock", "samples.lock was resolved again"),
        (
            "events",
            "it chose other events (--events, --random or --seed)",
        ),
        ("reading", "it read other columns"),
        ("on", "it built on another file, or filled another"),
        ("toolchain", "another build of rvr made it"),
    ];
    let changed: Vec<&str> = said
        .iter()
        .filter(|(key, _)| was.get(key) != now.get(key))
        .map(|(_, said)| *said)
        .collect();
    if changed.is_empty() {
        "it is another press's".into()
    } else {
        changed.join(", and ")
    }
}

/// Builds a JSON journal record for completed `input` with its `taken` summary and spool `held` metadata.
pub fn line(input: usize, taken: &Taken, held: Value) -> Value {
    json!({
        "input": input,
        "rows": taken.rows,
        "record": taken.record,
        "entries": taken.entries,
        "missing": taken.missing,
        "cutflow": taken.cutflow,
        "held": held,
    })
}

/// Decodes a `Taken` summary from a journal input line, or `None` if malformed.
pub fn taken(line: &Value) -> Option<Taken> {
    let numbers = line["cutflow"].as_array()?.iter().map(Value::as_u64);
    Some(Taken {
        rows: usize::try_from(line["rows"].as_u64()?).ok()?,
        record: line.get("record").filter(|r| r.is_object())?.clone(),
        entries: line["entries"].as_u64()?,
        missing: line["missing"].as_u64()?,
        cutflow: numbers.collect::<Option<_>>()?,
    })
}

/// Append-only journal for an active press, flushed atomically at each checkpoint.
pub struct Journal {
    waiting: Mutex<Waiting>,
    /// Open journal file, serialized across checkpoints.
    file: Mutex<Arc<File>>,
    path: PathBuf,
}

/// Pending input lines queued since the last checkpoint, plus total finished count.
struct Waiting {
    lines: Vec<String>,
    finished: usize,
}

/// Truncates `file` to `end` and seeks to that offset for subsequent appends.
fn cut(mut file: &File, end: u64) -> std::io::Result<()> {
    file.set_len(end)?;
    file.seek(SeekFrom::Start(end)).map(drop)
}

impl Journal {
    /// Opens a fresh journal with header `press`, or truncates and resumes an existing one from `done`.
    fn on(
        mut file: Arc<File>,
        path: PathBuf,
        press: &Value,
        done: Option<&Done>,
    ) -> std::io::Result<Self> {
        cut(&file, done.map_or(0, |done| done.end))?;
        if done.is_none() {
            writeln!(file, "{}", json!({ "press": press }))?;
        }
        let finished = done.map_or(0, |done| done.inputs.len());
        let waiting = Mutex::new(Waiting {
            lines: Vec::new(),
            finished,
        });
        Ok(Journal {
            waiting,
            file: Mutex::new(file),
            path,
        })
    }

    /// Queues a completed input line to be written on the next checkpoint.
    pub fn finished(&self, line: &Value) {
        let mut waiting = lock(&self.waiting);
        waiting.lines.push(line.to_string());
        waiting.finished += 1;
    }

    /// Syncs the spool and appends all queued input lines plus a checkpoint marker, returning total finished inputs.
    pub fn checkpoint(&self, spool: &Spool) -> Result<usize, String> {
        let mut file = lock(&self.file);
        // Only drain lines whose spool writes are already complete; concurrent completions wait for the next checkpoint.
        let (lines, finished) = {
            let mut waiting = lock(&self.waiting);
            (std::mem::take(&mut waiting.lines), waiting.finished)
        };
        if lines.is_empty() {
            return Ok(finished);
        }
        let start = file.stream_position();
        let written = || -> std::io::Result<()> {
            spool.sync().map_err(|e| match e {
                rowver::Error::Io(e) => e,
                e => std::io::Error::other(e.to_string()),
            })?;
            let mut out = std::io::BufWriter::new(&**file);
            for line in &lines {
                writeln!(out, "{line}")?;
            }
            writeln!(out, "{}", json!({ "checkpoint": true }))?;
            out.flush()?;
            drop(out);
            file.sync_data()
        };
        match written() {
            Ok(()) => Ok(finished),
            Err(e) => {
                let why = rowver::plain_io(&self.path, &e);
                // Rewind the file to the previous checkpoint and re-queue the unwritten lines.
                if let Ok(start) = start {
                    let _ = cut(&file, start);
                }
                lock(&self.waiting).lines.splice(0..0, lines);
                Err(why)
            }
        }
    }

    /// Appends a non-synced `placed` identity marker before renaming `staged` into place, returning its start offset.
    pub fn placing(&self, staged: &Path) -> Option<u64> {
        let it = identity(staged)?;
        let mut file = lock(&self.file);
        let at = file.stream_position().ok()?;
        // If the rename fails, `unplaced` truncates back to `at` even if the write was partial.
        let _ = writeln!(file, "{}", json!({ "placed": it }));
        Some(at)
    }

    /// Truncates back a `placed` marker written at `at` after a failed rename (so its inode cannot match a later file).
    pub fn unplaced(&self, at: u64) {
        let _ = cut(&lock(&self.file), at);
    }

    /// Runs periodic checkpoints every `every` until `ended` disconnects, retrying failed checkpoints on the next tick.
    pub fn keep_up(&self, spool: &Spool, every: Duration, ended: Receiver<()>) {
        while let Err(RecvTimeoutError::Timeout) = ended.recv_timeout(every) {
            let _ = self.checkpoint(spool);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // SPEC 1.5
    #[test]
    fn a_full_disk_is_told_to_free_space_and_any_other_failure_to_stage_how_to_stage() {
        use std::io::ErrorKind::{PermissionDenied, QuotaExceeded, StorageFull};
        let (target, folder) = (Path::new("study.rvr"), Path::new("study.rvr.partial"));
        let told = |kind| unstaged(target, folder, &std::io::Error::from(kind));
        for kind in [StorageFull, QuotaExceeded] {
            let said = told(kind);
            assert!(
                said.starts_with("study.rvr could not be staged in study.rvr.partial: ")
                    && said.ends_with(". Free some space on its disk, then try again."),
                "{said}"
            );
        }
        let said = told(PermissionDenied);
        assert!(
            said.ends_with(
                ". Make its folder writable, or remove study.rvr.partial if it is there."
            ),
            "{said}"
        );
    }

    // SPEC 7.5.7
    #[test]
    fn a_staging_folder_goes_again_once_its_journal_is_closed_only_if_nothing_is_in_it() {
        let dir = std::env::temp_dir().join(format!("rvr-emptied-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("study.rvr");
        let staged = Staged::lock(&target).unwrap();
        let folder = staged.folder.clone();
        drop(staged);
        assert!(!folder.exists());
        // Simulate an empty leftover directory after NFS/AFS releases an unlinked open file.
        std::fs::create_dir(&folder).unwrap();
        drop(Emptied(None));
        assert!(folder.is_dir());
        // If another press has already created a journal inside, do not remove the directory.
        std::fs::write(folder.join(JOURNAL), b"").unwrap();
        drop(Emptied(Some(folder.clone())));
        assert!(folder.join(JOURNAL).is_file());
        std::fs::remove_file(folder.join(JOURNAL)).unwrap();
        drop(Emptied(Some(folder.clone())));
        assert!(!folder.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // SPEC 7.5.7
    #[test]
    fn a_folder_is_known_as_left_only_when_its_journal_names_the_file_moved_in() {
        let dir = std::env::temp_dir().join(format!("rvr-placed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("study.rvr");
        let staged = Staged::lock(&target).unwrap();
        let (spool, journal) = stage(&target, &staged, &json!({"inputs": 1}), None).unwrap();
        let file = staged.folder.join("pressed.rvr");
        std::fs::write(&file, b"pressed").unwrap();
        journal.placing(&file);
        staged.keep.set(true);
        drop((journal, spool, staged));
        // Stopped before rename: not yet obsolete, so `tidy` must leave it alone.
        assert!(left(&folder(&target), &target, None).is_none());
        tidy(&target, None);
        assert!(folder(&target).is_dir());
        std::fs::rename(&file, &target).unwrap();
        assert!(left(&folder(&target), &target, None).is_some());
        tidy(&target, None);
        assert!(!folder(&target).exists());
        // Roll back the `placed` marker if the rename fails so its inode cannot match a later file.
        std::fs::remove_file(&target).unwrap();
        let staged = Staged::lock(&target).unwrap();
        let (spool, journal) = stage(&target, &staged, &json!({"inputs": 1}), None).unwrap();
        std::fs::write(&file, b"pressed").unwrap();
        let at = journal.placing(&file).unwrap();
        journal.unplaced(at);
        std::fs::rename(&file, &target).unwrap();
        staged.keep.set(true);
        drop((journal, spool, staged));
        assert!(left(&folder(&target), &target, None).is_none());
        assert!(unfinished(&folder(&target)).is_some());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // SPEC 7.5.1
    #[cfg(unix)]
    #[test]
    fn a_press_stages_only_in_a_folder_of_its_own_no_wider_open_than_the_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("rvr-staged-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("elsewhere")).unwrap();
        std::fs::write(dir.join("elsewhere/kept.txt"), b"kept").unwrap();
        let target = dir.join("study.rvr");
        std::fs::write(&target, b"").unwrap();
        // Refuse symlinks (to a directory or dangling) and regular files without touching their targets.
        for (link, to) in [
            (true, dir.join("elsewhere")),
            (true, dir.join("nowhere")),
            (false, PathBuf::new()),
        ] {
            if link {
                std::os::unix::fs::symlink(&to, folder(&target)).unwrap();
            } else {
                std::fs::write(folder(&target), b"").unwrap();
            }
            assert!(
                Staged::lock(&target)
                    .is_err_and(|why| why.contains("is a link or a file, not a folder")),
                "{to:?}"
            );
            std::fs::remove_file(folder(&target)).unwrap();
        }
        assert_eq!(
            std::fs::read(dir.join("elsewhere/kept.txt")).unwrap(),
            b"kept"
        );
        // Existing staging directory permissions are narrowed to match `target` on lock.
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::create_dir(folder(&target)).unwrap();
        std::fs::set_permissions(folder(&target), std::fs::Permissions::from_mode(0o755)).unwrap();
        let staged = Staged::lock(&target).unwrap();
        assert_eq!(
            std::fs::metadata(&staged.folder)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        drop(staged);
        // Group/other write bits are always stripped even if `target` is group-writable.
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o664)).unwrap();
        std::fs::create_dir(folder(&target)).unwrap();
        std::fs::set_permissions(folder(&target), std::fs::Permissions::from_mode(0o777)).unwrap();
        let staged = Staged::lock(&target).unwrap();
        assert_eq!(
            std::fs::metadata(&staged.folder)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        drop(staged);
        // Refuse a symlink in the journal file's place without touching its target.
        std::fs::create_dir(folder(&target)).unwrap();
        std::os::unix::fs::symlink(
            dir.join("elsewhere/kept.txt"),
            folder(&target).join(JOURNAL),
        )
        .unwrap();
        assert!(Staged::lock(&target)
            .is_err_and(|why| why.contains("is a link or a folder, not a plain file")));
        assert_eq!(
            std::fs::read(dir.join("elsewhere/kept.txt")).unwrap(),
            b"kept"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // SPEC 7.5.2, 7.5.3, 7.5.5
    #[test]
    fn only_the_lines_a_checkpoint_covers_are_picked_up() {
        let dir = std::env::temp_dir().join(format!("rvr-journal-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("study.rvr");
        let press = json!({"recipe": "abc", "inputs": 3, "toolchain": crate::press::toolchain()});
        let taken = |rows| Taken {
            rows,
            record: json!({"tree": "t", "uuid": null, "entries": 10}),
            entries: 10,
            missing: 0,
            cutflow: vec![rows as u64],
        };
        let staged = Staged::lock(&target).unwrap();
        let (spool, journal) = stage(&target, &staged, &press, None).unwrap();
        journal.finished(&line(2, &taken(4), json!([])));
        assert_eq!(journal.checkpoint(&spool), Ok(1));
        journal.finished(&line(0, &taken(5), json!([])));
        // Active press holds the lock: concurrent lock fails and `under_way` returns true.
        assert!(Staged::lock(&target).is_err_and(|why| why.contains("is under way")));
        assert!(under_way(&staged.folder));
        staged.keep.set(true);
        drop((journal, spool, staged));
        assert!(!under_way(&folder(&target)));
        // Simulate a line truncated by a crash.
        let path = folder(&target).join(JOURNAL);
        write!(
            File::options().append(true).open(&path).unwrap(),
            "{{\"input\": 1, \"rows\""
        )
        .unwrap();
        let Found::Same(done) = read(&folder(&target), &press) else {
            panic!("the same press")
        };
        assert_eq!(done.inputs.keys().collect::<Vec<_>>(), [&2]);
        assert_eq!(super::taken(&done.inputs[&2]).unwrap().rows, 4);
        let other = json!({"recipe": "abd", "inputs": 3, "toolchain": crate::press::toolchain()});
        let Found::Other(why) = read(&folder(&target), &other) else {
            panic!("another press")
        };
        assert_eq!(why, "recipe.toml changed");
        // Resuming truncates past the last checkpoint, clears stale files (preserving symlink
        // targets), and checkpoints new completions within `every`.
        std::fs::write(dir.join("kept.txt"), b"kept").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.join("kept.txt"), folder(&target).join("pressed.rvr"))
            .unwrap();
        let staged = Staged::lock(&target).unwrap();
        let picked = pick_up(&staged, &press, true).unwrap();
        let (spool, journal) = stage(&target, &staged, &press, Some(picked)).unwrap();
        assert!(std::fs::symlink_metadata(staged.folder.join("pressed.rvr")).is_err());
        assert_eq!(std::fs::read(dir.join("kept.txt")).unwrap(), b"kept");
        journal.finished(&line(1, &taken(6), json!([])));
        let (ticking, ended) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| journal.keep_up(&spool, Duration::from_millis(10), ended));
            std::thread::sleep(Duration::from_millis(100));
            drop(ticking);
        });
        let Found::Same(done) = read(&staged.folder, &press) else {
            panic!("the same press")
        };
        assert_eq!(done.inputs.keys().collect::<Vec<_>>(), [&1, &2]);
        assert_eq!(
            unfinished(&staged.folder)
                .map(|(press, done)| (press["inputs"].clone(), done.inputs.len())),
            Some((3.into(), 2))
        );
        // Dropping with `keep == false` removes the staging directory.
        drop((journal, spool, staged));
        assert!(!folder(&target).exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
