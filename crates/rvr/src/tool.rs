//! `rvr tool FILE`: lists, reads, sets, or drops custom top-level tool keys in an `.rvr` header
//! in place (docs/SPEC.md §8.11).

use crate::options::Options;
use rowver::change::Change;
use rowver::rvr::Reader;
use serde_json::Value;
use std::path::Path;

pub(crate) const USAGE: &str = "usage:
  rvr tool FILE                                 the file's tool keys, with their sizes
  rvr tool FILE KEY --set DATA.json [--force | -f]
      make the JSON object DATA.json holds the tool key KEY, in the file itself; one there is
      replaced once you say so, or with --force
  rvr tool FILE KEY --get [OUT.json] [--force | -f]
      KEY's object, to OUT.json (written over once you say so, or with --force) or standard output
  rvr tool FILE KEY... --drop [--force | -f]    drop KEY (or each KEY named), once you say so, or with --force";

/// Entry point for `rvr tool`; returns exit status (`2` for invalid CLI usage).
pub fn main(options: &Options) -> u8 {
    let words = options.plain();
    let acts: Vec<&str> = ["--set", "--get", "--drop"]
        .into_iter()
        .filter(|flag| options.has(flag))
        .collect();
    // Dash-prefixed tokens are allowed as KEY right after FILE (and as extra keys under `--drop`); elsewhere treat as typos.
    let mut numbered = words.iter().enumerate();
    let mistyped = numbered.find(|(at, word)| {
        (*at == 0 || (*at > 1 && acts != ["--drop"])) && crate::options::short(word)
    });
    if let Some((_, word)) = mistyped {
        return crate::wrong("tool", &format!("{word} is not one of its flags (a tool key whose name begins with - is named right after FILE)"));
    }
    let (file, force) = (Path::new(words[0]), options.has("--force"));
    // `-f` immediately after FILE is parsed as KEY (SPEC §5.1.2); append a hint if the user likely meant `--force`.
    let meant = match words.get(1) {
        Some(&"-f") => {
            " (-f right after FILE is taken as KEY: give it after KEY, or write --force)"
        }
        _ => "",
    };
    let done = match (words.get(1), acts.as_slice(), words.len()) {
        (None, [], _) => list(file),
        (Some(key), ["--set"], 2) => set(file, key, Path::new(options.value("--set").unwrap_or_default()), force),
        (Some(key), ["--get"], 2 | 3) => get(file, key, words.get(2).map(Path::new), force),
        (Some(_), ["--drop"], _) => {
            // Deduplicate repeated key names while preserving order.
            dropped(file, &once(words[1..].iter().copied()), force)
        }
        (None, _, _) => return crate::wrong("tool", "give the tool key's name, KEY, before --set, --get or --drop"),
        (Some(_), [], _) => return crate::wrong("tool", &format!("give what to do with KEY: --set DATA.json, --get [OUT.json] or --drop{meant}")),
        (Some(_), [_, _, ..], _) => return crate::wrong("tool", "give one of --set, --get and --drop"),
        (Some(_), _, _) => return crate::wrong("tool", &format!("only --get takes a word after KEY, the file it writes, and --drop more keys{meant}")),
    };
    // Append the `-f` hint only when the file does not actually contain a tool key literally named `"-f"`.
    let keyless = || {
        let keys = rowver::rvr::header_text(file).and_then(|text| rowver::rvr::tool_texts(&text));
        keys.is_ok_and(|keys| keys.iter().all(|(key, _)| key != "-f"))
    };
    let done = done.map_err(|why| {
        if !meant.is_empty() && keyless() {
            format!("{why}{meant}")
        } else {
            why
        }
    });
    crate::report("tool", done.map(|()| 0))
}

/// Deduplicates `names` in first-seen order.
fn once<'a>(names: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let mut once = Vec::new();
    for name in names {
        if !once.contains(&name) {
            once.push(name);
        }
    }
    once
}

/// Formats `text` as a double-quoted Python string literal, escaping non-printable ASCII as `\u`/`\U`.
fn quoted(text: &str) -> String {
    let mut out = String::from('"');
    for c in text.chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            ' '..='~' => out.push(c),
            c if u32::from(c) <= 0xffff => out.push_str(&format!("\\u{:04x}", u32::from(c))),
            c => out.push_str(&format!("\\U{:08x}", u32::from(c))),
        }
    }
    out + "\""
}

/// Returns whether `key` contains characters outside printable ASCII (e.g., control or bidi characters).
fn unplain(key: &str) -> bool {
    !key.chars().all(|c| matches!(c, ' '..='~'))
}

/// Formats `key` for terminal display, quoting it if it contains non-printable ASCII characters.
fn seen(key: &str) -> String {
    if unplain(key) {
        quoted(key)
    } else {
        key.to_owned()
    }
}

/// Extracts all top-level tool keys and their raw JSON byte slices from header `text`.
fn keys(file: &Path, text: &[u8]) -> Result<Vec<(String, Vec<u8>)>, String> {
    let spans = rowver::rvr::tool_texts(text).map_err(|e| rowver::plain(file, &e))?;
    Ok(spans
        .into_iter()
        .map(|(key, span)| (key, text[span].to_vec()))
        .collect())
}

/// Extracts the raw JSON bytes of tool key `key` from `text`, failing if missing or duplicated.
fn held(file: &Path, text: &[u8], key: &str) -> Result<Vec<u8>, String> {
    let mut copies: Vec<Vec<u8>> = keys(file, text)?
        .into_iter()
        .filter(|(name, _)| name == key)
        .map(|(_, bytes)| bytes)
        .collect();
    match copies.len() {
        0 => Err(absent(file, key)),
        1 => Ok(copies.remove(0)),
        n => Err(format!("{} holds the tool key {} {n} times, which FORMAT.md §1 refuses, so rvr tool cannot write out one: rowver.drop_tool({}, {}) in Python drops it and gives back every copy", file.display(), seen(key), quoted(&file.display().to_string()), quoted(key))),
    }
}

/// Reads the raw header text of `file`, along with any header-validation error preventing normal open.
fn opened(file: &Path) -> Result<(Vec<u8>, Option<rowver::Error>), String> {
    let refused = match Reader::open(file).and_then(|reader| reader.header_text()) {
        Ok(text) => return Ok((text, None)),
        Err(e) => e,
    };
    // Fall back to reading raw header bytes so broken tool keys can still be inspected or dropped.
    let text = rowver::rvr::header_text(file).map_err(|_| rowver::plain(file, &refused))?;
    match rowver::rvr::checked_header(&text) {
        Err(why) => Ok((text, Some(why))),
        Ok(_) => Err(rowver::plain(file, &refused)),
    }
}

/// Returns the compact JSON byte length of `value`.
fn size(value: &Value) -> usize {
    serde_json::to_string(value).map_or(0, |text| text.len())
}

/// Lists all tool keys and sizes in `file`, plus recovery advice if bad tool keys prevent opening.
fn list(file: &Path) -> Result<(), String> {
    let (text, broken) = opened(file)?;
    let keys = keys(file, &text)?;
    let shown = file.display();
    match keys.len() {
        0 => println!("{shown} has no tool keys."),
        n => {
            println!(
                "{shown} has {}:",
                crate::samples::some(n, "tool key", "tool keys")
            );
            for (key, bytes) in &keys {
                println!("  {} ({} bytes)", seen(key), bytes.len());
            }
        }
    }
    // If the header failed validation, identify which tool key(s), if any, would allow it to open if dropped.
    let Some(why) = broken else {
        return Ok(());
    };
    let (said, under) = match &why {
        rowver::Error::Breaks { fact, under, .. } => (fact.clone(), under.clone()),
        rowver::Error::Tool { fact, key } => (fact.clone(), Some(key.clone())),
        other => (other.to_string(), None),
    };
    // Deduplicate repeated tool key names.
    let names = once(keys.iter().map(|(name, _)| name.as_str()));
    let elsewhere = under.is_some_and(|key| !names.contains(&key.as_str()));
    let opens = |without: &[&str]| !elsewhere && rowver::change::opens_without(&text, without);
    match names.iter().find(|name| opens(&[name])) {
        Some(key) => println!(
            "{shown} does not open ({said}): {} takes out the key that breaks it",
            command(file, vec![key])
        ),
        None if names.len() > 1 && opens(&names) => {
            // Find the minimal offending subset of keys, falling back to dropping all tool keys if needed.
            let needed = |key: &&str| {
                let mut others = names.clone();
                others.retain(|other| other != key);
                !opens(&others)
            };
            let needed: Vec<&str> = names.iter().copied().filter(needed).collect();
            let drop = if opens(&needed) { needed } else { names };
            println!("{shown} does not open ({said}): more than one of its tool keys breaks it, and {} takes them out", command(file, drop))
        }
        None => println!("{shown} does not open ({said})"),
    }
    Ok(())
}

/// Formats a shell `rvr tool ... --drop` command for `keys`, falling back to `rowver.drop_tool(...)`
/// in Python when key names collide with CLI flags or contain non-printable ASCII (SPEC §5.1.2).
fn command(file: &Path, mut keys: Vec<&str>) -> String {
    let shown = file.display().to_string();
    let flag = |key: &&&str| {
        let flag = key.split_once('=').map_or(**key, |(flag, _)| flag);
        ["--set", "--get", "--drop", "--force"].contains(&flag)
    };
    let first = |key: &&str| key.starts_with("--") || *key == "-f";
    let why = if let Some(key) = keys.iter().find(flag) {
        format!("rvr tool reads {key} as its flag")
    } else if let Some(key) = keys.iter().find(|key| unplain(key)) {
        format!("{} holds a character outside printable ASCII", seen(key))
    } else if keys.iter().filter(|key| first(key)).count() > 1 {
        "rvr tool names only one key beginning with -- or named -f, right after FILE".to_owned()
    } else {
        keys.sort_by_key(|key| !first(key));
        let keys: Vec<String> = keys.iter().map(|key| rowver::shell(key)).collect();
        return format!(
            "rvr tool {} {} --drop",
            rowver::shell(&shown),
            keys.join(" ")
        );
    };
    let mut words = vec![quoted(&shown)];
    words.extend(keys.into_iter().map(quoted));
    format!("rowver.drop_tool({}) in Python ({why})", words.join(", "))
}

/// Prompts interactively unless `force` is true; returns `Err(nobody)` when non-interactive without `force`.
fn asked(force: bool, question: &str, nobody: &str) -> Result<bool, String> {
    match (force, crate::at_terminal()) {
        (true, _) => Ok(true),
        (false, false) => Err(nobody.into()),
        (false, true) => crate::yes(question),
    }
}

/// Sets tool key `key` in `file` to the JSON object from `data`, confirming before replacing an existing key.
fn set(file: &Path, key: &str, data: &Path, force: bool) -> Result<(), String> {
    let text = std::fs::read(data).map_err(|e| rowver::plain_io(data, &e))?;
    // Validate key and JSON payload before prompting, attributing invalid keys to `file` and invalid data to `data`.
    let value = rowver::change::tool_data(key, &text).map_err(|e| {
        let refused = match rowver::rvr::tool_key(key) {
            Ok(_) => data,
            Err(_) => file,
        };
        rowver::plain(refused, &e)
    })?;
    let new = size(&value);
    let locked = crate::locked(file)?;
    // Read and validate the updated header under lock before prompting.
    let (change, header) =
        Change::setting(&locked, key, value).map_err(|e| rowver::plain(file, &e))?;
    // Sum byte lengths across all copies if an external writer stored duplicate keys.
    let held: Vec<usize> = keys(file, change.text())?
        .into_iter()
        .filter(|(name, _)| name == key)
        .map(|(_, bytes)| bytes.len())
        .collect();
    let was = (!held.is_empty()).then(|| held.iter().sum::<usize>());
    let shown = file.display();
    if let Some(was) = was {
        let question = format!(
            "Replace the tool key {key} of {shown} ({was} bytes) with {} ({new} bytes)? [y/N] ",
            data.display()
        );
        let nobody = format!("nothing was set: {key} is a tool key of it already, and rvr tool asks before it replaces one, and no one is at a terminal to answer. Give --force (or -f) to replace it without asking.");
        if !asked(force, &question, &nobody)? {
            return Err(format!("{shown} is as it was: {key} not replaced."));
        }
    }
    change
        .finish(&header)
        .map_err(|e| rowver::plain(file, &e))?;
    crate::anew(file, &locked);
    match was {
        None => println!("Set the tool key {key} of {shown} ({new} bytes)."),
        Some(was) => {
            println!("Replaced the tool key {key} of {shown} ({new} bytes; it held {was}).")
        }
    }
    Ok(())
}

/// Writes tool key `key`'s raw JSON bytes (plus trailing newline) to `out` (confirming overwrite) or stdout.
fn get(file: &Path, key: &str, out: Option<&Path>, force: bool) -> Result<(), String> {
    let bytes = held(file, &opened(file)?.0, key)?;
    let n = bytes.len();
    let text = String::from_utf8_lossy(&bytes).into_owned() + "\n";
    let Some(out) = out else {
        return crate::out("tool", text.as_bytes());
    };
    if rowver::write::same_file(out, file) {
        return Err(format!(
            "{} is {} itself: write the key's object to another file",
            out.display(),
            file.display()
        ));
    }
    // Confirm before overwriting an existing output file.
    if let Ok(there) = std::fs::metadata(out) {
        let question = format!(
            "Write the tool key {key} of {} ({n} bytes) over {} ({} bytes)? [y/N] ",
            file.display(),
            out.display(),
            there.len()
        );
        let nobody = format!("nothing was written: {} is there already, and rvr tool asks before it writes over a file, and no one is at a terminal to answer. Give --force (or -f) to write over it without asking.", out.display());
        if !asked(force, &question, &nobody)? {
            return Err(format!(
                "{} is as it was: the tool key {key} not written to it.",
                out.display()
            ));
        }
    }
    crate::tables::put(out, &text).map_err(|e| rowver::plain_io(out, &e))?;
    println!(
        "Wrote the tool key {key} of {} to {} ({n} bytes).",
        file.display(),
        out.display()
    );
    Ok(())
}

/// Formats the error message when `file` has no tool key named `key`.
fn absent(file: &Path, key: &str) -> String {
    format!(
        "{} has no tool key {key}: rvr tool {} lists its tool keys",
        file.display(),
        rowver::shell(&file.display().to_string())
    )
}

/// Drops one or more tool `keys` from `file` atomically after confirmation (including malformed keys).
fn dropped(file: &Path, keys: &[&str], force: bool) -> Result<(), String> {
    let shown = file.display();
    let locked = crate::locked(file)?;
    // Locate raw key spans without full header parsing so malformed keys can be dropped and the result validated before prompting.
    let change = Change::dropping(&locked, keys).map_err(|e| rowver::plain(file, &e))?;
    // Sum byte lengths across all copies of each dropped key.
    let sizes: Vec<usize> = change
        .dropped()
        .iter()
        .map(|copies| copies.iter().map(|bytes| bytes.len()).sum())
        .collect();
    let held: Vec<String> = keys
        .iter()
        .zip(&sizes)
        .map(|(key, size)| format!("{} ({size} bytes)", seen(key)))
        .collect();
    let named = match keys {
        [key] => format!("the tool key {} of {shown} ({} bytes)", seen(key), sizes[0]),
        _ => format!("the tool keys {} of {shown}", held.join(", ")),
    };
    let question = format!("Drop {named}? [y/N] ");
    let nobody = "nothing was dropped: rvr tool asks before it drops a tool key, and no one is at a terminal to answer. Give --force (or -f) to drop it without asking.";
    if !asked(force, &question, nobody)? {
        return Err(format!(
            "{shown} is as it was: {} not dropped.",
            keys.join(", ")
        ));
    }
    let header = change.header().clone();
    change
        .finish(&header)
        .map_err(|e| rowver::plain(file, &e))?;
    crate::anew(file, &locked);
    println!("Dropped {named}.");
    Ok(())
}
