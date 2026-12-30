//! `rvr branches`: lists the branches of a sample's tree alphabetically with their RowVer type
//! and shape, reading from `samples.lock` when present or inspecting the first ROOT file directly.

use crate::options::Options;
use rowver::rvr::grouped as count;
use std::path::Path;

pub(crate) const USAGE: &str = "usage:
  rvr branches [DIR] [--sample NAME] [--find TEXT]
      the branches of the first file of the first sample (or NAME) of the study in DIR (.),
      in alphabetical order; --find shows only the branches whose name holds TEXT (in any
      case)";

/// Runs `rvr branches` and returns its exit code.
pub fn main(options: &Options) -> u8 {
    crate::report("branches", run(options).map(|()| 0))
}

fn run(options: &Options) -> Result<(), String> {
    let find = options.value("--find").map(str::to_lowercase);
    let dir = Path::new(options.words.first().map_or(".", String::as_str));
    let (name, tree, at, list) = if dir.join("samples.lock").exists() {
        let lock = crate::texts::lock(dir)?;
        // Warn if `samples.toml` changed or cannot be read alongside the lockfile.
        match std::fs::read_to_string(dir.join("samples.toml")) {
            Ok(samples) if crate::agree::stale(&samples, &lock) => println!("samples.toml has changed since samples.lock was written: these are the files of the lock ({}).", lock.resolved),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => println!("There is no samples.toml beside samples.lock to read: these are the files of the lock ({}).", lock.resolved),
            Err(e) => println!("samples.toml beside samples.lock could not be read ({}): showing branch list from lock ({}).", rowver::described(&e), lock.resolved),
        }
        let sample = &lock.samples[crate::open::sample_in(&lock, options.value("--sample"))?];
        let list = lock
            .branches_of(sample)
            .expect("the lock validator checks every sample names a branch list it holds");
        let at = sample.files.first().map_or(String::new(), |f| f.at.clone());
        (sample.name.clone(), sample.tree.clone(), at, list.clone())
    } else {
        crate::texts::started(dir)?;
        let (sample, at, list) =
            crate::samples::first_file(&dir.join("samples.toml"), options.value("--sample"))?;
        (sample.name, sample.tree, at, list)
    };
    let first = at.rsplit('/').next().unwrap_or(&at);
    let found = |name: &str| {
        find.as_ref()
            .is_none_or(|text| name.to_lowercase().contains(text))
    };
    let total = count(list.list.len() as u64);
    match &find {
        None => println!("{name}: {first}, tree {tree}, {total} branches"),
        Some(text) => {
            let n = list.list.iter().filter(|b| found(&b.name)).count();
            println!("{name}: {first}, tree {tree}, {n} of its {total} branches hold {text:?}")
        }
    }
    // Print readable branches sorted case-insensitively by name: `<name>  <kind>  <shape>`.
    let mut listed: Vec<(&str, &str, String)> = Vec::new();
    let mut unreadable = Vec::new();
    for branch in list.list.iter().filter(|b| found(&b.name)) {
        let shape = branch.shape.to_string();
        match &branch.why {
            Some(why) => unreadable.push((branch.name.as_str(), why.as_str())),
            None => listed.push((&branch.name, &branch.kind, shape)),
        }
    }
    listed.sort_by_cached_key(|(name, _, _)| name.to_lowercase());
    let width = listed
        .iter()
        .map(|(name, _, _)| name.len())
        .max()
        .unwrap_or(0);
    println!();
    for (name, kind, shape) in &listed {
        println!("  {name:width$}  {kind:2}  {shape}");
    }
    if !unreadable.is_empty() {
        println!("\nNot readable by rvr:");
        for (name, why) in unreadable {
            println!("  {name}  ({why})");
        }
    }
    Ok(())
}
