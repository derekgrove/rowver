//! Per-chunk evaluation during a press: applies cuts and totals, gathers stored columns for
//! spooling, and trial-evaluates derived columns over kept events (docs/SPEC.md §4.2-§4.6).

use crate::holes::{Failed, Fault};
use rowver::write;
use rowver::write::NumericBuffer;
use rvr_recipe::{Array, Columns, Constant, Kind, Recipe, Scope, Values};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::Arc;

/// Buffered values for one stored column across a file's kept events.
pub(crate) struct Gathered {
    /// Column name.
    pub(crate) name: String,
    /// Column element type determined by the plan.
    pub(crate) kind: Kind,
    /// Accumulated little-endian element bytes.
    pub(crate) bytes: Vec<u8>,
    /// Per-event element counts for list (jagged) columns.
    pub(crate) counts: Option<Vec<usize>>,
}

impl Gathered {
    /// Creates an empty column buffer of type `kind`, storing per-event counts when `listed` is true.
    pub(crate) fn new(name: &str, (kind, listed): (Kind, bool)) -> Self {
        Gathered {
            name: name.to_owned(),
            kind,
            bytes: Vec::new(),
            counts: listed.then(Vec::new),
        }
    }
}

/// Evaluates one cut and returns a mask of events that pass (events where `when` is false pass automatically).
fn lets_through(
    cut: &rvr_recipe::Cut,
    scope: &Scope,
    entries: usize,
) -> Result<Vec<bool>, rvr_recipe::Error> {
    let place = format!("[keep] {}", cut.name);
    let applies = match &cut.when {
        None => None,
        Some(when) => match scope.evaluate(when).map_err(|e| e.at(&place))? {
            Array::Constant(Constant::Missing(_)) => return Ok(vec![true; entries]),
            value => Some(Scope::condition(value, entries).map_err(|e| e.at(&place))?),
        },
    };
    if applies
        .as_ref()
        .is_some_and(|applies| !applies.contains(&true))
    {
        return Ok(vec![true; entries]);
    }
    let mut pass = scope.mask(&cut.pass, entries).map_err(|e| e.at(&place))?;
    for (pass, applies) in pass.iter_mut().zip(applies.iter().flatten()) {
        *pass |= !applies;
    }
    Ok(pass)
}

/// Applies all recipe cuts to one chunk of events, updating cumulative `cutflow` counts.
pub(crate) fn kept(
    recipe: &Recipe,
    scope: &Scope,
    mut keep: Vec<bool>,
    cutflow: &mut [u64],
) -> Result<Vec<bool>, rvr_recipe::Error> {
    let entries = keep.len();
    for (index, cut) in recipe.keep.iter().enumerate() {
        for (keep, through) in keep.iter_mut().zip(lets_through(cut, scope, entries)?) {
            *keep &= through;
        }
        cutflow[index] += keep.iter().filter(|keep| **keep).count() as u64;
    }
    Ok(keep)
}

/// Accumulates all main-tree `[totals]` expressions over `scope` in entry order so sums are independent of chunking.
pub(crate) fn summed(
    recipe: &Recipe,
    scope: &Scope,
    events: usize,
    totals: &mut [f64],
) -> Result<(), rvr_recipe::Error> {
    let lines = recipe.totals.iter().filter(|total| total.tree.is_none());
    for (total, sum) in lines.zip(totals) {
        add_to(
            sum,
            &total.name,
            scope
                .evaluate(&total.value)
                .and_then(|v| rvr_recipe::per_event(v, events)),
        )?;
    }
    Ok(())
}

/// Adds each event value from `array` to `sum` in order, returning a data error at the first entry that makes the sum non-finite.
pub(crate) fn add_to(
    sum: &mut f64,
    name: &str,
    array: rvr_recipe::Result<Array>,
) -> Result<(), rvr_recipe::Error> {
    let place = format!("[totals] {name}");
    let values = match array.map_err(|e| e.at(&place))? {
        Array::Event(values) => values,
        _ => return Err(rvr_recipe::problem(format!("{place}: a total sums one number per event, and this gives a list for each: sum the list, as sum(...)"))),
    };
    for index in 0..values.len() {
        let value = values.number(index);
        *sum += value;
        if !sum.is_finite() {
            let (why, mend) = if value.is_finite() {
                (
                    ", the values adding up past what a double holds",
                    format!("mend [totals] {name} so that its events give smaller values"),
                )
            } else {
                (
                    "",
                    "give such events a finite value, as if(isfinite(x), x, 0)".to_owned(),
                )
            };
            return Err(rvr_recipe::data(index, format!("{place}: its sum is not a finite number once this entry's value, {value:?}, is added{why}, and a file holds only finite totals: {mend}")));
        }
    }
    Ok(())
}

/// Evaluates one stored column over `scope`, converts it to its recipe storage type, and canonicalizes bits unless preserved.
pub(crate) fn stored(
    recipe: &Recipe,
    scope: &Scope,
    (column, expression): &(String, rvr_recipe::Expression),
    events: usize,
) -> rvr_recipe::Result<Array> {
    // Do not repeat the column name if the error already begins with it (e.g., an unreadable branch of the same name).
    let named = |e: rvr_recipe::Error| {
        if e.0.starts_with(&format!("{column}: ")) {
            e
        } else {
            e.at(&format!("[columns] {column}"))
        }
    };
    let array = scope
        .evaluate(expression)
        .and_then(|value| rvr_recipe::per_event(value, events))
        .map_err(named)?;
    let array = match recipe.stored.get(column) {
        Some(kind) => array
            .convert(*kind)
            .map_err(|e| e.at(&format!("[columns] {column}")))?,
        None => array,
    };
    Ok(if recipe.keeps_bits(column, expression) {
        array
    } else {
        array.settled()
    })
}

/// Appends one chunk of evaluated column values to `held`, returning an error on a type or shape mismatch.
pub(crate) fn gather(held: &mut Gathered, column: Array) -> Result<(), String> {
    let (values, offsets) = match &column {
        Array::Event(values) => (values, None),
        Array::Object { offsets, values } => (values, Some(offsets)),
        Array::Constant(_) => {
            return Err(format!(
                "[columns] {} gave a fixed value, not a column",
                held.name
            ))
        }
    };
    if values.kind != held.kind || offsets.is_some() != held.counts.is_some() {
        return Err(format!(
            "[columns] {} gave {} {}, where the agreement check found it {}",
            held.name,
            values.kind.name(),
            if offsets.is_some() { "lists" } else { "values" },
            held.kind.name()
        ));
    }
    let w = held.kind.width();
    let bytes = values.to_bytes();
    match (offsets, &mut held.counts) {
        (Some(offsets), Some(counts)) => {
            let (from, to) = (offsets[0], offsets[offsets.len() - 1]);
            held.bytes.extend_from_slice(&bytes[from * w..to * w]);
            counts.extend(offsets.windows(2).map(|pair| pair[1] - pair[0]));
        }
        _ => held.bytes.extend_from_slice(&bytes),
    }
    Ok(())
}

/// Records the current `(byte_len, count_len)` checkpoint for each gathered column.
pub(crate) fn held_lengths(gathered: &[Gathered]) -> Vec<(usize, usize)> {
    gathered
        .iter()
        .map(|g| (g.bytes.len(), g.counts.as_ref().map_or(0, Vec::len)))
        .collect()
}

/// Truncates each gathered column back to its saved `(byte_len, count_len)` checkpoint.
pub(crate) fn put_back(gathered: &mut [Gathered], before: &[(usize, usize)]) {
    for (held, (bytes, counts)) in gathered.iter_mut().zip(before) {
        held.bytes.truncate(*bytes);
        if let Some(held) = &mut held.counts {
            held.truncate(*counts);
        }
    }
}

/// Column scope over one chunk's kept events (stored columns plus already-evaluated derived columns).
struct Run(RefCell<BTreeMap<String, Array>>);

impl Columns for Run {
    fn column(&self, name: &str) -> rvr_recipe::Result<Option<Array>> {
        Ok(self.0.borrow().get(name).cloned())
    }

    fn has(&self, name: &str) -> bool {
        self.0.borrow().contains_key(name)
    }
}

/// Trial-evaluates derived columns over the chunk's kept events (added since `before`) to catch
/// data errors with the exact source entry index before flushing to the spool.
pub(crate) fn derived_tried(
    recipe: &Recipe,
    kinds: &[(Kind, bool)],
    gathered: &[Gathered],
    before: &[(usize, usize)],
    sample: &BTreeMap<String, Constant>,
    entries: &[u64],
) -> Result<(), Failed> {
    let mut held = BTreeMap::new();
    for (column, (bytes, counts)) in gathered.iter().zip(before) {
        let values = Values::from_bytes(column.kind, &column.bytes[*bytes..]);
        let array = match &column.counts {
            None => Array::Event(values),
            Some(all) => {
                let mut offsets = vec![0];
                for count in &all[*counts..] {
                    offsets.push(offsets[offsets.len() - 1] + count);
                }
                Array::Object {
                    offsets: Arc::new(offsets),
                    values,
                }
            }
        };
        held.insert(column.name.clone(), array);
    }
    let run = Run(RefCell::new(held));
    // Totals are only finalized after all events are read, so use placeholder values during trial evaluation.
    let mut sample = sample.clone();
    rowver::rvr::derived::standing_in(&mut sample, recipe);
    for ((name, expression), want) in recipe.derived.iter().zip(kinds) {
        let parsed =
            rvr_recipe::parse(expression).expect("the recipe validator read every derived column");
        let array =
            rowver::rvr::derived::evaluate(&parsed, &run, &sample, entries.len()).map_err(|e| {
                match e.1 {
                    Some(row) => Failed::new(
                        Fault::Data,
                        format!(
                            "entry {}: derived column {name}: {}",
                            rowver::rvr::grouped(entries[row]),
                            e.0
                        ),
                    ),
                    None => Failed::new(Fault::Bug, format!("derived column {name}: {}", e.0)),
                }
            })?;
        let Some(found) = array.shape() else {
            return Err(Failed::new(
                Fault::Bug,
                format!("derived column {name}: a fixed value, not a column"),
            ));
        };
        if found != *want {
            return Err(Failed::new(
                Fault::Bug,
                format!(
                    "derived column {name}: it gave {} where the agreement check found {}",
                    found.0.name(),
                    want.0.name()
                ),
            ));
        }
        run.0.borrow_mut().insert(name.clone(), array);
    }
    Ok(())
}

/// Flushes buffered column values and source entry numbers to `spool` at the given `order`.
pub(crate) fn spooled(
    spool: &write::Spool,
    gathered: &mut [Gathered],
    entry: &mut Vec<i64>,
    order: write::Order,
) -> Result<(), String> {
    let failed = |e: rowver::Error| {
        let why = match &e {
            rowver::Error::Io(io) | rowver::Error::File(_, io)
                if matches!(
                    io.kind(),
                    std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded
                ) =>
            {
                "the disk is full".to_owned()
            }
            rowver::Error::Io(io) => rowver::described(io),
            e => e.to_string(),
        };
        format!(
            "its kept values could not be held on disk ({why}): free disk space beside the output"
        )
    };
    let entries = write::array(&std::mem::take(entry));
    spool
        .add(gathered.len(), order, write::Values::Flat(entries))
        .map_err(failed)?;
    for (index, held) in gathered.iter_mut().enumerate() {
        let buffer = NumericBuffer {
            kind: held.kind.name().into(),
            count: held.bytes.len() / held.kind.width(),
            bytes: std::mem::take(&mut held.bytes),
        };
        let values = match &mut held.counts {
            Some(counts) => write::Values::Jagged {
                counts: std::mem::take(counts),
                content: buffer,
            },
            None => write::Values::Flat(buffer),
        };
        spool.add(index, order, values).map_err(failed)?;
    }
    Ok(())
}
