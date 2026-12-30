//! Hostile-input integration tests: verifies every CLI command cleanly rejects damaged `.rvr`
//! files, broken `samples.lock` files, and cyclic recipes without modifying the working directory.

mod common;

use common::{rvr, samples, study, Study};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const SAMPLES: &str = "[[sample]]\nname = \"flat\"\nfiles = \"uproot_flat.root\"\n";
const RECIPE: &str = "format = \"rvr-recipe\"\nversion = 1\n\n[define]\n\n[keep]\n\n[columns]\nbranches = [\"nJet\"]\n\n[totals]\n\n[derived]\n";

/// Reads the valid two-sample fixture from the conformance corpus.
fn whole() -> Vec<u8> {
    let corpus = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/conformance/rvr/valid");
    std::fs::read(corpus.join("fixture.rvr")).unwrap()
}

/// Snapshots every regular file in `dir` and its raw bytes (excluding subdirectories).
fn holding(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let entries = std::fs::read_dir(dir).unwrap().map(Result::unwrap);
    entries
        .filter(|entry| entry.file_type().unwrap().is_file())
        .map(|entry| (entry.path(), std::fs::read(entry.path()).unwrap()))
        .collect()
}

/// Runs `rvr` in `dir`, asserting a clean refusal (exit 1 or 2), output containing `names`, and no filesystem side effects.
fn refused(dir: &Path, args: &[&str], names: &str) -> String {
    let before = holding(dir);
    let (code, said) = rvr(dir, args);
    assert!(code == 1 || code == 2, "rvr {args:?} exited {code}: {said}");
    assert!(said.contains(names), "rvr {args:?}: {said}");
    assert!(!said.contains("panicked"), "rvr {args:?}: {said}");
    assert!(
        holding(dir) == before,
        "rvr {args:?} changed the folder: {said}"
    );
    said
}

// SPEC 1.5, 5.1.6, 8.12, 9.1; FORMAT 1
#[test]
fn a_file_that_does_not_open_is_refused_by_every_command_that_takes_one() {
    let whole = whole();
    let length_at = whole.len() - 12;
    let header_at = common::parts(&whole).1.len() + 8;
    let mut long_header = whole.clone();
    long_header[length_at..length_at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    let mut no_header = whole.clone();
    no_header[length_at..length_at + 4].copy_from_slice(&0_u32.to_le_bytes());
    let mut not_json = whole.clone();
    not_json[header_at] = b'[';
    let damaged: [(&str, &[u8]); 8] = [
        ("empty", b""),
        ("the magic alone", common::MAGIC),
        ("text", b"this is a note, not a pressed file\n"),
        ("cut in half", &whole[..whole.len() / 2]),
        ("its last byte gone", &whole[..whole.len() - 1]),
        ("a header longer than the file", &long_header),
        ("a header of no bytes", &no_header),
        ("a header that is not JSON", &not_json),
    ];
    let dir = Study::new("hostile-files");
    std::fs::write(dir.join("good.rvr"), &whole).unwrap();
    for (what, bytes) in damaged {
        println!("{what}");
        std::fs::write(dir.join("bad.rvr"), bytes).unwrap();
        for args in [
            &["validate", "bad.rvr"][..],
            &["dump", "bad.rvr"],
            &["dump", "bad.rvr", "--all"],
            &["dump", "bad.rvr", "--recipe"],
            &["diff", "bad.rvr", "good.rvr"],
            &["diff", "good.rvr", "bad.rvr"],
            &["diff", "good.rvr", "bad.rvr", "--rows"],
            &["derive", "bad.rvr", "twice = MET * 2"],
            &["reproduce", "bad.rvr"],
            &["reproduce", "bad.rvr", "texts", "--texts"],
            &["empty", "bad.rvr", "--force"],
            &["refill", "bad.rvr"],
            &["tool", "bad.rvr"],
            &["tool", "bad.rvr", "fixture_tool", "--get"],
        ] {
            refused(&dir, args, "bad.rvr");
        }
    }
}

// SPEC 1.5, 9.1, 9.3; FORMAT 7, 12
#[test]
fn a_file_with_a_damaged_frame_is_refused_wherever_its_values_are_read() {
    let mut bytes = whole();
    let (text, _) = common::parts(&bytes);
    let header: serde_json::Value = serde_json::from_slice(text).unwrap();
    let met = &header["data"]["cols"][1];
    assert_eq!(met["name"], "MET");
    // Flip a payload byte inside the first compressed frame (past its 4-byte magic and frame header).
    let frame = 8 + met["at"].as_u64().unwrap() as usize;
    bytes[frame + 8] ^= 0xff;
    let dir = Study::new("hostile-frame");
    std::fs::write(dir.join("good.rvr"), whole()).unwrap();
    std::fs::write(dir.join("bad.rvr"), &bytes).unwrap();
    for args in [
        &["validate", "bad.rvr"][..],
        &["dump", "bad.rvr", "--all"],
        &["diff", "good.rvr", "bad.rvr", "--rows"],
    ] {
        let said = refused(&dir, args, "bad.rvr");
        assert!(said.contains("MET"), "rvr {args:?}: {said}");
    }
    // Header-only inspection still succeeds because the JSON header is intact.
    assert_eq!(rvr(&dir, &["header", "bad.rvr"]).0, 0);
}

// SPEC 1.5, 5.1.6, 6.1.1; FORMAT 6.3
#[test]
fn a_damaged_lock_is_refused_by_every_command_that_reads_it() {
    let dir = study("hostile-lock", &samples(SAMPLES), RECIPE);
    let (code, said) = rvr(&dir, &["samples", "resolve", "samples.toml"]);
    assert_eq!(code, 0, "{said}");
    let lock = std::fs::read_to_string(dir.join("samples.lock")).unwrap();
    let half = lock.lines().count() / 2;
    let half: String = lock.split_inclusive('\n').take(half).collect();
    let huge = lock.replacen("entries = 5", "entries = 99999999999999999999", 1);
    let negative = lock.replacen("entries = 5", "entries = -5", 1);
    let twice = format!("{lock}\n{lock}");
    for text in ["", "samples.lock", &half, &huge, &negative, &twice] {
        assert_ne!(text, lock);
        std::fs::write(dir.join("samples.lock"), text).unwrap();
        for args in [
            &["press"][..],
            &["status"],
            &["branches"],
            &["try", "nJet"],
            &["samples", "plan", "samples.lock"],
            &["samples", "check", "samples.lock"],
        ] {
            refused(&dir, args, "samples.lock");
        }
    }
}

// SPEC 1.5, 4.1.5, 5.1.6
#[test]
fn a_recipe_whose_names_go_round_in_a_circle_is_refused_by_every_command_that_reads_it() {
    let dir = study("hostile-recipe", &samples(SAMPLES), RECIPE);
    let (code, said) = rvr(&dir, &["samples", "resolve", "samples.toml"]);
    assert_eq!(code, 0, "{said}");
    for (table, lines, says) in [
        ("[define]\n", "a = \"a + 1\"\n", "[define] a uses a, itself"),
        (
            "[define]\n",
            "a = \"b + 1\"\nb = \"c + 1\"\nc = \"a + 1\"\n",
            "[define] a uses b, which is defined below it",
        ),
        (
            "[derived]\n",
            "a = \"a * 2\"\n",
            "a is this derived column itself",
        ),
        (
            "[derived]\n",
            "a = \"b * 2\"\nb = \"a * 2\"\n",
            "[derived] a uses b, but",
        ),
    ] {
        let recipe = RECIPE.replace(table, &format!("{table}{lines}"));
        std::fs::write(dir.join("recipe.toml"), recipe).unwrap();
        for args in [
            &["press"][..],
            &["status"],
            &["try", "nJet"],
            &["samples", "resolve", "samples.toml"],
        ] {
            refused(&dir, args, says);
        }
    }
}
