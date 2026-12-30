//! Study specification (`samples.toml`, docs/SPEC.md §3) and lockfile (`samples.lock`,
//! docs/FORMAT.md §6.3) parsing, validation, and cross-checking.

pub mod lock;
pub mod samples;

/// Validation diagnostics collected from a study file, plus lines for missing required sections/headers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Problems {
    /// Human-readable error messages, one per issue.
    pub said: Vec<String>,
    /// Boilerplate lines to insert for missing required headers or tables.
    pub missing: Vec<&'static str>,
}

impl Problems {
    /// Creates a `Problems` containing a single message.
    pub(crate) fn one(said: impl Into<String>) -> Self {
        Problems {
            said: vec![said.into()],
            missing: Vec::new(),
        }
    }

    /// Appends a problem message unless an identical message was already recorded.
    fn say(&mut self, said: impl Into<String>) {
        let said = said.into();
        if !self.said.contains(&said) {
            self.said.push(said);
        }
    }

    /// Returns `Ok(value)` if no problems were recorded, otherwise `Err(self)`.
    fn or<T>(self, value: T) -> Result<T, Problems> {
        if self.said.is_empty() && self.missing.is_empty() {
            Ok(value)
        } else {
            Err(self)
        }
    }
}

impl std::fmt::Display for Problems {
    /// Formats one problem per line, listing missing headers/tables first.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let missing = (!self.missing.is_empty()).then(|| {
            format!(
                "it leaves out {}: write {} in",
                self.missing.join(", "),
                match self.missing.len() {
                    1 => "it",
                    _ => "them",
                }
            )
        });
        let lines: Vec<&str> = missing
            .iter()
            .map(String::as_str)
            .chain(self.said.iter().map(String::as_str))
            .collect();
        f.write_str(&lines.join("\n"))
    }
}

pub(crate) use rvr_recipe::unknown;

/// Returns the string slice if `value` is a non-empty TOML string.
fn nonempty(value: &toml::Value) -> Option<&str> {
    value.as_str().filter(|text| !text.is_empty())
}

/// Returns the strings if `value` is a non-empty TOML array of non-empty strings.
fn nonempty_texts(value: &toml::Value) -> Option<Vec<String>> {
    let list = value.as_array().filter(|list| !list.is_empty())?;
    list.iter()
        .map(|text| nonempty(text).map(str::to_owned))
        .collect()
}

/// Lexically normalizes `.` and `..` components in a local path without resolving symlinks.
pub fn lexical(path: &std::path::Path) -> std::path::PathBuf {
    use std::path::{Component, Path};
    let mut out = std::path::PathBuf::new();
    // Preserve leading `~` as home shorthand (never popped by `..`); keep `./~` for literal `~` dirs.
    let home = path.components().next() == Some(Component::Normal("~".as_ref()));
    for (at, part) in path.components().enumerate() {
        match part {
            Component::CurDir => {}
            Component::ParentDir
                if matches!(out.components().next_back(), Some(Component::Normal(_)))
                    && !(home && out == Path::new("~")) =>
            {
                out.pop();
                if out == Path::new(".") {
                    out.clear();
                }
            }
            Component::Normal(name) if at > 0 && name == "~" && out.as_os_str().is_empty() => {
                out.push("./~")
            }
            part => out.push(part),
        }
    }
    out
}

/// Returns whether `text` is a valid UTC timestamp formatted as `YYYY-MM-DDTHH:MM:SSZ`.
pub(crate) fn utc(text: &str) -> bool {
    let form = b"0000-00-00T00:00:00Z";
    let fits = |(c, form): (u8, &u8)| match form {
        b'0' => c.is_ascii_digit(),
        mark => c == *mark,
    };
    if text.len() != form.len() || !text.bytes().zip(form).all(fits) {
        return false;
    }
    let n = |r: std::ops::Range<usize>| text[r].parse::<u32>().unwrap_or(99);
    let (year, month, day) = (n(0..4), n(5..7), n(8..10));
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    (1..=days).contains(&day) && n(11..13) < 24 && n(14..16) < 60 && n(17..19) < 60
}

/// Splits a file path or URL into `(directory, filename)`, using `.` for bare names and `/` at root.
pub fn split(asked: &str) -> (&str, &str) {
    match asked.rsplit_once('/') {
        Some(("", name)) => ("/", name),
        Some(split) => split,
        None => (".", asked),
    }
}

/// Rejoins `(folder, name)` as split by `split`.
pub fn join(folder: &str, name: &str) -> String {
    match folder {
        "/" => format!("/{name}"),
        _ => format!("{folder}/{name}"),
    }
}

/// Matches `name` against glob `pattern` (`*` matches any sequence of chars, `?` matches any single char).
pub fn matches(pattern: &str, name: &str) -> bool {
    let (p, n): (Vec<char>, Vec<char>) = (pattern.chars().collect(), name.chars().collect());
    let (mut pi, mut ni, mut star, mut mark) = (0, 0, None, 0);
    while ni < n.len() {
        if pi < p.len() && p[pi] == '*' {
            (star, mark, pi) = (Some(pi), ni, pi + 1);
        } else if pi < p.len() && (p[pi] == '?' || p[pi] == n[ni]) {
            (pi, ni) = (pi + 1, ni + 1);
        } else if let Some(s) = star {
            (pi, mark) = (s + 1, mark + 1);
            ni = mark;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|c| *c == '*')
}

/// Returns whether `text` consists of exactly `count` lowercase hexadecimal characters.
pub(crate) fn hex(text: &str, count: usize) -> bool {
    text.len() == count
        && text
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

#[cfg(test)]
mod tests {
    use super::*;

    // FORMAT 6, 6.3
    #[test]
    fn times_and_hex() {
        assert!(utc("2026-02-28T23:59:59Z") && utc("2024-02-29T00:00:00Z"));
        assert!(
            !utc("2026-02-29T00:00:00Z")
                && !utc("2026-13-01T00:00:00Z")
                && !utc("2026-01-01 00:00:00")
        );
        assert!(hex("0a1b2c3d", 8) && !hex("0A1B2C3D", 8) && !hex("0a1b2c3", 8));
        let p = |text: &str| lexical(std::path::Path::new(text));
        assert_eq!(p("./d/x.root"), p("d/x.root"));
        assert_eq!(p("d/../e/./x.root"), p("e/x.root"));
        assert_eq!(p("../x.root"), std::path::PathBuf::from("../x.root"));
        // A leading ~ is the home folder: no .. climbs out of it, and a folder named ~ is another.
        assert_ne!(p("~/../x.root"), p("x.root"));
        assert_eq!(p("~/d/../x.root"), p("~/x.root"));
        assert_ne!(p("./~/x.root"), p("~/x.root"));
        assert_eq!(p("./~/x.root"), p("d/../~/x.root"));
        assert_eq!(p("./~/../x.root"), p("x.root"));
    }

    // SPEC 3.8.2; FORMAT 6.3
    #[test]
    fn patterns_and_paths_parted_and_joined_back_as_written() {
        assert!(
            matches("Run2012*_TauPlusX.root", "Run2012B_TauPlusX.root")
                && matches("*.root", "a.root")
        );
        assert!(!matches(
            "Run2012?_Tau*.root",
            "Run2012BC_DoubleMuParked_Muons.root"
        ));
        assert!(matches(
            "SMS-Signal*_Summer22_130X.root",
            "SMS-Signal-2L_TuneCP5_13p6TeV_madgraphMLM-pythia8_Summer22_130X.root"
        ));
        assert!(matches("a?c*", "abc") && !matches("a?c", "ac") && matches("*", ""));
        // A * in a name is matched by a * of the pattern as any other character is.
        assert!(
            matches("x*.root", "x*1.root")
                && matches("a*b", "a*xb")
                && matches("x*", "x*y*")
                && !matches("x*.root", "y*.root")
        );
        for asked in [
            "root://eospublic.cern.ch//x.root",
            "root://h//eos/a/x.root",
            "/x.root",
            "./x.root",
            "~/d/x.root",
            "d//x.root",
        ] {
            let (folder, name) = split(asked);
            assert_eq!(join(folder, name), asked);
        }
        assert_eq!(join(split("x.root").0, "x.root"), "./x.root");
    }
}
