//! Per-sample file resolution for `rvr samples resolve`: expands globs, pins file size, Adler-32,
//! ROOT UUID, and tree entry count, and extracts the branch list from the first file without
//! reading event data. Lock serialization lives in `rowver::study::lock`.

use super::remote::{self, HttpsFile, Storage, STOPPED};
use hep_root::columns::{inventory, Kind, Shape};
use rowver::study::lock::{self, Branch, Branches, File};
use rowver::study::samples::Sample;
pub use rowver::study::{join, matches, split};
use rvr_recipe::meant;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

fn pattern(text: &str) -> bool {
    text.contains(['*', '?'])
}

/// Parse an EOS xattr checksum payload into an 8-digit lowercase hex Adler-32 string.
#[cfg(any(target_os = "linux", test))]
fn parse_xattr_adler32(raw: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(raw).ok()?;
    let text = text.trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
    let digits = match text.get(..7) {
        Some(named) if named.eq_ignore_ascii_case("adler32") => {
            text[7..].strip_prefix([':', '='])?.trim()
        }
        _ => text,
    };
    if digits.is_empty() || digits.len() > 8 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let sum = u32::from_str_radix(digits, 16).ok()?;
    Some(format!("{sum:08x}"))
}

/// Read an extended attribute from `path` on Linux into a small stack buffer.
#[cfg(target_os = "linux")]
fn read_xattr(path: &Path, attr: &[u8]) -> Option<Vec<u8>> {
    use std::ffi::{c_char, c_void, CString};
    use std::os::unix::ffi::OsStrExt;
    extern "C" {
        fn getxattr(
            path: *const c_char,
            name: *const c_char,
            value: *mut c_void,
            size: usize,
        ) -> isize;
    }
    debug_assert!(attr.ends_with(&[0]));
    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut buf = [0u8; 128];
    // SAFETY: `c_path` and `attr` are valid NUL-terminated C strings; `buf` is writable for `buf.len()` bytes.
    let len = unsafe {
        getxattr(
            c_path.as_ptr(),
            attr.as_ptr().cast::<c_char>(),
            buf.as_mut_ptr().cast::<c_void>(),
            buf.len(),
        )
    };
    if len <= 0 || (len as usize) > buf.len() {
        return None;
    }
    Some(buf[..len as usize].to_vec())
}

/// Query an EOS FUSE Adler-32 checksum via Linux extended attributes, if available.
#[cfg(target_os = "linux")]
fn eos_adler32(path: &Path) -> Option<String> {
    for attr in [
        b"user.eos.checksumtype\0".as_slice(),
        b"sys.eos.checksumtype\0".as_slice(),
        b"eos.checksumtype\0".as_slice(),
    ] {
        if let Some(raw) = read_xattr(path, attr) {
            if let Ok(kind) = std::str::from_utf8(&raw) {
                let kind = kind.trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
                if !kind.is_empty() && !kind.eq_ignore_ascii_case("adler32") {
                    return None;
                }
            }
        }
    }
    for attr in [
        b"user.eos.checksum\0".as_slice(),
        b"sys.eos.checksum\0".as_slice(),
        b"eos.checksum\0".as_slice(),
    ] {
        if let Some(raw) = read_xattr(path, attr) {
            if let Some(sum) = parse_xattr_adler32(&raw) {
                return Some(sum);
            }
        }
    }
    None
}

#[cfg(not(target_os = "linux"))]
fn eos_adler32(_path: &Path) -> Option<String> {
    None
}

/// Computes a file's Adler-32 checksum, returning `(hex, scanned)` where `scanned` is `false` when read from EOS xattr.
pub fn adler32_file_scanned(path: &Path) -> std::io::Result<(String, bool)> {
    if let Some(sum) = eos_adler32(path) {
        return Ok((sum, false));
    }
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut buf = vec![0u8; 1 << 20];
    let mut sum = 1;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            return Ok((format!("{sum:08x}"), true));
        }
        sum = adler32(sum, &buf[..n]);
    }
}

/// Computes a file's Adler-32 checksum (via EOS xattr on Linux when available, otherwise streaming read).
pub fn adler32_file(path: &Path) -> std::io::Result<String> {
    adler32_file_scanned(path).map(|(sum, _)| sum)
}

/// Updates an Adler-32 checksum over `data` using 16-lane auto-vectorizable accumulation (`#[inline(never)]` keeps codegen stable).
#[inline(never)]
fn adler32(sum: u32, data: &[u8]) -> u32 {
    const MOD: u64 = 65521;
    let (mut a, mut b) = (u64::from(sum & 0xffff), u64::from(sum >> 16));
    // Process 256 x 16-byte chunks per block so each `ones` lane (<= 255 * 256) fits in u16.
    for block in data.chunks(4096) {
        let (mut ones, mut twos) = ([0u16; 16], [0u32; 16]);
        let words = block.chunks_exact(16);
        let rest = words.remainder();
        for word in words {
            for j in 0..16 {
                ones[j] += u16::from(word[j]);
                twos[j] += u32::from(ones[j]);
            }
        }
        // Byte j of word t (out of n words) contributes to `b` exactly `16 * (n - t) - j` times.
        b += (block.len() - rest.len()) as u64 * a;
        for j in 0..16 {
            a += u64::from(ones[j]);
            b += 16 * u64::from(twos[j]) - j as u64 * u64::from(ones[j]);
        }
        for &byte in rest {
            a += u64::from(byte);
            b += a;
        }
        (a, b) = (a % MOD, b % MOD);
    }
    ((b << 16) | a) as u32
}

/// Returns whether `text` uses home-directory shorthand (`~` or `~/...`; `~user` is treated as relative).
pub fn in_home(text: &str) -> bool {
    text == "~" || text.starts_with("~/")
}

/// Returns `$HOME` if it is set and absolute.
pub fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|home| home.is_absolute())
}

/// Resolves a local path from `samples.toml` or `samples.lock` (expanding `~/`, preserving absolute paths, or joining with `base`).
pub fn local(text: &str, base: &Path) -> Result<PathBuf, String> {
    if !in_home(text) {
        return Ok(base.join(text));
    }
    let rest = text.trim_start_matches('~').trim_start_matches('/');
    match home() {
        Some(home) => Ok(home.join(rest)),
        None => Err(format!("{text}: HOME is not set to a full path, so rvr cannot tell which folder ~ is: set HOME, or name the file by its full path")),
    }
}

/// Returns a human-readable mismatch summary if `bytes` or `adler32` disagrees with `file` in `samples.lock`.
pub fn differs(file: &File, bytes: Option<u64>, adler32: Option<&str>) -> Option<String> {
    let number = |hex: Option<&str>| hex.and_then(|h| u32::from_str_radix(h.trim(), 16).ok());
    let size = bytes.is_some_and(|b| b != file.bytes);
    let sum =
        matches!((number(file.adler32.as_deref()), number(adler32)), (Some(a), Some(b)) if a != b);
    let shown = |b: Option<u64>| b.map_or("? bytes".to_string(), |b| format!("{b} bytes"));
    (size || sum).then(|| {
        format!(
            "{}: it was {}, adler32 {}; it is now {}, adler32 {}",
            file.at,
            shown(Some(file.bytes)),
            file.adler32.as_deref().unwrap_or("?"),
            shown(bytes),
            adler32.unwrap_or("?")
        )
    })
}

/// Converts a `hep-root` column `Kind` into its `.rvr` type tag (e.g. `"f4"`, `"i8"`).
pub fn kind_name(kind: Kind) -> &'static str {
    match kind {
        Kind::Bool => "b1",
        Kind::I8 => "i1",
        Kind::U8 => "u1",
        Kind::I16 => "i2",
        Kind::U16 => "u2",
        Kind::I32 => "i4",
        Kind::U32 => "u4",
        Kind::I64 => "i8",
        Kind::U64 => "u8",
        Kind::F32 => "f4",
        Kind::F64 => "f8",
    }
}

/// Builds the full `Branches` inventory recorded for `tree` in `samples.lock`.
pub fn branch_list(tree: &hep_root::Tree) -> Branches {
    Branches::new(branches_named(tree, |_| true))
}

/// Returns deduplicated `Branch` schemas for branches in `tree` matching `wanted`, in traversal order.
pub fn branches_named(tree: &hep_root::Tree, wanted: impl Fn(&str) -> bool) -> Vec<Branch> {
    let mut seen = std::collections::BTreeSet::new();
    // `inventory(tree)` aligns 1-to-1 with `tree.walk()` in depth-first order.
    inventory(tree)
        .into_iter()
        .zip(tree.walk())
        .filter(|(info, _)| wanted(&info.path) && seen.insert(info.path.clone()))
        .map(|(info, (_, branch))| {
            let of = |shape| match Kind::of(branch) {
                Ok(kind) => Ok((kind, shape)),
                Err(e) => Err(e.to_string()),
            };
            let kind_and_shape = match &info.shape {
                Shape::Scalar => of(lock::Shape::Flat),
                Shape::Fixed(n) => of(lock::Shape::Fixed(*n as u64)),
                Shape::Jagged { .. } => of(lock::Shape::Jagged),
                Shape::JaggedFixed { len, .. } => of(lock::Shape::JaggedFixed(*len as u64)),
                Shape::Vector(kind) => Ok((*kind, lock::Shape::Jagged)),
                Shape::String => Err("string: strings are not read".into()),
                Shape::VectorString => Err("vector of strings: strings are not read".into()),
                Shape::NestedVector { depth, .. } => Err(format!(
                    "nested vector (depth {depth}): nested vectors are not read"
                )),
                Shape::Object { class } => Err(format!("{class}: unsplit objects are not read")),
                Shape::VectorObject { class } => Err(format!(
                    "vector<{class}>: vectors of unsplit objects are not read"
                )),
                Shape::Unreadable { reason } => Err(reason.clone()),
                _ => Err("unsupported ROOT branch layout".into()),
            };
            let (kind, shape, why) = match kind_and_shape {
                Ok((kind, shape)) => (kind_name(kind), shape, None),
                Err(why) => ("none", lock::Shape::Flat, Some(why)),
            };
            Branch {
                name: info.path,
                kind: kind.into(),
                shape,
                why,
            }
        })
        .collect()
}

/// Summarizes up to five missing or mismatched branches between `want` and `have` (empty if all match).
pub fn differ<'a>(
    want: impl Iterator<Item = &'a Branch>,
    have: impl Iterator<Item = &'a Branch>,
) -> String {
    let known = |b: &'a Branch| (b.name.as_str(), (b.kind.as_str(), b.shape));
    let want: BTreeMap<_, _> = want.map(known).collect();
    let have: BTreeMap<_, _> = have.map(known).collect();
    let mut said = Vec::new();
    for (name, b) in &want {
        match have.get(name) {
            None => said.push(format!("{name} missing")),
            Some(h) if h != b => said.push(format!(
                "{name} {} {} here, {} {} in the sample",
                h.0, h.1, b.0, b.1
            )),
            Some(_) => {}
        }
    }
    let more = said.len().saturating_sub(5);
    said.truncate(5);
    if more > 0 {
        said.push(format!("and {more} more"));
    }
    said.join(", ")
}

/// Lock identity extracted from a ROOT file header and one target tree.
struct Identity {
    uuid: String,
    entries: u64,
    list: Option<Branches>,
}

/// Reads a ROOT file's UUID and target `tree` entry count (plus full branch list when `listed` is
/// true; otherwise reads only the start of the TTree record to avoid fetching megabyte branch tables).
fn root_identity<S: hep_root::ByteSource>(
    source: S,
    shown: &str,
    tree: &str,
    listed: bool,
) -> Result<Identity, String> {
    let file = hep_root::RootFile::open(source).map_err(|e| match e {
        // File shorter than its header end offset indicates a truncated copy.
        hep_root::Error::SourceChanged(why) if why.starts_with("header says the file ends at") => {
            format!("{shown} is cut short ({why}), as a copy that did not finish leaves a file: put a whole copy in its place, then run resolve again")
        }
        // Distinguish truncated/corrupt ROOT bytes from transport or general I/O errors (matching `open.rs`).
        hep_root::Error::Io(e) if matches!(e.kind(), std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::InvalidData) => format!("{shown} is not a ROOT file this reader can open: {e}"),
        e @ (hep_root::Error::Remote(_) | hep_root::Error::SourceChanged(_) | hep_root::Error::Io(_)) => format!("{shown} could not be read: {e}"),
        e => format!("{shown} is not a ROOT file this reader can open: {e}"),
    })?;
    file.set_decompression_threads(1);
    let uuid = file.header().uuid_string();
    let found = if listed {
        file.tree_at(tree)
            .map(|t| (t.entries, Some(branch_list(&t))))
    } else {
        file.tree_entries(tree).map(|entries| (entries, None))
    };
    match found {
        Ok((entries, list)) => Ok(Identity {
            uuid,
            entries: entries.max(0) as u64,
            list,
        }),
        Err(hep_root::Error::KeyNotFound(_)) => Err(no_tree(&file, shown, tree)),
        Err(e) => Err(format!("{shown}: its tree {tree:?} could not be read: {e}")),
    }
}

/// Formats an error listing available trees (or flagging an RNTuple) when `tree` is missing from `file`.
fn no_tree<S: hep_root::ByteSource>(
    file: &hep_root::RootFile<S>,
    shown: &str,
    tree: &str,
) -> String {
    let listing = match file.trees_listing() {
        Ok(listing) => listing,
        Err(e) => return format!("{shown} has no tree {tree:?}, and its trees could not be listed ({e}): check that it is a whole ROOT file (a copy that did not finish leaves one cut short), then resolve again"),
    };
    let asked = tree.trim_matches('/');
    if listing.rntuples.iter().any(|path| path == asked) {
        return format!("{shown} holds {tree:?} as an RNTuple, which rvr cannot read (it reads TTrees): write its events as a TTree");
    }
    let trees: Vec<String> = listing.trees.into_iter().map(|t| t.path).collect();
    let trees = if trees.is_empty() {
        "none".into()
    } else {
        trees.join(", ")
    };
    // Report any directories skipped due to `LISTING_DEPTH` / `LISTING_DIRECTORIES` limits (SPEC §6.2.7).
    let (depth, most) = (
        hep_root::file::LISTING_DEPTH,
        hep_root::file::LISTING_DIRECTORIES,
    );
    let left = match listing.unopened {
        0 => String::new(),
        n => {
            let was = if n == 1 { "was" } else { "were" };
            format!(" ({}, past the {depth} folders deep or {most} folders the listing opens, {was} not looked in)", super::some(n, "folder", "folders"))
        }
    };
    format!("{shown} has no tree {tree:?}. Its trees: {trees}{left}.")
}

/// Shared resolution state: study directory, optional remote storage client, cached listings, and stop flag.
pub struct Context {
    pub base: PathBuf,
    pub storage: Option<Storage>,
    /// Error explanation if remote storage could not be initialized.
    pub offline: String,
    /// Memoized sorted file listings for local directories.
    folders: super::Once<PathBuf, Result<Arc<[String]>, String>>,
    /// Cancellation flag stopping further file discovery and remote waits.
    stop: AtomicBool,
    /// When true, compute/fetch full pinning metadata (Adler-32/HEAD); false for lightweight inspection (e.g. `rvr branches`).
    pub pins: bool,
}

impl Context {
    pub fn new(base: PathBuf, proxy: Option<String>, ca: Option<String>) -> Self {
        let storage = Storage::new(proxy.as_deref(), ca.as_deref());
        let offline = storage.as_ref().err().cloned().unwrap_or_default();
        Context {
            base,
            storage: storage.ok(),
            offline,
            folders: Default::default(),
            stop: Default::default(),
            pins: true,
        }
    }

    /// Signals all in-flight and pending resolution operations (including remote waits) to stop.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        if let Some(storage) = &self.storage {
            storage.watch.stop.store(true, Ordering::Release);
        }
    }

    /// Returns `Err(STOPPED)` if cancellation has been requested.
    fn going(&self) -> Result<(), String> {
        if self.stop.load(Ordering::Acquire) {
            Err(STOPPED.into())
        } else {
            Ok(())
        }
    }

    /// Lists regular files (and symlinks to regular files) in `dir`, sorted by name and cached per run.
    pub fn listed(&self, dir: &Path) -> Result<Arc<[String]>, String> {
        self.folders.get(dir.to_path_buf(), || {
            let mut names = Vec::new();
            // Skip unreadable entries and non-regular files.
            for entry in std::fs::read_dir(dir).map_err(|e| e.to_string())?.flatten() {
                // Follow symlinks to include links targeting regular files; avoid extra stat calls on plain entries.
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                if kind.is_file()
                    || (kind.is_symlink()
                        && std::fs::metadata(entry.path()).is_ok_and(|m| m.is_file()))
                {
                    names.push(entry.file_name().to_string_lossy().into_owned());
                }
            }
            names.sort();
            Ok(names.into())
        })
    }

    /// Computes a canonical identity key for deduplicating local paths (following symlinks) or remote URLs (via door + normalized path).
    pub fn which(&self, at: &str) -> PathBuf {
        let lexical = |path: &Path| rowver::study::lexical(path);
        if at.contains("://") {
            return match remote::door(at) {
                Ok((door, path)) => format!("{door}{}", lexical(Path::new(&path)).display()).into(),
                Err(_) => at.into(),
            };
        }
        match local(at, &self.base) {
            Ok(path) => path.canonicalize().unwrap_or_else(|_| lexical(&path)),
            Err(_) => lexical(Path::new(at)),
        }
    }

    fn storage(&self) -> Result<&Storage, String> {
        self.storage.as_ref().ok_or_else(|| self.offline.clone())
    }
}

/// Returns whether filename `found` matches `name` (either glob pattern or exact literal).
fn wanted(name: &str, found: &str) -> bool {
    if pattern(name) {
        matches(name, found)
    } else {
        found == name
    }
}

/// Resolves all files matched by one path, URL, or glob `asked`, invoking `each` for every pinned file
/// (passing the branch list for the first file when `listed` is true).
fn files_of(
    ctx: &Context,
    asked: &str,
    tree: &str,
    listed: bool,
    each: &mut dyn FnMut(File, Option<Branches>) -> Result<(), String>,
) -> Result<(), String> {
    // Abort before listing another directory if cancellation was requested.
    ctx.going()?;
    let (folder, name) = split(asked);
    if pattern(folder) {
        return Err(format!("{asked}: a pattern may only be in the file name, not in a folder. Write one pattern per folder."));
    }
    let mut give = |at: String, bytes: u64, adler32: Option<String>, identity: Identity| {
        let file = File {
            at,
            bytes,
            adler32,
            uuid: identity.uuid,
            entries: identity.entries,
            stop: None,
            take: None,
        };
        each(file, identity.list)
    };
    if asked.contains("://") {
        let storage = ctx.storage()?;
        for (i, entry) in in_storage(storage, asked)?.iter().enumerate() {
            ctx.going()?;
            let at = join(folder, &entry.name);
            let (bytes, adler32) = pinned(ctx, storage, &at, entry.bytes)?;
            let source = HttpsFile::new(storage, &at, bytes)?;
            let identity = root_identity(source, &at, tree, listed && i == 0)?;
            give(at, bytes, adler32, identity)?;
        }
        return Ok(());
    }
    let dir = local(folder, &ctx.base)?;
    let names = ctx
        .listed(&dir)
        .map_err(|e| format!("{asked}: the folder {folder} cannot be read: {e}"))?;
    let found: Vec<&String> = names.iter().filter(|found| wanted(name, found)).collect();
    if found.is_empty() {
        let near = meant(name, names.iter().map(String::as_str));
        let shown = match folder {
            "." => "the study folder",
            folder => folder,
        };
        return Err(format!("{asked} matched no file in {shown}.{near}"));
    }
    for (i, found) in found.into_iter().enumerate() {
        ctx.going()?;
        let path = dir.join(found);
        let meta = std::fs::metadata(&path).map_err(|e| rowver::plain_io(&path, &e))?;
        // Keep directory prefix as written in samples.toml so samples.lock stays relocatable.
        let at = join(folder, found);
        let source = hep_root::LocalFile::open(&path).map_err(|e| format!("{at}: {e}"))?;
        let identity = root_identity(source, &at, tree, listed && i == 0)?;
        let adler32 = if ctx.pins {
            Some(adler32_file(&path).map_err(|e| format!("{at}: {}", rowver::described(&e)))?)
        } else {
            None
        };
        give(at, meta.len(), adler32, identity)?;
    }
    Ok(())
}

/// Expands a remote storage URL or glob pattern against its WebDAV directory listing, requiring at least one match.
fn in_storage(storage: &Storage, asked: &str) -> Result<Vec<remote::Entry>, String> {
    let (folder, name) = split(asked);
    let entries = storage.list(folder)?;
    let found: Vec<_> = entries
        .iter()
        .filter(|e| wanted(name, &e.name))
        .cloned()
        .collect();
    if !found.is_empty() {
        return Ok(found);
    }
    // Check if the pattern only failed due to URL percent-encoding differences so we can suggest the exact server spelling.
    let plain = |n: &str| remote::decoded(n).unwrap_or_else(|| n.to_owned());
    // Decode the pattern too unless doing so would turn `%2A`/`%3F` into glob wildcards.
    let wild = |n: &str| n.matches(['*', '?']).count();
    let decoded = Some(plain(name)).filter(|n| wild(n) == wild(name));
    let alike = |listed: &str| {
        if pattern(name) {
            matches(name, &plain(listed))
                || decoded.as_ref().is_some_and(|n| matches(n, &plain(listed)))
        } else {
            plain(name) == plain(listed)
        }
    };
    if let Some(entry) = entries.iter().find(|e| alike(&e.name)) {
        let (one, write) = if pattern(name) {
            ("one", "the pattern")
        } else {
            ("this one", "it")
        };
        return Err(format!("{asked} matched no file: a name is matched as its storage spells it, with or without %-escapes as in a URL, and it spells {one} {}: write {write} so", entry.name));
    }
    let near = meant(name, entries.iter().map(|e| e.name.as_str()));
    Err(format!(
        "{asked} matched no file ({} files in that folder).{near}",
        entries.len()
    ))
}

/// Resolves the pinned `(bytes, adler32)` of remote file `at` using HEAD (when `ctx.pins` or listing size is 0) and listing size.
fn pinned(
    ctx: &Context,
    storage: &Storage,
    at: &str,
    listed: u64,
) -> Result<(u64, Option<String>), String> {
    // Issue HEAD when pinning checksums/sizes or when the WebDAV listing reported 0 bytes.
    let (said, adler32) = if ctx.pins || listed == 0 {
        storage.digest(at).map_err(|failed| failed.why)?
    } else {
        (None, None)
    };
    // Prefer HEAD size when available (matching press/check), falling back to non-zero listing size.
    match (said, listed) {
        (Some(0), 0) => Err(format!("{at} is empty (0 bytes), so it is no ROOT file: remove it, or name the files so that this one is not among them")),
        (Some(0), listed) => Err(format!("{at}: its storage answers that it holds 0 bytes, but lists it with {listed}, so the lock cannot pin its size: try again later, or ask the storage's admins")),
        (Some(size), _) | (None, size @ 1..) => Ok((size, adler32)),
        (None, 0) => Err(format!("{at}: its storage gives no size for it, so the lock cannot pin it")),
    }
}

/// Constructs an unplanned `lock::Sample` from `sample`, its resolved `files`, and branch inventory `list`.
fn locked(sample: &Sample, files: Vec<File>, list: &Branches) -> Result<lock::Sample, String> {
    let ats: Vec<&str> = files.iter().map(|f| f.at.as_str()).collect();
    let metadata = rowver::study::samples::file_filled(&sample.metadata, &ats)
        .ok_or_else(|| format!("its metadata uses {{file}}, which names a sample's one file, but it has {} files: give each file a sample of its own, or leave {{file}} out", files.len()))?;
    Ok(lock::Sample {
        name: sample.name.clone(),
        label: sample.label.clone(),
        asked: sample.files.clone(),
        tree: sample.tree.clone(),
        branches: list.sha256.clone(),
        events: sample.events,
        events_total: 0,
        events_read: 0,
        metadata,
        files,
    })
}

/// Resolves and pins every file of `sample`, invoking `first` as soon as the first file's branch
/// list is read (stopping early if `ctx.stop()` is called).
pub fn resolve(
    ctx: &Context,
    sample: &Sample,
    first: &dyn Fn(lock::Sample, &Branches),
) -> Result<(lock::Sample, Branches), String> {
    let mut files: Vec<File> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut list: Option<Branches> = None;
    for asked in &sample.files {
        let listed = list.is_none();
        files_of(ctx, asked, &sample.tree, listed, &mut |file, found| {
            if !seen.insert(ctx.which(&file.at)) {
                return Err(format!("{} is reached twice, by two of files or by a pattern and a name: name each file once", file.at));
            }
            if let Some(found) = found {
                first(locked(sample, vec![file.clone()], &found)?, &found);
                list = Some(found);
            }
            files.push(file);
            Ok(())
        })?;
    }
    let list = list.ok_or("it has no files")?;
    let entries: Vec<u64> = files.iter().map(|f| f.entries).collect();
    lock::entries_in_all(&entries, "its")?;
    if list.list.iter().any(|b| b.name.is_empty()) {
        return Err(format!("its tree {} has a branch with no name, which samples.lock cannot record: write the files again with every branch named", sample.tree));
    }
    Ok((locked(sample, files, &list)?.planned(sample.events), list))
}

#[cfg(test)]
mod tests {
    use super::*;

    // SPEC 7.2.3
    #[test]
    fn two_branch_lists_differ_by_name_kind_and_shape() {
        let branch = |name: &str, kind: &str, shape| Branch {
            name: name.into(),
            kind: kind.into(),
            shape,
            why: None,
        };
        let want = Branches::new(vec![
            branch("nJet", "i4", lock::Shape::Flat),
            branch("Jet_pt", "f4", lock::Shape::Jagged),
        ]);
        let have = Branches::new(vec![
            branch("nJet", "u4", lock::Shape::Flat),
            branch("Muon_pt", "f4", lock::Shape::Jagged),
        ]);
        assert_eq!(
            differ(want.list.iter(), have.list.iter()),
            "Jet_pt missing, nJet u4 flat here, i4 flat in the sample"
        );
        assert_eq!(differ(want.list.iter(), want.list.iter()), "");
        let unread = |why: &str| Branch {
            name: "obj".into(),
            kind: "none".into(),
            shape: lock::Shape::Flat,
            why: Some(why.into()),
        };
        assert_eq!(
            differ([unread("old words")].iter(), [unread("new words")].iter()),
            "",
            "why is not compared"
        );
    }

    // SPEC 3.8.1
    #[test]
    fn a_local_path_is_under_home_absolute_or_the_study_s() {
        let home = std::env::var("HOME").unwrap();
        let local = |text| local(text, Path::new("s")).unwrap();
        assert_eq!(local("~"), PathBuf::from(&home));
        assert_eq!(
            (local("~/d/x.root"), local("~//d/x.root")),
            (
                PathBuf::from(&home).join("d/x.root"),
                PathBuf::from(&home).join("d/x.root")
            )
        );
        assert_eq!(
            (local("/d/x.root"), local("d/x.root")),
            (PathBuf::from("/d/x.root"), PathBuf::from("s/d/x.root"))
        );
        assert_eq!(
            (split("/x.root"), split("x.root"), split("~/x.root")),
            (("/", "x.root"), (".", "x.root"), ("~", "x.root"))
        );
    }

    // SPEC 6.2.2, 6.2.3
    #[test]
    fn adler32_of_known_text() {
        let path = std::env::temp_dir().join(format!("rvr-samples-adler-{}", std::process::id()));
        std::fs::write(&path, b"Wikipedia").unwrap();
        assert_eq!(adler32_file(&path).unwrap(), "11e60398");
        assert_eq!(
            adler32_file_scanned(&path).unwrap(),
            ("11e60398".into(), true)
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn xattr_adler32_parser_accepts_only_valid_adler32() {
        assert_eq!(parse_xattr_adler32(b"11e60398"), Some("11e60398".into()));
        assert_eq!(
            parse_xattr_adler32(b"adler32:0a1b2c3d\0"),
            Some("0a1b2c3d".into())
        );
        assert_eq!(
            parse_xattr_adler32(b"ADLER32=a1b2c3d\n"),
            Some("0a1b2c3d".into())
        );
        assert_eq!(
            parse_xattr_adler32(b"d41d8cd98f00b204e9800998ecf8427e"),
            None
        );
        assert_eq!(parse_xattr_adler32(b""), None);
        assert_eq!(parse_xattr_adler32(b"crc32c:11e60398"), None);
        assert_eq!(parse_xattr_adler32(b"not-hex!"), None);
    }

    // SPEC 6.2.2
    #[test]
    fn adler32_lanes_agree_with_the_plain_sum() {
        let plain = |sum: u32, data: &[u8]| {
            let (mut a, mut b) = (sum & 0xffff, sum >> 16);
            for &byte in data {
                a = (a + u32::from(byte)) % 65521;
                b = (b + a) % 65521;
            }
            (b << 16) | a
        };
        let mixed: Vec<u8> = (0..30_011u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect();
        for data in [vec![0xff; 30_011], mixed] {
            for len in [
                0, 1, 15, 16, 17, 4095, 4096, 4097, 5552, 5553, 11_111, 30_011,
            ] {
                assert_eq!(
                    adler32(1, &data[..len]),
                    plain(1, &data[..len]),
                    "{len} bytes"
                );
            }
            // Verify incremental updates across uneven splits and near-overflow initial sums.
            let (head, tail) = data.split_at(7_777);
            assert_eq!(adler32(adler32(1, head), tail), plain(1, &data));
            assert_eq!(adler32(0xfff0_fff0, &data), plain(0xfff0_fff0, &data));
        }
    }
}
