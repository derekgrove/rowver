//! Loads a study's three source files (`recipe.toml`, `samples.toml`, `samples.lock`) and wraps
//! recipe and lock validation errors with user-facing guidance.

use rowver::study::lock::Lock;
use rvr_recipe::Recipe;
use std::path::{Path, PathBuf};

/// Path to the recipe reference documentation.
const RECIPES: &str = rvr_recipe::REFERENCE;

/// Canonicalizes `given` and verifies that it is an existing directory.
pub(crate) fn folder(given: &Path) -> Result<PathBuf, String> {
    let dir = given
        .canonicalize()
        .map_err(|e| rowver::plain_io(given, &e))?;
    if dir.is_dir() {
        Ok(dir)
    } else {
        Err(format!(
            "{} is not a folder: give the folder of a study",
            given.display()
        ))
    }
}

/// Resolves a study directory's canonical path, validated study name, and output `.rvr` path (`--out` or `DIR/<name>.rvr`).
pub fn study(
    given: Option<PathBuf>,
    out: Option<PathBuf>,
) -> Result<(PathBuf, String, PathBuf), String> {
    let given = given.unwrap_or_else(|| PathBuf::from("."));
    let dir = folder(&given)?;
    let name = dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("study")
        .to_string();
    if !rowver::rvr::study_name(&name) {
        return Err(format!("{}: the study folder's name {name:?} is not one a file can record (nonempty, not . or .., with no /, \\ or control character): rename the folder", dir.display()));
    }
    let target = out.unwrap_or_else(|| {
        if given.as_os_str() == "." {
            PathBuf::from(format!("{name}.rvr"))
        } else {
            given.join(format!("{name}.rvr"))
        }
    });
    Ok((dir, name, target))
}

/// Raw UTF-8 contents of a study's three source files.
#[derive(Clone)]
pub struct Texts {
    /// Contents of `recipe.toml`.
    pub recipe: String,
    /// Contents of `samples.toml`.
    pub samples: String,
    /// Contents of `samples.lock`.
    pub lock: String,
}

/// Canonical filenames of a study's three source files.
const FILES: [&str; 3] = ["recipe.toml", "samples.toml", "samples.lock"];

/// Recovery hint when `samples.toml` is missing alongside an existing `samples.lock`.
const BACK: &str = "put samples.toml back (git checkout samples.toml)";

/// Formats ordered setup/recovery instructions listing the `missing` study files in `dir`.
fn lacking(dir: &Path, missing: &[&str]) -> String {
    let shown = dir.display();
    if missing == FILES {
        return format!("{shown} is not a study folder: it has no recipe.toml, samples.toml or samples.lock.\nRun this in a study's folder (or name the folder), or make a study with rvr new DIR.");
    }
    if missing == ["samples.toml"] {
        return format!("{shown} has a samples.lock but no samples.toml: {BACK}. A .rvr file carries both, so a press needs both.");
    }
    let lock = !missing.contains(&"samples.lock");
    let mut steps = Vec::new();
    if missing.contains(&"recipe.toml") {
        let it = if missing.len() == 1 {
            "one"
        } else {
            "recipe.toml"
        };
        steps.push(format!(
            "write {it} (rvr new DIR makes an example; the reference is {RECIPES})"
        ));
    }
    if missing.contains(&"samples.toml") {
        // When `samples.lock` exists, `samples.toml` was previously present and deleted.
        steps.push(if lock {
            BACK.into()
        } else {
            "write samples.toml, saying what the study reads (rvr new DIR makes an example)".into()
        });
    }
    if !lock {
        steps.push("run rvr samples resolve samples.toml there".into());
    }
    format!(
        "{shown} has no {}: {}.",
        missing.join(" or "),
        steps.join(", then ")
    )
}

/// Verifies `given` is an existing directory containing at least one study file.
pub(crate) fn started(given: &Path) -> Result<(), String> {
    let dir = folder(given)?;
    let gone = |file: &&str| matches!(std::fs::metadata(dir.join(file)), Err(e) if e.kind() == std::io::ErrorKind::NotFound);
    if FILES.iter().all(gone) {
        Err(lacking(&dir, &FILES))
    } else {
        Ok(())
    }
}

/// Reads one study file (`file`) from `dir`, returning setup instructions if missing.
fn one(dir: &Path, file: &str) -> Result<String, String> {
    std::fs::read_to_string(dir.join(file)).map_err(|e| {
        let dir = dir.canonicalize().unwrap_or_else(|_| dir.into());
        match e.kind() {
            std::io::ErrorKind::NotFound => lacking(&dir, &[file]),
            _ => rowver::plain_io(dir.join(file), &e),
        }
    })
}

/// Reads `dir/recipe.toml`, returning setup instructions if missing.
pub(crate) fn recipe_file(dir: &Path) -> Result<String, String> {
    one(dir, "recipe.toml")
}

/// Reads all three study files from `dir`, combining any missing-file or I/O errors into one message.
pub fn read(dir: &Path) -> Result<Texts, String> {
    let read = FILES.map(|file| std::fs::read_to_string(dir.join(file)));
    let (mut missing, mut said) = (Vec::new(), Vec::new());
    for (file, text) in FILES.iter().zip(&read) {
        match text {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => missing.push(*file),
            Err(e) => said.push(rowver::plain_io(dir.join(file), e)),
            Ok(_) => {}
        }
    }
    if !missing.is_empty() {
        said.insert(0, lacking(dir, &missing));
    }
    if !said.is_empty() {
        return Err(said.join("\n"));
    }
    let [recipe, samples, lock] = read.map(Result::unwrap_or_default);
    Ok(Texts {
        recipe,
        samples,
        lock,
    })
}

/// Reads and validates `dir/samples.lock`.
pub fn lock(dir: &Path) -> Result<Lock, String> {
    lock_of(&one(dir, "samples.lock")?, "samples.lock")
}

/// Parses and validates a lock file's text, naming `name` in any error message.
pub fn lock_of(text: &str, name: &str) -> Result<Lock, String> {
    Lock::read(text).map_err(|p| {
        format!(
            "{name} does not check out: {}. Run rvr samples resolve samples.toml again.",
            p.to_string().replace('\n', "; ")
        )
    })
}

/// Parses and validates `recipe.toml` text, prefixing each error line with `"recipe.toml: "`.
pub fn read_recipe(source: &str) -> Result<Recipe, String> {
    Recipe::read(source).map_err(|e| {
        e.0.lines()
            .map(|line| format!("recipe.toml: {line}"))
            .collect::<Vec<_>>()
            .join("\n")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_is_told_once_what_it_lacks_and_what_to_do_in_order() {
        let told = |missing: &[&str]| lacking(Path::new("/s"), missing);
        let recipe = format!("(rvr new DIR makes an example; the reference is {RECIPES})");
        assert_eq!(told(&FILES), "/s is not a study folder: it has no recipe.toml, samples.toml or samples.lock.\nRun this in a study's folder (or name the folder), or make a study with rvr new DIR.");
        assert_eq!(
            told(&["recipe.toml"]),
            format!("/s has no recipe.toml: write one {recipe}.")
        );
        assert_eq!(told(&["samples.toml"]), "/s has a samples.lock but no samples.toml: put samples.toml back (git checkout samples.toml). A .rvr file carries both, so a press needs both.");
        assert_eq!(
            told(&["samples.lock"]),
            "/s has no samples.lock: run rvr samples resolve samples.toml there."
        );
        assert_eq!(told(&["recipe.toml", "samples.toml"]), format!("/s has no recipe.toml or samples.toml: write recipe.toml {recipe}, then put samples.toml back (git checkout samples.toml)."));
        assert_eq!(told(&["recipe.toml", "samples.lock"]), format!("/s has no recipe.toml or samples.lock: write recipe.toml {recipe}, then run rvr samples resolve samples.toml there."));
        assert_eq!(told(&["samples.toml", "samples.lock"]), "/s has no samples.toml or samples.lock: write samples.toml, saying what the study reads (rvr new DIR makes an example), then run rvr samples resolve samples.toml there.");
    }
}
