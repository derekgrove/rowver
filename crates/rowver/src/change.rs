//! Atomic file updates under exclusive locks, with rollback journals or staged replacement (docs/SPEC.md §8.12).
// Appends new columns or rewrites the header in place with a rollback journal, or stages a full
// replacement file when the target cannot be locked or written in place.

use crate::write::{read_at, write_at, Source};
use crate::{invalid, Error, Result};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Magic header for rowver rollback journal files.
const MAGIC: &[u8; 8] = b"\x89RVJ\r\n\x1a\n";

/// Maximum number of pre-tail bytes hashed into a journal to identify its target file.
const NAMED: u64 = 65_536;

/// Error message when a file exceeds `usize::MAX` bytes on a 32-bit platform.
pub(crate) const LONG: &str =
    "the file is longer than this computer can address: read it on a 64-bit computer";

/// Returns a short reason why `kind` prevents opening a file for writing, if applicable.
fn unwritable(kind: ErrorKind) -> Option<&'static str> {
    match kind {
        ErrorKind::PermissionDenied => Some("you may not write it"),
        ErrorKind::ReadOnlyFilesystem => Some("its filesystem is read-only"),
        _ => None,
    }
}

/// Formats a user-facing description and fix hint for an unwritable file error.
pub fn unwritable_said(kind: ErrorKind, path: &Path) -> (&'static str, String) {
    match kind {
        ErrorKind::ReadOnlyFilesystem => (
            "lies on a read-only filesystem",
            "mount it writable".to_owned(),
        ),
        _ => ("is read-only", format!("chmod u+w {}", path.display())),
    }
}

/// Returns the rollback journal path for `path` (`<path>-journal`).
pub fn journal(path: &Path) -> PathBuf {
    crate::write::beside(path, "-journal")
}

/// Resolves symlinks so updates lock and modify the underlying target file.
pub fn resolved(path: &Path) -> PathBuf {
    match std::fs::symlink_metadata(path) {
        Ok(held) if held.file_type().is_symlink() => {
            std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
        }
        _ => path.to_path_buf(),
    }
}

/// Outcome of recovering from an interrupted update journal (docs/SPEC.md §8.12).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Restored {
    /// No journal file existed.
    Nothing,
    /// Valid journal found and the file was rolled back under an exclusive lock.
    PutBack,
    /// Valid journal found and the file was rolled back without a filesystem lock.
    PutBackWithoutLock,
    /// Incomplete or corrupt journal discarded because the update never modified the file.
    LetGo,
    /// The update had already completed; only the leftover journal was removed.
    Finished,
    /// The target file no longer existed, so its orphaned journal was removed.
    NoFile,
}

/// Reverts an interrupted in-place update on `path` if a rollback journal is present.
pub fn restore(path: impl AsRef<Path>) -> Result<Restored> {
    let path = &resolved(path.as_ref());
    if !journal(path).exists() {
        return Ok(Restored::Nothing);
    }
    match std::fs::metadata(path) {
        // Orphaned journal whose target file was deleted; remove it before another file takes the name.
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let_go_journal(path).map(|()| Restored::NoFile)
        }
        _ => Locked::take(path).map(|locked| locked.restored),
    }
}

/// Opens `path` for reading and writing; in debug builds, `RVR_READ_ONLY_DISK` simulates `ReadOnlyFilesystem`.
fn opened_to_write(path: &Path) -> std::io::Result<File> {
    #[cfg(debug_assertions)]
    if let Some(named) = std::env::var_os("RVR_READ_ONLY_DISK") {
        if std::fs::canonicalize(&named)
            .is_ok_and(|named| std::fs::canonicalize(path).is_ok_and(|path| path == named))
        {
            return Err(ErrorKind::ReadOnlyFilesystem.into());
        }
    }
    File::options().read(true).write(true).open(path)
}

/// Removes an orphaned journal file, ignoring `NotFound` if another process removed it first.
fn let_go_journal(path: &Path) -> Result<()> {
    match std::fs::remove_file(journal(path)) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(crate::about(&journal(path), e.into())),
        _ => {
            synced(path);
            Ok(())
        }
    }
}

/// Runs `restore` and discards the `Restored` status.
pub(crate) fn restored(path: &Path) -> Result<()> {
    restore(path).map(drop)
}

/// Probes whether `path` can be written and locked in place, returning any write error and fallback reason.
pub fn probe(path: impl AsRef<Path>) -> (Option<ErrorKind>, Option<String>) {
    let path = path.as_ref();
    if unheld_at(path).is_err() {
        return (None, None);
    }
    let file = match opened_to_write(path) {
        Err(e) => {
            return (
                unwritable(e.kind()).map(|_| e.kind()),
                unwritable(e.kind()).map(str::to_owned),
            )
        }
        Ok(file) => file,
    };
    // Skip probing files already locked by this process.
    let Ok(file) = unheld(file, path) else {
        return (None, None);
    };
    match file.try_lock_shared() {
        Err(std::fs::TryLockError::Error(e)) => (
            None,
            Some(format!(
                "its filesystem gives no lock: {}",
                crate::described(&e)
            )),
        ),
        _ => (None, None),
    }
}

/// Exclusive writer handle for an `.rvr` file (docs/SPEC.md §8.12).
// All reads and writes share this single file descriptor so closing another descriptor of the
// same file cannot drop POSIX locks on filesystems like Linux NFS.
#[derive(Debug)]
pub struct Locked {
    path: PathBuf,
    file: Handle,
    /// Reason the filesystem could not lock the file; triggers staged full-file replacement.
    lockless: Option<String>,
    /// Error kind from opening for write when the file is read-only; triggers staged replacement.
    unwritable: Option<ErrorKind>,
    restored: Restored,
    /// Set once a staged replacement has renamed a new file over `path`, invalidating this handle.
    moved: AtomicBool,
    /// Number of completed or reverted `Change` operations performed under this lock.
    changes: std::sync::atomic::AtomicU64,
    /// Process-local lock registry token (`0` for unregistered test handles).
    token: u64,
}

/// Cached tail snapshot from `Locked::inspect`: `(file_size, tail_start, tail_bytes, (token, changes))`.
pub(crate) type Seen = (u64, u64, Vec<u8>, (u64, u64));

impl Locked {
    /// Acquires an exclusive writer lock on `path` and recovers any interrupted journal.
    pub fn take(path: impl AsRef<Path>) -> Result<Self> {
        let path = resolved(path.as_ref());
        Self::taken(
            &path,
            |write| {
                if write {
                    opened_to_write(&path)
                } else {
                    File::open(&path)
                }
            },
            File::try_lock,
        )
    }

    /// Allocates a registry token and attempts to open, lock, and recover `path`.
    fn taken(
        path: &Path,
        open: impl Fn(bool) -> std::io::Result<File>,
        lock: impl Fn(&File) -> std::result::Result<(), std::fs::TryLockError>,
    ) -> Result<Self> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let token = NEXT.fetch_add(1, Ordering::Relaxed);
        let taken = Self::tried(path, token, open, lock);
        if taken.is_err() {
            let_go(token);
        }
        taken
    }

    /// Opens and locks `path` under `token`, retrying briefly on transient contention or replacement.
    fn tried(
        path: &Path,
        token: u64,
        open: impl Fn(bool) -> std::io::Result<File>,
        lock: impl Fn(&File) -> std::result::Result<(), std::fs::TryLockError>,
    ) -> Result<Self> {
        // Retry briefly if another command holds a short lock or concurrently renames a new file over `path`.
        let mut busy = false;
        for _ in 0..5 {
            // Claim in the process-local registry before and after open because POSIX locks
            // (e.g. Linux NFS) are per-process rather than per-thread.
            if let Ok(there) = std::fs::metadata(path) {
                claim(token, ids(&there), path)?;
            }
            let opened =
                open(true)
                    .map(|file| (file, None))
                    .or_else(|e| match unwritable(e.kind()) {
                        Some(_) => open(false).map(|file| (file, Some(e.kind()))),
                        None => Err(e),
                    });
            let (file, unwritable) = opened.map_err(|e| crate::about(path, e.into()))?;
            let file = claimed(token, file, path)?;
            let lockless = match lock(&file) {
                Ok(()) => None,
                Err(std::fs::TryLockError::WouldBlock) => {
                    busy = true;
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    continue;
                }
                // On Linux NFS, an exclusive lock fails on a read-only descriptor; since the file
                // is already unwritable, updates will stage a replacement regardless.
                Err(std::fs::TryLockError::Error(_)) if unwritable.is_some() => None,
                Err(std::fs::TryLockError::Error(e)) => Some(crate::described(&e)),
            };
            busy = false;
            if identity(&file).ok() == std::fs::metadata(path).ok().map(|m| ids(&m)) {
                let mut locked = Self {
                    path: path.to_path_buf(),
                    file: Handle::new(file),
                    lockless,
                    unwritable,
                    restored: Restored::Nothing,
                    moved: false.into(),
                    changes: 0.into(),
                    token,
                };
                locked.restored = locked.put_back()?;
                return Ok(locked);
            }
        }
        Err(invalid(if busy {
            format!(
                "{} is locked by another process: wait for it to finish, then try again",
                path.display()
            )
        } else {
            format!(
                "{} was replaced concurrently on open, indicating another active writer: wait for it to finish, then try again",
                path.display()
            )
        }))
    }

    /// Returns the reason updates must stage a replacement file instead of editing in place, if any.
    pub fn anew(&self) -> Option<String> {
        match (&self.lockless, self.unwritable) {
            (Some(why), _) => Some(format!("its filesystem gives no lock: {why}")),
            (None, kind) => kind.and_then(unwritable).map(str::to_owned),
        }
    }

    /// Applies any existing rollback journal for this locked file, failing if the file is unwritable.
    fn put_back(&self) -> Result<Restored> {
        let shown = self.path.display();
        let can = || {
            let Some(kind) = self.unwritable else {
                return Ok(());
            };
            let (is, fix) = unwritable_said(kind, &self.path);
            Err(invalid(format!("{shown} has an incomplete update journal and {is}, so it cannot be reverted: {fix}, then retry opening or updating the file.")))
        };
        let restored = put_back(&self.file, &self.path, can, false)?;
        Ok(match (restored, &self.lockless) {
            (Restored::PutBack, Some(_)) => Restored::PutBackWithoutLock,
            (restored, _) => restored,
        })
    }

    /// Returns the I/O error kind if the file could only be opened read-only.
    pub fn unwritable(&self) -> Option<ErrorKind> {
        self.unwritable
    }

    /// Opens a `Reader` sharing this lock's descriptor and returns its header validation result.
    pub fn inspect(&self) -> Result<(crate::rvr::Reader, Result<()>)> {
        let (size, start, tail) = self.tail()?;
        let (mut reader, checked) = crate::rvr::Reader::locked(
            &self.path,
            self.file.clone(),
            &tail[..tail.len() - 12],
            start,
        )?;
        reader.seen = Some((
            size,
            start,
            tail,
            (self.token, self.changes.load(Ordering::Relaxed)),
        ));
        Ok((reader, checked))
    }

    /// Opens a validated `Reader` sharing this lock's descriptor.
    pub fn reader(&self) -> Result<crate::rvr::Reader> {
        let (reader, checked) = self.inspect()?;
        checked.map(|()| reader)
    }

    /// Reads the raw, unchecked JSON header bytes through the locked descriptor.
    pub fn header_text(&self) -> Result<Vec<u8>> {
        self.tail().map(|(_, _, mut tail)| {
            tail.truncate(tail.len().saturating_sub(12));
            tail
        })
    }

    /// Reads up to the first 8 bytes of the file through the locked descriptor.
    pub fn head(&self) -> Result<Vec<u8>> {
        let mut head = vec![0; self.file.metadata()?.len().min(8) as usize];
        read_at(&self.file, &mut head, 0)?;
        Ok(head)
    }

    /// Checks that `self.path` still refers to the same inode as when the lock was acquired.
    pub fn there(&self) -> Result<()> {
        unreplaced(&self.file, &self.path)
    }

    /// Returns the resolved path of the locked file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the journal recovery outcome recorded when this lock was acquired.
    pub fn restored(&self) -> Restored {
        self.restored
    }

    /// Atomically replaces the locked file with `staged`, failing if another process replaced it first.
    pub fn replace(self, staged: &Path) -> Result<()> {
        moved_over(&self.file, staged, &self.path)
    }

    /// Reads the file length, header start offset, and full footer tail (header + length + magic).
    pub(crate) fn tail(&self) -> Result<(u64, u64, Vec<u8>)> {
        if self.moved.load(Ordering::Relaxed) {
            return Err(invalid(format!(
                "{} was written anew and moved over since it was locked: lock it again",
                self.path.display()
            )));
        }
        let size = usize::try_from(self.file.metadata()?.len()).map_err(|_| invalid(LONG))?;
        let start = crate::rvr::frame(&self.file, size)?;
        let mut tail = vec![0; size - start];
        read_at(&self.file, &mut tail, start as u64)?;
        Ok((size as u64, start as u64, tail))
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        let _ = self.file.unlock();
        // Release this handle before unregistering the token so another in-process lock waits for close.
        self.file.close();
        let_go(self.token);
    }
}

/// Process-local lock record: `(token, (dev, ino), owner_thread, deferred_reader_fds)`.
type Held = (u64, (u64, u64), std::thread::ThreadId, Vec<File>);

/// Returns the process-local registry of currently locked files.
fn held() -> std::sync::MutexGuard<'static, Vec<Held>> {
    static HELD: std::sync::Mutex<Vec<Held>> = std::sync::Mutex::new(Vec::new());
    crate::parallel::lock(&HELD)
}

/// Removes `token` from the lock registry and closes any deferred reader descriptors.
fn let_go(token: u64) {
    held().retain(|(held, ..)| *held != token);
}

/// Closes a released file descriptor, deferring closure if this process currently holds a lock
/// on the same inode (preventing POSIX lock release on Linux NFS).
// Executed under the registry mutex so any subsequent lock claim sees the closed state.
pub(crate) fn closed(file: File) {
    let Ok(id) = identity(&file) else {
        return;
    };
    let mut held = held();
    match held.iter_mut().find(|(_, at, ..)| *at == id) {
        Some((.., kept)) => kept.push(file),
        None => drop(file),
    }
}

/// Shared file handle that routes final descriptor closure through `closed`.
#[derive(Debug)]
pub(crate) struct Handle(Option<Arc<File>>);

impl Handle {
    /// Wraps `file` in a shared `Handle`.
    pub(crate) fn new(file: File) -> Self {
        Self(Some(Arc::new(file)))
    }

    /// Drops this handle's reference, deferring descriptor close via `closed` if it was the last.
    fn close(&mut self) {
        if let Some(file) = self.0.take().and_then(Arc::into_inner) {
            closed(file);
        }
    }
}

impl From<Arc<File>> for Handle {
    fn from(file: Arc<File>) -> Self {
        Self(Some(file))
    }
}

impl std::ops::Deref for Handle {
    type Target = Arc<File>;
    fn deref(&self) -> &Arc<File> {
        self.0
            .as_ref()
            .expect("a handle is let go only as it is dropped")
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.close();
    }
}

/// Registers `(dev, ino)` under `token` (or checks availability when `token == 0`), rejecting
/// conflicts with active in-process locks (panicking in debug builds on same-thread re-lock).
fn claim(token: u64, id: (u64, u64), path: &Path) -> Result<()> {
    if cfg!(not(unix)) {
        return Ok(());
    }
    let mut held = held();
    let here = std::thread::current().id();
    if let Some(thread) = held
        .iter()
        .find(|(held, at, ..)| *held != token && *at == id)
        .map(|(_, _, thread, _)| *thread)
    {
        drop(held);
        let shown = path.display();
        if thread != here {
            return Err(invalid(format!("{shown} is already being updated by another thread in this process: wait for that update to finish")));
        }
        let bug = format!("internal error in rowver: {shown} was locked twice by the same thread; please report this issue");
        #[cfg(debug_assertions)]
        panic!("{bug}");
        #[cfg(not(debug_assertions))]
        return Err(invalid(bug));
    }
    if token != 0 {
        match held.iter_mut().find(|(held, ..)| *held == token) {
            Some(entry) => (entry.1, entry.2) = (id, here),
            None => held.push((token, id, here, Vec::new())),
        }
    }
    Ok(())
}

/// Claims a newly opened descriptor under `token`, routing it to `closed` if already locked.
fn claimed(token: u64, file: File, path: &Path) -> Result<File> {
    let id = identity(&file).map_err(|e| crate::about(path, e.into()))?;
    match claim(token, id, path) {
        Ok(()) => Ok(file),
        Err(e) => {
            closed(file);
            Err(e)
        }
    }
}

/// Rejects `path` before opening if another lock in this process already holds its inode.
pub(crate) fn unheld_at(path: &Path) -> Result<()> {
    match std::fs::metadata(path) {
        Ok(there) => claim(0, ids(&there), path),
        Err(_) => Ok(()),
    }
}

/// Verifies a newly opened reader descriptor is not locked by this process (catches rename races).
pub(crate) fn unheld(file: File, path: &Path) -> Result<File> {
    claimed(0, file, path)
}

/// Fails if `path` no longer resolves to the same `(dev, ino)` as `file`.
fn unreplaced(file: &File, path: &Path) -> Result<()> {
    let same = std::fs::metadata(path).ok().map(|m| ids(&m))
        == Some(identity(file).map_err(|e| crate::about(path, e.into()))?);
    if same {
        Ok(())
    } else {
        Err(invalid(format!(
            "{} was replaced by another program while rvr held it: run the command again",
            path.display()
        )))
    }
}

/// Moves `staged` over `path` preserving `old`'s permissions, failing if `path` was already replaced.
fn moved_over(old: &File, staged: &Path, path: &Path) -> Result<()> {
    let failed = |e: std::io::Error| crate::about(path, e.into());
    unreplaced(old, path)?;
    crate::write::moved_over(
        staged,
        path,
        Some(old.metadata().map_err(failed)?.permissions()),
    )
    .map_err(failed)?;
    synced(path);
    Ok(())
}

/// Validates a tool key name and parses its JSON object payload under docs/FORMAT.md §1 and §11.
pub fn tool_data(key: &str, text: &[u8]) -> Result<Value> {
    crate::rvr::tool_key(key)?;
    let value = crate::json::strict_tool(text, key)?;
    if !value.is_object() {
        return Err(invalid(format!("the tool key {key} must be one JSON object (docs/FORMAT.md §11): write its data as one object, {{ … }}")));
    }
    Ok(value)
}

/// Sets tool key `key` to `value` on `locked` and commits the updated header (docs/SPEC.md §8.11).
pub fn set_tool(locked: &Locked, key: &str, value: Value) -> Result<()> {
    let (change, header) = Change::setting(locked, key, value)?;
    change.finish(&header)
}

/// Validates that `header` fits within format limits and passes header checks before writing.
/// Errors under `given` are attributed to the caller's tool input rather than existing file corruption.
fn opens(header: &Value, path: &Path, advice: &str, given: Option<&str>) -> Result<()> {
    let text = serde_json::to_vec(header)?;
    crate::write::length(text.len(), advice).map_err(|e| crate::about(path, e))?;
    let under = |e: &Error| match e {
        Error::Tool { key, .. } => Some(key.clone()),
        Error::Breaks { under, .. } => under.clone(),
        _ => None,
    };
    match crate::rvr::checked_header(&text) {
        Err(e) if given.is_some() && under(&e).as_deref() == given => {
            Err(crate::about(path, crate::rvr::to_write(e)))
        }
        checked => checked.map(drop).map_err(|e| crate::about(path, e)),
    }
}

/// Serializes and validates `header`, appending its 4-byte little-endian length and 8-byte magic.
fn opening(header: &Value, advice: &str) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(header)?;
    let length = crate::write::length(bytes.len(), advice)?;
    crate::rvr::checked_to_write(&bytes)?;
    bytes.reserve_exact(12);
    bytes.extend_from_slice(&length.to_le_bytes());
    bytes.extend_from_slice(crate::rvr::MAGIC);
    Ok(bytes)
}

/// Returns whether `text` passes header validation once `keys` are stripped from the raw JSON.
pub fn opens_without(text: &[u8], keys: &[&str]) -> bool {
    without(text, keys).is_ok_and(|(rest, ..)| crate::rvr::checked_header(&rest).is_ok())
}

/// Returns whether invalid header `text` becomes valid once all tool keys are stripped (docs/FORMAT.md §11).
pub fn shut_by_tools(text: &[u8]) -> bool {
    let names: Vec<String> = crate::rvr::tool_texts(text)
        .map(|keys| keys.into_iter().map(|(name, _)| name).collect())
        .unwrap_or_default();
    !names.is_empty()
        && crate::rvr::checked_header(text).is_err()
        && opens_without(text, &names.iter().map(String::as_str).collect::<Vec<_>>())
}

/// Drops the named tool `keys` from `locked` in a single atomic change, returning each removed value's raw bytes.
pub fn drop_tool(locked: &Locked, keys: &[&str]) -> Result<Vec<Vec<Vec<u8>>>> {
    let change = Change::dropping(locked, keys)?;
    let dropped = change
        .dropped()
        .into_iter()
        .map(|copies| copies.into_iter().map(<[u8]>::to_vec).collect())
        .collect();
    let header = change.header().clone();
    change.finish(&header)?;
    Ok(dropped)
}

/// Byte ranges of removed tool key values (including duplicate occurrences) in the original header.
type Cuts = Vec<Vec<std::ops::Range<usize>>>;

/// Result of `without`: `(blanked_header_bytes, removed_value_ranges, first_key_member_index)`.
type Without = (Vec<u8>, Cuts, usize);

/// Blanks out every top-level member named in `keys` while preserving line/column positions.
/// Operates directly on raw bytes so malformed tool payloads (e.g. lone surrogates or deep nesting) can still be dropped.
fn without<'k>(text: &[u8], keys: &[&'k str]) -> std::result::Result<Without, Option<&'k str>> {
    let members = crate::json::members(text).ok_or(None)?;
    let names: Vec<String> = members
        .iter()
        .map(|m| crate::json::name(&text[m.name.clone()]))
        .collect();
    let mut cuts = Cuts::new();
    for &key in keys {
        let held = members.iter().zip(&names).filter(|(_, name)| *name == key);
        let cut: Vec<_> = held.map(|(member, _)| member.value.clone()).collect();
        if cut.is_empty() {
            return Err(Some(key));
        }
        cuts.push(cut);
    }
    let place = |key: &&str| names.iter().position(|name| name == key);
    let at = keys.first().and_then(place).unwrap_or_default();
    let mut out = text.to_vec();
    // Clear all commas, then restore commas after every retained member except the last.
    let mut commas = Vec::new();
    for (member, name) in members.iter().zip(&names) {
        if let Some(comma) = member.comma {
            out[comma] = b' ';
        }
        if !keys.contains(&name.as_str()) {
            commas.push(member.comma);
            continue;
        }
        for byte in &mut out[member.name.start..member.value.end] {
            if *byte != b'\n' {
                *byte = b' ';
            }
        }
    }
    commas.pop();
    for comma in commas.into_iter().flatten() {
        out[comma] = b',';
    }
    Ok((out, cuts, at))
}

/// Transactional update on a `Locked` file, rolled back automatically if dropped before `finish`.
// In-place updates write a rollback journal before modifying any byte; fallback updates copy into
// a sibling `FILE.anew-PID-N` file and rename it into place on `finish`.
pub struct Change<'a> {
    locked: &'a Locked,
    header: Value,
    /// Original file length, original tail start offset, and original tail bytes.
    size: u64,
    start: u64,
    tail: Vec<u8>,
    /// Byte ranges of dropped tool keys in `tail` (empty for other update types).
    cut: Cuts,
    /// End of array payload relative to byte 8 (docs/FORMAT.md §7); next appended column offset.
    end: u64,
    /// True if the file is an emptied (header-only) `.rvr` whose column spans refer to omitted arrays.
    empty: bool,
    /// Staged replacement path and file handle, populated once a fallback rewrite starts.
    staged: Option<(PathBuf, Arc<File>)>,
    prepared: bool,
    finished: bool,
}

impl<'a> Change<'a> {
    /// Begins an update on `locked` by reading and strictly parsing its current header.
    pub fn begin(locked: &'a Locked) -> Result<Self> {
        Self::begun(locked, |text| Ok((crate::json::strict(text)?, Vec::new())))
    }

    /// Begins a tool-key removal change, stripping `keys` unparsed and checking the remaining header (docs/SPEC.md §8.11).
    pub fn dropping(locked: &'a Locked, keys: &[&str]) -> Result<Self> {
        // Allow dropping any non-reserved key name, including invalid names that prevent opening.
        keys.iter().try_for_each(|key| crate::rvr::not_own(key))?;
        if keys.is_empty() {
            return Err(invalid("no tool key was named to drop: name one or more"));
        }
        let shown = locked.path.display();
        let change = Self::begun(locked, |text| match without(text, keys) {
            Ok((rest, cuts, _)) => Ok((crate::json::strict(&rest)?, cuts)),
            Err(Some(missing)) => Err(invalid(format!(
                "{shown} has no tool key {missing}: rvr tool {} lists its tool keys",
                crate::shell(&shown.to_string())
            ))),
            // Report the underlying header parse error when the header is not a JSON object.
            Err(None) => Err(crate::rvr::checked_header(text)
                .err()
                .unwrap_or_else(|| invalid(format!("{shown}'s header is not one JSON object")))),
        })?;
        opens(&change.header, &locked.path, crate::write::FEWER, None)?;
        Ok(change)
    }

    /// Begins a tool-key update, inserting `value` at `key`'s existing position and validating the result (docs/SPEC.md §8.11).
    pub fn setting(locked: &'a Locked, key: &str, value: Value) -> Result<(Self, Value)> {
        // Reject format-owned keys; other invalid key names are caught by `opens`.
        crate::rvr::not_own(key)?;
        // Strip existing copies unparsed so malformed or duplicate entries for `key` can be replaced.
        let mut place = None;
        let change = Self::begun(locked, |text| match without(text, &[key]) {
            Ok((rest, cuts, at)) => {
                place = Some(at);
                Ok((crate::json::strict(&rest)?, cuts))
            }
            Err(_) => Ok((crate::json::strict(text)?, Vec::new())),
        })?;
        let mut header = change.header.clone();
        match (place, header.as_object_mut()) {
            (Some(at), Some(map)) => {
                map.shift_insert(at, key.to_owned(), value);
            }
            _ => header[key] = value,
        }
        opens(
            &header,
            &locked.path,
            "give the tool key less to hold",
            Some(key),
        )?;
        Ok((change, header))
    }

    /// Begins a change reusing the tail snapshot from `reader` if `locked` has not changed since.
    pub fn of(locked: &'a Locked, reader: &crate::rvr::Reader) -> Result<Self> {
        match &reader.seen {
            Some((size, start, tail, at))
                if *at == (locked.token, locked.changes.load(Ordering::Relaxed))
                    && !locked.moved.load(Ordering::Relaxed) =>
            {
                stop(1);
                Self::from(
                    locked,
                    (*size, *start, tail.clone()),
                    reader.header().clone(),
                    Vec::new(),
                )
            }
            _ => Self::begin(locked),
        }
    }

    /// Reads the tail from `locked`, parses the header using `read`, and initializes a `Change`.
    fn begun(
        locked: &'a Locked,
        read: impl FnOnce(&[u8]) -> Result<(Value, Cuts)>,
    ) -> Result<Self> {
        let path = &locked.path;
        stop(1);
        let (size, start, tail) = locked.tail().map_err(|e| crate::about(path, e))?;
        let (header, cut) = read(&tail[..tail.len() - 12]).map_err(|e| crate::about(path, e))?;
        Self::from(locked, (size, start, tail), header, cut)
    }

    /// Constructs a `Change` from an already-read tail snapshot, parsed header, and dropped key ranges.
    fn from(
        locked: &'a Locked,
        (size, start, tail): (u64, u64, Vec<u8>),
        header: Value,
        cut: Cuts,
    ) -> Result<Self> {
        let end = crate::rvr::placed(&header, start as usize - 8)
            .map_err(|e| crate::about(&locked.path, e))?;
        Ok(Self {
            locked,
            header,
            size,
            start,
            tail,
            cut,
            end: start - 8,
            empty: start == 8 && end > 0,
            staged: None,
            prepared: false,
            finished: false,
        })
    }

    /// Returns the parsed header from when the change began (excluding dropped or replaced tool keys).
    pub fn header(&self) -> &Value {
        &self.header
    }

    /// Returns the raw JSON header bytes from when the change began.
    pub fn text(&self) -> &[u8] {
        &self.tail[..self.tail.len() - 12]
    }

    /// Returns the raw byte slices of every tool-key value removed by `dropping`.
    pub fn dropped(&self) -> Vec<Vec<&[u8]>> {
        self.cut
            .iter()
            .map(|copies| copies.iter().map(|cut| &self.text()[cut.clone()]).collect())
            .collect()
    }

    /// Returns the target file descriptor (the staged replacement if rewriting anew, else the locked file).
    fn file(&self) -> &Arc<File> {
        match &self.staged {
            Some((_, file)) => file,
            None => &self.locked.file,
        }
    }

    /// Compresses and appends `columns` after the existing arrays using `workers` threads, returning their metadata records.
    pub fn pack(&mut self, columns: Vec<(String, Source)>, workers: usize) -> Result<Vec<Value>> {
        let path = &self.locked.path;
        if self.empty {
            return Err(invalid(format!("{} is empty: columns can only be added to a file that holds its arrays (run `rvr refill` to restore them)", path.display())));
        }
        // Without new columns, this update is header-only and journals lazily in `finish`.
        if columns.is_empty() {
            return Ok(Vec::new());
        }
        // Zero-row columns write zero array bytes, so in-place updates stay header-only until `finish`;
        // staged replacements still copy the prefix now.
        let rowless = self.header["data"]["rows"].as_u64() == Some(0);
        if !rowless || self.locked.anew().is_some() {
            self.prepare(u64::MAX, &[])?;
        }
        // Attribute I/O errors to the staged file when rewriting anew, or to `path` when editing in place.
        let written = self
            .staged
            .as_ref()
            .map_or_else(|| path.clone(), |(at, _)| at.clone());
        // Pass `None` when not yet prepared so zero-row packing only validates and measures without writing.
        let into = self.prepared.then(|| self.file().clone());
        let (records, end) = crate::write::added(
            into,
            self.end,
            &self.header["data"],
            columns,
            workers,
            &written,
        )
        .map_err(|e| crate::about(path, e))?;
        if end != self.end && !self.prepared {
            return Err(invalid(format!("{}: internal error in rowver: zero-row columns unexpectedly wrote bytes without a journal, so the file is unchanged; please report this issue", path.display())));
        }
        self.end = end;
        Ok(records)
    }

    /// Computes derived column metadata records under `header` against the arrays written so far.
    pub fn derived(&self, header: &Value, derived: &[(String, String)]) -> Result<Vec<Value>> {
        let before = crate::rvr::items(&self.header["derived"]["columns"]);
        let file = crate::rvr::Reader::laid(
            &self.locked.path,
            self.file().clone(),
            self.end,
            header.clone(),
        )?;
        crate::rvr::derived::records(&file, derived, before)
    }

    /// Writes and syncs the new `header`, then removes the journal or atomically renames the staged file.
    pub fn finish(mut self, header: &Value) -> Result<()> {
        let path = self.locked.path.clone();
        // Reject any header that readers cannot open before touching the file.
        let shown = path.display();
        let bytes = opening(header, crate::write::FEWER).map_err(|e| invalid(format!("{shown} is unchanged: the new header cannot be parsed ({e}), so it was not written")))?;
        // Verify the header's byte spans match the arrays actually written (or preserved for empty files).
        let bug = |why: String| {
            invalid(format!("{}: internal error in rowver: the new header layout disagrees with written arrays ({why}), so the file has been reverted; please report this issue", path.display()))
        };
        let (end, spans) = crate::rvr::spans(header).map_err(|e| bug(e.to_string()))?;
        if self.empty {
            let old_spans = crate::rvr::spans(&self.header)
                .map_err(|e| bug(e.to_string()))?
                .1;
            if spans != old_spans {
                return Err(bug(
                    "an empty file's records lay out the arrays they did".into()
                ));
            }
        } else if end != self.end {
            return Err(bug(format!(
                "its arrays end at byte {end} after byte 8, and those written at {}",
                self.end
            )));
        }
        self.prepare(8 + self.end + bytes.len() as u64, &bytes)?;
        let (file, at) = (self.file(), 8 + self.end);
        let written = write_at(file, &bytes, at)
            .and_then(|()| file.set_len(at + bytes.len() as u64))
            .and_then(|()| file.sync_all());
        written.map_err(|e| crate::about(&path, e.into()))?;
        stop(3);
        match &self.staged {
            Some((at, _)) => {
                moved_over(&self.locked.file, at, &path)?;
                self.locked.moved.store(true, Ordering::Relaxed);
            }
            None => {
                // If the journal cannot be deleted, revert now so a future open won't unexpectedly roll back.
                let journaled = journal(&path);
                // Treat `NotFound` as already removed (e.g. retried NFS unlink).
                std::fs::remove_file(&journaled).or_else(|e| if e.kind() == ErrorKind::NotFound { Ok(()) } else { Err(e) }).map_err(|e| invalid(format!("{} is unchanged: the update succeeded, but its journal {} could not be removed ({}), so the update has been reverted: make the directory writable, then try again", path.display(), journaled.display(), crate::described(&e))))?;
                synced(&path);
            }
        }
        self.finished = true;
        Ok(())
    }

    /// Prepares the update once before the first write: creates either the rollback journal
    /// (`after = u64::MAX` when appending arrays) or a staged copy of the existing file prefix.
    fn prepare(&mut self, after: u64, new: &[u8]) -> Result<()> {
        if self.prepared {
            return Ok(());
        }
        match self.locked.anew() {
            None => self.journal(after, new)?,
            Some(_) => {
                let path = &self.locked.path;
                let (at, mut out) = staged(self.locked, ".anew")?;
                if let Err(e) =
                    crate::write::copied(&self.locked.file, 0, self.start, path, &mut out, &at)
                {
                    let _ = std::fs::remove_file(&at);
                    return Err(e);
                }
                self.staged = Some((at, Arc::new(out)));
            }
        }
        self.prepared = true;
        Ok(())
    }

    /// Writes and fsyncs the rollback journal beside the file before modifying any bytes in place.
    fn journal(&mut self, after: u64, new: &[u8]) -> Result<()> {
        let mut kept = MAGIC.to_vec();
        for number in [self.size, self.start, after] {
            kept.extend(number.to_le_bytes());
        }
        kept.extend(
            named(&self.locked.file, self.start)
                .map_err(|e| crate::about(&self.locked.path, e.into()))?,
        );
        kept.extend(&self.tail);
        kept.extend(new);
        let sum = Sha256::digest(&kept);
        kept.extend(sum);
        let at = journal(&self.locked.path);
        // Report permission errors against an existing journal file rather than the parent folder.
        let there = at.symlink_metadata().is_ok();
        let made = private(
            File::options().write(true).create(true).truncate(true),
            self.locked.file.metadata().ok(),
        )
        .open(&at);
        let ours = made.is_ok();
        let written = made.and_then(|mut out| {
            std::io::Write::write_all(&mut out, &kept).and_then(|()| out.sync_all())
        });
        if let Err(e) = written {
            if ours {
                let _ = std::fs::remove_file(&at);
            }
            return Err(match e.kind() {
                ErrorKind::PermissionDenied if !there => {
                    invalid(shut(&self.locked.path, "the journal of the change"))
                }
                _ => crate::about(&at, e.into()),
            });
        }
        synced(&self.locked.path);
        stop(2);
        Ok(())
    }
}

/// Creates a unique staging file beside `locked` with matching permissions, reporting read-only folder errors clearly.
pub(crate) fn staged(locked: &Locked, suffix: &str) -> Result<(PathBuf, File)> {
    let path = locked.path();
    staging(path, suffix, locked.file.metadata().ok()).map_err(|e| match e.kind() {
        ErrorKind::ReadOnlyFilesystem => invalid(format!("{} cannot be changed: its filesystem is read-only, so neither it nor a new file beside it can be written: copy it to a disk you may write, and change the copy", path.display())),
        ErrorKind::PermissionDenied => invalid(shut(path, "the new file that replaces it")),
        _ => crate::about(path, e.into()),
    })
}

/// Formats an error explaining that `path`'s parent directory is not writable for `what`.
fn shut(path: &Path, what: &str) -> String {
    format!("{} cannot be changed: its folder may not be written, and {what} is written there first: give yourself the right to write it (chmod u+w {}, if it is yours), or copy the file to a folder you may write, and change the copy", path.display(), folder(path).display())
}

impl Drop for Change<'_> {
    fn drop(&mut self) {
        self.locked.changes.fetch_add(1, Ordering::Relaxed);
        if self.prepared && !self.finished {
            let _ = match &self.staged {
                Some((at, _)) => std::fs::remove_file(at).map_err(crate::Error::from),
                None => put_back(&self.locked.file, &self.locked.path, || Ok(()), true).map(drop),
            };
        }
    }
}

/// Restricts file creation mode to be no more permissive than `like` (always readable/writable by owner).
fn private(
    options: &mut std::fs::OpenOptions,
    like: Option<std::fs::Metadata>,
) -> &mut std::fs::OpenOptions {
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(
        options,
        like.map_or(0, |m| {
            std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o666
        }) | 0o600,
    );
    #[cfg(not(unix))]
    let _ = like;
    options
}

/// Monotonic per-process counter for unique staging filenames (`FILE.anew-PID-N`, `FILE.empty-PID-N`).
static STAGED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Creates a new staging file `FILE{suffix}-PID-N` beside `path` using `create_new`, skipping any colliding names.
pub(crate) fn staging(
    path: &Path,
    suffix: &str,
    like: Option<std::fs::Metadata>,
) -> std::io::Result<(PathBuf, File)> {
    loop {
        let at = crate::write::beside(
            path,
            &format!(
                "{suffix}-{}-{}",
                std::process::id(),
                STAGED.fetch_add(1, Ordering::Relaxed)
            ),
        );
        match private(
            File::options().read(true).write(true).create_new(true),
            like.clone(),
        )
        .open(&at)
        {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(crate::tagged(&at, e)),
            Ok(file) => return Ok((at, file)),
        }
    }
}

/// Recovers `path` from its rollback journal if one exists.
/// Discards invalid journals, cleans up journals of completed header-only updates (unless
/// `unfinished` forces rollback for an aborted in-process `Change`), and otherwise restores the old tail.
fn put_back(
    file: &File,
    path: &Path,
    can: impl Fn() -> Result<()>,
    unfinished: bool,
) -> Result<Restored> {
    let journaled = journal(path);
    let kept = match std::fs::read(&journaled) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Restored::Nothing),
        held => held.map_err(|e| crate::about(&journaled, e.into()))?,
    };
    let restored = match parsed(&kept) {
        Some(journaled) => {
            let finished = finished(file, path, &journaled)? && !unfinished;
            if !finished {
                can()?;
                write_at(file, journaled.tail, journaled.start)
                    .and_then(|()| file.set_len(journaled.size))
                    .map_err(|e| crate::about(path, e.into()))?;
            }
            file.sync_all().map_err(|e| crate::about(path, e.into()))?;
            if finished {
                Restored::Finished
            } else {
                Restored::PutBack
            }
        }
        None => Restored::LetGo,
    };
    std::fs::remove_file(&journaled).map_err(|e| crate::about(&journaled, e.into()))?;
    synced(path);
    Ok(restored)
}

/// Checks that `journaled` matches `file` and returns whether a header-only update had already completed.
fn finished(file: &File, path: &Path, journaled: &Journaled) -> Result<bool> {
    let Journaled {
        name,
        size,
        start,
        after,
        tail,
        new,
    } = *journaled;
    let (shown, beside) = (path.display(), journal(path));
    let refused = || {
        invalid(format!("{} is not of this {shown} ({shown} was replaced since a change to it was cut short): remove {} if {shown} is the file you want", beside.display(), beside.display()))
    };
    // Header-only updates keep length within `[min(size, after), max(size, after)]`;
    // array-appending updates keep length >= `start` (with `after == u64::MAX`).
    let shortest = if new.is_some() {
        size.min(after)
    } else {
        start
    };
    let length = file.metadata()?.len();
    if length < shortest || length > size.max(after) || named(file, start)?.as_slice() != name {
        return Err(refused());
    }
    let Some(new) = new else {
        return Ok(false);
    };
    let mut now = vec![0; (length - start) as usize];
    read_at(file, &mut now, start).map_err(|e| crate::about(path, e.into()))?;
    // A torn write leaves each tail byte matching the old tail, the new tail, or a zero-filled extended page.
    let torn = now.iter().enumerate().all(|(at, byte)| {
        tail.get(at) == Some(byte)
            || new.get(at) == Some(byte)
            || (*byte == 0 && start + at as u64 >= shortest)
    });
    if torn {
        Ok(now == new)
    } else {
        Err(refused())
    }
}

/// Parsed contents of a validated rollback journal.
struct Journaled<'a> {
    /// SHA-256 of up to `NAMED` pre-tail bytes identifying the target file.
    name: &'a [u8],
    /// File length before the update and byte offset where the old tail began.
    size: u64,
    start: u64,
    /// Target file length after the update (`u64::MAX` for array-appending updates).
    after: u64,
    /// Original tail bytes, plus new tail bytes for header-only updates.
    tail: &'a [u8],
    new: Option<&'a [u8]>,
}

/// Parses and checksum-verifies raw journal bytes, returning `None` if truncated or corrupt.
fn parsed(kept: &[u8]) -> Option<Journaled<'_>> {
    let n = kept.len().checked_sub(32).filter(|n| *n >= 64)?;
    let (body, sum) = kept.split_at(n);
    if &body[..8] != MAGIC || Sha256::digest(body).as_slice() != sum {
        return None;
    }
    let number = |at: usize| u64::from_le_bytes(body[at..at + 8].try_into().unwrap_or_default());
    let (size, start, after, tails) = (number(8), number(16), number(24), &body[64..]);
    let only_header = after != u64::MAX;
    let old = usize::try_from(size.checked_sub(start)?).ok()?;
    let new = if only_header {
        usize::try_from(after.checked_sub(start)?).ok()?
    } else {
        0
    };
    if tails.len() != old.checked_add(new)? {
        return None;
    }
    let (tail, new) = tails.split_at(old);
    Some(Journaled {
        name: &body[32..64],
        size,
        start,
        after,
        tail,
        new: only_header.then_some(new),
    })
}

/// Hashes up to `NAMED` bytes immediately before `start` to fingerprint the target file across reboots or copies.
fn named(file: &File, start: u64) -> std::io::Result<[u8; 32]> {
    let from = start.saturating_sub(NAMED);
    let mut bytes = vec![0; (start - from) as usize];
    read_at(file, &mut bytes, from)?;
    Ok(Sha256::digest(&bytes).into())
}

/// Returns the `(dev, ino)` identity of an open file descriptor.
fn identity(file: &File) -> std::io::Result<(u64, u64)> {
    file.metadata().map(|m| ids(&m))
}

/// Extracts `(dev, ino)` from file metadata (`(0, 0)` on non-Unix platforms).
pub(crate) fn ids(held: &std::fs::Metadata) -> (u64, u64) {
    #[cfg(unix)]
    return (
        std::os::unix::fs::MetadataExt::dev(held),
        std::os::unix::fs::MetadataExt::ino(held),
    );
    #[cfg(not(unix))]
    {
        let _ = held;
        (0, 0)
    }
}

/// Returns the parent directory of `path`, or `.` when `path` has no parent component.
#[doc(hidden)]
pub fn folder(path: &Path) -> &Path {
    path.parent()
        .filter(|folder| !folder.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

/// Best-effort fsync of `path`'s parent directory to persist rename and unlink operations.
pub(crate) fn synced(path: &Path) {
    let _ = File::open(folder(path)).and_then(|f| f.sync_all());
}

/// Debug-only fault-injection hook: exits with status 99 at `step` when `RVR_STOP_CHANGE` matches (docs/SPEC.md §8.12).
fn stop(step: u8) {
    #[cfg(debug_assertions)]
    if std::env::var("RVR_STOP_CHANGE")
        .ok()
        .and_then(|n| n.parse().ok())
        == Some(step)
    {
        eprintln!("Stopped after step {step} of the change, as RVR_STOP_CHANGE asks.");
        std::process::exit(99);
    }
    let _ = step;
}

#[cfg(test)]
mod tests {
    use super::{Change, Locked, Restored};

    // SPEC 8.12
    #[test]
    #[cfg(unix)]
    fn a_reader_let_go_while_this_program_holds_its_file_locked_keeps_its_descriptor_open_until_the_lock_lets_go(
    ) {
        use std::os::fd::AsRawFd;
        let fixture = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/conformance/rvr/valid/fixture.rvr"
        ))
        .unwrap();
        let path =
            std::env::temp_dir().join(format!("rowver-unit-{}-kept.rvr", std::process::id()));
        std::fs::write(&path, &fixture).unwrap();
        let id = super::ids(&std::fs::metadata(&path).unwrap());
        // The inode the descriptor `fd` names now, as the system says (none once it is closed).
        let names = |fd: i32| {
            std::fs::metadata(format!("/dev/fd/{fd}"))
                .ok()
                .map(|m| std::os::unix::fs::MetadataExt::ino(&m))
        };
        // A reader opened first (a rowver.File in Python), then the file locked, then the reader let go by another thread.
        let reader = crate::rvr::Reader::open(&path).unwrap();
        let locked = Locked::take(&path).unwrap();
        std::thread::spawn(move || drop(reader)).join().unwrap();
        let fd = {
            let held = super::held();
            let (.., kept) = held
                .iter()
                .find(|(token, ..)| *token == locked.token)
                .unwrap();
            assert_eq!(kept.len(), 1, "the reader's descriptor, kept by the lock");
            kept[0].as_raw_fd()
        };
        assert_eq!(names(fd), Some(id.1), "open while the lock is held");
        drop(locked);
        assert_ne!(names(fd), Some(id.1), "closed once the lock let go");
        assert!(super::held().iter().all(|(_, at, ..)| *at != id));
        // A reader let go while no lock holds the file closes its descriptor at once.
        drop(crate::rvr::Reader::open(&path).unwrap());
        assert!(super::held().iter().all(|(_, at, ..)| *at != id));
        std::fs::remove_file(&path).unwrap();
    }

    /// The fixture written at a path of its own, and the lock of a filesystem that gives none.
    fn lockless(name: &str) -> (std::path::PathBuf, Locked) {
        let fixture = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/conformance/rvr/valid/fixture.rvr"
        ))
        .unwrap();
        let path =
            std::env::temp_dir().join(format!("rowver-unit-{}-{name}.rvr", std::process::id()));
        std::fs::write(&path, &fixture).unwrap();
        let file = std::fs::File::options()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        (
            path.clone(),
            Locked {
                path,
                file: super::Handle::new(file),
                lockless: Some("Operation not supported".into()),
                unwritable: None,
                restored: Restored::Nothing,
                moved: false.into(),
                changes: 0.into(),
                token: 0,
            },
        )
    }

    /// Another lock of the file at `path` on a filesystem that gives none, as another program's.
    fn lockless_at(path: &std::path::Path) -> Locked {
        let file = std::fs::File::options()
            .read(true)
            .write(true)
            .open(path)
            .unwrap();
        Locked {
            path: path.to_path_buf(),
            file: super::Handle::new(file),
            lockless: Some("Operation not supported".into()),
            unwritable: None,
            restored: Restored::Nothing,
            moved: false.into(),
            changes: 0.into(),
            token: 0,
        }
    }

    /// The files staged beside the file at `path`: `FILE.anew-…` and `FILE.empty-…`.
    fn staged_beside(path: &std::path::Path) -> Vec<String> {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let mut staged: Vec<String> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| {
                n.starts_with(&format!("{name}.anew-")) || n.starts_with(&format!("{name}.empty-"))
            })
            .collect();
        staged.sort();
        staged
    }

    // SPEC 8.12
    #[test]
    fn two_writers_without_locks_stage_apart_and_the_second_to_move_over_is_refused() {
        let (path, first) = lockless("two-writers");
        let second = lockless_at(&path);
        let (mut one, mut two) = (
            Change::begin(&first).unwrap(),
            Change::begin(&second).unwrap(),
        );
        // Each begun at once, its magic and arrays copied into a new file of its own beside the file.
        one.prepare(u64::MAX, &[]).unwrap();
        two.prepare(u64::MAX, &[]).unwrap();
        assert_eq!(staged_beside(&path).len(), 2, "{:?}", staged_beside(&path));
        let with = |change: &Change, key: &str| {
            let mut header = change.header().clone();
            header[key] = serde_json::json!({});
            header
        };
        let (first_header, second_header) = (with(&one, "one"), with(&two, "two"));
        one.finish(&first_header).unwrap();
        let said = two.finish(&second_header).unwrap_err().to_string();
        assert!(
            said.contains(&format!(
                "{} was replaced by another program while rvr held it: run the command again",
                path.display()
            )),
            "{said}"
        );
        crate::rvr::validate_file(&path).unwrap();
        let header = crate::rvr::Reader::open(&path).unwrap().header().clone();
        assert_eq!(
            (header.get("one").is_some(), header.get("two").is_some()),
            (true, false),
            "the first change in it, not the second"
        );
        assert_eq!(staged_beside(&path), Vec::<String>::new());
        std::fs::remove_file(&path).unwrap();
    }

    // SPEC 8.12
    #[test]
    fn a_staged_file_left_by_a_crash_is_left_as_it_is_and_never_blocks_a_change() {
        let (path, locked) = lockless("left-by-a-crash");
        // Left by a crash of a program whose process ID this one has now, under the next names it would take.
        let next = super::STAGED.load(std::sync::atomic::Ordering::Relaxed);
        let left: Vec<std::path::PathBuf> = [".anew", ".empty"]
            .iter()
            .flat_map(|suffix| (next..next + 3).map(move |n| (suffix, n)))
            .map(|(suffix, n)| {
                crate::write::beside(&path, &format!("{suffix}-{}-{n}", std::process::id()))
            })
            .collect();
        for at in &left {
            std::fs::write(at, b"left by a crash").unwrap();
            std::fs::set_permissions(at, std::os::unix::fs::PermissionsExt::from_mode(0o444))
                .unwrap();
        }
        super::set_tool(&locked, "k", serde_json::json!({})).unwrap();
        drop(locked);
        crate::write::empty(lockless_at(&path)).unwrap();
        assert!(crate::rvr::Reader::open(&path).unwrap().empty());
        assert!(left
            .iter()
            .all(|at| std::fs::read(at).unwrap() == b"left by a crash"));
        assert_eq!(staged_beside(&path).len(), left.len());
        for at in left.iter().chain([&path]) {
            std::fs::remove_file(at).unwrap();
        }
    }

    // SPEC 8.12
    #[test]
    #[cfg(unix)]
    fn descriptors_refused_as_a_file_another_thread_holds_was_opened_are_kept_by_its_lock_and_closed_as_it_lets_go(
    ) {
        let (path, _) = lockless("race-kept");
        let open = || std::fs::read_dir("/dev/fd").unwrap().count();
        let before = open();
        // A thousand refusals in the race (the path looked at, then the file another thread holds
        // opened there), a hundred for each lock taken, so that few descriptors are open at once.
        for _ in 0..10 {
            let (taken, release) = (std::sync::mpsc::channel(), std::sync::mpsc::channel::<()>());
            let holder = {
                let path = path.clone();
                std::thread::spawn(move || {
                    let locked = Locked::take(&path).unwrap();
                    taken.0.send(locked.token).unwrap();
                    release.1.recv().unwrap();
                })
            };
            let token = taken.1.recv().unwrap();
            for _ in 0..100 {
                let file = std::fs::File::open(&path).unwrap();
                assert!(super::unheld(file, &path)
                    .unwrap_err()
                    .to_string()
                    .contains("already being updated by another thread"));
            }
            let kept = super::held()
                .iter()
                .find(|(held, ..)| *held == token)
                .map(|(.., kept)| kept.len());
            assert_eq!(
                kept,
                Some(100),
                "each kept by the lock, open while it is held"
            );
            release.0.send(()).unwrap();
            holder.join().unwrap();
        }
        // Other tests open and close files as this runs: a leak would be a thousand more.
        let after = open();
        assert!(
            after < before + 50,
            "{before} descriptors open before, {after} after"
        );
        std::fs::remove_file(&path).unwrap();
    }

    // SPEC 8.12
    #[test]
    fn a_journal_of_no_file_that_another_command_let_go_first_counts_as_let_go() {
        let path =
            std::env::temp_dir().join(format!("rowver-unit-{}-let-go.rvr", std::process::id()));
        super::let_go_journal(&path).unwrap();
        // One that cannot be removed (a folder there) is told, naming it.
        std::fs::create_dir(super::journal(&path)).unwrap();
        let said = super::let_go_journal(&path).unwrap_err().to_string();
        assert!(
            said.contains(&super::journal(&path).display().to_string()),
            "{said}"
        );
        std::fs::remove_dir(super::journal(&path)).unwrap();
    }

    // SPEC 8.12
    #[test]
    fn a_file_on_a_filesystem_without_locks_is_changed_anew() {
        let (path, locked) = lockless("lockless");
        let was = super::ids(&std::fs::metadata(&path).unwrap());
        assert_eq!(
            locked.anew().as_deref(),
            Some("its filesystem gives no lock: Operation not supported")
        );
        super::set_tool(&locked, "k", serde_json::json!({})).unwrap();
        assert_ne!(
            super::ids(&std::fs::metadata(&path).unwrap()),
            was,
            "a new file, moved over it"
        );
        let header = crate::rvr::Reader::open(&path).unwrap().header().clone();
        assert_eq!(header["k"], serde_json::json!({}));
        std::fs::remove_file(&path).unwrap();
    }

    // SPEC 8.12
    #[test]
    fn a_file_on_a_read_only_filesystem_is_locked_to_be_read_and_changed_anew() {
        let (path, _) = lockless("read-only-disk");
        let before = std::fs::read(&path).unwrap();
        // CVMFS, or a read-only mount: opened to be written, the file is refused as on a read-only disk.
        let open = |write: bool| match write {
            true => Err(std::io::Error::from(std::io::ErrorKind::ReadOnlyFilesystem)),
            false => std::fs::File::open(&path),
        };
        let locked = Locked::taken(&path, open, std::fs::File::try_lock).unwrap();
        assert_eq!(
            (locked.unwritable(), locked.anew().as_deref()),
            (
                Some(std::io::ErrorKind::ReadOnlyFilesystem),
                Some("its filesystem is read-only")
            )
        );
        assert_eq!(locked.reader().unwrap().header()["rowver"], 15);
        drop(locked);
        // A change to it cut short: told how it is put back.
        let held = Locked::take(&path).unwrap();
        let mut change = Change::begin(&held).unwrap();
        change.journal(u64::MAX, &[]).unwrap();
        std::mem::forget(change);
        drop(held);
        let said = Locked::taken(&path, open, std::fs::File::try_lock)
            .unwrap_err()
            .to_string();
        let shown = path.display();
        assert_eq!(said, format!("{shown} has an incomplete update journal and lies on a read-only filesystem, so it cannot be reverted: mount it writable, then retry opening or updating the file."));
        assert!(Locked::take(&path).is_ok());
        assert_eq!(
            (
                std::fs::read(&path).unwrap(),
                super::journal(&path).exists()
            ),
            (before, false)
        );
        std::fs::remove_file(&path).unwrap();
    }

    // SPEC 8.12
    #[test]
    #[cfg(unix)]
    fn a_file_opened_only_to_be_read_whose_lock_fails_is_changed_anew_for_it_may_not_be_written() {
        let (path, _) = lockless("read-only-lock");
        // Linux NFS: an exclusive lock is an fcntl write lock, refused on a descriptor only read.
        let refused = |_: &std::fs::File| {
            Err(std::fs::TryLockError::Error(
                std::io::Error::from_raw_os_error(9),
            ))
        };
        let open = |write: bool| match write {
            true => Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
            false => std::fs::File::open(&path),
        };
        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o444))
            .unwrap();
        assert_eq!(
            super::probe(&path),
            (
                Some(std::io::ErrorKind::PermissionDenied),
                Some("you may not write it".into())
            ),
            "as rvr status tells it, holding no lock"
        );
        let locked = Locked::taken(&path, open, refused).unwrap();
        assert_eq!(
            (locked.unwritable(), locked.anew().as_deref()),
            (
                Some(std::io::ErrorKind::PermissionDenied),
                Some("you may not write it")
            )
        );
        let was = super::ids(&std::fs::metadata(&path).unwrap());
        super::set_tool(&locked, "k", serde_json::json!({})).unwrap();
        assert_ne!(
            super::ids(&std::fs::metadata(&path).unwrap()),
            was,
            "a new file, moved over it"
        );
        // Opened to be written, a lock refused so is the filesystem's: it gives none.
        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o644))
            .unwrap();
        let locked = Locked::taken(
            &path,
            |write| std::fs::File::options().read(true).write(write).open(&path),
            refused,
        )
        .unwrap();
        assert_eq!(
            locked.anew().as_deref(),
            Some("its filesystem gives no lock: Bad file descriptor")
        );
        std::fs::remove_file(&path).unwrap();
    }

    // SPEC 8.12
    #[test]
    fn a_file_held_once_then_replaced_each_time_it_was_opened_is_told_replaced() {
        let (path, _) = lockless("replaced-each-time");
        let (other, _) = lockless("replaced-each-time-other");
        let tries = std::cell::Cell::new(0);
        let held_once = |file: &std::fs::File| match tries.replace(tries.get() + 1) {
            0 => Err(std::fs::TryLockError::WouldBlock),
            _ => file.try_lock(),
        };
        // Each time it is opened, the file at its path is another.
        let open = |_: bool| std::fs::File::open(&other);
        let said = Locked::taken(&path, open, held_once)
            .unwrap_err()
            .to_string();
        assert_eq!(said, format!("{} was replaced concurrently on open, indicating another active writer: wait for it to finish, then try again", path.display()));
        std::fs::remove_file(&path).unwrap();
        std::fs::remove_file(&other).unwrap();
    }

    // SPEC 8.12
    #[test]
    #[cfg(unix)]
    fn a_lock_let_go_takes_only_its_own_entry_among_the_files_held() {
        let (path, other) = lockless("own-entry");
        let id = super::identity(&other.file).unwrap();
        let count = || super::held().iter().filter(|held| held.1 == id).count();
        let locked = Locked::take(&path).unwrap();
        assert_eq!(count(), 1);
        // Another lock of the same file, never among those held (as a test's), let go.
        drop(other);
        assert_eq!(count(), 1, "the file locked is held still");
        drop(locked);
        assert_eq!(count(), 0);
        std::fs::remove_file(&path).unwrap();
    }

    // SPEC 8.12
    #[test]
    fn a_change_cut_short_on_a_filesystem_without_locks_is_put_back_without_one() {
        let (path, _) = lockless("put-back");
        let before = std::fs::read(&path).unwrap();
        // A change cut short where the file could be locked: journaled, then its tail written over.
        let held = Locked::take(&path).unwrap();
        let mut change = Change::begin(&held).unwrap();
        change.journal(u64::MAX, &[]).unwrap();
        std::mem::forget(change);
        drop(held);
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .and_then(|mut f| std::io::Write::write_all(&mut f, b"cut short"))
            .unwrap();
        let file = std::fs::File::options()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let locked = Locked {
            path: path.clone(),
            file: super::Handle::new(file),
            lockless: Some("Operation not supported".into()),
            unwritable: None,
            restored: Restored::Nothing,
            moved: false.into(),
            changes: 0.into(),
            token: 0,
        };
        assert_eq!(locked.put_back().unwrap(), Restored::PutBackWithoutLock);
        assert_eq!(
            (
                std::fs::read(&path).unwrap(),
                super::journal(&path).exists()
            ),
            (before, false)
        );
        std::fs::remove_file(&path).unwrap();
    }
    // SPEC 8.12
    #[test]
    fn a_change_that_wrote_its_new_header_but_did_not_finish_is_put_back() {
        let (path, _) = lockless("unfinished");
        let before = std::fs::read(&path).unwrap();
        let held = Locked::take(&path).unwrap();
        let mut change = Change::begin(&held).unwrap();
        let mut header = change.header().clone();
        header["k"] = serde_json::json!({});
        let (bytes, at) = (
            super::opening(&header, crate::write::FEWER).unwrap(),
            8 + change.end,
        );
        change.prepare(at + bytes.len() as u64, &bytes).unwrap();
        // The new header written whole, as finish writes it, and the sync that would keep it failed.
        super::write_at(change.file(), &bytes, at)
            .and_then(|()| change.file().set_len(at + bytes.len() as u64))
            .unwrap();
        drop(change);
        assert_eq!(
            (
                std::fs::read(&path).unwrap(),
                super::journal(&path).exists()
            ),
            (before, false)
        );
        std::fs::remove_file(&path).unwrap();
    }

    // SPEC 8.12
    #[test]
    #[cfg(target_os = "macos")]
    fn a_change_whose_journal_cannot_go_is_put_back_and_said() {
        let folder =
            std::env::temp_dir().join(format!("rowver-unit-{}-appended", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join("f.rvr");
        std::fs::copy(
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../tests/conformance/rvr/valid/fixture.rvr"
            ),
            &path,
        )
        .unwrap();
        // A folder entries may be added to but not taken from.
        let flag = |on: &str| {
            assert!(std::process::Command::new("chflags")
                .arg(on)
                .arg(&folder)
                .status()
                .unwrap()
                .success())
        };
        let before = std::fs::read(&path).unwrap();
        flag("uappnd");
        // Nothing that may panic until the flag is cleared, or the folder could not be removed.
        let made = Locked::take(&path)
            .and_then(|locked| super::set_tool(&locked, "k", serde_json::json!({})));
        let (left, now) = (super::journal(&path).exists(), std::fs::read(&path));
        flag("nouappnd");
        let said = made.unwrap_err().to_string();
        assert!(
            said.contains("is unchanged: the update succeeded, but its journal")
                && said.contains("so the update has been reverted"),
            "{said}"
        );
        assert!(left, "the journal could not go");
        assert_eq!(now.unwrap(), before);
        assert_eq!(Locked::take(&path).unwrap().restored, Restored::PutBack);
        assert!(!super::journal(&path).exists());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
