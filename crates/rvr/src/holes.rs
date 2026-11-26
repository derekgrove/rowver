//! What a press does with what it cannot read (SPEC §7.3, §7.4): a hole of one kind, or the end of
//! the press, for a data error or a failure that is not the file's own.

use std::sync::Mutex;

/// Why an input, or a run of its entries, was not read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// Its storage kept failing after every wait.
    Unreachable,
    /// Its bytes do not decompress, or are not ROOT's.
    Damaged,
    /// It is not there any more.
    Gone,
    /// It is not the file the lock names.
    Changed,
    /// Its storage refuses it with a valid proxy.
    Refused,
    /// Not the file's fault, and every later file would fail the same: the press stops, and
    /// makes no hole of it.
    Save,
    /// A value in the data the recipe cannot take (docs/SPEC.md §2.6): the press stops, and keeps
    /// what it read.
    Data,
    /// Another input ended the press.
    Stopped,
    /// A bug in rvr, a broken invariant no recipe, study or storage reaches: the press stops, keeps
    /// what it read, and asks to be reported.
    Bug,
    /// A file the press needs but cannot read, with no entry to make a hole of (one of no entries
    /// read for its totals): the press stops, and keeps what it read.
    Needed,
}

impl Fault {
    /// The kind of hole it leaves, or `None` when it ends the press.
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

    /// Whether the entries after it in the same file can still be read (only after a damaged basket).
    pub fn local(self) -> bool {
        self == Fault::Damaged
    }
}

/// Whether a hole of `kind` may pass (a storage busy, down or refusing), so is read again.
pub fn passing(kind: &str) -> bool {
    matches!(kind, "unreachable" | "refused")
}

/// A failure to read, what it is and why, in words for a person.
#[derive(Clone, Debug)]
pub struct Failed {
    pub fault: Fault,
    pub why: String,
}

impl Failed {
    /// A failure of this kind, and why.
    pub fn new(fault: Fault, why: impl Into<String>) -> Self {
        Failed {
            fault,
            why: why.into(),
        }
    }
}

/// What the last request to a remote file that failed means for the file.
#[derive(Default)]
pub struct Seen(Mutex<Option<Fault>>);

impl Seen {
    /// Note a failed request.
    pub fn note(&self, fault: Fault) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(fault);
    }

    /// A request succeeded: what failed before it says nothing of what fails next.
    pub fn clear(&self) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// The last failed request's fault, if one failed since the last that succeeded.
    pub fn last(&self) -> Option<Fault> {
        *self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// What a hep-root error reading a file means for it (for a remote file, as `seen` says).
// A layout hep-root cannot read, or an object a file lacks, is the file's: the agreement check and
// the check against the lock found every branch and tree it should have. An entry or a branch
// asked for outside what those checks found is a bug in rvr.
pub fn fault_of(error: &hep_root::Error, seen: Option<&Seen>) -> Fault {
    use hep_root::Error as E;
    let remote = seen.and_then(Seen::last);
    match error {
        E::Remote(why) if why.contains(crate::samples::remote::STOPPED) => Fault::Stopped,
        // A remote file answers 404 as a changed source; its request said it is gone.
        E::Remote(_) | E::Io(_) | E::SourceChanged(_) if remote.is_some() => {
            remote.unwrap_or(Fault::Unreachable)
        }
        E::Remote(_) => Fault::Unreachable,
        E::SourceChanged(_) => Fault::Changed,
        // A local file not there is gone, one cut short is damaged; one that cannot be read (no
        // rights, a mount gone, too many open files) is not the file's fault.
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
        // An error of a kind rvr asks for nothing that gives it (an efficiency's interval), or one
        // hep-root names later: not known to be the file's, so no hole is made of it.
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
        // Only what is about the file's bytes or place lasts.
        let lasting: Vec<&str> = kinds.into_iter().filter(|kind| !passing(kind)).collect();
        assert_eq!(lasting, ["damaged", "gone", "changed"]);
    }
}
