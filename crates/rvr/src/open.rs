//! Input file opening for a press: verifies files against `samples.lock` (docs/SPEC.md §7.2.3),
//! handles local and remote byte sources, and exposes ROOT tree branches to expression evaluation.

use crate::held::Held;
use crate::holes::{fault_of, Failed, Fault, Seen};
use crate::samples::remote::{HttpsFile, Storage, Watch, READING};
use crate::samples::resolve::{self, adler32_file_scanned};
use hep_root::{ByteSource, RootFile, Tree};
use rowver::rvr::grouped as count;
use rowver::study::lock::{File, Lock};
use rvr_recipe::{Array, Columns, Constant, Kind, Recipe, Values};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Internal byte counters recorded during a press for `RVR_STATS`.
#[derive(Default)]
pub(crate) struct IoStats {
    pub basket: Arc<AtomicU64>,
    pub wire: Arc<AtomicU64>,
    pub adler32: Arc<AtomicU64>,
    pub fallbacks: Arc<AtomicU64>,
}

/// Resources and counters shared across file opens during a press.
pub(crate) struct Reach<'a> {
    /// Grid-proxy-authenticated remote HTTP storage client, if initialized.
    pub storage: Option<&'a Storage>,
    /// Error explanation if remote storage could not be initialized.
    pub offline: &'a str,
    /// Study directory used to resolve relative local paths in `samples.lock`.
    pub dir: &'a Path,
    /// Shared cancellation watch signaled when a fatal error stops the press.
    pub watch: Arc<Watch>,
    /// When true, compute full-file Adler-32 checksums on local files before reading (used by `press`, not `try`/`branches`).
    pub whole: bool,
    /// Shared counter of total bytes read for progress bars.
    pub read: Arc<AtomicU64>,
    /// Internal byte and fallback counters for `RVR_STATS`.
    pub stats: Arc<IoStats>,
    /// Per-file basket decompression thread budget for `hep-root`.
    pub decompression_threads: usize,
}

/// Basket decompression threads per open file so total threads stay within `workers`.
pub(crate) fn decompression_threads(workers: usize, files: usize) -> usize {
    let active_files = workers.min(files).max(1);
    (workers / active_files).max(1)
}

/// Lazy branch reader over entries `first..last` of one open ROOT tree.
pub(crate) struct Branches<'a, S: ByteSource> {
    file: &'a RootFile<S>,
    tree: &'a Tree,
    first: i64,
    last: i64,
    read: RefCell<HashMap<String, Array>>,
    /// First `hep-root` read error encountered, used to distinguish unreadable files from recipe errors.
    failure: RefCell<Option<hep_root::Error>>,
}

impl<'a, S: ByteSource> Branches<'a, S> {
    /// Creates a branch reader for entries `first..last` of `tree`.
    pub fn over(file: &'a RootFile<S>, tree: &'a Tree, first: i64, last: i64) -> Self {
        let read = RefCell::new(HashMap::new());
        Branches {
            file,
            tree,
            first,
            last,
            read,
            failure: RefCell::new(None),
        }
    }

    /// Records the first `hep-root` error and returns a formatted recipe error for branch `name`.
    fn failed(&self, name: &str, why: String, error: hep_root::Error) -> rvr_recipe::Error {
        self.failure.borrow_mut().get_or_insert(error);
        rvr_recipe::problem(format!("{name}: {why}"))
    }

    /// Takes and returns the first branch read error recorded, if any.
    pub fn failure(&self) -> Option<hep_root::Error> {
        self.failure.take()
    }
}

/// Converts a `hep-root` column kind to its corresponding `.rvr` `Kind`.
pub(crate) fn kind_of(kind: hep_root::columns::Kind) -> Kind {
    Kind::named(resolve::kind_name(kind)).expect("every hep-root kind has a .rvr name")
}

impl<S: ByteSource> Columns for Branches<'_, S> {
    fn has(&self, name: &str) -> bool {
        self.tree.branch(name).is_some()
    }

    fn column(&self, name: &str) -> rvr_recipe::Result<Option<Array>> {
        if let Some(held) = self.read.borrow().get(name) {
            return Ok(Some(held.clone()));
        }
        let Some(branch) = self.tree.branch(name) else {
            return Ok(None);
        };
        let values = match self.file.read_range(branch, self.first, self.last) {
            Ok(values) => values,
            Err(e) => return Err(self.failed(name, e.to_string(), e)),
        };
        let held = Values::from_bytes(kind_of(values.kind), &values.bytes);
        let array = match &values.counts {
            // Count totals that do not match the element count indicate corrupt file bytes, not a recipe bug.
            Some(counts) => Array::object(counts, held)
                .map_err(|e| self.failed(name, e.0.clone(), hep_root::Error::format(0, e.0)))?,
            None => Array::Event(held),
        };
        self.read
            .borrow_mut()
            .insert(name.to_owned(), array.clone());
        Ok(Some(array))
    }
}

/// Returns whether `branch` may be accessed by the recipe directly or via `branch(sample.FIELD)`.
pub(crate) fn mentioned(
    mentions: &BTreeSet<String>,
    sample: &BTreeMap<String, Constant>,
    branch: &str,
) -> bool {
    mentions.contains(branch)
        || sample
            .values()
            .any(|value| matches!(value, Constant::Text(text) if text == branch))
}

/// Returns a `Fault::Changed` error if `bytes` or `adler32` disagrees with the lock entry `file`.
pub(crate) fn changed(
    file: &File,
    bytes: Option<u64>,
    adler32: Option<String>,
) -> Result<(), Failed> {
    match resolve::differs(file, bytes, adler32.as_deref()) {
        None => Ok(()),
        Some(how) => Err(Failed::new(Fault::Changed, format!("{how}. It has changed since samples.lock was written: if the change is wanted, run rvr samples resolve samples.toml and review the new lock."))),
    }
}

/// Verifies one input file against `samples.lock` and opens it from `read_at` (local path or HTTPS URL).
/// On a missing local file, error hints use `(then, command)` for the follow-up action.
pub(crate) fn open(
    reach: &Reach,
    file: &File,
    read_at: &str,
    (then, command): (&str, &str),
) -> Result<RootFile<Held>, Failed> {
    if read_at.contains("://") {
        open_remote(reach, file, read_at)
    } else {
        open_local(reach, file, read_at, (then, command))
    }
}

/// Opens and verifies a local input file.
fn open_local(
    reach: &Reach,
    file: &File,
    read_at: &str,
    (then, command): (&str, &str),
) -> Result<RootFile<Held>, Failed> {
    let at = &file.at;
    // Resolve relative paths from `samples.lock` against the study directory.
    let path = resolve::local(read_at, reach.dir).map_err(|why| Failed::new(Fault::Save, why))?;
    // A missing parent directory suggests an unmounted volume (Save) rather than a deleted file (Gone).
    let folder = path.parent().is_none_or(Path::exists);
    let meta = std::fs::metadata(&path).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound if !folder => Failed::new(Fault::Save, format!(
                "{at} cannot be read: parent directory not found (check mount or path)"
            )),
            std::io::ErrorKind::NotFound => Failed::new(Fault::Gone, format!(
                "{at} no longer exists: put it back and {then} (if it moved, run rvr samples resolve samples.toml again, then {command})."
            )),
            _ => Failed::new(Fault::Save, rowver::plain_io(at, &e)),
        })?;
    // Permission errors or lost mounts abort the press (Save) rather than recording a file hole.
    let unreadable = |e: std::io::Error| Failed::new(Fault::Save, rowver::plain_io(at, &e));
    // Compute the full-file Adler-32 only when the lock records one and `reach.whole` is enabled.
    let adler32 = match file.adler32 {
        Some(_) if reach.whole => {
            let (adler32, scanned) = adler32_file_scanned(&path).map_err(unreadable)?;
            if scanned {
                reach.read.fetch_add(meta.len(), Ordering::Relaxed);
                reach.stats.adler32.fetch_add(meta.len(), Ordering::Relaxed);
            }
            Some(adler32)
        }
        _ => None,
    };
    changed(file, Some(meta.len()), adler32)?;
    let local = hep_root::LocalFile::open(&path).map_err(|e| {
        let why = match &e {
            hep_root::Error::Io(io) => rowver::plain_io(at, io),
            _ => format!("{at}: {e}"),
        };
        Failed::new(fault_of(&e, None), why)
    })?;
    opened(reach, file, Box::new(local), None, None)
}

/// Opens and verifies a remote input file via its WebDAV door HTTPS URL.
fn open_remote(reach: &Reach, file: &File, https: &str) -> Result<RootFile<Held>, Failed> {
    let at = &file.at;
    // Missing storage initialization affects all remote files, so classify as Save rather than a hole.
    let offline = || Failed::new(Fault::Save, format!("{at}: {}", reach.offline));
    let storage = reach.storage.ok_or_else(offline)?;
    // Query remote size/Adler-32 in parallel with opening the ROOT header; check size/digest first
    // so a modified remote file is reported as Changed before any open error.
    std::thread::scope(|scope| {
        let digest = scope.spawn(|| storage.digest_at(at, https));
        let seen = Arc::new(Seen::default());
        let remote = HttpsFile::reading(storage, at, https, file.bytes)
            .map_err(|why| Failed::new(Fault::Unreachable, why))?
            .counting(&reach.stats.wire, &reach.stats.fallbacks);
        let again = Some((READING, reach.watch.clone()));
        let source = Box::new(remote.seeing(&seen));
        let root = opened(reach, file, source, again, Some(seen));
        let (bytes, adler32) = digest.join().map_err(|_| {
            Failed::new(
                Fault::Bug,
                format!("{at}: asking its storage stopped unexpectedly"),
            )
        })??;
        changed(file, bytes, adler32)?;
        root
    })
}

/// Returns the index of `named` in `names` (defaulting to `0` when `named` is `None`).
pub(crate) fn sample_at(names: &[&str], named: Option<&str>, file: &str) -> Result<usize, String> {
    if names.is_empty() {
        return Err(format!(
            "{file} has no samples: add one to samples.toml and resolve again"
        ));
    }
    let Some(name) = named else { return Ok(0) };
    names.iter().position(|s| *s == name).ok_or_else(|| {
        format!(
            "{file} has no sample named {name}; it has {}",
            names.join(", ")
        )
    })
}

/// Returns the index of `named` in `lock` (defaulting to the first sample when `named` is `None`).
pub(crate) fn sample_in(lock: &Lock, named: Option<&str>) -> Result<usize, String> {
    let names: Vec<&str> = lock.samples.iter().map(|s| s.name.as_str()).collect();
    sample_at(&names, named, "samples.lock")
}

/// Opens the first non-empty file of `lock.samples[sample]`, returning the open ROOT file and lock entry.
pub(crate) fn first_readable<'a>(
    lock: &'a Lock,
    sample: usize,
    dir: &Path,
) -> Result<(RootFile<Held>, &'a File), String> {
    let s = &lock.samples[sample];
    let file = s.files.iter().find(|f| f.entries != 0).ok_or_else(|| {
        format!(
            "sample {} has no file with events: try another sample, with --sample NAME",
            s.name
        )
    })?;
    let watch = Arc::new(Watch::default());
    let (storage, offline) = connect(&[file], &watch);
    let reach = Reach {
        storage: storage.as_ref(),
        offline: &offline,
        dir,
        watch,
        whole: false,
        read: Default::default(),
        stats: Default::default(),
        decompression_threads: 1,
    };
    let url = if file.at.contains("://") {
        crate::samples::remote::https(&file.at)?
    } else {
        file.at.clone()
    };
    open(&reach, file, &url, ("run rvr try again", "rvr try"))
        .map(|root| (root, file))
        .map_err(|failed| failed.why)
}

/// Wraps `source` in `Held`, opens it as a `RootFile`, and verifies its ROOT UUID matches `file`.
fn opened(
    reach: &Reach,
    file: &File,
    source: Box<dyn ByteSource>,
    again: Option<(&'static [u64], Arc<Watch>)>,
    seen: Option<Arc<Seen>>,
) -> Result<RootFile<Held>, Failed> {
    let at = &file.at;
    let source = Held {
        shown: source.describe(),
        inner: source,
        held: Mutex::new(Vec::new()),
        again,
        seen: seen.clone(),
        bytes: reach.read.clone(),
        basket: reach.stats.basket.clone(),
    };
    let root = RootFile::open(source).map_err(|e| {
        let why = match &e {
            hep_root::Error::Io(io) => format!("{at} could not be read: {}", rowver::plain_it(io)),
            hep_root::Error::Remote(_) | hep_root::Error::SourceChanged(_) => {
                format!("{at} could not be read: {e}")
            }
            _ => format!("{at} is not a ROOT file this reader can open: {e}"),
        };
        Failed::new(fault_of(&e, seen.as_deref()), why)
    })?;
    root.set_decompression_threads(reach.decompression_threads.max(1));
    let uuid = root.header().uuid_string();
    if file.uuid != uuid {
        return Err(Failed::new(Fault::Changed, format!("{at} is not the file samples.lock recorded: its ROOT UUID was {}, it is now {uuid}. Run rvr samples resolve samples.toml and review the new lock.", file.uuid)));
    }
    Ok(root)
}

/// Formats the failing entry index (or chunk range) relative to `first`.
pub(crate) fn entries(
    error: &rvr_recipe::Error,
    first: u64,
    part: &std::ops::Range<usize>,
) -> String {
    match error.1 {
        Some(row) => format!("entry {}", count(first + row as u64)),
        None if part.end > part.start => {
            rowver::rvr::span(first + part.start as u64, first + part.end as u64)
        }
        None => "no entries".into(),
    }
}

/// Formats a recovery hint for an event read error (nearest branch/define suggestion or damage guidance).
pub(crate) fn hint(error: &rvr_recipe::Error, branches: &[String], recipe: &Recipe) -> String {
    if let Some(name) = error.missing() {
        let defined = recipe.defines.keys().map(String::as_str);
        let mut names: Vec<&str> = branches.iter().map(String::as_str).chain(defined).collect();
        names.sort();
        names.dedup();
        let near = rvr_recipe::meant(name.trim(), names.into_iter());
        return format!(".{near} rvr branches lists every branch the file has.");
    }
    if error.0.contains("decompression failed") || error.0.contains("compression algorithm") {
        ". The file is damaged there: if another copy of it exists, put it in its place, run rvr samples resolve samples.toml, then rvr press --fill.".into()
    } else {
        String::new()
    }
}

/// Initializes remote HTTP storage if any input in `files` is remote; otherwise returns `(None, "")`.
pub(crate) fn connect(files: &[&File], watch: &Arc<Watch>) -> (Option<Storage>, String) {
    if !files.iter().any(|file| file.at.contains("://")) {
        return (None, String::new());
    }
    let proxy = crate::samples::proxy();
    proxy.say();
    let (path, ca) = (proxy.path.as_deref(), proxy.ca.as_deref());
    match Storage::with_watch(path, ca, READING, watch.clone()) {
        Ok(storage) => (Some(storage), String::new()),
        Err(why) => (None, why),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // SPEC 7.2.3
    #[test]
    fn checksums_compare_as_numbers_and_only_when_both_are_known() {
        let file = |adler32: Option<&str>| File {
            at: "f.root".into(),
            bytes: 10,
            adler32: adler32.map(str::to_owned),
            uuid: String::new(),
            entries: 0,
            stop: None,
            take: None,
        };
        assert!(changed(&file(Some("0a1b2c3d")), Some(10), Some("a1b2c3d".into())).is_ok());
        assert!(changed(&file(None), Some(10), Some("0a1b2c3d".into())).is_ok());
        assert!(changed(&file(Some("0a1b2c3d")), Some(10), None).is_ok());
        assert!(changed(&file(Some("0a1b2c3d")), Some(10), Some("0a1b2c3e".into())).is_err());
        assert!(changed(&file(Some("0a1b2c3d")), Some(11), Some("0a1b2c3d".into())).is_err());
        // A remote storage server omitting file size does not mean 0 bytes.
        assert!(changed(&file(Some("0a1b2c3d")), None, Some("0a1b2c3d".into())).is_ok());
    }

    #[test]
    fn decompression_threads_respects_worker_budget() {
        assert_eq!(decompression_threads(1, 1), 1);
        assert_eq!(decompression_threads(1, 100), 1);
        assert_eq!(decompression_threads(8, 100), 1);
        assert_eq!(decompression_threads(8, 1), 8);
        assert_eq!(decompression_threads(8, 2), 4);
        assert_eq!(decompression_threads(8, 3), 2);
        assert_eq!(decompression_threads(8, 0), 8);
    }
}
