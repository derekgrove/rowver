//! `rvr dump`: prints an `.rvr` file's JSON header, embedded study texts, and column previews
//! (or all rows as TSV with `--all`).

use rowver::rvr::{derived, items, names, push_shown, width, Held, Reader};
use serde_json::Value;

/// Formats an error when `data.cols` references a column that cannot be read from `reader`.
fn unheld(reader: &Reader, name: &str) -> String {
    format!("{}: data.cols records a column {name:?}, which the file does not hold: its header is damaged; copy it again, or press its study again", reader.path().display())
}

/// Formats up to the first `n` little-endian scalar values as `[v0, v1, ...]`.
fn first(kind: &str, bytes: &[u8], n: usize) -> String {
    let w = width(kind).unwrap_or(1);
    let mut out = String::from("[");
    let _ = push_shown(kind, &bytes[..bytes.len().min(n * w)], &mut out);
    out.push_str(if bytes.len() / w > n { ", ...]" } else { "]" });
    out
}

/// Formats up to the first 5 values of a flat column, adding `, ...` when `rows` exceeds the preview slice.
fn shown(kind: &str, held: &[u8], rows: usize) -> String {
    let shown = first(kind, held, 5);
    if rows > held.len() / width(kind).unwrap_or(1) {
        shown.replacen(']', ", ...]", 1)
    } else {
        shown
    }
}

/// Prints a one-line summary for a flat or jagged column (name, type, length, expression if derived, preview).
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

/// Appends the formatted scalar or `[a, b]` list value for `row` to `out`.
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

/// Prints an embedded study text delimited by `##### begin/end <name> #####` markers.
fn print_source(source: &str, name: &str) {
    println!("##### begin {name} #####");
    print!("{source}");
    if !source.ends_with('\n') {
        println!();
    }
    println!("##### end {name} #####");
}

/// Computes the column-name padding width (at least 14 characters, or the longest column name).
fn wide(reader: &Reader) -> usize {
    let data = &reader.header()["data"];
    let derived = derived::listed(reader.header());
    names(&data["cols"])
        .chain(names(&data["sample_cols"]))
        .chain(derived.iter().map(|(name, _)| name.as_str()))
        .map(|name| name.chars().count())
        .fold(14, usize::max)
}

/// Prints every sample metadata column with each sample's value.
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

/// Message printed in place of column listings when a file has been emptied.
const NO_COLUMNS: &str = "No columns: the file is empty (rvr empty let them go); rvr refill presses them again from the study it carries.";

/// Prints preview summaries for `sample`, `entry`, stored columns, derived columns, and sample columns.
fn print_columns(reader: &Reader) -> Result<(), String> {
    if reader.empty() {
        println!("{NO_COLUMNS}");
        return Ok(());
    }
    let data = &reader.header()["data"];
    let failed = |e: rowver::Error| rowver::plain(reader.path(), &e);
    let rows = reader.rows().map_err(failed)?;
    // Read only the leading rows needed for the preview.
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
    // Evaluate all derived columns together first; on error, fall back per column to identify which failed.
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

/// Streams every row of every column (`sample`, `entry`, stored, derived) as tab-separated lines,
/// followed by the sample columns.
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
    // Verify derived columns first, then stream spans in bounded batches and flush every 64 KiB.
    let mut each = |first: usize, last: usize, columns: Vec<Held>| {
        use std::fmt::Write;
        let samples = columns[0].bytes.as_chunks::<4>().0;
        let entries = columns[1].bytes.as_chunks::<8>().0;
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

/// Embedded study texts mapped by CLI flag: `(flag, made_key, banner_title)`.
const TEXTS: [(&str, &str, &str); 3] = [
    ("--recipe", "recipe", "recipe.toml"),
    ("--samples", "samples", "samples.toml"),
    ("--lock", "lock", "samples.lock"),
];

/// Prints the requested sections of `file` (or all sections when `flags` is empty), even if invalid.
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
            // Only replace actual string fields so damaged headers with wrong JSON types don't break.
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
        return if all {
            print_all(&reader)
        } else {
            print_columns(&reader)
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
            flag => {
                if let Some(entry) = TEXTS.iter().find(|(own, _, _)| *own == flag) {
                    print_text(entry);
                }
            }
        }
    }
    Ok(())
}
