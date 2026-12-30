//! Interactive insertion of required empty TOML tables (`recipe.toml`'s five tables and
//! `samples.toml`'s three tables) in their canonical order when omitted.

use std::path::Path;

pub use rvr_recipe::TABLES;

/// Prompts interactively to insert missing required empty tables into `dir/recipe.toml`, returning whether it was updated.
pub fn offer(dir: &Path, source: &str, then: &str, going: &str) -> Result<bool, String> {
    let Err(refused) = rvr_recipe::Recipe::read(source) else {
        return Ok(false);
    };
    let missing = refused.lacking();
    let Ok(root) = source.parse() else {
        return Ok(false);
    };
    if missing.is_empty() || !crate::at_terminal() {
        return Ok(false);
    }
    // Compute and verify the rewritten TOML before asking so a "yes" answer cannot fail placement.
    let text = match written(source, &root, missing, &TABLES, "recipe.toml") {
        Ok(text) => text,
        Err(why) => {
            eprintln!("{why}");
            return Ok(false);
        }
    };
    // Only offer when adding empty tables makes the recipe valid (e.g., an empty `[columns]` must still be filled by hand).
    if rvr_recipe::Recipe::read(&text).is_err() {
        return Ok(false);
    }
    let named = listed(missing, "and");
    let by_hand = format!("add {named} to it");
    ask_and_write(
        &dir.join("recipe.toml"),
        source,
        &text,
        &asked(missing, &named, going),
        &by_hand,
        then,
    )?;
    eprintln!("Added {named} to recipe.toml.");
    Ok(true)
}

/// Prompts with `question`, atomically rewriting `path` with `text` on confirmation or returning manual instructions.
pub fn ask_and_write(
    path: &Path,
    source: &str,
    text: &str,
    question: &str,
    by_hand: &str,
    then: &str,
) -> Result<(), String> {
    let name = path
        .file_name()
        .map_or(String::new(), |n| n.to_string_lossy().into_owned());
    let unchanged = |why: String| {
        Err(format!(
            "{why}, so {name} is as it was: {by_hand}, then {then} again."
        ))
    };
    match crate::yes(question) {
        Err(why) => unchanged(why),
        Ok(false) => unchanged("not written in".into()),
        Ok(true) => rewrite(path, source, text, then, by_hand),
    }
}

/// Atomically writes `text` to `path` after verifying its contents still equal `source`.
pub fn rewrite(
    path: &Path,
    source: &str,
    text: &str,
    then: &str,
    by_hand: &str,
) -> Result<(), String> {
    let name = path
        .file_name()
        .map_or(String::new(), |n| n.to_string_lossy().into_owned());
    let path = path
        .canonicalize()
        .map_err(|e| rowver::plain_io(&name, &e))?;
    if std::fs::read_to_string(&path).ok().as_deref() != Some(source) {
        return Err(format!(
            "{name} changed while rvr asked, so it is as you saved it: {then} again."
        ));
    }
    put(&path, text).map_err(|e| {
        format!(
            "{name} could not be written ({}), so it is as it was: {by_hand}, then {then} again.",
            rowver::described(&e)
        )
    })
}

/// Atomically writes `text` to `path` (following symlinks) while preserving existing permissions.
pub fn put(path: &Path, text: &str) -> std::io::Result<()> {
    let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let staged = rowver::write::beside(&path, ".rvr-new");
    // Remove any stale staging file left behind by an interrupted write.
    let _ = std::fs::remove_file(&staged);
    crate::files::in_place(
        &staged,
        &path,
        true,
        || std::fs::write(&staged, text),
        || Ok(()),
        |_, e| e,
    )
}

/// Inserts each `missing` empty table into `source` in canonical `order`, verifying the parsed
/// TOML equals `root` plus those empty tables.
pub fn written(
    source: &str,
    root: &toml::Table,
    missing: &[&str],
    order: &[&str],
    file: &str,
) -> Result<String, String> {
    let lines: Vec<(usize, &str)> = source
        .split_inclusive('\n')
        .scan(0, |at, line| {
            *at += line.len();
            Some((*at - line.len(), line.trim()))
        })
        .collect();
    // Locate each table's start offset, including any leading comment block separated by a blank
    // line (or file start) that does not look like commented-out TOML keys.
    let mut begins: Vec<(&str, usize)> = Vec::new();
    for (index, (at, line)) in lines.iter().enumerate() {
        let Some(table) =
            opens(line, order).filter(|table| !begins.iter().any(|(name, _)| name == table))
        else {
            continue;
        };
        let first = (0..index)
            .rev()
            .take_while(|&above| lines[above].1.starts_with('#'))
            .last()
            .unwrap_or(index);
        let keyed = lines[first..index]
            .iter()
            .any(|(_, comment)| unkeyed(comment));
        let own = (first == 0 || lines[first - 1].1.is_empty()) && !keyed;
        begins.push((table, if own { lines[first].0 } else { *at }));
    }
    let mut places: Vec<(usize, &str)> = order
        .iter()
        .enumerate()
        .filter(|(_, table)| missing.contains(table))
        .map(|(index, table)| {
            let next = order[index + 1..]
                .iter()
                .find_map(|later| begins.iter().find(|(name, _)| name == later));
            (next.map_or(source.len(), |(_, at)| *at), *table)
        })
        .collect();
    // Stable sort preserves canonical order for multiple tables inserted at the same offset.
    places.sort_by_key(|(at, _)| *at);
    let crlf =
        source.contains("\r\n") && source.matches('\n').count() == source.matches("\r\n").count();
    let end = if crlf { "\r\n" } else { "\n" };
    let mut out = String::with_capacity(source.len() + 16 * places.len());
    let mut from = 0;
    for (at, table) in places {
        out.push_str(&source[from..at]);
        from = at;
        if !out.is_empty() && !out.ends_with(end) {
            out.push_str(end);
        }
        if !out.is_empty() && !out.ends_with(&end.repeat(2)) {
            out.push_str(end);
        }
        out.push_str(&format!("[{table}]{end}"));
        if at < source.len() {
            out.push_str(end);
        }
    }
    out.push_str(&source[from..]);
    let mut expected = root.clone();
    for table in missing {
        expected.insert(table.to_string(), toml::Value::Table(toml::Table::new()));
    }
    match out.parse::<toml::Table>() {
        Ok(read) if read == expected => Ok(out),
        _ => Err(format!(
            "{} could not be written into {file} in {}, so it is as it was: add {} by hand.",
            listed(missing, "and"),
            place(missing),
            if missing.len() == 1 { "it" } else { "them" }
        )),
    }
}

/// Table names represented as TOML arrays of tables (`[[name]]`).
const ARRAYS: [&str; 1] = ["sample"];

/// Matches a trimmed TOML table header line (`[name]` or `[[name]]`) against `order`.
pub fn header<'a>(line: &str, order: &[&'a str]) -> Option<&'a str> {
    let (name, rest, doubled) = match line
        .strip_prefix("[[")
        .and_then(|rest| rest.split_once("]]"))
    {
        Some((name, rest)) => (name, rest, true),
        None => line
            .strip_prefix('[')?
            .split_once(']')
            .map(|(name, rest)| (name, rest, false))?,
    };
    let (name, rest) = (name.trim(), rest.trim_start());
    (rest.is_empty() || rest.starts_with('#')).then_some(())?;
    (ARRAYS.contains(&name) == doubled).then_some(())?;
    order.iter().copied().find(|table| *table == name)
}

/// Matches either a direct header from `order` or a dotted subtable belonging to one (e.g. `[eras.UL18]` -> `"eras"`).
fn opens<'a>(line: &str, order: &[&'a str]) -> Option<&'a str> {
    header(line, order).or_else(|| {
        let name = line
            .strip_prefix('[')
            .filter(|rest| !rest.starts_with('['))?
            .split_once('.')?
            .0
            .trim();
        order
            .iter()
            .copied()
            .find(|table| *table == name && !ARRAYS.contains(table))
    })
}

/// Returns whether a comment line looks like a commented-out TOML key assignment (e.g. `# ht = "sum(Jet_pt)"`).
fn unkeyed(comment: &str) -> bool {
    let words = comment.trim_start_matches('#').trim();
    words.split_once('=').is_some_and(|(key, _)| {
        let key = key.trim();
        !key.is_empty()
            && key
                .chars()
                .all(|c| c.is_alphanumeric() || "_-.\"'".contains(c))
    })
}

/// Formats the interactive confirmation prompt for inserting missing recipe tables.
fn asked(missing: &[&str], named: &str, going: &str) -> String {
    format!(
        "{}\nAdd {named} to recipe.toml, empty and in {}, then {going}? [y/N] ",
        lacks(missing),
        place(missing)
    )
}

/// Returns `"its place"` for a single missing table or `"their places"` for multiple.
fn place(missing: &[&str]) -> &'static str {
    if missing.len() == 1 {
        "its place"
    } else {
        "their places"
    }
}

/// Formats the explanation listing which required recipe tables are missing.
fn lacks(missing: &[&str]) -> String {
    format!(
        "recipe.toml has no {} table: every recipe has its five tables, {}, each written even when it is empty.",
        listed(missing, "or"),
        listed(&TABLES, "and")
    )
}

/// Joins bracketed table names with commas and `word` before the final item (e.g. `"[define], [keep] and [totals]"`).
pub fn listed(tables: &[&str], word: &str) -> String {
    let named: Vec<String> = tables.iter().map(|table| format!("[{table}]")).collect();
    match named.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} {word} {last}", rest.join(", ")),
        _ => named.concat(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // SPEC 3.1.4, 4.1.6
    #[test]
    fn missing_tables_are_written_where_they_belong() {
        // Insert before the following table and its leading section comment.
        let source = "format = \"rvr-recipe\"\nversion = 1\n\n[define]\n\n[keep]\n\n[columns]\nbranches = [\"x\"]\n\n# Worked out when read.\n[derived]\ny = \"x * 2\"\n";
        let whole = source.replace("\n# Worked", "\n[totals]\n\n# Worked");
        assert_eq!(
            written(
                source,
                &source.parse().unwrap(),
                &["totals"],
                &TABLES,
                "recipe.toml"
            )
            .unwrap(),
            whole
        );
        // Insert at the start, insert multiple tables in order, and append after a final line lacking a newline.
        let source = "version = 1\n\n# Cuts.\n[keep]\nk = \"x > 1\"\n\n[totals]\nsumw = \"w\"";
        let whole = "version = 1\n\n[define]\n\n# Cuts.\n[keep]\nk = \"x > 1\"\n\n[columns]\n\n[totals]\nsumw = \"w\"\n\n[derived]\n";
        assert_eq!(
            written(
                source,
                &source.parse().unwrap(),
                &["define", "columns", "derived"],
                &TABLES,
                "recipe.toml"
            )
            .unwrap(),
            whole
        );
        let source = "format = \"rvr-recipe\"\nversion = 1\n";
        let whole = format!("{source}\n[define]\n\n[keep]\n\n[columns]\n\n[totals]\n\n[derived]\n");
        assert_eq!(
            written(
                source,
                &source.parse().unwrap(),
                &TABLES,
                &TABLES,
                "recipe.toml"
            )
            .unwrap(),
            whole
        );
        // Keep commented-out keys attached to their preceding table and preserve CRLF line endings.
        let source =
            "[define]\n\n[keep]\n\n[columns]\nbranches = [\"x\"]\n# ht = \"sum(x)\"\n[derived]\n";
        let whole = source.replace("[derived]", "\n[totals]\n\n[derived]");
        assert_eq!(
            written(
                source,
                &source.parse().unwrap(),
                &["totals"],
                &TABLES,
                "recipe.toml"
            )
            .unwrap(),
            whole
        );
        let source = &source.replace("\n# ht", "\n\n# ht");
        let whole = source.replace("[derived]", "\n[totals]\n\n[derived]");
        assert_eq!(
            written(
                source,
                &source.parse().unwrap(),
                &["totals"],
                &TABLES,
                "recipe.toml"
            )
            .unwrap(),
            whole
        );
        assert_eq!(
            (
                header("[ derived ]", &TABLES),
                header("[derived] # read", &TABLES),
                header("[derived.x]", &TABLES)
            ),
            (Some("derived"), Some("derived"), None)
        );
        assert_eq!(header("[[sample]]", &["places", "sample"]), Some("sample"));
        assert_eq!(
            (
                header("[[derived]]", &TABLES),
                header("[sample]", &["sample"])
            ),
            (None, None)
        );
        let order = ["places", "defaults", "eras", "sample"];
        let source = "[eras.UL18]\nera = 3\n\n[[sample]]\nname = \"a\"\n";
        let text = written(
            source,
            &source.parse().unwrap(),
            &["places", "defaults"],
            &order,
            "samples.toml",
        )
        .unwrap();
        assert!(
            text.starts_with("[places]\n\n[defaults]\n\n[eras.UL18]"),
            "{text}"
        );
        let source = "[define]\r\n\r\n[keep]\r\n\r\n[columns]\r\nb = 1\r\n\r\n[derived]\r\n";
        let whole = source.replace("[derived]", "[totals]\r\n\r\n[derived]");
        assert_eq!(
            written(
                source,
                &source.parse().unwrap(),
                &["totals"],
                &TABLES,
                "recipe.toml"
            )
            .unwrap(),
            whole
        );
    }

    // SPEC 4.1.6
    #[test]
    fn a_place_that_would_change_the_recipe_is_refused() {
        // Reject placement if a header-like line inside a multiline string would corrupt the TOML.
        let source =
            "[define]\n\n[keep]\n\n[columns]\nnote = \"\"\"\n[derived]\n\"\"\"\n\n[derived]\n";
        let refused = written(
            source,
            &source.parse().unwrap(),
            &["totals"],
            &TABLES,
            "recipe.toml",
        )
        .unwrap_err();
        assert_eq!(refused, "[totals] could not be written into recipe.toml in its place, so it is as it was: add it by hand.");
    }

    // SPEC 4.1.6, 5.1.7
    #[test]
    fn the_offer_asks_alike_whatever_is_missing() {
        assert_eq!(asked(&["keep"], "[keep]", "continue pressing"), "recipe.toml has no [keep] table: every recipe has its five tables, [define], [keep], [columns], [totals] and [derived], each written even when it is empty.\nAdd [keep] to recipe.toml, empty and in its place, then continue pressing? [y/N] ");
        assert_eq!(asked(&["define", "keep", "derived"], "[define], [keep] and [derived]", "go on with the try"), "recipe.toml has no [define], [keep] or [derived] table: every recipe has its five tables, [define], [keep], [columns], [totals] and [derived], each written even when it is empty.\nAdd [define], [keep] and [derived] to recipe.toml, empty and in their places, then go on with the try? [y/N] ");
    }
}
