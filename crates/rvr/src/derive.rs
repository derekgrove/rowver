//! `rvr derive FILE`: add, drop and rename the derived columns of a pressed file, keeping the
//! recipe it carries in step; and the records of a press's derived columns. rowver works them out.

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

/// Take the derived columns `names` out of a press's header and out of the `[derived]` table of
/// the recipe it carries: what a press read, kept when those derived columns failed.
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
    // A [derived] table not written a line per column is changed in the recipe's TOML instead,
    // written again whole: the recipe loses its comments and layout, not its order.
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

/// Put `text` in `header` as the recipe its file carries, with the checksums over it.
fn carry(header: &mut Value, text: &str) -> Result<(), String> {
    let made = &mut header["made"];
    made["recipe"]["text"] = text.into();
    made["recipe"]["sha256"] = rowver::write::text_checksum(text).into();
    let checksum = rowver::write::made_checksum(made).map_err(|e| e.to_string())?;
    made["sha256"] = checksum.into();
    Ok(())
}

/// Put the records of its derived columns in `header`, which has no `derived` when there are none.
fn record(header: &mut Value, records: Vec<Value>) {
    let root = header.as_object_mut().expect("a header is an object");
    match records.is_empty() {
        true => root.shift_remove("derived"),
        false => root.insert("derived".into(), json!({ "columns": records })),
    };
}

/// `text` as a TOML string on one line, as SPEC §8.8 writes a column: JSON's escapes are TOML's, but for DEL, which TOML escapes too.
fn one_line(text: &str) -> String {
    serde_json::Value::from(text)
        .to_string()
        .replace('\u{7f}', "\\u007F")
}

/// `name` as a TOML key: bare when TOML lets it be, else quoted.
fn key(name: &str) -> String {
    let bare = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    match !name.is_empty() && name.chars().all(bare) {
        true => name.to_owned(),
        false => toml::Value::from(name).to_string(),
    }
}

/// A recipe's TOML written again with `[derived]` holding `kept`: every table, and every key in it, in
/// the order read, a value that is a table written inline; refused unless it reads as the same recipe.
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
    // Its lines end as the text's did.
    if text.contains("\r\n") {
        out = out.replace('\n', "\r\n");
    }
    match Recipe::read(&out) {
        Ok(again) if again == (Recipe { derived: kept.to_vec(), ..recipe.clone() }) => Ok(out),
        _ => Err("rvr could not write the recipe the file carries again without those derived columns, reading as the same recipe".into()),
    }
}

/// Sign `header` when there is a key.
pub(crate) fn signed(header: &mut Value, signer: Option<&[u8; 32]>) -> Result<(), String> {
    match signer {
        Some(secret) => rowver::sign::sign(header, secret)
            .map_err(|e| format!("the file could not be signed with your key: {e}")),
        None => Ok(()),
    }
}

/// `signed`, and refused unless every reader would open it: for a new file (a change in place checks its own).
pub(crate) fn sealed(header: &mut Value, signer: Option<&[u8; 32]>) -> Result<(), String> {
    signed(header, signer)?;
    let text = serde_json::to_vec(header).map_err(|e| e.to_string())?;
    rowver::rvr::checked_to_write(&text)
        .map(drop)
        .map_err(|e| e.to_string())
}

/// Write `from` again at `to` with `header`, sealed.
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

/// Remove the lines of these names from a recipe's `[derived]` table.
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

/// Refuse a name a derived column of this file cannot have, saying why.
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

/// `rvr derive` with its options: the exit status (2 for a wrong use of it).
pub fn main(options: &Options) -> u8 {
    let (path, change) = match asked(options) {
        Ok(asked) => asked,
        Err(why) => return crate::wrong("derive", &why),
    };
    crate::report("derive", run(path, change).map(|()| 0))
}

/// What `rvr derive` is asked to change, its words read.
enum Asked<'a> {
    /// `--drop NAME…`, each name once.
    Drop(Vec<String>),
    /// `--rename OLD NEW`.
    Rename(&'a str, &'a str),
    /// `'NAME = EXPRESSION'…`, each split at its first `=`.
    Add(Vec<(&'a str, &'a str)>),
}

/// The file derive changes and what it changes, or how its words do not fit its flags (wrong use).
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

/// The line of the `[derived]` table that holds `name`, by its index among `lines`.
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

/// Where the `[derived]` table of a recipe's lines is: its heading's index, and the index of the
/// line after it ends.
fn table(lines: &[&str]) -> Option<(usize, usize)> {
    let heading = lines.iter().position(|line| {
        crate::tables::header(line.trim(), &crate::tables::TABLES) == Some("derived")
    })?;
    let end = (heading + 1..lines.len())
        .find(|&at| lines[at].trim_start().starts_with('['))
        .unwrap_or(lines.len());
    Some((heading, end))
}

/// The first line of the `[derived]` table at `table` that is not a derived column on a line of its
/// own, `NAME = "EXPRESSION"`: what it is instead.
fn spread(lines: &[&str], table: (usize, usize)) -> Option<String> {
    (table.0 + 1..table.1).map(|at| lines[at]).filter(|line| !line.trim().is_empty() && !line.trim_start().starts_with('#')).find_map(|line| {
        let (key, value) = line.split_once('=').map_or((None, ""), |(key, value)| (Some(key.trim()), value.trim_start()));
        // Only the line whose value opens a string of several lines names its key: one inside it never does.
        let opens = value.starts_with("\"\"\"") || value.starts_with("'''");
        match (line.parse::<toml::Table>(), key) {
            (Ok(read), _) if read.len() == 1 && read.values().all(toml::Value::is_str) => None,
            (Ok(read), Some(key)) if read.values().any(toml::Value::is_table) => match dotted(key) {
                true => Some(format!("{key} is a dotted key")),
                false => Some(format!("{key} is a table, not text")),
            },
            (Ok(_), Some(key)) => Some(format!("{key}'s value is not text")),
            (Err(_), Some(key)) if opens => Some(format!("{key} is a string written over more than one line")),
            _ => Some(format!("the line {:?} is not NAME = \"EXPRESSION\" (an entry over more than one line goes on so)", line.trim())),
        }
    })
}

/// Whether a key as written is dotted: a `.` outside its quotes.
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

/// A change to a recipe's lines, given where its `[derived]` table lies.
type Edit<'a> = dyn Fn(&mut Vec<String>, (usize, usize)) -> Result<(), String> + 'a;

/// The recipe's text with its `[derived]` table changed as `edit` says, refused when the
/// table then does not read as `expected`.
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
    // Its lines end as the recipe's do.
    let end = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut text = owned.join(end);
    text.push_str(end);
    let recipe = Recipe::read(&text).map_err(|e| e.line())?;
    if recipe.derived != expected {
        return Err("rvr could not change the [derived] table of the recipe the file carries: it writes each derived column on a line of its own, NAME = \"EXPRESSION\"".into());
    }
    Ok(text)
}

/// The recipe a pressed file carries.
struct Carried<'a> {
    path: &'a Path,
    header: &'a Value,
    recipe: Recipe,
    text: String,
}

/// What a change makes of a file's derived columns.
struct Changed {
    /// Every derived column it has now, with its expression.
    derived: Vec<(String, String)>,
    /// The recipe it carries now.
    text: String,
    /// What was done, as `Dropped twice from`.
    said: String,
}

/// The first of the `derived` columns whose expression uses `name`.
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
    /// The recipe without the derived columns `names`, which no other may use.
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

    /// The recipe with the derived column `old`, which no other may use, named `new`.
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

    /// The recipe with these derived columns added, each after those before it.
    fn add(&self, lines: Vec<(&str, &str)>) -> Result<Changed, String> {
        let mut derived = self.recipe.derived.clone();
        let mut added: Vec<(&str, String)> = Vec::new();
        for (name, expression) in lines {
            // Written as in recipe.toml, NAME = "EXPRESSION", it is that string.
            let quoted = match expression.starts_with('"') {
                true => format!("v = {expression}").parse::<toml::Table>().ok(),
                false => None,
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
            // After the table's last line of its own: not a comment heading the next table.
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

/// Change the derived columns of the file at `path` as asked.
fn run(path: &Path, change: Asked) -> Result<(), String> {
    // Held from its first read to its last write: no other writer changes it meanwhile (SPEC §8.12).
    let locked = crate::locked(path)?;
    let file = locked.reader().map_err(|e| rowver::plain(path, &e))?;
    // A file is changed, and signed again, only when its derived columns are what it records.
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
        // The record is kept as it is, under its new name: its values have not changed.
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
    // Of one kind in every sample, those that kept no row too, as a press checks (FORMAT §10).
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
    // Its new header, which every reader opens (the change checks it), is written in the file itself (SPEC §8.12).
    self::signed(&mut header, secret.as_ref())
        .map_err(|why| format!("{} could not be written: {why}", path.display()))?;
    // Begun from the header read under the lock above, not read again.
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
