//! Recipe document loader and validator for `recipe.toml`: parses defines, event cuts,
//! stored columns, sample totals, and derived columns.
//!
//! ```toml
//! format = "rvr-recipe"
//! version = 1
//!
//! [define]
//! good_muon = "Muon_pt > 15 and Muon_tightId"
//!
//! [keep]
//! two_muons = "count(good_muon) == 2"
//! hem = { if = "sample.year == 2018", apply = "count(Jet_pt[Jet_eta < -1.3] > 30) == 0" }
//!
//! [columns]
//! branches = ["Muon_pt", "MET", "genWeight"]
//! ht = "sum(Jet_pt)"
//! rho = "branch(sample.rho)"
//!
//! [totals]
//! sumw = "genWeight"
//!
//! [derived]
//! met_over_ht = "MET / ht"
//! weight = "genWeight / sample.sumw"
//! ```
//!
//! See this crate's README for the complete specification of tables, keys, and functions.

use crate::check::{Checks, Sort};
use crate::parse::{parse, parsed, Expression};
use crate::{problem, Result};
use std::collections::{BTreeMap, BTreeSet};
use toml::{Table, Value};

/// A named selection cut in `[keep]`; an event must pass every applicable cut to be kept.
#[derive(Clone, Debug, PartialEq)]
pub struct Cut {
    pub name: String,
    /// Optional sample-level condition restricting which samples this cut applies to.
    pub when: Option<Expression>,
    pub pass: Expression,
}

impl Cut {
    /// Iterate over this cut's expressions (`when` if present, followed by `pass`).
    pub fn expressions(&self) -> impl Iterator<Item = &Expression> {
        self.when.iter().chain([&self.pass])
    }
}

/// An entry in `[totals]`: summed across all read events before cuts, or over an auxiliary `tree`.
#[derive(Clone, Debug, PartialEq)]
pub struct Total {
    pub name: String,
    pub value: Expression,
    pub tree: Option<String>,
}

/// Parsed and statically checked `recipe.toml`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Recipe {
    pub title: Option<String>,
    /// Optional `chunk_rows` override for `.rvr` chunk sizing (`docs/FORMAT.md` §7).
    pub chunk_rows: Option<usize>,
    /// Named expression aliases from `[define]` (not written to the `.rvr` file).
    pub defines: BTreeMap<String, Expression>,
    /// Event cuts from `[keep]` in file order (defining cutflow order).
    pub keep: Vec<Cut>,
    /// Stored per-event columns from `[columns]` in file order.
    pub columns: Vec<(String, Expression)>,
    /// Explicit output storage types specified via `{ value = ..., stored = ... }`.
    pub stored: BTreeMap<String, crate::Kind>,
    /// Pre-cut or auxiliary-tree totals from `[totals]` in file order.
    pub totals: Vec<Total>,
    /// Derived columns from `[derived]` in file order as `(name, raw_expression)`.
    pub derived: Vec<(String, String)>,
    /// `[define]` names in declaration order paired with their expanded nesting depth.
    pub depths: Vec<(String, usize)>,
}

/// Default rows per chunk when `chunk_rows` is omitted (`docs/FORMAT.md` §7).
pub const CHUNK_ROWS: usize = 65_536;

/// Inclusive `(min, max)` bounds allowed for `chunk_rows` (`docs/FORMAT.md` §3).
pub const CHUNK_BOUNDS: (usize, usize) = (1_024, 16_777_216);

/// Reserved per-row field names that cannot be used for user columns.
pub const RESERVED: [&str; 3] = ["sample", "entry", "file"];

/// Press-generated per-sample metadata keys that expressions cannot read and columns cannot shadow.
pub const ADDED: [&str; 3] = ["events_read", "events_total", "events_missing"];

/// Return true if `name` is reserved (either in [`RESERVED`] or [`ADDED`]).
pub fn taken(name: &str) -> bool {
    RESERVED.contains(&name) || ADDED.contains(&name)
}

/// Format all reserved column names (`RESERVED` and `ADDED`) as a human-readable list.
pub fn given() -> String {
    let names: Vec<&str> = RESERVED.iter().chain(&ADDED).copied().collect();
    format!(
        "{} or {}",
        names[..names.len() - 1].join(", "),
        names[names.len() - 1]
    )
}

/// Return true if `text` parses as a single bare identifier matching `text`.
pub fn plain(text: &str) -> bool {
    matches!(parse(text), Ok(Expression::Name(name)) if name == text)
}

/// Collect all identifiers and string literals mentioned in `expression` (including `branch('...')` targets).
pub fn names(expression: &Expression, found: &mut BTreeSet<String>) {
    gather(expression, found, true, false);
}

/// Collect all bare identifiers (branches and `[define]` names) referenced in `expression`.
pub fn uses(expression: &Expression, found: &mut BTreeSet<String>) {
    gather(expression, found, false, false);
}

/// Collect all column names read by `expression` (bare identifiers plus literal `branch('...')` targets).
pub fn reads(expression: &Expression, found: &mut BTreeSet<String>) {
    gather(expression, found, false, true);
}

/// For dynamic `branch(...)` calls with non-literal arguments, collect referenced `sample.*` fields and candidate names/literals.
pub fn branch_names(
    expression: &Expression,
    fields: &mut BTreeSet<String>,
    texts: &mut BTreeSet<String>,
) {
    match expression {
        Expression::Call(function, arguments)
            if function == "branch" && named(arguments).is_none() =>
        {
            for argument in arguments {
                fields_of(argument, fields);
                gather(argument, texts, true, false);
            }
        }
        _ => expression
            .children()
            .for_each(|child| branch_names(child, fields, texts)),
    }
}

/// Return the single literal string argument of a call such as `branch('Jet.pt')`, if present.
fn named(arguments: &[Expression]) -> Option<&String> {
    match arguments {
        [Expression::Constant(crate::Constant::Text(held))] => Some(held),
        _ => None,
    }
}

/// Walk `expression`, collecting bare names and optionally string literals (`text`) or `branch('...')` literals (`branches`).
fn gather(expression: &Expression, found: &mut BTreeSet<String>, text: bool, branches: bool) {
    let held = match expression {
        Expression::Constant(crate::Constant::Text(held)) if text => Some(held),
        Expression::Name(name) => Some(name),
        Expression::Call(function, arguments) if branches && function == "branch" => {
            named(arguments)
        }
        _ => None,
    };
    match held {
        Some(held) => drop(found.insert(held.clone())),
        None => expression
            .children()
            .for_each(|child| gather(child, found, text, branches)),
    }
}

/// Collect all `sample.<KEY>` metadata field names referenced in `expression`.
pub fn fields_of(expression: &Expression, found: &mut BTreeSet<String>) {
    match expression {
        Expression::Sample(field) => drop(found.insert(field.clone())),
        _ => expression
            .children()
            .for_each(|child| fields_of(child, found)),
    }
}

/// Collect all constant comparisons (`==`, `!=`, `in [...]`) against `sample.*` fields as `(field, is_not_equal, values)`.
pub fn compared(expression: &Expression, found: &mut Vec<(String, bool, Vec<crate::Constant>)>) {
    use crate::Operator;
    use Expression::{Binary, Constant, In, Sample};
    match expression {
        Binary(operator @ (Operator::Equal | Operator::NotEqual), left, right) => {
            match (&**left, &**right) {
                (Sample(field), Constant(value)) | (Constant(value), Sample(field)) => {
                    found.push((
                        field.clone(),
                        *operator == Operator::NotEqual,
                        vec![value.clone()],
                    ))
                }
                _ => {}
            }
        }
        In(left, list) => {
            let fixed: Option<Vec<_>> = list
                .iter()
                .map(|member| match member {
                    Constant(value) => Some(value.clone()),
                    _ => None,
                })
                .collect();
            if let (Sample(field), Some(values)) = (&**left, fixed) {
                found.push((field.clone(), false, values));
            }
        }
        _ => {}
    }
    expression
        .children()
        .for_each(|child| compared(child, found));
}

/// Return true if `expression` calls `branch(...)` with a non-literal (e.g. `sample.KEY`) argument.
fn by_sample(expression: &Expression) -> bool {
    matches!(expression, Expression::Call(function, arguments) if function == "branch" && named(arguments).is_none())
        || expression.children().any(by_sample)
}

/// Format a TOML syntax error with its line number and a fallback description for empty parser messages.
fn unparsed(text: &str, error: &toml::de::Error) -> String {
    let line = error.span().map(|span| {
        let before = &text.as_bytes()[..span.start.min(text.len())];
        before.iter().filter(|byte| **byte == b'\n').count() + 1
    });
    let found = match error.message().trim() {
        "" => "a name has no value after its =",
        said => said,
    };
    match line {
        Some(line) => format!("The recipe is not valid TOML, line {line}: {found}"),
        None => format!("The recipe is not valid TOML: {found}"),
    }
}

/// Allowed top-level keys in `recipe.toml`.
const TOP: [&str; 9] = [
    "format",
    "version",
    "title",
    "chunk_rows",
    "define",
    "keep",
    "columns",
    "totals",
    "derived",
];

/// Required top-level tables in `recipe.toml`, in canonical order.
pub const TABLES: [&str; 5] = ["define", "keep", "columns", "totals", "derived"];

/// Format bracketed table names joined with commas and `word` (e.g., `"[define], [keep] and [totals]"`).
fn listed(tables: &[&str], word: &str) -> String {
    let named: Vec<String> = tables.iter().map(|table| format!("[{table}]")).collect();
    match named.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} {word} {last}", rest.join(", ")),
        _ => named.concat(),
    }
}

/// Format an error message listing missing required tables and how to add them.
fn lacks(missing: &[&str]) -> String {
    let add = match missing {
        [one] => format!("Add the line [{one}]."),
        _ => format!("Add {}, each on a line of its own.", listed(missing, "and")),
    };
    format!("A recipe has no {} table: every recipe has its five tables, {}, each written even when it is empty. {add}", listed(missing, "or"), listed(&TABLES, "and"))
}

/// Result of parsing and statically checking a single expression.
struct Checked {
    expression: Expression,
    sort: Sort,
    depth: usize,
    said: Vec<String>,
}

/// Parse and statically check `text` using the known identifier `sorts` and nesting `depths`.
fn checked(
    text: &str,
    sorts: &BTreeMap<String, Sort>,
    depths: &BTreeMap<String, usize>,
) -> Result<Checked> {
    let (expression, depth) = parsed(text, &|name| depths.get(name).copied().unwrap_or(1))?;
    let mut checks = Checks {
        sorts,
        said: Vec::new(),
    };
    let sort = checks.sort(&expression);
    Ok(Checked {
        expression,
        sort,
        depth,
        said: checks.said,
    })
}

/// Mutable state accumulated while parsing and validating a `recipe.toml` document.
struct Reading {
    said: Vec<String>,
    /// Required top-level tables absent from the document.
    lacking: Vec<&'static str>,
    /// Static sort inferred for each `[define]` alias seen so far.
    sorts: BTreeMap<String, Sort>,
    /// Expanded nesting depth of each `[define]` or `[derived]` name seen so far.
    depths: BTreeMap<String, usize>,
}

impl Reading {
    /// Record an error prefixed with its location `place`.
    fn say(&mut self, place: &str, said: impl std::fmt::Display) {
        self.said.push(format!("{place}: {said}"));
    }

    /// Parse and statically check a TOML string value at `place`, returning `(expr, sort, depth)`.
    fn expression(&mut self, value: &Value, place: &str) -> Option<(Expression, Sort, usize)> {
        let Some(text) = value.as_str() else {
            self.said
                .push(format!("{place} must be an expression in quotes"));
            return None;
        };
        match checked(text, &self.sorts, &self.depths) {
            Ok(checked) => {
                for said in checked.said {
                    self.say(place, said);
                }
                Some((checked.expression, checked.sort, checked.depth))
            }
            Err(error) => {
                self.say(place, error.0);
                None
            }
        }
    }

    /// Record an error if `name` at `place` is not a plain identifier or collides with reserved names.
    fn nameable(&mut self, name: &str, place: &str, what: &str, example: &str) {
        if !plain(name) || taken(name) {
            let given = given();
            self.say(
                place,
                format!("{what} is named with one plain name, such as {example}, and not {given}"),
            );
        }
    }

    /// Look up table `key` in `root`, recording an error if present with a non-table value.
    fn table<'a>(&mut self, root: &'a Table, key: &str) -> Option<&'a Table> {
        match root.get(key) {
            None => None,
            Some(Value::Table(table)) => Some(table),
            Some(_) => {
                self.said.push(format!("[{key}] must be a table"));
                None
            }
        }
    }

    /// Record an error for every key in `found` that is not in `allowed`.
    fn only(&mut self, found: &Table, allowed: &[&str], place: &str) {
        for key in found.keys().filter(|key| !allowed.contains(&key.as_str())) {
            self.said.push(crate::unknown(place, key, allowed));
        }
    }
}

impl Recipe {
    /// Return true if `expression` directly selects a single branch (either an undefined identifier or `branch(...)`).
    pub fn alone(&self, expression: &Expression) -> bool {
        match expression {
            Expression::Name(name) => !self.defines.contains_key(name),
            Expression::Call(function, _) => function == "branch",
            _ => false,
        }
    }

    /// Return true if `[columns]` entry `column` preserves input NaN bit patterns (unconverted direct branch copy, `docs/FORMAT.md` §4).
    pub fn keeps_bits(&self, column: &str, expression: &Expression) -> bool {
        self.alone(expression) && !self.stored.contains_key(column)
    }

    /// Return the configured `chunk_rows`, or [`CHUNK_ROWS`] if unset.
    pub fn chunk_rows(&self) -> usize {
        self.chunk_rows.unwrap_or(CHUNK_ROWS)
    }

    /// Parse and statically validate a `recipe.toml` string, collecting all diagnostics across lines.
    pub fn read(text: &str) -> Result<Self> {
        let root: Table = text
            .parse()
            .map_err(|error: toml::de::Error| problem(unparsed(text, &error)))?;
        let mut reading = Reading {
            said: Vec::new(),
            lacking: Vec::new(),
            sorts: BTreeMap::new(),
            depths: BTreeMap::new(),
        };
        let recipe = reading.recipe(&root);
        if reading.said.is_empty() {
            Ok(recipe)
        } else {
            Err(crate::Error(
                reading.said.join("\n"),
                None,
                crate::Cause::Lacking(reading.lacking),
            ))
        }
    }

    /// Parse and statically check a standalone expression in the context of this recipe's `[define]` table.
    pub fn expression(&self, text: &str) -> Result<Expression> {
        // Compute static sorts for `[define]` entries in declaration order (each only sees earlier ones).
        let mut sorts = BTreeMap::new();
        for (name, _) in &self.depths {
            let sort = Checks {
                sorts: &sorts,
                said: Vec::new(),
            }
            .sort(&self.defines[name]);
            sorts.insert(name.clone(), sort);
        }
        let depths = self.depths.iter().cloned().collect();
        let checked = checked(text, &sorts, &depths)?;
        if checked.said.is_empty() {
            Ok(checked.expression)
        } else {
            Err(problem(checked.said.join("\n")))
        }
    }
}

impl Reading {
    /// Parse all sections of `root` into a [`Recipe`], collecting any validation errors.
    fn recipe(&mut self, root: &Table) -> Recipe {
        self.only(root, &TOP, "A recipe");
        if root.get("format").and_then(Value::as_str) != Some("rvr-recipe")
            || root.get("version").and_then(Value::as_integer) != Some(1)
        {
            self.said
                .push("A recipe starts with format = \"rvr-recipe\" and version = 1".into());
        }
        self.lacking = TABLES
            .into_iter()
            .filter(|table| !root.contains_key(*table))
            .collect();
        if !self.lacking.is_empty() {
            self.said.push(lacks(&self.lacking));
        }
        let mut recipe = Recipe::default();
        match root.get("title") {
            None => {}
            Some(Value::String(title)) => recipe.title = Some(title.clone()),
            Some(_) => self
                .said
                .push("title must be text, as title = \"my study\"".into()),
        }
        let (fewest, most) = (CHUNK_BOUNDS.0 as i64, CHUNK_BOUNDS.1 as i64);
        match root.get("chunk_rows") {
            None => {}
            Some(Value::Integer(rows)) if (fewest..=most).contains(rows) => recipe.chunk_rows = Some(*rows as usize),
            Some(_) => self.said.push("chunk_rows must be a whole number from 1,024 to 16,777,216, the rows of one chunk of the file's arrays (FORMAT.md §7): leave it out for 65,536".into()),
        }
        self.defines(root, &mut recipe);
        self.keep(root, &mut recipe);
        let before = self.said.len();
        self.columns(root, &mut recipe);
        if recipe.columns.is_empty() && self.said.len() == before {
            self.said.push("The recipe stores nothing: under [columns], list branches (branches = [\"MET_pt\"]) or name computed columns (ht = \"sum(Jet_pt)\")".into());
        }
        self.totals(root, &mut recipe);
        // A total is known once every event is read: only a derived column may use one.
        let total = |expression: &Expression| {
            let mut fields = BTreeSet::new();
            fields_of(expression, &mut fields);
            fields
                .into_iter()
                .find(|field| recipe.totals.iter().any(|t| &t.name == field))
        };
        let places: Vec<(String, &Expression)> = recipe
            .defines
            .iter()
            .map(|(name, e)| (format!("[define] {name}"), e))
            .chain(recipe.keep.iter().flat_map(|cut| {
                cut.expressions()
                    .map(move |e| (format!("[keep] {}", cut.name), e))
            }))
            .chain(
                recipe
                    .columns
                    .iter()
                    .map(|(name, e)| (format!("[columns] {name}"), e)),
            )
            .chain(
                recipe
                    .totals
                    .iter()
                    .map(|t| (format!("[totals] {}", t.name), &t.value)),
            )
            .collect();
        for (place, expression) in places {
            if let Some(field) = total(expression) {
                self.said.push(format!("{place} uses sample.{field}, a total of [totals], known only once every event is read: use it under [derived]"));
            }
        }
        self.derived(root, &mut recipe);
        recipe
    }

    /// `[define]`: names for expressions, each using only the names above it.
    fn defines(&mut self, root: &Table, recipe: &mut Recipe) {
        let Some(defines) = self.table(root, "define") else {
            return;
        };
        let every: BTreeSet<&String> = defines.keys().collect();
        let mut above: BTreeSet<&String> = BTreeSet::new();
        for (name, value) in defines {
            let place = format!("[define] {name}");
            if !plain(name) || name == "sample" {
                self.say(
                    &place,
                    "a defined name is one plain name an expression can use, such as good_muon",
                );
            }
            if let Some((value, sort, depth)) = self.expression(value, &place) {
                let mut used = BTreeSet::new();
                uses(&value, &mut used);
                for later in used
                    .iter()
                    .filter(|used| every.contains(used) && !above.contains(used))
                {
                    let itself = if later == name {
                        ", itself"
                    } else {
                        ", which is defined below it"
                    };
                    self.said.push(format!("{place} uses {later}{itself}: a defined name may use only the names defined above it"));
                }
                self.sorts.insert(name.clone(), sort);
                self.depths.insert(name.clone(), depth);
                recipe.depths.push((name.clone(), depth));
                recipe.defines.insert(name.clone(), value);
            }
            above.insert(name);
        }
    }

    /// `[keep]`: the cuts, in order, each a condition or `{ if, apply }`.
    fn keep(&mut self, root: &Table, recipe: &mut Recipe) {
        let Some(keep) = self.table(root, "keep") else {
            return;
        };
        for (name, value) in keep {
            let place = format!("[keep] {name}");
            if !plain(name) {
                self.say(
                    &place,
                    "a cut is named with one plain name, such as two_muons",
                );
            }
            let (when, pass) = match value {
                Value::Table(cut) => {
                    self.only(cut, &["if", "apply"], &place);
                    let when = cut
                        .get("if")
                        .map(|when| self.condition(when, &format!("{place} if")));
                    let pass = match cut.get("apply") {
                        Some(pass) => self.condition(pass, &place),
                        None => {
                            self.said.push(format!("{place} needs apply = \"…\": the cut, for the samples its if is true for"));
                            None
                        }
                    };
                    match when {
                        Some(None) => (None, None),
                        when => (when.flatten(), pass),
                    }
                }
                Value::String(_) => (None, self.condition(value, &place)),
                _ => {
                    self.said.push(format!(
                        "{place} must be a condition in quotes, or {{ if = \"…\", apply = \"…\" }}"
                    ));
                    (None, None)
                }
            };
            if let Some(pass) = pass {
                recipe.keep.push(Cut {
                    name: name.clone(),
                    when,
                    pass,
                });
            }
        }
    }

    /// A cut's condition: an expression that gives a true-or-false value.
    fn condition(&mut self, value: &Value, place: &str) -> Option<Expression> {
        let (expression, sort, _) = self.expression(value, place)?;
        if let Some(said) = crate::check::untrue(sort, "A cut's condition") {
            self.say(place, said);
        }
        Some(expression)
    }

    /// `[columns]`: the branches stored as they are, and the columns computed.
    fn columns(&mut self, root: &Table, recipe: &mut Recipe) {
        let Some(columns) = self.table(root, "columns") else {
            return;
        };
        // How many columns have each name.
        let mut named: BTreeMap<String, usize> = BTreeMap::new();
        for (name, value) in columns {
            if name == "branches" {
                let Some(list) = value.as_array() else {
                    self.said.push("[columns] branches must be a list of branch names, as branches = [\"MET_pt\"]".into());
                    continue;
                };
                for branch in list {
                    let Some(branch) = branch.as_str().filter(|branch| !branch.is_empty()) else {
                        self.said.push(format!("[columns] branches must be a list of branch names, and {branch} is not one"));
                        continue;
                    };
                    if taken(branch) {
                        self.said.push(format!("[columns] branches lists {branch}, a name every row or sample has already ({}): store the branch under another name, as {branch}_branch = \"branch('{branch}')\"", given()));
                    }
                    if recipe.defines.contains_key(branch) {
                        self.said.push(format!("[columns] branches lists {branch}, a name [define] gives an expression: list branches only, and store the expression as a column of its own, such as {branch}_stored = \"{branch}\""));
                    }
                    *named.entry(branch.to_owned()).or_default() += 1;
                    recipe
                        .columns
                        .push((branch.to_owned(), Expression::Name(branch.to_owned())));
                }
                continue;
            }
            let place = format!("[columns] {name}");
            *named.entry(name.clone()).or_default() += 1;
            self.nameable(name, &place, "a column", "ht");
            let value = match value {
                Value::Table(column) => {
                    self.only(column, &["value", "stored"], &place);
                    if let Some(kind) = column.get("stored") {
                        match kind.as_str().map(crate::Kind::named) {
                            Some(Ok(kind)) => drop(recipe.stored.insert(name.clone(), kind)),
                            Some(Err(e)) => self.say(&format!("{place} stored"), e.0),
                            None => self.said.push(format!(
                                "{place} stored must be a number kind in quotes, such as \"i4\""
                            )),
                        }
                    }
                    match column.get("value") {
                        Some(value) => value,
                        None => {
                            self.said.push(format!(
                                "{place} needs value = \"…\": the expression it stores"
                            ));
                            continue;
                        }
                    }
                }
                value => value,
            };
            if let Some((expression, sort, _)) = self.expression(value, &place) {
                if sort == Sort::Text {
                    self.say(
                        &place,
                        "a column holds numbers or true-or-false values, not text",
                    );
                }
                recipe.columns.push((name.clone(), expression));
            }
        }
        for (name, _) in named.iter().filter(|(_, times)| **times > 1) {
            self.said.push(format!(
                "Two columns are named {name}: give one another name"
            ));
        }
    }

    /// `[totals]`: sums over every event read, or over another tree of each file.
    fn totals(&mut self, root: &Table, recipe: &mut Recipe) {
        let Some(totals) = self.table(root, "totals") else {
            return;
        };
        for (name, value) in totals {
            let place = format!("[totals] {name}");
            self.nameable(name, &place, "a total", "sumw");
            if recipe.columns.iter().any(|(n, _)| n == name) || recipe.defines.contains_key(name) {
                self.say(&place, format!("{name} is already the name of a column or a line of [define]; give the total another"));
            }
            let (value, tree) = match value {
                Value::Table(line) => {
                    self.only(line, &["value", "tree"], &place);
                    let tree = line.get("tree").and_then(|tree| {
                        match tree.as_str().filter(|tree| !tree.is_empty()) {
                            Some(tree) => Some(tree.to_owned()),
                            None => {
                                self.said.push(format!(
                                    "{place} tree must name a tree of each file, such as \"Runs\""
                                ));
                                None
                            }
                        }
                    });
                    match line.get("value") {
                        Some(value) => (value, tree),
                        None => {
                            self.said
                                .push(format!("{place} needs a value: what is summed"));
                            continue;
                        }
                    }
                }
                value => (value, None),
            };
            let Some((value, sort, _)) = self.expression(value, &place) else {
                continue;
            };
            if sort == Sort::Text {
                self.say(&place, "a total sums numbers, not text");
            }
            let mut used = BTreeSet::new();
            uses(&value, &mut used);
            if let (Some(tree), Some(defined)) = (
                &tree,
                used.iter().find(|used| recipe.defines.contains_key(*used)),
            ) {
                self.said.push(format!("{place} reads the tree {tree}, and {defined} is a line of [define], over the events read: name that tree's branches"));
            }
            recipe.totals.push(Total {
                name: name.clone(),
                value,
                tree,
            });
        }
    }

    /// Parse `[derived]`: expressions evaluated over stored columns and earlier derived columns.
    fn derived(&mut self, root: &Table, recipe: &mut Recipe) {
        let Some(derived) = self.table(root, "derived") else {
            return;
        };
        // Derived columns cannot see `[define]` aliases; reset depth tracking so stored columns have depth 1.
        self.sorts.clear();
        self.depths.clear();
        let mut held: BTreeSet<String> = recipe
            .columns
            .iter()
            .map(|(name, _)| name.clone())
            .collect();
        let every: BTreeSet<&String> = derived.keys().collect();
        for (name, value) in derived {
            let place = format!("[derived] {name}");
            self.nameable(name, &place, "a derived column", "ht_over_met");
            if held.contains(name)
                || recipe.defines.contains_key(name)
                || recipe.totals.iter().any(|t| &t.name == name)
            {
                self.say(&place, format!("{name} is already the name of a column, a total or a line of [define]; give the derived column another"));
            }
            let Some((parsed, _, depth)) = self.expression(value, &place) else {
                held.insert(name.clone());
                continue;
            };
            self.depths.insert(name.clone(), depth);
            if by_sample(&parsed) {
                self.say(&place, "branch(sample.KEY) names another column for each sample, which a derived column cannot be checked against before the press: name the column, as branch('Jet.pt')");
            }
            let mut used = BTreeSet::new();
            reads(&parsed, &mut used);
            for missing in used.iter().filter(|used| !held.contains(*used)) {
                let why = if recipe.defines.contains_key(missing) {
                    format!("{missing} is a line of [define], which the file does not keep")
                } else if missing == name {
                    format!("{missing} is this derived column itself")
                } else if every.contains(missing) {
                    format!("{missing} is a derived column below it")
                } else {
                    format!("the file does not store {missing}")
                };
                self.said.push(format!("{place} uses {missing}, but {why}: a derived column uses only the columns the file stores, under [columns], and the derived columns above it"));
            }
            held.insert(name.clone());
            recipe
                .derived
                .push((name.clone(), value.as_str().unwrap_or_default().to_owned()));
        }
    }
}
