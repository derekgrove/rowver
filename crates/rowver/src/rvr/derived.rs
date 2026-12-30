//! The `derived` section: the columns a file keeps as the expressions that compute them, each
//! with the checksums and facts of its values. The records are checked with the header; the
//! values are worked out here a run of rows at a time, each run within one chunk of the file and
//! one file read, from the chunks of the columns they use (the chunks in one pool of threads, a
//! few ahead), and measured chunk by chunk, in row order.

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

/// Check the derived section against the file's own header (docs/FORMAT.md §10): one derived
/// column or more, each record's fields, a name no stored, sample or other derived column has,
/// an expression, a kind, and the forms of its checksums and facts.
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

/// The metadata fields an expression can read: numbers, text, and truth values.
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

/// `metadata` with each total of `recipe` standing in as 1, as a derived column is tried before every event is read.
pub fn standing_in(metadata: &mut BTreeMap<String, Constant>, recipe: &Recipe) {
    for total in &recipe.totals {
        metadata
            .entry(total.name.clone())
            .or_insert(Constant::Float(1.0));
    }
}

/// A derived column's values over the `rows` rows of `columns`, worked out a run at a time; a data error names its row.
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

/// One run of rows a derived column is worked out over: within one chunk (none: no rows) and one file.
struct Span<'h> {
    chunk: Option<usize>,
    first: usize,
    last: usize,
    sample: &'h str,
    path: &'h str,
}

impl<'h> Span<'h> {
    /// A run of no rows, in no chunk: it says only what kind each column is.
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

/// The runs of a file, in row order: each file's rows cut at the chunks' edges (FORMAT.md §7). Over
/// no rows (`hollow`, an empty file), one run of no rows a file with rows; for a file of no rows,
/// one run of no rows of its first sample, which still says what kind of column each is. Refused
/// when its files hold rows past its chunks', which its samples' rows make.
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

/// What an expression of a run sees of its sample: the sample's metadata as a press gives it, and the file.
fn metadata(header: &Value, sample: &str, path: &str) -> BTreeMap<String, Constant> {
    let mut held = header["made"]["files"][sample]["metadata"]
        .as_object()
        .map(fields)
        .unwrap_or_default();
    held.retain(|key, _| !rvr_recipe::ADDED.contains(&key.as_str()));
    held.insert("file".into(), Constant::Text(path.into()));
    held
}

/// The columns of a file an expression can name: its stored columns, a chunk at a time, and its
/// derived columns, worked out a run at a time.
struct Store<'a> {
    file: &'a Reader,
    derived: &'a [(String, String)],
    /// Each stored column's (and `sample`'s and `entry`'s) chunk read last, by name: the chunk, and its rows' values.
    chunk: RefCell<BTreeMap<String, (usize, Rc<Held>)>>,
    /// Each derived column's expression, read once.
    parsed: RefCell<BTreeMap<String, Rc<Expression>>>,
    /// The derived columns being worked out, which none of them may use.
    working: RefCell<BTreeSet<String>>,
    /// How a column an expression asked for failed, said as it is rather than as the expression's.
    failed: RefCell<Option<crate::Error>>,
    chunks: Arc<Vec<Rows>>,
}

impl<'a> Store<'a> {
    /// The store of a file's columns; with no chunks for work over no rows (`hollow`), which reads
    /// none, and for an empty file, whose chunks are never made.
    fn new(file: &'a Reader, derived: &'a [(String, String)], hollow: bool) -> Result<Self> {
        let chunks = if hollow || file.empty() {
            Arc::default()
        } else {
            file.chunks()?
        };
        Ok(Self::over(file, derived, chunks))
    }

    /// A store of a file's columns over its `chunks`, nothing read yet.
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

    /// A stored column of no rows, of the kind its record gives.
    fn none_of(record: &Value) -> Held {
        let (kind, listed) = super::columns::form(record);
        Held {
            kind: kind.into(),
            bytes: Vec::new(),
            offsets: listed.then(|| Arc::new(vec![0])),
        }
    }

    /// What a refusal calls derived column `name`: its place in the header, or for one being
    /// added, its name.
    fn place(&self, name: &str) -> String {
        match listed(self.file.header()).iter().any(|(n, _)| n == name) {
            true => format!("derived.columns[{name:?}]"),
            false => format!("derived column {name}"),
        }
    }

    /// The rows of chunk `k` of the stored column `name` (or `sample` or `entry`), read once while
    /// that chunk's runs are worked on.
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

    /// Derived column `name`'s expression, read once.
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

/// One run's rows of a file's columns, as an expression reads them: each read or worked out once.
struct Run<'s, 'a> {
    store: &'s Store<'a>,
    span: &'s Span<'s>,
    metadata: BTreeMap<String, Constant>,
    held: RefCell<BTreeMap<String, Array>>,
}

impl Columns for Run<'_, '_> {
    /// The column's rows of the run: a stored one's, from its chunk; a derived one's, worked out.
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
    /// A failure of a column the expression asked for, kept to be said as it is.
    fn failed(&self, e: crate::Error) -> rvr_recipe::Error {
        let said = rvr_recipe::problem(e.to_string());
        self.store.failed.borrow_mut().get_or_insert(e);
        said
    }

    /// Derived column `name` worked out over the run's rows; a column it uses that failed is said
    /// as it failed, and its own expression failing, in a column a newer rvr recorded, says to update.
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

/// Rows `from..to` of a column held, as an expression reads them.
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

/// A run's values as a column holds them.
fn held_of(array: &Array) -> Held {
    let (values, offsets) = match array {
        Array::Event(values) => (values, None),
        Array::Object { offsets, values } => (values, Some(offsets)),
        Array::Constant(_) => unreachable!("per_event gives one value per row"),
    };
    let mut bytes = values.to_bytes();
    // A run's lists need not begin at its first value: only the values they hold are kept.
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

/// Add the next run's rows to a column, of the kind and shape of those before.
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

/// The rows derived columns are worked out over: every row, rows `first..last` alone, or none,
/// which still says what kind of column each is.
#[derive(Clone, Copy, PartialEq)]
enum Over {
    All,
    Rows(usize, usize),
    None,
}

/// Work the derived columns `names` (with their expressions) of the store's file out over the
/// rows `over`, every one over each run, and hand `each` every run's rows of them in row order;
/// before them, when `stored` is given, its rows of `sample`, `entry` and those stored columns.
fn worked(
    store: &Store,
    names: &[(String, String)],
    over: Over,
    stored: Option<&[String]>,
    each: &mut dyn FnMut(&Span, Vec<Held>) -> Result<()>,
) -> Result<()> {
    // An empty file's rows are let go: its expressions are tried over none, so a function's name
    // is checked first, and then it is refused as empty.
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
    // The runs of one chunk are worked out together, the chunks in one pool of threads, each
    // with a store of its own, and taken here in row order.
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
    // Runs handed on with stored columns are worked out one chunk at a time.
    let workers = match stored {
        Some(_) => 1,
        None => crate::parallel::cores(),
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

/// A derived column measured: its record from its kind on, and its values when they are kept.
type Measured = (Map<String, Value>, Option<Held>);

/// The derived columns `names` over every row, their values kept when `keep`.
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

/// The derived columns `names` over the rows `over`, not measured.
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

/// A derived column after `worked`, which works each one out over one run or more.
fn worked_out(column: Option<Held>) -> Held {
    column.expect("a derived column is worked out over a run at least")
}

/// The derived columns `names` worked out over every row, each checked against the file's record
/// of it (and known to be from then on): their values, when `keep`.
fn agreeing(store: &Store, names: &[(String, String)], keep: bool) -> Result<Vec<Option<Held>>> {
    let mut out = Vec::new();
    for ((name, expression), (record, held)) in names.iter().zip(measured(store, names, keep)?) {
        agrees(store, name, expression, record)?;
        store.file.checked(name, true);
        out.push(held);
    }
    Ok(out)
}

/// The records of `derived`: one of `before` with the same name and expression, or worked out.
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

/// Derived columns of a file, worked out and each checked against the file's record of it.
pub fn columns(file: &Reader, names: &[String]) -> Result<Vec<Held>> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let derived = listed(file.header());
    let store = Store::new(file, &derived, false)?;
    let held = agreeing(&store, &named(&derived, names)?, true)?;
    Ok(held.into_iter().map(worked_out).collect())
}

/// Each derived column `names` asks for, with its expression.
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
                    let hint = match known.is_empty() {
                        true => "the file has no derived columns".into(),
                        false => format!("available derived columns: {}", known.join(", ")),
                    };
                    invalid(format!("no derived column named {name} ({hint})"))
                })
        })
        .collect()
}

/// Every row of a file a run at a time to `each`: sample, entry, `stored`, then the derived columns, checked first.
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

/// Require derived column `name`'s record to be what working it out here gave, `again`.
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
    // A jagged record's only number is its content's count.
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
    // A newer rvr's record is not to be replaced by this rowver's: it says to update too.
    if let Some(hint) = unread(header) {
        let other = match header["made"]["toolchain"]["program"].as_str() {
            Some("rvr") => "a newer rvr",
            _ => "the program that made it",
        };
        return Err(invalid(format!("{differs}: its header was changed, or {other} works the expression out otherwise. {hint}")));
    }
    // rvr derive changes only a file whose derived columns are what it records: a press of the study
    // the file carries (with the derived columns rvr derive added to it) makes it again.
    let path = crate::shell(&file.path().display().to_string());
    Err(invalid(format!("{differs}: its header was changed, or the rowver that wrote it works the expression out differently. rvr reproduce {path} presses the study it carries again, as this rowver works it out, and compares the two (with --study FOLDER, the folder its lock's relative paths are from).")))
}

/// Rows `from..to` of derived columns `names` of a file, each checked against its record first (once an open file).
pub fn slice(file: &Reader, names: &[String], from: usize, to: usize) -> Result<Vec<Held>> {
    file.within(&names.join(", "), from, to)?;
    let derived = listed(file.header());
    let store = Store::new(file, &derived, from >= to)?;
    let wanted = named(&derived, names)?;
    if from >= to {
        return kept(&store, &wanted, Over::None);
    }
    // A record is of every row, so each column is worked out over every row once to check it.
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

/// An empty file's derived columns, worked out over no rows: each of its record's kind and shape
/// (its checksums and facts are of the rows the file no longer holds); how many.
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

/// Check a file's derived columns against the recipe it carries and its records, a run at a
/// time, none held whole; how many.
pub fn checked(file: &Reader) -> Result<usize> {
    let derived = listed(file.header());
    if agreed(file.header())? == 0 {
        return Ok(0);
    }
    let store = Store::new(file, &derived, false)?;
    agreeing(&store, &derived, false)?;
    Ok(derived.len())
}

/// Return a remediation hint when a derived column fails in a file written by a newer or different tool.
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

/// Append a note that stored columns remain readable when a newer derived expression fails.
fn unread(header: &Value) -> Option<String> {
    newer(header).map(|update| format!("{update} Stored columns can still be read by name."))
}

/// Remediation hint when a file's recipe or derived columns cannot be evaluated.
pub fn remedy(header: &Value) -> String {
    newer(header).unwrap_or_else(|| "Re-press the study.".into())
}

/// Whether version `made` comes after `this`, each MAJOR.MINOR.PATCH (a part that is no number
/// counts as 0), by their three numbers.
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

/// A file's derived columns, by name and expression, as its header records them.
pub fn listed(header: &Value) -> Vec<(String, String)> {
    let text = |r: &Value, key: &str| r[key].as_str().unwrap_or_default().to_owned();
    items(&header["derived"]["columns"])
        .iter()
        .map(|r| (text(r, "name"), text(r, "expression")))
        .collect()
}

/// Check that the recipe a header carries lists its derived columns; how many there are.
pub(super) fn agreed(header: &Value) -> Result<usize> {
    let derived = listed(header);
    // A recipe this rowver cannot read is checked only when there are derived columns to work out.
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
