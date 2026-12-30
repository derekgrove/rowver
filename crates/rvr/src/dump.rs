//! `rvr dump`: the inside of a file, the header in full, the study's texts, then every column as
//! text: its first values, or with `--all` every value, one row a line.

use rowver::rvr::{derived, items, names, push_shown, width, Held, Reader};
use serde_json::Value;

/// What a column record of `data.cols` the file does not hold (a damaged header, as one with no name) is said as.
fn unheld(reader: &Reader, name: &str) -> String {
    format!("{}: data.cols records a column {name:?}, which the file does not hold: its header is damaged; copy it again, or press its study again", reader.path().display())
}

/// The first `n` values of little-endian bytes of a kind, as text, ending in `...` when there are more.
fn first(kind: &str, bytes: &[u8], n: usize) -> String {
    let w = width(kind).unwrap_or(1);
    let mut out = String::from("[");
    let _ = push_shown(kind, &bytes[..bytes.len().min(n * w)], &mut out);
    out.push_str(if bytes.len() / w > n { ", ...]" } else { "]" });
    out
}

/// The first values of a flat column of `rows` rows, `held` its first ones, as text.
fn shown(kind: &str, held: &[u8], rows: usize) -> String {
    let shown = first(kind, held, 5);
    match rows > held.len() / width(kind).unwrap_or(1) {
        true => shown.replacen(']', ", ...]", 1),
        false => shown,
    }
}

/// One line for a column of `rows` rows, `held` its first ones: name, `wide` characters at least,
/// kind, length, first values; for a derived column, `derived` and its expression, too.
fn show(name: &str, wide: usize, held: &Held, rows: usize, expression: Option<&str>) {
    let w = width(&held.kind).unwrap_or(1);
    let derived = match expression {
        Some(expression) => format!("derived = {expression:?}  "),
        None => String::new(),
    };
    match &held.offsets {
        None => println!(
            "{name:wide$} {}[{rows}]  {derived}{}",
            held.kind,
            shown(&held.kind, &held.bytes, rows)
        ),
        Some(offsets) => {
            let lists: Vec<String> = offsets
                .windows(2)
                .take(3)
                .map(|r| first(&held.kind, &held.bytes[r[0] * w..r[1] * w], 4))
                .collect();
            let more = if rows > 3 { ", ..." } else { "" };
            println!(
                "{name:wide$} jagged {}[{rows}]  {derived}[{}{more}]",
                held.kind,
                lists.join(", ")
            );
        }
    }
}

/// A column's value in one row written to `out`: a value, or a list `[a, b]`.
pub(crate) fn push_row(held: &Held, row: usize, out: &mut String) {
    let w = width(&held.kind).unwrap_or(1);
    let push = |from: usize, to: usize, out: &mut String| {
        let values = held.bytes.get(from * w..to * w).unwrap_or_default();
        let _ = push_shown(&held.kind, values, out);
    };
    match &held.offsets {
        None => push(row, row + 1, out),
        Some(offsets) => {
            out.push('[');
            push(offsets[row], offsets[row + 1], out);
            out.push(']');
        }
    }
}

/// One of the study's texts between two marker lines.
fn print_source(source: &str, name: &str) {
    println!("##### begin {name} #####");
    print!("{source}");
    if !source.ends_with('\n') {
        println!();
    }
    println!("##### end {name} #####");
}

/// Names line up in a column as wide as the longest of a file's columns, and never narrower than 14.
fn wide(reader: &Reader) -> usize {
    let data = &reader.header()["data"];
    let derived = derived::listed(reader.header());
    names(&data["cols"])
        .chain(names(&data["sample_cols"]))
        .chain(derived.iter().map(|(name, _)| name.as_str()))
        .map(|name| name.chars().count())
        .fold(14, usize::max)
}

/// Each sample column: its name, kind and every sample's value.
fn print_sample_columns(data: &Value, wide: usize) {
    let samples: Vec<&str> = names(&data["samples"]).collect();
    for record in items(&data["sample_cols"]) {
        let values = samples.iter().zip(items(&record["values"]));
        let values: Vec<String> = values.map(|(name, v)| format!("{name}: {v}")).collect();
        let (name, kind) = (
            record["name"].as_str().unwrap_or_default(),
            record["kind"].as_str().unwrap_or_default(),
        );
        println!(
            "{name:wide$} {kind} by sample[{}]  {}",
            samples.len(),
            values.join(", ")
        );
    }
}

/// What an empty file's columns say.
const NO_COLUMNS: &str = "No columns: the file is empty (rvr empty let them go); rvr refill presses them again from the study it carries.";

/// The columns, each with its kind, length and first values; then the sample columns.
fn print_columns(reader: &Reader) -> Result<(), String> {
    if reader.empty() {
        println!("{NO_COLUMNS}");
        return Ok(());
    }
    let data = &reader.header()["data"];
    let failed = |e: rowver::Error| rowver::plain(reader.path(), &e);
    let rows = reader.rows().map_err(failed)?;
    // Each column's first rows alone are read: as many as its first values shown.
    let few = rows.min(5);
    let sample = reader.sample_slice(0, few).map_err(failed)?;
    let sample: Vec<u8> = sample.iter().flat_map(|x| x.to_le_bytes()).collect();
    let entry = reader.entry_slice(0, few).map_err(failed)?;
    let entry: Vec<u8> = entry.iter().flat_map(|x| x.to_le_bytes()).collect();
    let wide = wide(reader);
    let (sample, entry) = (shown("i4", &sample, rows), shown("i8", &entry, rows));
    println!("{:wide$} i4[{rows}]  {sample}", "sample");
    println!("{:wide$} i8[{rows}]  {entry}", "entry");
    for record in items(&data["cols"]) {
        let name = record["name"].as_str().unwrap_or_default();
        let held = reader
            .slice(name, 0, few)
            .map_err(failed)?
            .ok_or_else(|| unheld(reader, name))?;
        show(name, wide, &held, rows, None);
    }
    // The derived columns are checked a run at a time, then their first rows worked out; when the
    // check fails, each one alone, to say which cannot be.
    let listed = derived::listed(reader.header());
    let names: Vec<String> = listed.iter().map(|(name, _)| name.clone()).collect();
    let checked = derived::checked(reader).and_then(|_| derived::slice(reader, &names, 0, few));
    for (at, (name, expression)) in listed.iter().enumerate() {
        let alone;
        let held = match &checked {
            Ok(held) => Ok(&held[at]),
            Err(_) => {
                alone = derived::columns(reader, std::slice::from_ref(name))
                    .and_then(|whole| whole[0].rows(0, few));
                alone.as_ref()
            }
        };
        match held {
            Ok(held) => show(name, wide, held, rows, Some(expression)),
            Err(why) => println!("{name:wide$} derived = {expression:?}  (not evaluated: {why})"),
        }
    }
    print_sample_columns(data, wide);
    Ok(())
}

/// Every value of every column: a line naming them, then one line a row, the values apart by
/// tabs (its sample, entry, then each column, stored then derived), each written as it is made
/// from the columns as read; then the sample columns.
fn print_all(reader: &Reader) -> Result<(), String> {
    if reader.empty() {
        println!("{NO_COLUMNS}");
        return Ok(());
    }
    let data = &reader.header()["data"];
    let stored: Vec<String> = names(&data["cols"]).map(str::to_owned).collect();
    let derived = derived::listed(reader.header());
    let heads: Vec<&str> = ["sample", "entry"]
        .into_iter()
        .chain(stored.iter().map(String::as_str))
        .chain(derived.iter().map(|(name, _)| name.as_str()))
        .collect();
    let samples_named: Vec<&str> = names(&data["samples"]).collect();
    let mut out = heads.join("\t") + "\n";
    // The derived columns checked against their records first; then a run of rows at a time, every
    // column of it read or worked out once, written, and let go.
    let mut each = |first: usize, last: usize, columns: Vec<Held>| {
        use std::fmt::Write;
        let samples = columns[0].bytes.as_chunks().0;
        let entries = columns[1].bytes.as_chunks().0;
        for row in 0..last - first {
            let sample = samples_named.get(i32::from_le_bytes(samples[row]) as usize);
            let entry = i64::from_le_bytes(entries[row]);
            let _ = write!(out, "{}\t{entry}", sample.copied().unwrap_or("?"));
            for held in &columns[2..] {
                out.push('\t');
                push_row(held, row, &mut out);
            }
            out.push('\n');
            if out.len() > 1 << 16 {
                crate::out("dump", out.as_bytes()).map_err(rowver::Error::Invalid)?;
                out.clear();
            }
        }
        Ok(())
    };
    derived::walk(reader, &stored, &mut each).map_err(|why| rowver::plain(reader.path(), &why))?;
    crate::out("dump", out.as_bytes())?;
    print_sample_columns(data, wide(reader));
    Ok(())
}

/// The study's texts a file holds, by the flag that prints one alone: (flag, `made` key, title).
const TEXTS: [(&str, &str, &str); 3] = [
    ("--recipe", "recipe", "recipe.toml"),
    ("--samples", "samples", "samples.toml"),
    ("--lock", "lock", "samples.lock"),
];

/// Print the parts the flags ask for, or everything (with `all`, every value); a header that fails its checks too.
pub fn main(file: &str, flags: &[&str], all: bool) -> Result<(), String> {
    let (reader, checked) = Reader::inspect(file).map_err(|e| rowver::plain(file, &e))?;
    if let Err(why) = &checked {
        println!(
            "{file} is not valid: {}\n",
            rowver::words(std::path::Path::new(file), why)
        );
    }
    let text = |key: &str| reader.header()["made"][key]["text"].as_str();
    let print_text = |(_, key, title): &(&str, &str, &str)| {
        print_source(text(key).unwrap_or_default(), title);
    };
    let pretty = |value: &Value| serde_json::to_string_pretty(value).unwrap_or_default();
    if flags.is_empty() {
        let mut header = reader.header().clone();
        for (_, key, title) in TEXTS {
            // A damaged header may hold anything where an object belongs: change only real texts.
            if let Some(text @ Value::String(_)) = header.pointer_mut(&format!("/made/{key}/text"))
            {
                *text = format!("[printed below as {title}]").into();
            }
        }
        println!("{}\n", pretty(&header));
        for text in &TEXTS {
            print_text(text);
            println!();
        }
        return match all {
            true => print_all(&reader),
            false => print_columns(&reader),
        };
    }
    for (i, flag) in flags.iter().enumerate() {
        if i > 0 {
            println!();
        }
        match *flag {
            "--files" => println!("{}", pretty(&reader.header()["made"]["files"])),
            "--columns" if all => print_all(&reader)?,
            "--columns" => print_columns(&reader)?,
            flag => TEXTS
                .iter()
                .filter(|(own, _, _)| *own == flag)
                .for_each(print_text),
        }
    }
    Ok(())
}
