//! Failure classification during a press (SPEC §7.3, §7.4): decides whether an unreadable input
//! leaves a hole or aborts the press.

use rowver::parallel::lock;
use std::sync::Mutex;

/// Classification of a failure encountered while reading an input file or entry chunk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// Remote storage continued failing after all retries.
    Unreachable,
    /// Input bytes failed decompression or ROOT format parsing.
    Damaged,
    /// Input file no longer exists.
    Gone,
    /// Input file no longer matches what `samples.lock` recorded.
    Changed,
    /// Remote storage rejected access despite a valid proxy.
    Refused,
    /// Environment or local-storage failure unrelated to the input file; aborts the press without recording a hole.
    Save,
    /// Input data value violates recipe constraints (docs/SPEC.md §2.6); aborts the press while keeping prior progress.
    Data,
    /// Another input already aborted the press.
    Stopped,
    /// Internal `rvr` invariant violation; aborts the press, preserves prior progress, and asks for a bug report.
    Bug,
    /// Required file with zero entries (needed for totals) could not be read; aborts the press while keeping prior progress.
    Needed,
}

impl Fault {
    /// Returns the `.rvr` hole kind string for this fault, or `None` if it aborts the press.
    pub fn kind(self) -> Option<&'static str> {
        Some(match self {
            Fault::Unreachable => "unreachable",
            Fault::Damaged => "damaged",
            Fault::Gone => "gone",
            Fault::Changed => "changed",
            Fault::Refused => "refused",
            Fault::Save | Fault::Data | Fault::Stopped | Fault::Bug | Fault::Needed => return None,
        })
    }

    /// Returns whether subsequent chunks in the same file can still be read (true only for damaged baskets).
    pub fn local(self) -> bool {
        self == Fault::Damaged
    }
}

/// Returns whether a hole of `kind` is transient (storage unavailable or refusing) and worth retrying.
pub fn passing(kind: &str) -> bool {
    matches!(kind, "unreachable" | "refused")
}

/// Classified read failure paired with a human-readable explanation.
#[derive(Clone, Debug)]
pub struct Failed {
    pub fault: Fault,
    pub why: String,
}

impl Failed {
    /// Creates a `Failed` value with the given `fault` kind and explanation.
    pub fn new(fault: Fault, why: impl Into<String>) -> Self {
        Failed {
            fault,
            why: why.into(),
        }
    }
}

/// Tracks the fault kind of the most recent failed remote request for one file.
#[derive(Default)]
pub struct Seen(Mutex<Option<Fault>>);

impl Seen {
    /// Records the fault kind of a failed request.
    pub fn note(&self, fault: Fault) {
        *lock(&self.0) = Some(fault);
    }

    /// Clears the recorded fault after a request succeeds.
    pub fn clear(&self) {
        *lock(&self.0) = None;
    }

    /// Returns the most recent failed request's fault since the last success, if any.
    pub fn last(&self) -> Option<Fault> {
        *lock(&self.0)
    }
}

/// Maps a `hep_root::Error` (and optional remote `seen` fault) to a `Fault` classification.
// Unsupported layouts or missing keys are treated as file damage because preflight agreement and
// lock checks already verified the expected trees and branches; out-of-range entries or unknown
// branches requested later indicate an internal bug in rvr.
pub fn fault_of(error: &hep_root::Error, seen: Option<&Seen>) -> Fault {
    use hep_root::Error as E;
    let remote = seen.and_then(Seen::last);
    match error {
        E::Remote(why) if why.contains(crate::samples::remote::STOPPED) => Fault::Stopped,
        // Remote HTTP 404 surfaces as SourceChanged, so prefer the specific remote fault if recorded.
        E::Remote(_) | E::Io(_) | E::SourceChanged(_) if remote.is_some() => {
            remote.unwrap_or(Fault::Unreachable)
        }
        E::Remote(_) => Fault::Unreachable,
        E::SourceChanged(_) => Fault::Changed,
        // Missing local files are Gone; truncated or corrupt files are Damaged; other I/O errors
        // (permissions, lost mount, FD exhaustion) are environment errors (Save).
        E::Io(e) if e.kind() == std::io::ErrorKind::NotFound => Fault::Gone,
        E::Io(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::InvalidData
            ) =>
        {
            Fault::Damaged
        }
        E::Io(_) => Fault::Save,
        E::Format { .. } | E::Compression { .. } | E::NoBasket { .. } => Fault::Damaged,
        E::Unsupported(_) | E::KeyNotFound(_) => Fault::Damaged,
        E::EntryOutOfRange { .. } | E::BranchNotFound(_) => Fault::Bug,
        // Any error variant rvr should never trigger (or future hep-root variants) is treated as a bug rather than a hole.
        _ => Fault::Bug,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // SPEC 7.3.1, 7.4.2
    #[test]
    fn a_read_failure_is_named_by_what_it_is() {
        let compression = hep_root::Error::Compression {
            algorithm: "zlib".into(),
            message: "bad".into(),
        };
        assert_eq!(fault_of(&compression, None), Fault::Damaged);
        let busy = hep_root::Error::Remote("f.root: its storage answered 503".into());
        assert_eq!(fault_of(&busy, None), Fault::Unreachable);
        let seen = Seen::default();
        seen.note(Fault::Refused);
        assert_eq!(fault_of(&busy, Some(&seen)), Fault::Refused);
        let stopped = hep_root::Error::Remote(crate::samples::remote::STOPPED.into());
        assert_eq!(fault_of(&stopped, Some(&seen)), Fault::Stopped);
        assert_eq!(
            fault_of(&hep_root::Error::Unsupported("TObjArray".into()), None),
            Fault::Damaged
        );
        assert_eq!(
            fault_of(&hep_root::Error::BranchNotFound("x".into()), None),
            Fault::Bug
        );
        assert_eq!(
            fault_of(&hep_root::Error::Interval("x".into()), None),
            Fault::Bug
        );
        seen.note(Fault::Gone);
        let deleted = hep_root::Error::SourceChanged("f.root no longer exists".into());
        assert_eq!(fault_of(&deleted, Some(&seen)), Fault::Gone);
        assert_eq!(fault_of(&deleted, None), Fault::Changed);
    }

    // SPEC 7.3.1, 7.5.4; FORMAT 6.2
    #[test]
    fn every_kind_of_hole_is_one_the_reader_knows() {
        use Fault::*;
        let kinds: Vec<&str> = [
            Unreachable,
            Damaged,
            Gone,
            Changed,
            Refused,
            Save,
            Data,
            Stopped,
            Bug,
            Needed,
        ]
        .iter()
        .filter_map(|fault| fault.kind())
        .collect();
        assert_eq!(kinds, rowver::rvr::HOLE_KINDS);
        // Permanent hole kinds reflect file content or presence rather than transient storage issues.
        let lasting: Vec<&str> = kinds.into_iter().filter(|kind| !passing(kind)).collect();
        assert_eq!(lasting, ["damaged", "gone", "changed"]);
    }
}
