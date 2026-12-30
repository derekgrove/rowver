//! Validation of `data.cols` records (docs/FORMAT.md §4): fields, names, types, `by_sample`
//! checksums, and summary statistics.

use super::{checksum, count, exactly, facts, field, list, nonempty, text, MEND};
use crate::numeric::width;
use crate::{invalid, Result};
use serde_json::Value;
use std::collections::HashSet;

/// Returns whether `kind` is a valid scalar type (any format type other than `"jagged"`).
pub(super) fn flat(kind: &str) -> bool {
    kind != "jagged" && width(kind).is_ok()
}

/// Returns `(scalar_kind, is_jagged)` for a column record.
pub(super) fn form(record: &Value) -> (&str, bool) {
    let listed = record["kind"] == "jagged";
    let kind = if listed {
        &record["content"]["kind"]
    } else {
        &record["kind"]
    };
    (kind.as_str().unwrap_or_default(), listed)
}

/// Formats a `(scalar_kind, is_jagged)` pair as `"f4"` or `"jagged of f4"`.
pub(super) fn form_shown((kind, listed): (&str, bool)) -> String {
    if listed {
        format!("jagged of {kind}")
    } else {
        kind.to_owned()
    }
}

/// Formats an invalid-type error for `kind` at `place`.
pub(super) fn unknown_kind(place: &str, kind: &str) -> crate::Error {
    invalid(format!("{place}.kind is {kind:?}, and a kind is one of f8, f4, i8, i4, i2, i1, u8, u4, u2, u1, b1 (or jagged, for a column) (docs/FORMAT.md §4): {MEND}"))
}

/// Validates that `record["by_sample"]` contains one 64-char hex SHA-256 per sample.
pub(super) fn by_sample(record: &Value, place: &str, samples: usize) -> Result<()> {
    let sums = list(record, place, "by_sample")?;
    if sums.len() != samples
        || !sums
            .iter()
            .all(|sum| sum.as_str().is_some_and(|sum| crate::study::hex(sum, 64)))
    {
        return Err(invalid(format!("{place}.by_sample must hold one SHA-256 per sample of data.samples ({samples}), each 64 lowercase hexadecimal characters (docs/FORMAT.md §8): {MEND}")));
    }
    Ok(())
}

/// Validates all `data.cols` records and checks that their names match `made.recipe.columns` in order.
pub(super) fn records(data: &Value, made: &Value) -> Result<()> {
    let samples = list(data, "data", "samples")?.len();
    by_sample(&data["entry"], "data.entry", samples)?;
    let columns = list(data, "data", "cols")?;
    let mut names = HashSet::new();
    for (index, record) in columns.iter().enumerate() {
        let name = nonempty(record, &format!("data.cols[{index}]"), "name")?;
        let place = format!("data.cols[{name:?}]");
        if rvr_recipe::taken(name) {
            return Err(invalid(format!("{place}: column name conflicts with reserved columns {} (docs/FORMAT.md §4): rename the column in the recipe and re-press", rvr_recipe::given())));
        }
        if !names.insert(name) {
            return Err(invalid(format!("{place}: two columns have this name, and each has its own (docs/FORMAT.md §4): {MEND}")));
        }
        record_of(record, &place, &["name"], true, samples)?;
    }
    super::snapshot::columns(made, columns)
}

/// Validates a stored (`stores = true`) or derived (`stores = false`) column record after its leading `head` keys.
pub(super) fn record_of(
    record: &Value,
    place: &str,
    head: &[&str],
    stores: bool,
    samples: usize,
) -> Result<()> {
    let array: &[&str] = if stores {
        &["at", "size", "sha256", "by_sample"]
    } else {
        &["sha256", "by_sample"]
    };
    let fields = |rest: &[&'static str]| head.iter().chain(rest).copied().collect::<Vec<&str>>();
    match text(record, place, "kind")? {
        "jagged" => {
            exactly(record, place, &fields(&["kind", "offsets", "content"]), &[])?;
            let (offsets, content) = (format!("{place}.offsets"), format!("{place}.content"));
            exactly(field(record, place, "offsets")?, &offsets, array, &[])?;
            exactly(
                field(record, place, "content")?,
                &content,
                &[&["kind", "count"][..], array].concat(),
                &[],
            )?;
            let kind = text(&record["content"], &content, "kind")?;
            if !flat(kind) {
                return Err(unknown_kind(&content, kind));
            }
            count(&record["content"], &content, "count")?;
            for (part, place) in [
                (&record["offsets"], &offsets),
                (&record["content"], &content),
            ] {
                checksum(part, place)?;
                by_sample(part, place, samples)?;
            }
        }
        kind if flat(kind) => {
            exactly(
                record,
                place,
                &fields(&[&["kind"][..], array, &["lim", "nice", "vals"]].concat()),
                &["vals"],
            )?;
            checksum(record, place)?;
            by_sample(record, place, samples)?;
            facts::forms(record, kind, place)?;
        }
        kind => return Err(unknown_kind(place, kind)),
    }
    Ok(())
}
