//! `rvr diff`: header-only comparison of two `.rvr` files without decompressing any arrays.
//!
//! Each column records per-sample SHA-256 digests (`by_sample`), allowing exact localization
//! of differing columns and samples from headers alone.

use rowver::rvr::items;
use serde_json::Value;

/// Formats a column's type as `"f4"` or `"jagged f4"`.
fn kind(column: &Value) -> String {
    match column["kind"].as_str() {
        Some("jagged") => format!(
            "jagged {}",
            column["content"]["kind"].as_str().unwrap_or("?")
        ),
        other => other.unwrap_or("?").to_string(),
    }
}

/// Returns the sub-records carrying `by_sample` checksums (`values`, or `offsets` and `content`).
fn parts(column: &Value) -> Vec<(&'static str, &Value)> {
    if column["kind"] == "jagged" {
        vec![
            ("offsets", &column["offsets"]),
            ("content", &column["content"]),
        ]
    } else {
        vec![("values", column)]
    }
}

/// Extracts `(name, record)` pairs from a JSON array of named header records.
fn named(list: &Value) -> Vec<(&str, &Value)> {
    items(list)
        .iter()
        .filter_map(|r| Some((r["name"].as_str()?, r)))
        .collect()
}

fn find<'a>(list: &[(&str, &'a Value)], name: &str) -> Option<&'a Value> {
    list.iter().find(|(n, _)| *n == name).map(|(_, r)| *r)
}

/// Pairs records present in both lists by name, labeling each as `"{what} {name}"`.
fn pairs<'a>(
    lists: &[Vec<(&str, &'a Value)>; 2],
    what: &str,
) -> Vec<(String, &'a Value, &'a Value)> {
    let first = lists[0].iter();
    first
        .filter_map(|(n, r)| Some((format!("{what} {n}"), *r, find(&lists[1], n)?)))
        .collect()
}

/// Reports records present in only one of the two files.
fn only(what: &str, lists: &[Vec<(&str, &Value)>; 2], files: [&str; 2]) -> Vec<String> {
    let mut said = Vec::new();
    for (list, other, file) in [
        (&lists[0], &lists[1], files[0]),
        (&lists[1], &lists[0], files[1]),
    ] {
        let alone = list.iter().filter(|(name, _)| find(other, name).is_none());
        said.extend(alone.map(|(name, _)| format!("{what} {name}: only in {file}")));
    }
    said
}

/// Compares two `.rvr` headers and returns one human-readable line per difference.
fn compare(a: &str, b: &str, headers: [&Value; 2]) -> Vec<String> {
    let (first, second) = (&headers[0]["data"], &headers[1]["data"]);
    let mut said = Vec::new();
    // Per-sample checksums depend on chunk boundaries and cannot be compared if `chunk_rows` differs.
    let cut = first["chunk_rows"] == second["chunk_rows"];
    if !cut {
        let rows = |data: &Value| rowver::rvr::grouped(data["chunk_rows"].as_u64().unwrap_or(0));
        said.push(format!("chunk_rows: the files are cut in chunks of {} and {} rows: their per-sample checksums cannot be compared; rvr diff --rows compares the events", rows(first), rows(second)));
    }
    if first["rows"] != second["rows"] {
        said.push(format!(
            "rows: {} in {a}, {} in {b}",
            first["rows"], second["rows"]
        ));
    }
    let samples = [named(&first["samples"]), named(&second["samples"])];
    let index = |i: usize, name: &str| {
        samples[i]
            .iter()
            .position(|(n, _)| *n == name)
            .unwrap_or(usize::MAX)
    };
    // Samples present in both files, paired with their records from each header.
    let shared: Vec<(&str, &Value, &Value)> = samples[0]
        .iter()
        .filter_map(|(n, one)| Some((*n, *one, find(&samples[1], n)?)))
        .collect();
    let columns = [named(&first["cols"]), named(&second["cols"])];
    let derived = [
        named(&headers[0]["derived"]["columns"]),
        named(&headers[1]["derived"]["columns"]),
    ];
    said.extend(only("sample", &samples, [a, b]));
    said.extend(only("column", &columns, [a, b]));
    said.extend(only("derived column", &derived, [a, b]));
    for (name, one, other) in &shared {
        if one["rows"] != other["rows"] {
            said.push(format!(
                "sample {name}: {} rows in {a}, {} in {b}",
                one["rows"], other["rows"]
            ));
        }
        if one["label"] != other["label"] {
            said.push(format!(
                "sample {name}: its label is {} in {a}, {} in {b}",
                one["label"], other["label"]
            ));
        }
    }
    let shared: Vec<&str> = shared.into_iter().map(|(name, _, _)| name).collect();
    let differs = |one: &Value, other: &Value, sample: &str| {
        cut && one["by_sample"][index(0, sample)] != other["by_sample"][index(1, sample)]
    };
    let mut both = pairs(&columns, "column");
    both.extend(pairs(&derived, "derived column"));
    for (name, one, other) in &both {
        let (kind_a, kind_b) = (kind(one), kind(other));
        if kind_a != kind_b {
            said.push(format!("{name}: {kind_a} in {a}, {kind_b} in {b}"));
        }
        if one["expression"] != other["expression"] {
            said.push(format!(
                "{name}: its expression is {} in {a}, {} in {b}",
                one["expression"], other["expression"]
            ));
        }
    }
    for sample in &shared {
        if differs(&first["entry"], &second["entry"], sample) {
            said.push(format!("entry: differs in sample {sample}"));
        }
    }
    both.retain(|(_, one, other)| kind(one) == kind(other));
    for (name, one, other) in &both {
        for sample in &shared {
            let found: Vec<&str> = parts(one)
                .into_iter()
                .zip(parts(other))
                .filter(|((_, x), (_, y))| differs(x, y, sample))
                .map(|((part, _), _)| part)
                .collect();
            match found.as_slice() {
                [] => {}
                ["values"] => said.push(format!("{name}: differs in sample {sample}")),
                found => said.push(format!(
                    "{name}: differs in sample {sample} ({})",
                    found.join(", ")
                )),
            }
        }
    }
    let held = [named(&first["sample_cols"]), named(&second["sample_cols"])];
    said.extend(only("sample column", &held, [a, b]));
    for (name, one, other) in pairs(&held, "sample column") {
        if one["kind"] != other["kind"] {
            said.push(format!(
                "{name}: {} in {a}, {} in {b}",
                one["kind"].as_str().unwrap_or("?"),
                other["kind"].as_str().unwrap_or("?")
            ));
            continue;
        }
        for sample in &shared {
            let (x, y) = (
                &one["values"][index(0, sample)],
                &other["values"][index(1, sample)],
            );
            if x != y {
                said.push(format!(
                    "{name}: differs in sample {sample}: {x} in {a}, {y} in {b}"
                ));
            }
        }
    }
    said
}

/// Prints header-level differences between `a` and `b` (0 = identical, 1 = different, 2 = read error).
pub fn main(a: &str, b: &str) -> u8 {
    let read = |path: &str| rowver::rvr::Reader::inspect(path).map_err(|e| rowver::plain(path, &e));
    let ((first, sound_a), (second, sound_b)) = match (read(a), read(b)) {
        (Ok(first), Ok(second)) => (first, second),
        (Err(e), _) | (_, Err(e)) => {
            eprintln!("rvr diff: {e}");
            return 2;
        }
    };
    let mut said = Vec::new();
    for (path, checked) in [(a, sound_a), (b, sound_b)] {
        if let Err(why) = checked {
            said.push(format!(
                "{path}: its header fails its checks, and is compared all the same: {}",
                rowver::words(std::path::Path::new(path), &why)
            ));
        }
    }
    let emptied = match (first.empty(), second.empty()) {
        (true, false) => Some((a, b)),
        (false, true) => Some((b, a)),
        _ => None,
    };
    if let Some((empty, full)) = emptied {
        said.push(format!("{empty} is empty: its arrays are gone (rvr refill presses them again), and {full} holds them"));
    }
    said.extend(compare(a, b, [first.header(), second.header()]));
    if said.is_empty() {
        println!("The headers show no difference in rows, samples, labels, columns, derived columns, by_sample or sample columns.");
        return 0;
    }
    println!("{}", said.join("\n"));
    1
}
