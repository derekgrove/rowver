//! Damage done everywhere at once, beside the one-rule refusals of `refusals.rs`: a file cut at
//! every length and changed at every byte, study texts with every character taken out, and row
//! counts that overflow. Each is refused in words, or reads as it did; none panics.

mod common;

use common::{golden, parts, rebuilt, sealed, split, to_bytes, written};
use rowver::parallel::{cores, map};
use rowver::rvr::{validate_file, Held, Reader};
use rowver::study::lock::Lock;
use rowver::write::{array, rows_agree, stream, Rows, Sample, Source, Values};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};

/// The fixture signed with a key of its own.
fn signed() -> Vec<u8> {
    let (mut header, arrays) = rebuilt(10.);
    rowver::sign::sign(&mut header, &[7; 32]).unwrap();
    to_bytes(&header, &arrays)
}

/// `bytes` with one bit of the byte at `at` changed, a different bit from one byte to the next.
fn flipped(bytes: &[u8], at: usize) -> Vec<u8> {
    let mut changed = bytes.to_vec();
    changed[at] ^= 1 << (at % 8);
    changed
}

/// Run `check` on every number below `n`, on every core, and fail with the first problem it gives.
fn each_below(n: usize, check: impl Fn(usize) -> Result<(), String> + Sync) {
    let numbers: Vec<usize> = (0..n).collect();
    if let Err(problem) = map(&numbers, cores(), |at| check(*at)) {
        panic!("{problem}");
    }
}

/// What a column read gave, to compare: its kind, its bytes and its offsets.
fn contents(held: Held) -> (String, Vec<u8>, Option<Vec<usize>>) {
    let offsets = held.offsets.map(|offsets| offsets.to_vec());
    (held.kind, held.bytes, offsets)
}

// FORMAT 1
#[test]
fn a_file_cut_at_any_length_is_refused_on_opening() {
    let whole = signed();
    each_below(whole.len(), |length| {
        let cut = written(&whole[..length], "cut");
        match Reader::open(&cut) {
            Ok(_) => Err(format!("cut to {length} bytes, it opened")),
            Err(_) => Ok(()),
        }
    });
}

// FORMAT 7, 8, 12
#[test]
fn no_change_to_a_byte_of_the_arrays_is_ever_read_as_another_value() {
    let whole = golden();
    let mut names = vec!["sample".to_owned(), "entry".to_owned()];
    names.extend(common::columns(0, 5, 10.).into_iter().map(|(name, _)| name));
    let read = |reader: &Reader, name: &String| {
        let column = reader.columns(std::slice::from_ref(name))?.remove(0);
        rowver::Result::Ok(contents(column.unwrap()))
    };
    let original = Reader::open(written(&whole, "whole")).unwrap();
    let wanted: Vec<_> = names
        .iter()
        .map(|name| (name, read(&original, name).unwrap()))
        .collect();

    // The arrays lie after the 8 bytes of the magic.
    let (_, arrays) = parts(&whole);
    let still_valid = AtomicUsize::new(0);
    each_below(arrays.len(), |byte| {
        let at = 8 + byte;
        let changed = written(&flipped(&whole, at), "array-byte");
        // A few changes leave a valid file: zstd can write one frame's bytes in several ways (its
        // header has a bit decoders ignore, for one). The file then holds the same values.
        let valid = validate_file(&changed).is_ok();
        if valid {
            still_valid.fetch_add(1, Ordering::Relaxed);
        }
        let Ok(reader) = Reader::open(&changed) else {
            return Ok(());
        };
        // Leaving the chunk table's checksums to validation, as the Python package does, a reader
        // still has each frame's own checksum to go by.
        let reader = reader.trusting();
        for (name, want) in &wanted {
            match read(&reader, name) {
                Ok(got) if got != *want => {
                    return Err(format!(
                        "byte {at} changed, and {name} reads as other values"
                    ))
                }
                Err(said) if valid => {
                    return Err(format!(
                        "byte {at} changed, the file is valid, and {name}: {said}"
                    ))
                }
                _ => {}
            }
        }
        Ok(())
    });
    let still_valid = still_valid.into_inner();
    assert!(
        still_valid < arrays.len() / 50,
        "{still_valid} of {} changes left a valid file, where nearly all are refused",
        arrays.len()
    );
}

// FORMAT 1, 9, 11
#[test]
fn a_change_to_any_byte_of_a_signed_header_is_refused_but_in_a_tool_key() {
    let whole = signed();
    // The tool key the fixture holds: no checksum or signature covers it (FORMAT §11).
    let tool = "fixture_tool";
    let without_tool = |header: &Value| {
        let mut header = header.clone();
        let members = header.as_object_mut().unwrap();
        members.retain(|key, _| ["rowver", "data", "made", "signature"].contains(&key.as_str()));
        header
    };
    let (original, arrays) = split(&whole);
    assert!(original.get(tool).is_some(), "the fixture holds {tool}");
    let start = 8 + arrays.len();
    each_below(whole.len() - start, |byte| {
        let at = start + byte;
        let changed = written(&flipped(&whole, at), "header-byte");
        match Reader::open(&changed) {
            Err(_) => Ok(()),
            Ok(reader) if without_tool(reader.header()) == without_tool(&original) => Ok(()),
            Ok(_) => Err(format!("byte {at} changed, and the file opens as another")),
        }
    });
}

// FORMAT 9
#[test]
fn a_signature_of_any_other_shape_is_refused() {
    let (header, arrays) = split(&signed());
    let good = &header["signature"];
    let mut wrong = vec![
        Value::Null,
        json!(true),
        json!(15),
        json!("signed"),
        json!([]),
        json!({}),
        json!([good]),
    ];
    for field in ["ed25519", "key", "sha256"] {
        let digits = good[field].as_str().unwrap();
        let values = [
            Value::Null,
            json!(7),
            json!([digits]),
            json!(""),
            json!(digits[1..]),
            json!(format!("{digits}0")),
            json!(format!(" {}", &digits[1..])),
            json!(digits.replacen(&digits[..1], "g", 1)),
            // As many bytes as are asked for, in characters of two bytes each.
            json!("é".repeat(digits.len() / 2)),
            json!("0".repeat(digits.len())),
            json!("f".repeat(digits.len())),
        ];
        for value in values {
            let mut signature = good.clone();
            signature[field] = value;
            wrong.push(signature);
        }
        let mut missing = good.clone();
        missing.as_object_mut().unwrap().shift_remove(field);
        wrong.push(missing);
    }
    for signature in wrong {
        let mut header = header.clone();
        header["signature"] = signature.clone();
        let path = written(
            &to_bytes(&header, std::slice::from_ref(&arrays)),
            "signature",
        );
        match Reader::open(&path) {
            Ok(_) => panic!("accepted: {signature}"),
            Err(said) => assert!(
                said.to_string().contains("signature"),
                "{signature}: {said}"
            ),
        }
    }
}

// SPEC 1.5; FORMAT 5
#[test]
fn of_several_sample_columns_missing_the_first_of_the_metadata_is_named_each_time() {
    let (header, arrays) = split(&golden());
    let mut header = sealed(header);
    let first = header["data"]["sample_cols"][0]["name"].clone();
    header["data"]["sample_cols"] = json!([]);
    let path = written(
        &to_bytes(&header, std::slice::from_ref(&arrays)),
        "sample-cols",
    );
    let want = format!("data.sample_cols has no column {first} of kind");
    for _ in 0..20 {
        let said = Reader::open(&path).err().unwrap().to_string();
        assert!(said.contains(&want), "{said}");
    }
}

/// A sample of this name and so many rows.
fn sample(name: &str, rows: usize) -> Sample {
    Sample {
        name: name.into(),
        label: name.into(),
        rows,
    }
}

/// No entries at all, for rows only declared.
fn no_entries() -> Source<'static> {
    Source::Values(Values::Flat(array::<i64>(&[])))
}

// FORMAT 1, 3
#[test]
fn rows_that_add_up_past_what_a_count_holds_are_refused_by_the_writer_its_target_untouched() {
    let target = written(b"what was there", "overflow");
    let refused = |samples: Vec<Sample>, files: Vec<Value>| {
        let rows = Rows {
            samples,
            files,
            entry: no_entries(),
            chunk_rows: 65_536,
        };
        let Err(said) = stream(rows, Vec::new(), 1, target.as_ref()) else {
            panic!("written")
        };
        assert_eq!(std::fs::read(&target).unwrap(), b"what was there");
        said.to_string()
    };
    let said = refused(vec![sample("A", usize::MAX), sample("B", 2)], Vec::new());
    assert!(
        said.contains("the samples' rows add up past what a count holds"),
        "{said}"
    );
    let file = |path: &str| json!({"sample": "A", "path": path, "rows": u64::MAX});
    let said = refused(
        vec![sample("A", 0)],
        vec![file("./a.root"), file("./b.root")],
    );
    assert!(
        said.contains("the data.files records' rows add up past what a count holds"),
        "{said}"
    );
}

// FORMAT 1, 3
#[test]
fn rows_that_overflow_never_agree_with_a_files() {
    let (header, _) = split(&golden());
    let data = &header["data"];
    // Added up without a check, these wrap around to the five rows the file holds.
    let wrapping = [sample("A", usize::MAX), sample("B", 6)];
    let said = rows_agree(&wrapping, no_entries(), data, &[])
        .unwrap_err()
        .to_string();
    assert!(said.contains("add up past what a count holds"), "{said}");

    let mut data = data.clone();
    data["samples"][0]["rows"] = u64::MAX.into();
    data["samples"][1]["rows"] = 6.into();
    let rows = [sample("A", 3), sample("B", 2)];
    let said = rows_agree(&rows, no_entries(), &data, &[])
        .unwrap_err()
        .to_string();
    assert!(said.contains("row counts overflow 2^64"), "{said}");
}

/// `text` without each of its characters in turn, and without each of its lines.
fn with_a_piece_gone(text: &str) -> Vec<String> {
    let characters = text.char_indices().map(|(at, c)| (at, at + c.len_utf8()));
    let mut line_end = 0;
    let lines = text.split_inclusive('\n').map(|line| {
        let start = line_end;
        line_end += line.len();
        (start, line_end)
    });
    characters
        .chain(lines)
        .map(|(from, to)| format!("{}{}", &text[..from], &text[to..]))
        .collect()
}

// SPEC 1.5, 3.1.1, 4.1.5; FORMAT 6.3
#[test]
fn a_study_text_with_any_character_or_line_gone_is_read_or_refused_in_words() {
    let samples = |text: &str| {
        rowver::study::samples::read(text)
            .err()
            .map(|problems| problems.to_string())
    };
    let lock = |text: &str| Lock::read(text).err().map(|problems| problems.to_string());
    let recipe = |text: &str| rvr_recipe::Recipe::read(text).err().map(|error| error.0);
    type Refusal<'a> = &'a (dyn Fn(&str) -> Option<String> + Sync);
    let texts: [(&str, String, Refusal); 3] = [
        ("samples.toml", common::SAMPLES.to_owned(), &samples),
        ("samples.lock", common::lock(), &lock),
        ("recipe.toml", common::recipe(), &recipe),
    ];
    for (name, text, refusal) in texts {
        assert_eq!(refusal(&text), None, "{name}");
        let changed = with_a_piece_gone(&text);
        each_below(changed.len(), |n| match refusal(&changed[n]) {
            Some(said) if said.trim().is_empty() => {
                Err(format!("{name} refused without a word:\n{}", changed[n]))
            }
            _ => Ok(()),
        });
    }
}

// SPEC 3.8; FORMAT 6.3
#[test]
fn a_lock_cut_after_any_line_is_refused() {
    let whole = common::lock();
    let lines = whole.trim_end().lines().count();
    for kept in 0..lines {
        let cut: String = whole.split_inclusive('\n').take(kept).collect();
        assert!(Lock::read(&cut).is_err(), "accepted:\n{cut}");
    }
}
