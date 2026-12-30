//! Recipe language for `rvr press`: TOML defining expressions, cuts, and columns evaluated
//! over columnar batches of events.
//!
//! Expressions are parsed into an AST once (`parse`) and interpreted per event batch
//! (`Scope::evaluate`). Type promotion follows NumPy's rules with the specific differences
//! documented in this crate's README.

mod array;
mod check;
mod document;
mod evaluate;
mod functions;
mod kind;
mod nearest;
mod parse;

pub use array::{Array, Constant, Operator, Store, Values, QUIET_NAN_F4, QUIET_NAN_F8};
pub use document::{
    branch_names, compared, fields_of, given, names, plain, reads, taken, uses, Cut, Recipe, Total,
    ADDED, CHUNK_BOUNDS, CHUNK_ROWS, RESERVED, TABLES,
};
pub use evaluate::{over_runs, per_event, Columns, Picked, Scope, FUNCTIONS};
pub use kind::Kind;
pub use nearest::{meant, nearest, slips, unknown};

/// URL of the recipe language reference listing every function with examples.
pub const REFERENCE: &str =
    "https://gitlab.cern.ch/dgrove/rowver/-/blob/main/crates/rvr-recipe/README.md";
pub use parse::{parse, Expression, DEEPEST};

/// Recipe parse, check, or evaluation error: message, optional failing event index, and category.
#[derive(Clone, Debug, thiserror::Error, PartialEq)]
#[error("{0}")]
pub struct Error(pub String, pub Option<usize>, Cause);

/// Machine-inspectable category attached to an [`Error`].
#[derive(Clone, Debug, PartialEq)]
enum Cause {
    /// Any other parse, type, or runtime error.
    Other,
    /// The batch produced too many pairs and should be split into smaller runs.
    Crowded,
    /// An expression referenced an unknown column name.
    Missing(String),
    /// A `[define]` name collides with a branch name in the input file.
    Clash,
    /// Required top-level recipe tables are missing (possibly alongside other errors).
    Lacking(Vec<&'static str>),
}

/// Result type for recipe parsing and evaluation.
pub type Result<T> = std::result::Result<T, Error>;

/// Create a general recipe or evaluation error.
pub fn problem(message: impl Into<String>) -> Error {
    Error(message.into(), None, Cause::Other)
}

/// Create a data error attributed to a specific event index.
pub fn data(event: usize, message: impl Into<String>) -> Error {
    Error(message.into(), Some(event), Cause::Other)
}

/// Create a `Crowded` error indicating the batch exceeded `RUN_PAIRS`.
pub(crate) fn crowded(message: impl Into<String>) -> Error {
    Error(message.into(), None, Cause::Crowded)
}

/// Create a `Missing` error for an unknown column `name`.
pub(crate) fn missing(name: &str) -> Error {
    Error(
        format!("There is no column named {name}"),
        None,
        Cause::Missing(name.to_owned()),
    )
}

/// Create a `Clash` error when `[define]` name `name` also exists as a branch.
pub(crate) fn clash(name: &str) -> Error {
    Error(format!("{name} is defined in [define] and also appears as a branch name in this file: rename the defined expression so each name is unambiguous"), None, Cause::Clash)
}

/// Run `work` over `first..last` in order, splitting any `Crowded` subrange in half until it succeeds.
pub fn in_runs<T>(
    first: usize,
    last: usize,
    work: &mut dyn FnMut(usize, usize) -> Result<T>,
) -> Result<Vec<T>> {
    let (mut done, mut pending) = (Vec::new(), vec![(first, last)]);
    while let Some((from, to)) = pending.pop() {
        match work(from, to) {
            Err(e) if e.crowded() && to - from > 1 => {
                let middle = from + (to - from) / 2;
                pending.extend([(middle, to), (from, middle)]);
            }
            other => done.push(other?),
        }
    }
    Ok(done)
}

impl Error {
    /// Return true if this error indicates a batch exceeded the pair-count limit.
    pub fn crowded(&self) -> bool {
        self.2 == Cause::Crowded
    }

    /// Return the missing column name if this error is a missing-column error.
    pub fn missing(&self) -> Option<&str> {
        match &self.2 {
            Cause::Missing(name) => Some(name),
            _ => None,
        }
    }

    /// Return true if this error indicates a `[define]` / branch name collision.
    pub fn clash(&self) -> bool {
        self.2 == Cause::Clash
    }

    /// Return the missing required recipe table names, if any.
    pub fn lacking(&self) -> &[&'static str] {
        match &self.2 {
            Cause::Lacking(tables) => tables,
            _ => &[],
        }
    }

    /// Return a copy of this error with its event index replaced by `event`.
    pub fn of_event(self, event: Option<usize>) -> Error {
        Error(self.0, event, self.2)
    }

    /// Shift any attached event index forward by `by` (for subrange evaluation).
    pub fn later(self, by: usize) -> Error {
        Error(self.0, self.1.map(|at| at + by), self.2)
    }

    /// Format multi-line error messages onto a single line separated by `"; "`.
    pub fn line(&self) -> String {
        self.0.replace('\n', "; ")
    }

    /// Prefix the error message with its location (e.g., `"[columns] ht: ..."`).
    pub fn at(self, place: &str) -> Error {
        Error(format!("{place}: {}", self.0), self.1, self.2)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // RECIPE functions-exactly
    #[test]
    fn a_crowded_run_is_worked_on_in_halves_in_order_and_a_mistake_ends_it() {
        // Runs of more than 3 rows are too crowded; every other run gives its rows.
        let mut tried = Vec::new();
        let mut work = |from: usize, to: usize| {
            tried.push((from, to));
            match to - from > 3 {
                true => Err(crowded("too many")),
                false => Ok((from..to).collect::<Vec<_>>()),
            }
        };
        let parts = in_runs(0, 10, &mut work).unwrap();
        assert_eq!(parts.concat(), (0..10).collect::<Vec<_>>());
        assert_eq!(
            tried,
            [(0, 10), (0, 5), (0, 2), (2, 5), (5, 10), (5, 7), (7, 10)]
        );
        // One row that is still crowded, or any other mistake, is said as it is.
        assert!(in_runs(0, 1, &mut |_, _| Err::<(), _>(crowded("too many")))
            .unwrap_err()
            .crowded());
        let mut mistaken = |from: usize, to: usize| match (from, to - from > 4) {
            (_, true) => Err(crowded("too many")),
            (4, _) => Err(data(1, "bad")),
            _ => Ok(()),
        };
        let said = in_runs(0, 8, &mut mistaken).unwrap_err();
        assert_eq!(
            (said.0.as_str(), said.1, said.crowded()),
            ("bad", Some(1), false)
        );
        assert!(!problem("more pairs than one run of events may hold at once").crowded());
    }

    /// No columns at all: every part of a run works or fails alone.
    struct Nothing;

    impl Columns for Nothing {
        fn column(&self, _: &str) -> Result<Option<Array>> {
            Ok(None)
        }

        fn has(&self, _: &str) -> bool {
            false
        }
    }

    // RECIPE functions-exactly
    #[test]
    fn a_failure_over_runs_names_the_rows_of_the_part_it_lies_in() {
        // Too crowded past 4 rows; the part from row 6 fails with no event of its own.
        let mut work = |_: &dyn Columns, from: usize, to: usize| match (to - from > 4, from) {
            (true, _) => Err(crowded("too many")),
            (_, 6) => Err(problem("unreadable")),
            _ => Ok(()),
        };
        let (error, part) = over_runs(&Nothing, 12, &mut work).unwrap_err();
        assert_eq!(
            (error.0.as_str(), error.1, part),
            ("unreadable", None, 6..9)
        );
    }
}
