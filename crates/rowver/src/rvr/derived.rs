//! Header `derived` section validation and chunk-wise evaluation of derived expressions
//! (docs/FORMAT.md §10). Expressions are evaluated in row order over contiguous per-file/per-chunk
//! spans, reading referenced stored columns on demand and verifying checksums and statistics.

use super::{exactly, items, list, nonempty, text, Held, Reader, MEND};
use crate::chunks::Rows;
use crate::write::Measuring;
use crate::{invalid, Result};
use rvr_recipe::{
    parse, per_event, Array, Columns, Constant, Expression, Kind, Recipe, Scope, Values,
};
use serde_json::{Map, Value};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::rc::Rc;
use std::sync::Arc;

/// Validates the `derived` header section against `data` (docs/FORMAT.md §10).
pub(super) fn validate(derived: &Value, data: &Value) -> Result<()> {
    exactly(derived, "derived", &["columns"], &[])?;
    let records = list(derived, "derived", "columns")?;
    if records.is_empty() {
        return Err(invalid("derived.columns is empty, and a file with no derived column has no derived key (docs/FORMAT.md §10): take it out"));
    }
    let samples = list(data, "data", "samples")?.len();
    let mut names: HashSet<&str> = HashSet::new();
    for column in list(data, "data", "cols")?
        .iter()
        .chain(list(data, "data", "sample_cols")?)
    {
        names.insert(column["name"].as_str().unwrap_or_default());
    }
    for (index, record) in records.iter().enumerate() {
        let name = nonempty(record, &format!("derived.columns[{index}]"), "name")?;
        let place = format!("derived.columns[{name:?}]");
        if rvr_recipe::taken(name) || !names.insert(name) {
            return Err(invalid(format!("{place}: derived column name conflicts with stored, sample, or reserved columns ({}) (docs/FORMAT.md §10): rename it in the recipe and re-press", rvr_recipe::given())));
        }
        if text(record, &place, "expression")?.trim().is_empty() {
            return Err(invalid(format!("{place}.expression is blank, and a derived column is kept as the expression that computes it (docs/FORMAT.md §10): {MEND}")));
        }
        super::columns::record_of(record, &place, &["name", "expression"], false, samples)?;
    }
    Ok(())
}

/// Converts scalar sample metadata fields (booleans, strings, integers, floats) to recipe constants.
pub fn fields(metadata: &Map<String, Value>) -> BTreeMap<String, Constant> {
    let read = |value: &Value| match value {
        Value::Bool(truth) => Some(Constant::Truth(*truth)),
        Value::String(text) => Some(Constant::Text(text.clone())),
        Value::Number(number) => match number.as_i64() {
            Some(whole) if crate::json::whole(number) => Some(Constant::Whole(whole)),
            _ => number.as_f64().map(Constant::Float),
        },
        _ => None,
    };
    metadata
        .iter()
        .filter_map(|(name, value)| Some((name.clone(), read(value)?)))
        .collect()
}

/// Inserts placeholder `1.0` values for recipe `[totals]` so derived expressions can be type-checked
/// before events are read.
pub fn standing_in(metadata: &mut BTreeMap<String, Constant>, recipe: &Recipe) {
    for total in &recipe.totals {
        metadata
            .entry(total.name.clone())
            .or_insert(Constant::Float(1.0));
    }
}

/// Evaluates a derived `expression` over `rows` rows of `columns` in bounded runs.
pub fn evaluate(
    expression: &Expression,
    columns: &dyn Columns,
    metadata: &BTreeMap<String, Constant>,
    rows: usize,
) -> rvr_recipe::Result<Array> {
    let defines = BTreeMap::new();
    let mut work = |run: &dyn Columns, from: usize, to: usize| {
        Scope::new(run, metadata, &defines)
            .evaluate(expression)
            .and_then(|value| per_event(value, to - from))
    };
    rvr_recipe::over_runs(columns, rows, &mut work)
        .map_err(|(e, _)| e)
        .and_then(Array::joined)
        .map(Array::settled)
}

/// Contiguous row range lying within a single chunk (or `None` for 0-row type checking) and source file.
struct Span<'h> {
    chunk: Option<usize>,
    first: usize,
    last: usize,
    sample: &'h str,
    path: &'h str,
}

impl<'h> Span<'h> {
    /// Creates a zero-row span used only to determine column types and shapes.
    fn of_no_rows(sample: &'h str, path: &'h str) -> Self {
        Span {
            chunk: None,
            first: 0,
            last: 0,
            sample,
            path,
        }
    }
}

/// Splits `data.files` row ranges at chunk boundaries (docs/FORMAT.md §7).
/// When `hollow` is true (or the file has 0 rows), emits zero-row spans for type checking.
fn spans<'h>(header: &'h Value, chunks: &[Rows], hollow: bool) -> Result<Vec<Span<'h>>> {
    let (mut out, mut first, mut k) = (Vec::new(), 0, 0);
    for read in items(&header["data"]["files"]) {
        let rows = super::whole_count(&read["rows"]).unwrap_or(0) as usize;
        let (sample, path) = (
            read["sample"].as_str().unwrap_or_default(),
            read["path"].as_str().unwrap_or_default(),
        );
        if hollow {
            if rows > 0 {
                out.push(Span::of_no_rows(sample, path));
            }
            continue;
        }
        let (mut at, end) = (first, first + rows);
        while at < end {
            while k < chunks.len() && chunks[k].2 <= at {
                k += 1;
            }
            let Some(chunk) = chunks.get(k) else {
                return Err(invalid(format!("the header's files hold more rows than its samples: data.files' rows go past the {} its samples' rows give (docs/FORMAT.md §3): {MEND}", chunks.last().map_or(0, |c| c.2))));
            };
            let to = chunk.2.min(end);
            out.push(Span {
                chunk: Some(k),
                first: at,
                last: to,
                sample,
                path,
            });
            at = to;
        }
        first = end;
    }
    if out.is_empty() {
        let sample = header["data"]["samples"][0]["name"].as_str();
        out.push(Span::of_no_rows(sample.unwrap_or_default(), ""));
    }
    Ok(out)
}

/// Builds the `sample.*` metadata map visible to expressions on `(sample, path)`.
fn metadata(header: &Value, sample: &str, path: &str) -> BTreeMap<String, Constant> {
    let mut held = header["made"]["files"][sample]["metadata"]
        .as_object()
        .map(fields)
        .unwrap_or_default();
    held.retain(|key, _| !rvr_recipe::ADDED.contains(&key.as_str()));
    held.insert("file".into(), Constant::Text(path.into()));
    held
}

/// Per-worker evaluation cache for stored column chunks, parsed expressions, and cycle detection.
struct Store<'a> {
    file: &'a Reader,
    derived: &'a [(String, String)],
    /// Most recently loaded chunk `(chunk_index, data)` per stored column name.
    chunk: RefCell<BTreeMap<String, (usize, Rc<Held>)>>,
    /// Cached parsed ASTs for derived column expressions.
    parsed: RefCell<BTreeMap<String, Rc<Expression>>>,
    /// Derived column names currently being evaluated (guards against circular dependencies).
    working: RefCell<BTreeSet<String>>,
    /// First underlying reader error encountered during evaluation, preserved over generic recipe errors.
    failed: RefCell<Option<crate::Error>>,
    chunks: Arc<Vec<Rows>>,
}

impl<'a> Store<'a> {
    /// Creates a `Store` for `file`, skipping chunk loading when `hollow` or `file.empty()`.
    fn new(file: &'a Reader, derived: &'a [(String, String)], hollow: bool) -> Result<Self> {
        let chunks = if hollow || file.empty() {
            Arc::default()
        } else {
            file.chunks()?
        };
        Ok(Self::over(file, derived, chunks))
    }

    /// Creates a `Store` sharing an already-resolved chunk table.
    fn over(file: &'a Reader, derived: &'a [(String, String)], chunks: Arc<Vec<Rows>>) -> Self {
        let (chunk, parsed, working, failed) = Default::default();
        Store {
            file,
            derived,
            chunk,
            parsed,
            working,
            failed,
            chunks,
        }
    }

    /// Constructs an empty `Held` matching the type and shape declared by `record`.
    fn none_of(record: &Value) -> Held {
        let (kind, listed) = super::columns::form(record);
        Held {
            kind: kind.into(),
            bytes: Vec::new(),
            offsets: listed.then(|| Arc::new(vec![0])),
        }
    }

    /// Formats the diagnostic label for derived column `name` (header path if recorded, else column name).
    fn place(&self, name: &str) -> String {
        if listed(self.file.header()).iter().any(|(n, _)| n == name) {
            format!("derived.columns[{name:?}]")
        } else {
            format!("derived column {name}")
        }
    }

    /// Loads and caches chunk `k` of stored column `name` (or `sample`/`entry`).
    fn chunk(&self, name: &str, k: usize) -> Result<Rc<Held>> {
        if let Some((_, held)) = self.chunk.borrow().get(name).filter(|(at, _)| *at == k) {
            return Ok(held.clone());
        }
        let (first, end) = (self.chunks[k].1, self.chunks[k].2);
        let held = self
            .file
            .together(&[name.to_owned()], Some((first, end)))?
            .pop()
            .flatten();
        let held = Rc::new(held.ok_or_else(|| invalid(format!("a bug in rowver: the rows of {name} were asked for, and the file holds no such column: please report it")))?);
        self.chunk
            .borrow_mut()
            .insert(name.to_owned(), (k, held.clone()));
        Ok(held)
    }

    /// Parses and caches the expression for derived column `name`.
    fn parsed(&self, name: &str, expression: &str) -> Result<Rc<Expression>> {
        if let Some(parsed) = self.parsed.borrow().get(name) {
            return Ok(parsed.clone());
        }
        let parsed = Rc::new(
            parse(expression).map_err(|e| invalid(format!("{}: {}", self.place(name), e.0)))?,
        );
        self.parsed
            .borrow_mut()
            .insert(name.to_owned(), parsed.clone());
        Ok(parsed)
    }
}

/// Evaluation context for a single `Span`, caching resolved stored and derived columns.
struct Run<'s, 'a> {
    store: &'s Store<'a>,
    span: &'s Span<'s>,
    metadata: BTreeMap<String, Constant>,
    held: RefCell<BTreeMap<String, Array>>,
}

impl Columns for Run<'_, '_> {
    /// Returns the column's values for this span, reading from the chunk cache or evaluating if derived.
    fn column(&self, name: &str) -> rvr_recipe::Result<Option<Array>> {
        if let Some(held) = self.held.borrow().get(name) {
            return Ok(Some(held.clone()));
        }
        if let Some(record) = self.store.file.record(name) {
            let (held, at) = match self.span.chunk {
                None => (Rc::new(Store::none_of(record)), 0),
                Some(k) => (
                    self.store.chunk(name, k).map_err(|e| self.failed(e))?,
                    self.store.chunks[k].1,
                ),
            };
            let array = array_of(&held, self.span.first - at, self.span.last - at)?;
            self.held
                .borrow_mut()
                .insert(name.to_owned(), array.clone());
            return Ok(Some(array));
        }
        match self.store.derived.iter().find(|(n, _)| n == name) {
            Some((_, expression)) => self
                .derived(name, expression)
                .map(Some)
                .map_err(|e| self.failed(e)),
            None => Ok(None),
        }
    }

    fn has(&self, name: &str) -> bool {
        self.store.file.record(name).is_some() || self.store.derived.iter().any(|(n, _)| n == name)
    }
}

impl Run<'_, '_> {
    /// Records an underlying `rowver::Error` on the store and converts it to a recipe error.
    fn failed(&self, e: crate::Error) -> rvr_recipe::Error {
        let said = rvr_recipe::problem(e.to_string());
        self.store.failed.borrow_mut().get_or_insert(e);
        said
    }

    /// Evaluates derived column `name` over this span, detecting cycles and appending upgrade hints
    /// when a newer toolchain's recorded expression fails.
    fn derived(&self, name: &str, expression: &str) -> Result<Array> {
        if let Some(held) = self.held.borrow().get(name) {
            return Ok(held.clone());
        }
        let place = self.store.place(name);
        if !self.store.working.borrow_mut().insert(name.to_owned()) {
            return Err(invalid(format!(
                "{place} uses itself, directly or through other derived columns. {}",
                super::DERIVED_MEND
            )));
        }
        let worked = self.store.parsed(name, expression).and_then(|parsed| {
            let span = self.span;
            evaluate(&parsed, self, &self.metadata, span.last - span.first).map_err(|e| {
                if let Some(failed) = self.store.failed.borrow_mut().take() {
                    return failed;
                }
                let said = match e.1 {
                    Some(at) => invalid(format!(
                        "sample {}: {place}, row {}: {}",
                        span.sample,
                        span.first + at,
                        e.0
                    )),
                    None => invalid(format!("sample {}: {place}: {}", span.sample, e.0)),
                };
                let header = self.store.file.header();
                let recorded = listed(header)
                    .iter()
                    .any(|(n, x)| n == name && x == expression);
                match unread(header).filter(|_| recorded) {
                    Some(hint) => invalid(format!("{said}. {hint}")),
                    None => said,
                }
            })
        });
        self.store.working.borrow_mut().remove(name);
        let worked = worked?;
        self.held
            .borrow_mut()
            .insert(name.to_owned(), worked.clone());
        Ok(worked)
    }
}

/// Slices rows `from..to` of `held` into a recipe `Array`.
fn array_of(held: &Held, from: usize, to: usize) -> rvr_recipe::Result<Array> {
    let kind = Kind::named(&held.kind)?;
    let (bytes, offsets) = held
        .part(from, to)
        .map_err(|e| rvr_recipe::problem(e.to_string()))?;
    Ok(match offsets {
        None => Array::Event(Values::from_bytes(kind, bytes)),
        Some(offsets) => Array::Object {
            offsets: Arc::new(offsets),
            values: Values::from_bytes(kind, bytes),
        },
    })
}

/// Converts a per-event recipe `Array` back into a `Held` column, trimming unused jagged prefixes/suffixes.
fn held_of(array: &Array) -> Held {
    let (values, offsets) = match array {
        Array::Event(values) => (values, None),
        Array::Object { offsets, values } => (values, Some(offsets)),
        Array::Constant(_) => unreachable!("per_event gives one value per row"),
    };
    let mut bytes = values.to_bytes();
    // Re-base offsets to 0 and keep only the element slice referenced by this span.
    let offsets = offsets.map(|offsets| {
        let (from, to) = (
            offsets.first().copied().unwrap_or(0),
            offsets.last().copied().unwrap_or(0),
        );
        let w = values.kind.width();
        bytes.truncate(to * w);
        bytes.drain(..from * w);
        Arc::new(offsets.iter().map(|at| at - from).collect())
    });
    Held {
        kind: values.kind.name().into(),
        bytes,
        offsets,
    }
}

/// Appends a span's `Held` values onto an accumulating column buffer.
fn append(column: &mut Option<Held>, run: Held) {
    let Some(column) = column else {
        *column = Some(run);
        return;
    };
    column.bytes.extend_from_slice(&run.bytes);
    if let (Some(all), Some(run)) = (&mut column.offsets, &run.offsets) {
        let all = Arc::make_mut(all);
        let end = all[all.len() - 1];
        all.extend(run[1..].iter().map(|at| end + at));
    }
}

/// Row subset over which derived columns are evaluated.
#[derive(Clone, Copy, PartialEq)]
enum Over {
    All,
    Rows(usize, usize),
    None,
}

/// Evaluates `names` over `over` in row order, invoking `each` per span (optionally prefixed with
/// `sample`, `entry`, and `stored` columns). Groups spans by chunk and evaluates chunks in parallel.
fn worked(
    store: &Store,
    names: &[(String, String)],
    over: Over,
    stored: Option<&[String]>,
    each: &mut dyn FnMut(&Span, Vec<Held>) -> Result<()>,
) -> Result<()> {
    // On an empty file, run a 0-row pass first to surface expression errors before reporting `EMPTY`.
    if over != Over::None && store.file.empty() {
        worked(store, names, Over::None, None, &mut |_, _| Ok(()))?;
        return Err(invalid(super::EMPTY));
    }
    let header = store.file.header();
    let mut cut = spans(header, &store.chunks, over == Over::None)?;
    if let Over::Rows(from, to) = over {
        cut.retain_mut(|span| {
            (span.first, span.last) = (span.first.max(from), span.last.min(to));
            span.first < span.last
        });
    }
    // Group adjacent spans within the same chunk so each worker reuses loaded chunk buffers.
    let mut groups: Vec<std::ops::Range<usize>> = Vec::new();
    for (at, span) in cut.iter().enumerate() {
        match groups.last_mut() {
            Some(group) if span.chunk.is_some() && cut[group.start].chunk == span.chunk => {
                group.end = at + 1
            }
            _ => groups.push(at..at + 1),
        }
    }
    let (file, derived, chunks) = (store.file, store.derived, &store.chunks);
    let work = |group: usize| -> Result<Vec<Vec<Held>>> {
        let store = Store::over(file, derived, chunks.clone());
        let run = |span: &Span| {
            let run = Run {
                store: &store,
                span,
                metadata: metadata(header, span.sample, span.path),
                held: RefCell::default(),
            };
            let values = names
                .iter()
                .map(|(name, expression)| run.derived(name, expression))
                .collect::<Result<Vec<Array>>>()?;
            let mut held = Vec::new();
            if let (Some(stored), Some(k)) = (stored, span.chunk) {
                let at = store.chunks[k].1;
                let rows = ["sample", "entry"].into_iter();
                for name in rows.chain(stored.iter().map(String::as_str)) {
                    let chunk = store.chunk(name, k)?;
                    held.push(chunk.rows(span.first - at, span.last - at)?);
                }
            }
            held.extend(values.iter().map(held_of));
            Ok(held)
        };
        cut[groups[group].clone()].iter().map(run).collect()
    };
    let mut forms: Vec<Option<(String, bool)>> = vec![None; names.len()];
    let mut spans = cut.iter();
    // Stream sequentially when also forwarding stored columns to bound memory usage.
    let workers = if stored.is_some() {
        1
    } else {
        crate::parallel::cores()
    };
    crate::parallel::ordered(groups.len(), workers, work, |runs| {
        for (held, span) in runs.into_iter().zip(&mut spans) {
            let derived = &held[held.len() - names.len()..];
            for (((name, _), known), run) in names.iter().zip(&mut forms).zip(derived) {
                let form = (run.kind.clone(), run.offsets.is_some());
                if *known.get_or_insert_with(|| form.clone()) != form {
                    return Err(invalid(format!("sample {}: {} is not the same kind of column for every sample: give each sample's value the same type", span.sample, store.place(name))));
                }
            }
            each(span, held)?;
        }
        Ok(())
    })
}

/// Measured derived column result: header fields (from `kind` onward) and optional buffered values.
type Measured = (Map<String, Value>, Option<Held>);

/// Evaluates `names` over all rows, computing checksums/statistics and optionally retaining values.
fn measured(store: &Store, names: &[(String, String)], keep: bool) -> Result<Vec<Measured>> {
    let samples = items(&store.file.header()["data"]["samples"]).len();
    let mut columns: Vec<(Option<Measuring>, Option<Held>)> =
        names.iter().map(|_| (None, None)).collect();
    worked(store, names, Over::All, None, &mut |_, held| {
        for (((name, _), (measuring, kept)), run) in names.iter().zip(&mut columns).zip(held) {
            let measuring = match measuring {
                Some(measuring) => measuring,
                None => measuring.insert(Measuring::new(
                    name,
                    &run.kind,
                    run.offsets.is_some(),
                    &store.chunks,
                )?),
            };
            let counts: Option<Vec<usize>> = run
                .offsets
                .as_ref()
                .map(|offsets| offsets.windows(2).map(|pair| pair[1] - pair[0]).collect());
            measuring
                .take(&run.bytes, counts.as_deref())
                .map_err(|e| invalid(format!("derived column {e}")))?;
            if keep {
                append(kept, run);
            }
        }
        Ok(())
    })?;
    columns
        .into_iter()
        .map(|(measuring, kept)| {
            let record = measuring.map(|m| m.finish(samples)).transpose()?;
            Ok((record.unwrap_or_default(), kept))
        })
        .collect()
}

/// Evaluates `names` over `over` and collects their `Held` values without recomputing statistics.
fn kept(store: &Store, names: &[(String, String)], over: Over) -> Result<Vec<Held>> {
    let mut columns: Vec<Option<Held>> = vec![None; names.len()];
    worked(store, names, over, None, &mut |_, held| {
        for (column, run) in columns.iter_mut().zip(held) {
            append(column, run);
        }
        Ok(())
    })?;
    Ok(columns.into_iter().map(worked_out).collect())
}

/// Unwraps a derived column accumulator guaranteed to have received at least one span from `worked`.
fn worked_out(column: Option<Held>) -> Held {
    column.expect("a derived column is worked out over a run at least")
}

/// Evaluates `names` over all rows, verifies each against its header record, marks it checked,
/// and returns its values when `keep` is true.
fn agreeing(store: &Store, names: &[(String, String)], keep: bool) -> Result<Vec<Option<Held>>> {
    let mut out = Vec::new();
    for ((name, expression), (record, held)) in names.iter().zip(measured(store, names, keep)?) {
        agrees(store, name, expression, record)?;
        store.file.checked(name, true);
        out.push(held);
    }
    Ok(out)
}

/// Computes header records for `derived`, reusing unchanged entries from `before`.
pub fn records(
    file: &Reader,
    derived: &[(String, String)],
    before: &[Value],
) -> Result<Vec<Value>> {
    let store = Store::new(file, derived, false)?;
    let kept: Vec<Option<&Value>> = derived
        .iter()
        .map(|(name, expression)| {
            before
                .iter()
                .find(|r| r["name"] == name.as_str() && r["expression"] == expression.as_str())
        })
        .collect();
    let todo: Vec<(String, String)> = derived
        .iter()
        .zip(&kept)
        .filter(|(_, kept)| kept.is_none())
        .map(|(column, _)| column.clone())
        .collect();
    let mut made = measured(&store, &todo, false)?.into_iter();
    let mut out = Vec::new();
    for ((name, expression), kept) in derived.iter().zip(kept) {
        if let Some(record) = kept {
            out.push(record.clone());
            continue;
        }
        let mut record = Map::new();
        record.insert("name".into(), name.as_str().into());
        record.insert("expression".into(), expression.as_str().into());
        record.extend(made.next().map(|(record, _)| record).unwrap_or_default());
        out.push(Value::Object(record));
    }
    Ok(out)
}

/// Evaluates and verifies the requested derived columns across all rows of `file`.
pub fn columns(file: &Reader, names: &[String]) -> Result<Vec<Held>> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let derived = listed(file.header());
    let store = Store::new(file, &derived, false)?;
    let held = agreeing(&store, &named(&derived, names)?, true)?;
    Ok(held.into_iter().map(worked_out).collect())
}

/// Resolves requested derived column `names` to `(name, expression)` pairs from `derived`.
fn named(derived: &[(String, String)], names: &[String]) -> Result<Vec<(String, String)>> {
    names
        .iter()
        .map(|name| {
            derived
                .iter()
                .find(|(n, _)| n == name)
                .cloned()
                .ok_or_else(|| {
                    let known: Vec<&str> = derived.iter().map(|(n, _)| n.as_str()).collect();
                    let hint = if known.is_empty() {
                        "the file has no derived columns".into()
                    } else {
                        format!("available derived columns: {}", known.join(", "))
                    };
                    invalid(format!("no derived column named {name} ({hint})"))
                })
        })
        .collect()
}

/// Verifies derived columns, then streams all rows span-by-span to `each` (`sample`, `entry`, `stored`, then derived).
pub fn walk(
    file: &Reader,
    stored: &[String],
    each: &mut dyn FnMut(usize, usize, Vec<Held>) -> Result<()>,
) -> Result<()> {
    checked(file)?;
    let derived = listed(file.header());
    let store = Store::new(file, &derived, false)?;
    let mut handed = |span: &Span, held| match span.chunk {
        Some(_) => each(span.first, span.last, held),
        None => Ok(()),
    };
    worked(&store, &derived, Over::All, Some(stored), &mut handed)
}

/// Verifies that recomputed derived record `again` matches the header record for `name`.
fn agrees(
    store: &Store,
    name: &str,
    expression: &str,
    mut again: Map<String, Value>,
) -> Result<()> {
    let file = store.file;
    let header = file.header();
    let record = items(&header["derived"]["columns"])
        .iter()
        .find(|r| r["name"] == name)
        .ok_or_else(|| invalid(format!("no derived column named {name}")))?;
    again.insert("name".into(), name.into());
    again.insert("expression".into(), expression.into());
    // A jagged record's only numeric field is `content.count`.
    let numbers = match record["kind"].as_str().unwrap_or_default() {
        "jagged" => super::facts::Numbers::Whole,
        kind => super::facts::numbers(kind),
    };
    if super::facts::same(&Value::Object(again), record, numbers) {
        return Ok(());
    }
    let differs = format!(
        "{}, evaluated here, does not match the header record (checksums or column stats differ)",
        store.place(name)
    );
    // Advise upgrading when a newer toolchain produced the mismatched record.
    if let Some(hint) = unread(header) {
        let other = match header["made"]["toolchain"]["program"].as_str() {
            Some("rvr") => "a newer rvr",
            _ => "the program that made it",
        };
        return Err(invalid(format!("{differs}: its header was changed, or {other} works the expression out otherwise. {hint}")));
    }
    // Suggest `rvr reproduce` to re-press and compare against the embedded study snapshot.
    let path = crate::shell(&file.path().display().to_string());
    Err(invalid(format!("{differs}: its header was changed, or the rowver that wrote it works the expression out differently. rvr reproduce {path} presses the study it carries again, as this rowver works it out, and compares the two (with --study FOLDER, the folder its lock's relative paths are from).")))
}

/// Evaluates rows `from..to` of derived columns `names`, verifying each column's full-file record once per open `Reader`.
pub fn slice(file: &Reader, names: &[String], from: usize, to: usize) -> Result<Vec<Held>> {
    file.within(&names.join(", "), from, to)?;
    let derived = listed(file.header());
    let store = Store::new(file, &derived, from >= to)?;
    let wanted = named(&derived, names)?;
    if from >= to {
        return kept(&store, &wanted, Over::None);
    }
    // Header checksums cover all rows, so verify any unchecked column over the full file first.
    let unchecked: Vec<(String, String)> = wanted
        .iter()
        .filter(|(name, _)| !file.checked(name, false))
        .cloned()
        .collect();
    if !unchecked.is_empty() {
        agreeing(&store, &unchecked, false)?;
    }
    kept(&store, &wanted, Over::Rows(from, to))
}

/// Type-checks derived columns of an empty file over 0 rows against their declared kinds/shapes, returning the count.
pub(super) fn checked_empty(file: &Reader) -> Result<usize> {
    let derived = listed(file.header());
    let store = Store::new(file, &derived, true)?;
    let records = items(&file.header()["derived"]["columns"]);
    let done = kept(&store, &derived, Over::None)?;
    for (((name, _), record), column) in derived.iter().zip(records).zip(&done) {
        let declared = super::columns::form(record);
        let given = (column.kind.as_str(), column.offsets.is_some());
        if given != declared {
            let shown = super::columns::form_shown;
            return Err(invalid(format!("derived.columns[{name:?}] declares {}, whereas evaluating the expression over 0 rows yields {} (docs/FORMAT.md §10): {MEND}", shown(declared), shown(given))));
        }
    }
    Ok(derived.len())
}

/// Verifies all derived columns against both the embedded recipe and their header records, returning the count.
pub fn checked(file: &Reader) -> Result<usize> {
    let derived = listed(file.header());
    if agreed(file.header())? == 0 {
        return Ok(0);
    }
    let store = Store::new(file, &derived, false)?;
    agreeing(&store, &derived, false)?;
    Ok(derived.len())
}

/// Returns a remediation hint when a derived column fails in a file written by a newer or different tool.
fn newer(header: &Value) -> Option<String> {
    let made = header["made"]["toolchain"]["version"].as_str()?;
    let program = header["made"]["toolchain"]["program"].as_str()?;
    if program != "rvr" {
        return Some(format!(
            "Written by {program} {made}, not rvr; re-press the study with rvr to evaluate derived columns here."
        ));
    }
    let this = env!("CARGO_PKG_VERSION");
    later(made, this).then(|| {
        format!(
            "Written by rvr {made} (current version is {this}); upgrade rowver/rvr to {made} or later to evaluate it."
        )
    })
}

/// Appends a note that stored columns remain readable when a newer derived expression fails.
fn unread(header: &Value) -> Option<String> {
    newer(header).map(|update| format!("{update} Stored columns can still be read by name."))
}

/// Returns a remediation hint when a file's recipe or derived columns cannot be evaluated.
pub fn remedy(header: &Value) -> String {
    newer(header).unwrap_or_else(|| "Re-press the study.".into())
}

/// Returns whether semantic version `made` is strictly newer than `this` (`MAJOR.MINOR.PATCH`).
fn later(made: &str, this: &str) -> bool {
    let numbers = |version: &str| {
        version
            .split('.')
            .take(3)
            .map(|part| part.parse().unwrap_or(0))
            .collect::<Vec<u64>>()
    };
    numbers(made) > numbers(this)
}

/// Returns all derived `(name, expression)` pairs recorded in `header`.
pub fn listed(header: &Value) -> Vec<(String, String)> {
    let text = |r: &Value, key: &str| r[key].as_str().unwrap_or_default().to_owned();
    items(&header["derived"]["columns"])
        .iter()
        .map(|r| (text(r, "name"), text(r, "expression")))
        .collect()
}

/// Verifies that the embedded recipe's `[derived]` table matches the header's derived columns; returns the count.
pub(super) fn agreed(header: &Value) -> Result<usize> {
    let derived = listed(header);
    // Only require the embedded recipe to parse when derived columns are actually present.
    match header["made"]["recipe"]["text"].as_str().map(Recipe::read) {
        Some(Ok(recipe)) if recipe.derived != derived => {
            return Err(invalid(format!("embedded [derived] recipe table does not match the header's derived columns: one was modified after writing. {}", remedy(header))))
        }
        Some(Err(e)) if !derived.is_empty() => {
            return Err(invalid(format!("embedded recipe cannot be parsed ({}), so derived columns cannot be evaluated. {}", e.line(), remedy(header))))
        }
        None if !derived.is_empty() => return Err(invalid(format!("file defines derived columns but embeds no recipe. {}", remedy(header)))),
        _ => {}
    }
    Ok(derived.len())
}

#[cfg(test)]
mod tests {
    use super::later;

    // FORMAT 10
    #[test]
    fn a_version_is_later_by_its_three_numbers() {
        assert!(
            later("15.1.0", "15.0.0") && later("16.0.0", "15.9.9") && later("15.0.10", "15.0.9")
        );
        assert!(!later("15.0.0", "15.0.0") && !later("15.0.0", "15.1.0"));
    }
}
