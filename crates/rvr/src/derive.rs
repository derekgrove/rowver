//! `rvr derive FILE`: adds, drops, or renames derived columns on a pressed file while keeping
//! its embedded recipe in sync; evaluation itself lives in `rowver::rvr::derived`.

use crate::options::Options;
use rowver::rvr::derived::records;
use rowver::rvr::{items, names};
use rvr_recipe::{parse, plain, reads, Recipe, RESERVED};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::Path;

pub(crate) const USAGE: &str = "usage:
  rvr derive FILE 'NAME = EXPRESSION'...
      add derived columns to a pressed file: each kept as its expression over the file's columns
  rvr derive FILE --drop NAME...
      remove derived columns
  rvr derive FILE --rename OLD NEW
      give a derived column another name; its expression stays as it is";

/// Removes derived columns `names` from `header` and its embedded recipe `[derived]` table
/// (used when a press drops failed derived columns while preserving stored columns).
pub(crate) fn without(header: &mut Value, names: &[String]) -> Result<(), String> {
    let text = header["made"]["recipe"]["text"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let recipe = Recipe::read(&text).map_err(|e| e.line())?;
    let kept: Vec<(String, String)> = recipe
        .derived
        .iter()
        .filter(|(name, _)| !names.contains(name))
        .cloned()
        .collect();
    // Fall back to regenerating the TOML document if `[derived]` is not formatted one entry per line.
    let text = edited(
        &text,
        &|lines, table| drop_lines(lines, table, names),
        &kept,
    )
    .or_else(|_| written_again(&text, &recipe, &kept))?;
    carry(header, &text)?;
    let mut records = items(&header["derived"]["columns"]).to_vec();
    records.retain(|record| !names.iter().any(|name| record["name"] == name.as_str()));
    record(header, records);
    Ok(())
}

/// Updates `header["made"]["recipe"]["text"]` and recomputes `made.recipe.sha256` and `made.sha256`.
fn carry(header: &mut Value, text: &str) -> Result<(), String> {
    let made = &mut header["made"];
    made["recipe"]["text"] = text.into();
    made["recipe"]["sha256"] = rowver::write::text_checksum(text).into();
    let checksum = rowver::write::made_checksum(made).map_err(|e| e.to_string())?;
    made["sha256"] = checksum.into();
    Ok(())
}

/// Updates `header["derived"]`, removing the key when `records` is empty.
fn record(header: &mut Value, records: Vec<Value>) {
    let root = header.as_object_mut().expect("a header is an object");
    if records.is_empty() {
        root.shift_remove("derived");
    } else {
        root.insert("derived".into(), json!({ "columns": records }));
    }
}

/// Formats `text` as a single-line TOML basic string (matching JSON escapes plus `\u007F` for DEL).
fn one_line(text: &str) -> String {
    serde_json::Value::from(text)
        .to_string()
        .replace('\u{7f}', "\\u007F")
}

/// Formats `name` as a bare TOML key when legal, otherwise as a quoted key.
fn key(name: &str) -> String {
    let bare = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    if !name.is_empty() && name.chars().all(bare) {
        name.to_owned()
    } else {
        toml::Value::from(name).to_string()
    }
}

/// Regenerates `text` from parsed TOML with `[derived]` replaced by `kept`, verifying semantic equivalence.
fn written_again(text: &str, recipe: &Recipe, kept: &[(String, String)]) -> Result<String, String> {
    let mut root: toml::Table = text.parse().map_err(|e: toml::de::Error| e.to_string())?;
    let derived = kept.iter().cloned();
    let derived = derived.map(|(name, expression)| (name, toml::Value::from(expression)));
    root.insert("derived".into(), derived.collect::<toml::Table>().into());
    let line = |(name, value): (&String, &toml::Value)| format!("{} = {value}\n", key(name));
    let own = root.iter().filter(|(_, value)| !value.is_table());
    let mut out: String = own.map(line).collect();
    for (name, value) in &root {
        if let Some(table) = value.as_table() {
            out.push_str(&format!("\n[{}]\n", key(name)));
            out.extend(table.iter().map(line));
        }
    }
    // Preserve CRLF line endings if the original recipe used them.
    if text.contains("\r\n") {
        out = out.replace('\n', "\r\n");
    }
    match Recipe::read(&out) {
        Ok(again) if again == (Recipe { derived: kept.to_vec(), ..recipe.clone() }) => Ok(out),
        _ => Err("rvr could not write the recipe the file carries again without those derived columns, reading as the same recipe".into()),
    }
}

/// Signs `header` with `signer` if a signing key is configured.
pub(crate) fn signed(header: &mut Value, signer: Option<&[u8; 32]>) -> Result<(), String> {
    match signer {
        Some(secret) => rowver::sign::sign(header, secret)
            .map_err(|e| format!("the file could not be signed with your key: {e}")),
        None => Ok(()),
    }
}

/// Signs `header` and validates it with `checked_to_write` before writing a new file.
pub(crate) fn sealed(header: &mut Value, signer: Option<&[u8; 32]>) -> Result<(), String> {
    signed(header, signer)?;
    let text = serde_json::to_vec(header).map_err(|e| e.to_string())?;
    rowver::rvr::checked_to_write(&text)
        .map(drop)
        .map_err(|e| e.to_string())
}

/// Signs, validates, and writes `from` to `to` with replacement `header`.
pub(crate) fn rewritten(
    from: &Path,
    to: &Path,
    header: &mut Value,
    signer: Option<&[u8; 32]>,
) -> Result<(), String> {
    sealed(header, signer)
        .map_err(|why| format!("{} could not be written: {why}", to.display()))?;
    rowver::write::rewrite(from, to, header).map_err(|e| e.to_string())
}

/// Removes the lines for `names` from `[derived]` in `lines`.
fn drop_lines(
    lines: &mut Vec<String>,
    table: (usize, usize),
    names: &[String],
) -> Result<(), String> {
    let gone: Result<BTreeSet<usize>, String> = names
        .iter()
        .map(|name| line_of(lines, table, name))
        .collect();
    for at in gone?.into_iter().rev() {
        lines.remove(at);
    }
    Ok(())
}

/// Checks that `name` is a valid, unused derived column identifier in `header` and `recipe`.
fn free(header: &Value, recipe: &Recipe, name: &str, path: &Path) -> Result<(), String> {
    if !plain(name) || RESERVED.contains(&name) {
        return Err(format!(
            "{name:?} is not a name a derived column can have: one plain name, such as ht_over_met"
        ));
    }
    let has = |key: &str| names(&header["data"][key]).any(|held| held == name);
    let added = rvr_recipe::ADDED;
    let mut samples = header["made"]["files"]
        .as_object()
        .into_iter()
        .flat_map(|files| files.values());
    let keyed = samples.any(|sample| sample["metadata"].get(name).is_some());
    let whose = if has("cols") {
        format!("a stored column of {}", path.display())
    } else if recipe.derived.iter().any(|(n, _)| n == name) {
        format!("a derived column of {}", path.display())
    } else if recipe.defines.contains_key(name) {
        format!(
            "a line of [define] in the recipe {} carries",
            path.display()
        )
    } else if has("sample_cols") || added.contains(&name) || keyed {
        format!(
            "a sample column or metadata key of {}, or of one rvr press gives every sample ({})",
            path.display(),
            added.join(", ")
        )
    } else {
        return Ok(());
    };
    Err(format!(
        "{name} is already the name of {whose}: give the derived column another name"
    ))
}

/// Runs `rvr derive` and returns its exit code (2 for invalid arguments).
pub fn main(options: &Options) -> u8 {
    let (path, change) = match asked(options) {
        Ok(asked) => asked,
        Err(why) => return crate::wrong("derive", &why),
    };
    crate::report("derive", run(path, change).map(|()| 0))
}

/// Parsed `rvr derive` operation.
enum Asked<'a> {
    /// `--drop NAME…` with duplicate names deduplicated.
    Drop(Vec<String>),
    /// `--rename OLD NEW`.
    Rename(&'a str, &'a str),
    /// `'NAME = EXPRESSION'…` split at the first `=`.
    Add(Vec<(&'a str, &'a str)>),
}

/// Parses `options` into the target file path and `Asked` operation.
fn asked(options: &Options) -> Result<(&Path, Asked<'_>), String> {
    let (path, rest) = options
        .words
        .split_first()
        .ok_or("derive takes a file and what to change of it")?;
    let change = match (options.has("--drop"), options.has("--rename"), rest) {
        (true, true, _) => return Err("derive takes --drop or --rename, not both".into()),
        (false, true, [old, new]) => Asked::Rename(old, new),
        (false, true, _) => {
            return Err("--rename takes the derived column's name and its new one".into())
        }
        (true, false, _) => {
            let mut once: Vec<String> = Vec::new();
            for name in rest {
                if !once.contains(name) {
                    once.push(name.clone());
                }
            }
            Asked::Drop(once)
        }
        (false, false, lines) => {
            let mut added = Vec::new();
            for line in lines {
                let (name, expression) = line
                    .split_once('=')
                    .ok_or_else(|| format!("{line:?} is not NAME = EXPRESSION"))?;
                added.push((name.trim(), expression.trim()));
            }
            Asked::Add(added)
        }
    };
    Ok((Path::new(path), change))
}

/// Finds the line index defining `name` within `[derived]` range `table`.
fn line_of(lines: &[String], table: (usize, usize), name: &str) -> Result<usize, String> {
    let written = [name.to_owned(), format!("\"{name}\""), format!("'{name}'")];
    let holds = |at: &usize| {
        let key = lines[*at].split_once('=').map(|(key, _)| key.trim());
        key.is_some_and(|key| written.iter().any(|name| name == key))
    };
    (table.0 + 1..table.1).find(holds).ok_or_else(|| {
        format!("rvr could not find {name} in the [derived] table of the recipe the file carries")
    })
}

/// Finds the `(header_line, end_line)` slice indices of the `[derived]` table in `lines`.
fn table(lines: &[&str]) -> Option<(usize, usize)> {
    let heading = lines.iter().position(|line| {
        crate::tables::header(line.trim(), &crate::tables::TABLES) == Some("derived")
    })?;
    let end = (heading + 1..lines.len())
        .find(|&at| lines[at].trim_start().starts_with('['))
        .unwrap_or(lines.len());
    Some((heading, end))
}

/// Returns a description of the first entry in `[derived]` that is not a single-line `NAME = "EXPR"` assignment.
fn spread(lines: &[&str], table: (usize, usize)) -> Option<String> {
    (table.0 + 1..table.1).map(|at| lines[at]).filter(|line| !line.trim().is_empty() && !line.trim_start().starts_with('#')).find_map(|line| {
        let (key, value) = line.split_once('=').map_or((None, ""), |(key, value)| (Some(key.trim()), value.trim_start()));
        // Only the line opening a multiline string identifies a key; continuation lines do not.
        let opens = value.starts_with("\"\"\"") || value.starts_with("'''");
        match (line.parse::<toml::Table>(), key) {
            (Ok(read), _) if read.len() == 1 && read.values().all(toml::Value::is_str) => None,
            (Ok(read), Some(key)) if read.values().any(toml::Value::is_table) => if dotted(key) {
                Some(format!("{key} is a dotted key"))
            } else {
                Some(format!("{key} is a table, not text"))
            },
            (Ok(_), Some(key)) => Some(format!("{key}'s value is not text")),
            (Err(_), Some(key)) if opens => Some(format!("{key} is a string written over more than one line")),
            _ => Some(format!("the line {:?} is not NAME = \"EXPRESSION\" (an entry over more than one line goes on so)", line.trim())),
        }
    })
}

/// Returns whether a TOML key contains an unquoted dot (`.`).
fn dotted(key: &str) -> bool {
    let mut quote = None;
    key.chars().any(|c| match (quote, c) {
        (None, '"' | '\'') => {
            quote = Some(c);
            false
        }
        (Some(q), c) if c == q => {
            quote = None;
            false
        }
        (None, '.') => true,
        _ => false,
    })
}

/// Line-level edit callback applied to the recipe's `[derived]` table.
type Edit<'a> = dyn Fn(&mut Vec<String>, (usize, usize)) -> Result<(), String> + 'a;

/// Applies line-level `edit` to `[derived]` in `text` and verifies the resulting recipe matches `expected`.
fn edited(text: &str, edit: &Edit, expected: &[(String, String)]) -> Result<String, String> {
    let lines: Vec<&str> = text.lines().collect();
    let mut owned: Vec<String> = lines.iter().map(|line| (*line).to_owned()).collect();
    let table = match table(&lines) {
        Some(table) => table,
        None if text
            .parse::<toml::Table>()
            .is_ok_and(|root| root.contains_key("derived")) =>
        {
            return Err("rvr derive changes the [derived] table of the recipe a file carries a line at a time, under a heading written [derived], and this one is written otherwise (inline, derived = { … }, or as another heading): write it so in recipe.toml, a line per column, and press again".into());
        }
        None => {
            if owned.last().is_some_and(|line| !line.trim().is_empty()) {
                owned.push(String::new());
            }
            owned.push("[derived]".into());
            (owned.len() - 1, owned.len())
        }
    };
    if let Some(what) = spread(&lines, table) {
        return Err(format!("rvr derive changes the [derived] table of the recipe a file carries a line at a time, and {what}: write each derived column on a line of its own in recipe.toml (a line per column, NAME = \"EXPRESSION\"), and press again"));
    }
    edit(&mut owned, table)?;
    // Preserve CRLF vs LF line endings from the original recipe.
    let end = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut text = owned.join(end);
    text.push_str(end);
    let recipe = Recipe::read(&text).map_err(|e| e.line())?;
    if recipe.derived != expected {
        return Err("rvr could not change the [derived] table of the recipe the file carries: it writes each derived column on a line of its own, NAME = \"EXPRESSION\"".into());
    }
    Ok(text)
}

/// Embedded recipe and header context of a pressed `.rvr` file being updated.
struct Carried<'a> {
    path: &'a Path,
    header: &'a Value,
    recipe: Recipe,
    text: String,
}

/// Result of editing the embedded recipe's `[derived]` table.
struct Changed {
    /// Updated `(name, expression)` list.
    derived: Vec<(String, String)>,
    /// Updated embedded recipe TOML text.
    text: String,
    /// Action prefix for the summary message (e.g. `"Dropped twice from"`).
    said: String,
}

/// Returns the first derived column in `derived` whose expression references `name`, if any.
fn user<'a>(name: &str, derived: &'a [(String, String)]) -> Option<&'a str> {
    let uses = |expression: &str| {
        let mut used = BTreeSet::new();
        if let Ok(expression) = parse(expression) {
            reads(&expression, &mut used);
        }
        used.contains(name)
    };
    let mut derived = derived.iter();
    derived
        .find(|(_, expression)| uses(expression))
        .map(|(user, _)| user.as_str())
}

impl Carried<'_> {
    /// Drops `names` from `[derived]`, failing if any remaining derived column depends on them.
    fn drop(&self, names: &[String]) -> Result<Changed, String> {
        let mut derived = self.recipe.derived.clone();
        for name in names {
            if !derived.iter().any(|(n, _)| n == name) {
                return Err(self.no_column(name));
            }
        }
        derived.retain(|(name, _)| !names.contains(name));
        for name in names {
            if let Some(user) = user(name, &derived) {
                return Err(format!("{user} uses {name}: drop {user} first, or with it"));
            }
        }
        let edit = |lines: &mut Vec<String>, table| drop_lines(lines, table, names);
        Ok(Changed {
            text: edited(&self.text, &edit, &derived)?,
            said: format!("Dropped {} from", names.join(", ")),
            derived,
        })
    }

    /// Renames `old` to `new` in `[derived]`, failing if another derived column references `old`.
    fn rename(&self, old: &str, new: &str) -> Result<Changed, String> {
        let mut derived = self.recipe.derived.clone();
        let at = derived.iter().position(|(name, _)| name == old);
        let at = at.ok_or_else(|| self.no_column(old))?;
        if let Some(user) = user(old, &derived) {
            return Err(format!(
                "{user} uses {old}: drop {user} first, or keep the name"
            ));
        }
        free(self.header, &self.recipe, new, self.path)?;
        derived[at].0 = new.to_owned();
        let edit = |lines: &mut Vec<String>, table: (usize, usize)| {
            let at = line_of(lines, table, old)?;
            let expression = lines[at].split_once('=').map_or("", |(_, rest)| rest);
            lines[at] = format!("{} ={expression}", key(new));
            Ok(())
        };
        Ok(Changed {
            text: edited(&self.text, &edit, &derived)?,
            said: format!("Renamed {old} to {new} in"),
            derived,
        })
    }

    /// Appends `lines` to `[derived]`, validating that each name is unique and legal.
    fn add(&self, lines: Vec<(&str, &str)>) -> Result<Changed, String> {
        let mut derived = self.recipe.derived.clone();
        let mut added: Vec<(&str, String)> = Vec::new();
        for (name, expression) in lines {
            // Unquote TOML-quoted expressions (e.g. `NAME = "EXPR"`).
            let quoted = if expression.starts_with('"') {
                format!("v = {expression}").parse::<toml::Table>().ok()
            } else {
                None
            };
            let quoted = quoted.as_ref().and_then(|table| table.get("v")?.as_str());
            let expression = quoted.unwrap_or(expression).to_owned();
            if added.iter().any(|(n, _)| *n == name) {
                return Err(format!(
                    "{name} is named twice in what was given: name each derived column once"
                ));
            }
            if derived.iter().any(|(n, _)| n == name) {
                return Err(format!("{} already has a derived column named {name}: an expression is not changed in place; drop it, then add it again", self.path.display()));
            }
            free(self.header, &self.recipe, name, self.path)?;
            derived.push((name.to_owned(), expression.clone()));
            added.push((name, expression));
        }
        let edit = |lines: &mut Vec<String>, table: (usize, usize)| {
            // Insert right after the last non-blank, non-comment line inside `[derived]`.
            let own = |at: &usize| {
                !lines[*at].trim().is_empty() && !lines[*at].trim_start().starts_with('#')
            };
            let last = (table.0..table.1).rev().find(own).unwrap_or(table.0);
            let new = added.iter();
            let new =
                new.map(|(name, expression)| format!("{} = {}", key(name), one_line(expression)));
            lines.splice(last + 1..last + 1, new);
            Ok(())
        };
        let names: Vec<&str> = added.iter().map(|(name, _)| *name).collect();
        Ok(Changed {
            text: edited(&self.text, &edit, &derived)?,
            said: format!("Added {} to", names.join(", ")),
            derived,
        })
    }

    fn no_column(&self, name: &str) -> String {
        let path = self.path.display();
        format!("{path} has no derived column named {name}")
    }
}

/// Applies `change` to the pressed file at `path` under an exclusive writer lock.
fn run(path: &Path, change: Asked) -> Result<(), String> {
    // Hold the exclusive file lock across read, evaluation, and header commit (SPEC §8.12).
    let locked = crate::locked(path)?;
    let file = locked.reader().map_err(|e| rowver::plain(path, &e))?;
    // Verify existing derived columns match their records before modifying or re-signing the file.
    let secret = crate::key::secret()?;
    rowver::rvr::derived::checked(&file).map_err(|e| rowver::plain(path, &e))?;
    let mut header = file.header().clone();
    let text = header["made"]["recipe"]["text"].as_str();
    let text = text.unwrap_or_default().to_owned();
    let recipe = Recipe::read(&text).map_err(|e| {
        format!(
            "{}: the recipe it carries cannot be read by this rvr ({}). {}",
            path.display(),
            e.line(),
            rowver::rvr::derived::remedy(&header)
        )
    })?;
    let mut kept = items(&header["derived"]["columns"]).to_vec();
    let held = kept.len();
    if let Asked::Rename(old, new) = change {
        // Reuse the existing metadata record under the new name since column values are unchanged.
        for record in kept.iter_mut().filter(|record| record["name"] == old) {
            record["name"] = new.into();
        }
    }
    let carried = Carried {
        path,
        header: &header,
        recipe,
        text,
    };
    let Changed {
        derived,
        text,
        said,
    } = match change {
        Asked::Drop(names) => carried.drop(&names)?,
        Asked::Rename(old, new) => carried.rename(old, new)?,
        Asked::Add(lines) => carried.add(lines)?,
    };
    let recipe = carried.recipe;
    let records = records(&file, &derived, &kept).map_err(|e| e.to_string())?;
    // Ensure newly added derived columns have a uniform type across all samples, even 0-row ones (FORMAT §10).
    if records.len() > held {
        let lock = header["made"]["lock"]["text"].as_str().unwrap_or_default();
        let lock = rowver::study::lock::Lock::read(lock)
            .map_err(|p| format!("{}: its lock cannot be read: {p}", path.display()))?;
        let changed = Recipe { derived, ..recipe };
        let kinds =
            rowver::rvr::kinds(&changed, &lock).map_err(|e| format!("{}: {e}", path.display()))?;
        rowver::rvr::derived_kinds(&changed, &lock, &kinds)
            .map_err(|e| format!("{}: {e}", path.display()))?;
    }
    carry(&mut header, &text)?;
    let now = crate::samples::some(records.len(), "derived column", "derived columns");
    record(&mut header, records);
    let root = header.as_object_mut();
    let was = root.and_then(|root| root.shift_remove("signature"));
    let was = was.as_ref().and_then(|signature| signature["key"].as_str());
    let signed = crate::key::resigned(secret.as_ref(), was);
    // Sign and commit the updated header atomically in place (SPEC §8.12).
    self::signed(&mut header, secret.as_ref())
        .map_err(|why| format!("{} could not be written: {why}", path.display()))?;
    // Reuse the tail snapshot already read under `locked`.
    let change = rowver::change::Change::of(&locked, &file).map_err(|e| rowver::plain(path, &e))?;
    change
        .finish(&header)
        .map_err(|e| rowver::plain(path, &e))?;
    crate::anew(path, &locked);
    println!("{said} {}: it has {now}; {signed}", path.display());
    println!("Its study's recipe.toml is as it was: make the same change under [derived] there to keep it when the study is pressed again.");
    Ok(())
}

#[cfg(test)]
mod tests {
    // SPEC 8.8
    #[test]
    fn a_derived_line_that_is_not_one_column_is_said_for_what_it_is() {
        let said = |line: &str| super::spread(&["[derived]", line], (0, 2));
        assert_eq!(said("twice = \"nJet * 2\""), None);
        assert_eq!(
            said("twice = \"\"\""),
            Some("twice is a string written over more than one line".into())
        );
        assert_eq!(said("a.b = \"x\""), Some("a.b is a dotted key".into()));
        assert_eq!(
            said("twice = { e = \"x\" }"),
            Some("twice is a table, not text".into())
        );
        assert_eq!(
            said("\"a.b\" = { e = \"x\" }"),
            Some("\"a.b\" is a table, not text".into())
        );
        assert_eq!(said("x = 2"), Some("x's value is not text".into()));
        assert!(
            said("nJet * 2\"\"\"").is_some_and(|what| what.starts_with("the line \"nJet * 2")),
            "{:?}",
            said("nJet * 2\"\"\"")
        );
        // A line inside a string of several lines, even one holding ==, is no column.
        assert!(
            said("nJet == 2\"\"\"").is_some_and(|what| what.starts_with("the line \"nJet == 2")),
            "{:?}",
            said("nJet == 2\"\"\"")
        );
    }
}
