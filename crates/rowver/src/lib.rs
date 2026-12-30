//! RowVer in Rust: read, validate, and write `.rvr` files as
//! [the format](https://gitlab.cern.ch/dgrove/rowver/-/blob/v15.1.2/docs/FORMAT.md) specifies them.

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

/// `.rvr` wire format version supported by this crate.
pub const VERSION: u64 = 15;

/// Errors returned while reading, validating, or writing `.rvr` files.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Format or validation failure with explanation and suggested fix.
    #[error("{0}")]
    Invalid(String),
    /// Unattributed I/O error; use [`plain_io`] to format with a file path.
    #[error("{0}")]
    Io(#[from] std::io::Error),
    /// I/O error associated with a specific file path.
    #[error("{}", plain_io(.0, .1))]
    File(std::path::PathBuf, std::io::Error),
    /// Header bytes are not valid JSON.
    #[error("{}", unread(.0, None))]
    Json(#[from] serde_json::Error),
    /// Header JSON parsed, but violated a strict rule of `docs/FORMAT.md` §1.
    #[error("{}", breaks(fact, under.as_deref(), (*line, *column), None))]
    Breaks {
        /// Description and JSON path of the rule violation.
        fact: String,
        /// Top-level header key containing the violation, if any.
        under: Option<String>,
        /// 1-based line number in the header JSON.
        line: usize,
        /// 1-based column number in the header JSON.
        column: usize,
    },
    /// A custom top-level tool key violates format constraints.
    #[error("{fact}: {}", rvr::dropping(None))]
    Tool {
        /// Description of the violation.
        fact: String,
        /// Offending tool key name.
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

/// Format `path` shell-quoted for command suggestions, or `<file>` when absent.
fn in_command(path: Option<&Path>) -> String {
    path.map_or("<file>".into(), |path| shell(&path.display().to_string()))
}

/// Format a JSON parse error on the file header for `path`.
fn unread(error: &serde_json::Error, path: Option<&Path>) -> String {
    let on = in_command(path);
    format!("header is not valid JSON per docs/FORMAT.md §1 ({error}): the file may be corrupt or written by an incompatible tool; re-copy or re-press the study (run `rvr tool {on}` to check if dropping a tool key fixes it)")
}

/// Crate-wide `Result` alias using [`Error`].
pub type Result<T> = std::result::Result<T, Error>;

/// Format `error` against `path` (or its embedded path) in plain language with remediation advice.
pub fn plain(path: impl AsRef<Path>, error: &Error) -> String {
    match error {
        Error::Io(e) => plain_io(path, e),
        e @ Error::File(..) => e.to_string(),
        e => named(path.as_ref(), &words(path.as_ref(), e)),
    }
}

/// Format `error` without a path prefix, substituting `path` into any suggested shell commands.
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

/// Format `error` against `path` in plain language without the trailing remediation suffix.
pub fn plain_what(path: impl AsRef<Path>, error: &Error) -> String {
    match error {
        Error::Io(e) => told(Some(path.as_ref()), e).0,
        Error::File(at, e) => told(Some(at), e).0,
        e => named(path.as_ref(), &e.to_string()),
    }
}

/// Prefix `text` with `path: ` unless it already starts with that path.
fn named(path: &Path, text: &str) -> String {
    let shown = path.display().to_string();
    if text.starts_with(&shown) {
        text.to_owned()
    } else {
        format!("{shown}: {text}")
    }
}

/// Attach `path` context to `error` (wrapping untagged I/O errors in `Error::File` and prefixing messages).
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

/// Wrapper attaching a file path to an `std::io::Error` across `Read`/`Write` trait boundaries.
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

/// Tag `error` with `path` (preserving `ErrorKind`) unless it is already tagged.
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

/// Extract the `(path, inner_error)` from an `io::Error` wrapped by [`tagged`], if present.
fn tagged_with(error: &std::io::Error) -> Option<(&Path, &std::io::Error)> {
    let tag = error.get_ref()?.downcast_ref::<Tagged>()?;
    Some((&tag.path, &tag.error))
}

/// Format an I/O error for `path` (or its embedded tagged path) in plain language with remediation advice.
pub fn plain_io(path: impl AsRef<Path>, error: &std::io::Error) -> String {
    with_fix(told(Some(path.as_ref()), error))
}

/// Format an I/O error without a path prefix (for callers that already include the path).
pub fn plain_it(error: &std::io::Error) -> String {
    with_fix(told(None, error))
}

/// Join a problem summary and an optional non-empty fix suggestion with `": "`.
fn with_fix((what, fix): (String, &str)) -> String {
    match fix {
        "" => what,
        fix => format!("{what}: {fix}"),
    }
}

/// Return the OS error description with any trailing `" (os error N)"` suffix stripped.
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
