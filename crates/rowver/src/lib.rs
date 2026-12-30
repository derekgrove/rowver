//! RowVer in Rust: read, validate, and write `.rvr` files as
//! [the format](https://gitlab.cern.ch/dgrove/rowver/-/blob/v15.1.1/docs/FORMAT.md) specifies them.

#![warn(missing_docs)]

pub mod change;
pub mod choice;
mod chunks;
mod codec;
mod decimal;
mod json;
mod numeric;
pub mod parallel;
pub mod rvr;
pub mod sign;
pub mod study;
pub mod write;

use std::path::Path;

/// The `.rvr` version this crate reads and writes; it reads no other.
pub const VERSION: u64 = 15;

/// What went wrong reading, checking or writing a file.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A file, or part of one, is not as the format says: why, and what to do.
    #[error("{0}")]
    Invalid(String),
    /// Reading or writing failed; `plain` says it in words.
    #[error("{0}")]
    Io(#[from] std::io::Error),
    /// Reading or writing this file failed, said in words.
    #[error("{}", plain_io(.0, .1))]
    File(std::path::PathBuf, std::io::Error),
    /// A header's JSON does not parse.
    #[error("{}", unread(.0, None))]
    Json(#[from] serde_json::Error),
    /// A header's JSON parses, but breaks a rule of docs/FORMAT.md §1.
    #[error("{}", breaks(fact, under.as_deref(), (*line, *column), None))]
    Breaks {
        /// What breaks the rule, and where in the header.
        fact: String,
        /// The top-level key it lies under.
        under: Option<String>,
        /// The line of the header's text it is on.
        line: usize,
        /// The column of that line.
        column: usize,
    },
    /// A top-level key that is no field of the format breaks the header: why, and the key.
    #[error("{fact}: {}", rvr::dropping(None))]
    Tool {
        /// What breaks the rule.
        fact: String,
        /// The key, which dropping takes out.
        key: String,
    },
}

/// Format a header format-violation message (`docs/FORMAT.md` §1) for `path`.
fn breaks(
    fact: &str,
    under: Option<&str>,
    (line, column): (usize, usize),
    path: Option<&Path>,
) -> String {
    let fix = match under {
        Some(key) if !rvr::TOP.contains(&key) => rvr::dropping(path),
        _ => "re-press the study with rvr so the file conforms to the format".into(),
    };
    format!("header violates docs/FORMAT.md §1: {fact} (line {line}, column {column}); {fix}")
}

/// Quote `word` for a shell if it contains characters a shell interprets.
pub fn shell(word: &str) -> String {
    match !word.is_empty()
        && !word.starts_with('=')
        && word
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.,/:=@+%".contains(&b))
    {
        true => word.to_owned(),
        false => format!("'{}'", word.replace('\'', r"'\''")),
    }
}

/// The file at `path` as a command names it, or `<file>` when none is given.
fn in_command(path: Option<&Path>) -> String {
    path.map_or("<file>".into(), |path| shell(&path.display().to_string()))
}

/// Format a JSON parse error on the file header for `path`.
fn unread(error: &serde_json::Error, path: Option<&Path>) -> String {
    let on = in_command(path);
    format!("header is not valid JSON per docs/FORMAT.md §1 ({error}): the file may be corrupt or written by an incompatible tool; re-copy or re-press the study (run `rvr tool {on}` to check if dropping a tool key fixes it)")
}

/// A value, or the `Error` that stopped it.
pub type Result<T> = std::result::Result<T, Error>;

/// What went wrong with the file at `path` (or the file the failure names), in plain words.
pub fn plain(path: impl AsRef<Path>, error: &Error) -> String {
    match error {
        Error::Io(e) => plain_io(path, e),
        e @ Error::File(..) => e.to_string(),
        e => named(path.as_ref(), &words(path.as_ref(), e)),
    }
}

/// `error` in words, its advice naming `path` where it runs a command on the file.
pub fn words(path: &Path, error: &Error) -> String {
    match error {
        Error::Breaks {
            fact,
            under,
            line,
            column,
        } => breaks(fact, under.as_deref(), (*line, *column), Some(path)),
        Error::Tool { fact, .. } => format!("{fact}: {}", rvr::dropping(Some(path))),
        Error::Json(e) => unread(e, Some(path)),
        e => e.to_string(),
    }
}

/// What went wrong with the file at `path` (or the file the failure names), without what to do.
pub fn plain_what(path: impl AsRef<Path>, error: &Error) -> String {
    match error {
        Error::Io(e) => told(Some(path.as_ref()), e).0,
        Error::File(at, e) => told(Some(at), e).0,
        e => named(path.as_ref(), &e.to_string()),
    }
}

/// `text` with the file's name before it, unless it begins with that name already.
fn named(path: &Path, text: &str) -> String {
    let shown = path.display().to_string();
    match text.starts_with(&shown) {
        true => text.to_owned(),
        false => format!("{shown}: {text}"),
    }
}

/// `error` said of the file at `path`: a failed read or write tagged with it, a refusal naming it.
pub(crate) fn about(path: &Path, error: Error) -> Error {
    match error {
        Error::Io(e) => match tagged_with(&e) {
            Some(_) => Error::Io(e),
            None => Error::File(path.to_path_buf(), e),
        },
        Error::Invalid(why) => Error::Invalid(named(path, &why)),
        e @ (Error::Json(_) | Error::Breaks { .. } | Error::Tool { .. }) => {
            Error::Invalid(named(path, &words(path, &e)))
        }
        e => e,
    }
}

/// A failed read or write of the file at `path`, carried through readers and writers.
#[derive(Debug)]
struct Tagged {
    path: std::path::PathBuf,
    error: std::io::Error,
}

impl std::fmt::Display for Tagged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&plain_io(&self.path, &self.error))
    }
}

impl std::error::Error for Tagged {}

/// `error`, of the same kind, naming the file at `path` it is about.
pub(crate) fn tagged(path: &Path, error: std::io::Error) -> std::io::Error {
    match tagged_with(&error) {
        Some(_) => error,
        None => std::io::Error::new(
            error.kind(),
            Tagged {
                path: path.to_path_buf(),
                error,
            },
        ),
    }
}

/// The file a failed read or write names, and its own failure, when `tagged` named one.
fn tagged_with(error: &std::io::Error) -> Option<(&Path, &std::io::Error)> {
    let tag = error.get_ref()?.downcast_ref::<Tagged>()?;
    Some((&tag.path, &tag.error))
}

/// A failed read or write of the file at `path` (or the file it names), in plain words with what to do.
pub fn plain_io(path: impl AsRef<Path>, error: &std::io::Error) -> String {
    with_fix(told(Some(path.as_ref()), error))
}

/// A failed read or write without a path prefix (for messages that already name the file).
pub fn plain_it(error: &std::io::Error) -> String {
    with_fix(told(None, error))
}

/// What went wrong, then what to do about it, when there is something to do.
fn with_fix((what, fix): (String, &str)) -> String {
    match fix {
        "" => what,
        fix => format!("{what}: {fix}"),
    }
}

/// The operating system's description of a failed read or write, without its error number.
pub fn described(error: &std::io::Error) -> String {
    let text = error.to_string();
    match text.rsplit_once(" (os error ") {
        Some((said, number)) if number.ends_with(')') => said.to_owned(),
        _ => text,
    }
}

/// Format an I/O error on optional `path` into a plain message and actionable suggestion.
fn told(path: Option<&Path>, error: &std::io::Error) -> (String, &'static str) {
    use std::io::ErrorKind::*;
    if let Some((path, error)) = tagged_with(error) {
        return told(Some(path), error);
    }
    let lead = path.map(|p| p.display().to_string());
    let with_space = |rest: &str| match &lead {
        Some(p) => format!("{p} {rest}"),
        None => rest.to_owned(),
    };
    let with_colon = |rest: &str| match &lead {
        Some(p) => format!("{p}: {rest}"),
        None => rest.to_owned(),
    };
    match error.kind() {
        NotFound => (with_space("not found"), "check the path"),
        IsADirectory => (with_space("is a directory, not a file"), "pass a file path"),
        NotADirectory => (
            with_colon("a parent path component is a file, not a directory"),
            "",
        ),
        UnexpectedEof => (
            with_space("ended unexpectedly (truncated or modified while being read)"),
            "reopen or re-copy the file",
        ),
        PermissionDenied => (
            with_colon("permission denied"),
            "check file permissions (ls -l)",
        ),
        AlreadyExists => (
            with_space("already exists"),
            "move it aside or choose another path",
        ),
        StorageFull | QuotaExceeded => (
            with_space("could not be written: disk is full"),
            "free disk space and try again",
        ),
        ReadOnlyFilesystem => (
            with_space("could not be written: filesystem is read-only"),
            "",
        ),
        _ => (
            with_colon(&format!("I/O error ({})", described(error))),
            "check the path and storage, then try again",
        ),
    }
}

impl From<&'static str> for Error {
    /// Describe a failure that has only a message.
    fn from(message: &'static str) -> Self {
        Error::Invalid(message.into())
    }
}

/// Describe a failed artifact validation.
pub(crate) fn invalid(message: impl Into<String>) -> Error {
    Error::Invalid(message.into())
}

/// The README's examples, compiled as tests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
pub struct ReadmeDoctests;
