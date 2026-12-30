//! `rvr` CLI library: creates studies, resolves samples, presses `.rvr` files, and validates,
//! dumps, inspects, and diffs them. Entry point `run` is also invoked by the Python `rvr` wrapper.

mod agree;
mod branches;
mod core;
mod derive;
mod diff;
mod dump;
mod empty;
mod files;
mod fill;
mod gather;
mod held;
mod holes;
mod journal;
mod key;
mod new;
mod open;
mod options;
mod plan;
mod press;
mod progress;
mod proxy;
mod reproduce;
mod reuse;
mod rowdiff;
mod samples;
mod status;
mod tables;
mod take;
mod texts;
mod tool;
mod trying;
mod written;

use options::{
    Command, Options,
    Takes::{Kinds, No, Value},
};
use rowver::change::Restored;
use std::path::Path;

/// Parses and validates a `recipe.toml` string for pressing.
pub use texts::read_recipe;

const USAGE: &str = "usage:
  rvr new DIR                              start a study: samples.toml, recipe.toml, .gitignore
  rvr samples expand|resolve|check|plan ...
                                           what a study reads (rvr samples alone lists them)
  rvr press [DIR] [--events N|all] [--random] [--seed S] [--out FILE] [--workers N] [--full]
            [--fill [KINDS]] [--restart]
                                           press the study in DIR (.) into DIR/<its name>.rvr;
                                           --fill reads only its holes again
  rvr status [DIR] [--out FILE] [--events N|all] [--random] [--seed S] [--holes]
                                           is the study's .rvr current and whole, and what would
                                           press read
  rvr branches [DIR] [--sample NAME] [--find TEXT]
                                           the branches a sample's file holds
  rvr try \"EXPRESSION\" [DIR] [--events N] [--sample NAME] [--kept]
                                           what an expression gives on a sample's first events
  rvr derive FILE 'NAME = EXPRESSION'... | --drop NAME... | --rename OLD NEW
                                           add, drop or rename derived columns of a pressed file
  rvr validate FILE... [--complete]        check files and evaluate derived columns;
                                           --complete fails a file with holes, or an empty one
  rvr dump FILE [--files] [--recipe] [--samples] [--lock] [--columns] [--all]
                                           the header in full, the study's texts, every column
                                           (--all: every value, one row a line)
  rvr header FILE                          the JSON header only, as the file holds it
  rvr diff A B                             which column of which sample differs, from the headers
  rvr diff A B --rows [--key COLUMN,…] [--sample NAME]
                                           event by event: the events only one holds, the first
                                           value that differs (matched by file and entry, or --key)
  rvr reproduce FILE [DIR] [--study FOLDER] [--workers N] [--texts]
                                           press FILE's own study again and diff the two;
                                           --texts writes its three texts into DIR, pressing none
  rvr empty FILE... [--study FOLDER] [--anyway] [--force | -f]
                                           strip a file's column arrays, keeping its header to refill
  rvr refill FILE [--study FOLDER] [--workers N]
                                           re-press an emptied file's column arrays from its study
  rvr tool FILE [KEY --set DATA.json | KEY --get [OUT.json] | KEY... --drop] [--force | -f]
                                           inspect, set, export, or drop a file's tool keys
  rvr key new [NAME]                       create a signing keypair
  rvr key show                             print your public key
  rvr key trust KEY NAME...                trust files signed by KEY under NAME
  rvr proxy                                show your grid proxy status
  rvr proxy init [--hours H]               create a CMS grid proxy from ~/.globus (1 to 720, default 192)
  rvr --version                            print rvr version and build commit
  rvr, rvr help [CMD], rvr --help (-h)     print this usage (or pass --help / -h to any command)";

/// Usage strings for commands defined directly in this module.
const NEW: &str =
    "usage:\n  rvr new DIR    start a study in DIR: samples.toml, recipe.toml and .gitignore";
const VALIDATE: &str = "usage:\n  rvr validate FILE... [--complete]    check files in full; --complete fails a file with holes, or an empty one";
const DUMP: &str = "usage:\n  rvr dump FILE [--files] [--recipe] [--samples] [--lock] [--columns] [--all]\n      the header in full, the study's texts and every column, or only the parts named, in the order\n      given; --all prints every value of every column, one row a line (with --columns, or alone)";
const HEADER: &str = "usage:\n  rvr header FILE    the header's bytes, as the file holds them";
const DIFF: &str = "usage:\n  rvr diff A B                                     where two files differ, from their headers alone\n  rvr diff A B --rows [--key COLUMN,…] [--sample NAME]\n      event by event: the events only one holds, and the first value that differs";

/// Command registry defining each subcommand's accepted flags, positional bounds, and usage text.
const COMMANDS: &[Command] = &[
    Command {
        name: "new",
        flags: &[],
        words: (1, 1, "one folder, DIR"),
        dashes: false,
        usage: NEW,
    },
    Command {
        name: "samples expand",
        flags: &[("--json", No, None)],
        words: (1, 1, "one samples.toml"),
        dashes: false,
        usage: samples::USAGE,
    },
    Command {
        name: "samples resolve",
        flags: &[],
        words: (1, 1, "one samples.toml"),
        dashes: false,
        usage: samples::USAGE,
    },
    Command {
        name: "samples check",
        flags: &[],
        words: (1, 1, "one samples.lock"),
        dashes: false,
        usage: samples::USAGE,
    },
    Command {
        name: "samples plan",
        flags: &[
            ("--events", Value, None),
            ("--random", No, None),
            ("--seed", Value, None),
        ],
        words: (1, 1, "one samples.lock"),
        dashes: false,
        usage: samples::USAGE,
    },
    Command {
        name: "branches",
        flags: &[("--sample", Value, None), ("--find", Value, None)],
        words: (0, 1, "at most one study folder"),
        dashes: false,
        usage: branches::USAGE,
    },
    Command {
        name: "try",
        flags: &[
            ("--events", Value, None),
            ("--sample", Value, None),
            ("--kept", No, None),
        ],
        words: (1, 2, "one expression and at most one study folder"),
        dashes: true,
        usage: trying::USAGE,
    },
    Command {
        name: "press",
        flags: &[
            ("--events", Value, None),
            ("--random", No, None),
            ("--seed", Value, None),
            ("--out", Value, None),
            ("--workers", Value, None),
            ("--full", No, None),
            ("--fill", Kinds, None),
            ("--restart", No, None),
        ],
        words: (0, 1, "at most one study folder"),
        dashes: false,
        usage: press::USAGE,
    },
    Command {
        name: "status",
        flags: &[
            ("--out", Value, None),
            ("--events", Value, None),
            ("--random", No, None),
            ("--seed", Value, None),
            ("--holes", No, None),
        ],
        words: (0, 1, "at most one study folder"),
        dashes: false,
        usage: status::USAGE,
    },
    Command {
        name: "derive",
        flags: &[("--drop", No, None), ("--rename", No, None)],
        words: (2, usize::MAX, "a file and what to change of it"),
        dashes: false,
        usage: derive::USAGE,
    },
    Command {
        name: "validate",
        flags: &[("--complete", No, None)],
        words: (1, usize::MAX, "the files to check"),
        dashes: false,
        usage: VALIDATE,
    },
    Command {
        name: "dump",
        flags: &[
            ("--files", No, None),
            ("--recipe", No, None),
            ("--samples", No, None),
            ("--lock", No, None),
            ("--columns", No, None),
            ("--all", No, None),
        ],
        words: (1, 1, "one file"),
        dashes: false,
        usage: DUMP,
    },
    Command {
        name: "header",
        flags: &[],
        words: (1, 1, "one file"),
        dashes: false,
        usage: HEADER,
    },
    Command {
        name: "diff",
        flags: &[
            ("--rows", No, None),
            ("--key", Value, None),
            ("--sample", Value, None),
        ],
        words: (2, 2, "two files, A and B"),
        dashes: false,
        usage: DIFF,
    },
    Command {
        name: "reproduce",
        flags: &[
            ("--study", Value, None),
            ("--workers", Value, None),
            ("--texts", No, None),
        ],
        words: (1, 2, "a file and at most one folder"),
        dashes: false,
        usage: reproduce::USAGE,
    },
    Command {
        name: "empty",
        flags: &[
            ("--study", Value, None),
            ("--anyway", No, None),
            ("--force", No, Some("-f")),
        ],
        words: (1, usize::MAX, "the files to empty"),
        dashes: false,
        usage: empty::USAGE,
    },
    Command {
        name: "refill",
        flags: &[("--study", Value, None), ("--workers", Value, None)],
        words: (1, 1, "one file"),
        dashes: false,
        usage: empty::USAGE,
    },
    Command {
        name: "tool",
        flags: &[
            ("--set", Value, None),
            ("--get", No, None),
            ("--drop", No, None),
            ("--force", No, Some("-f")),
        ],
        words: (
            1,
            usize::MAX,
            "a file, then a tool key (or keys to drop) and what to do with it",
        ),
        dashes: true,
        usage: tool::USAGE,
    },
    Command {
        name: "key new",
        flags: &[],
        words: (0, 1, "at most one name"),
        dashes: false,
        usage: key::USAGE,
    },
    Command {
        name: "key show",
        flags: &[],
        words: (0, 0, "no words"),
        dashes: false,
        usage: key::USAGE,
    },
    Command {
        name: "key trust",
        flags: &[],
        words: (2, usize::MAX, "a key and its owner's name"),
        dashes: false,
        usage: key::USAGE,
    },
    Command {
        name: "proxy",
        flags: &[],
        words: (0, 0, "no words but init"),
        dashes: false,
        usage: proxy::USAGE,
    },
    Command {
        name: "proxy init",
        flags: &[("--hours", Value, None)],
        words: (0, 0, "no words"),
        dashes: false,
        usage: proxy::USAGE,
    },
    Command {
        name: "help",
        flags: &[],
        words: (0, 0, "no words"),
        dashes: false,
        usage: USAGE,
    },
];

/// Yields each command's name and positional argument description for CLI tests.
#[doc(hidden)]
pub fn commands() -> impl Iterator<Item = (&'static str, &'static str)> {
    COMMANDS.iter().map(|c| (c.name, c.words.2))
}

/// Top-level commands that dispatch to a second-level subcommand.
const SUBCOMMANDS: [(&str, &[&str]); 3] = [
    ("samples", &["expand", "resolve", "check", "plan"]),
    ("key", &["new", "show", "trust"]),
    ("proxy", &["init"]),
];

/// Installs a panic hook that exits with status 141 (`SIGPIPE`) on broken stdout pipes (`rvr dump … | head`).
pub fn quiet_on_closed_pipe() {
    let usual = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let said = info
            .payload()
            .downcast_ref::<String>()
            .map(String::as_str)
            .unwrap_or("");
        if said.starts_with("failed printing to stdout") && said.contains("Broken pipe") {
            std::process::exit(CLOSED);
        }
        usual(info);
    }));
}

/// Exit status when stdout closes early (POSIX `128 + SIGPIPE`; SPEC §5.1.6).
pub(crate) const CLOSED: i32 = 141;

/// Writes `bytes` to stdout, exiting with 141 on broken pipe or returning a formatted error for `command`.
pub(crate) fn out(command: &str, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(bytes).and_then(|()| stdout.flush()).map_err(|e| match e.kind() {
        std::io::ErrorKind::BrokenPipe => std::process::exit(CLOSED),
        _ => format!("rvr {command}: standard output could not be written ({}): free space where it goes, or send it elsewhere", rowver::described(&e)),
    })
}

/// Looks up a command specification by full name.
fn named(name: &str) -> Option<&'static Command> {
    COMMANDS.iter().find(|c| c.name == name)
}

/// Prints a usage error for `command` to stderr and returns exit code 2.
pub(crate) fn wrong(command: &str, why: &str) -> u8 {
    let usage = named(command).map_or(USAGE, |c| c.usage);
    eprintln!("rvr {command}: {why}\n{usage}");
    2
}

/// Executes `rvr` with the given CLI arguments (excluding `argv[0]`) and returns its exit code.
pub fn run(args: &[std::ffi::OsString]) -> u8 {
    let mut words = Vec::new();
    for arg in args {
        match arg.to_str() {
            Some(word) => words.push(word),
            None => {
                eprintln!("rvr: the argument {:?} is not UTF-8 text, and rvr reads only UTF-8: give it in UTF-8 (rename a file whose name is not)", arg.to_string_lossy());
                return 2;
            }
        }
    }
    match read_words(&words) {
        Ok((command, options)) => command_run(command.name, &options),
        Err(status) => status,
    }
}

/// Parses CLI tokens into a command definition and its options, or handles `--help`/`--version`/usage errors.
fn read_words(args: &[&str]) -> Result<(&'static Command, Options), u8> {
    let mut tops: Vec<&str> = COMMANDS
        .iter()
        .map(|c| c.name.split(' ').next().unwrap_or(c.name))
        .collect();
    tops.dedup();
    // Skip any leading flags (and their arguments) to locate the command name and optional subcommand.
    let Some(at) = first_word(args) else {
        return Err(bare(args));
    };
    if !tops.contains(&args[at]) {
        eprintln!(
            "rvr: {} is not a command.{}\n{USAGE}",
            args[at],
            rvr_recipe::meant(args[at], tops.iter().copied())
        );
        return Err(2);
    }
    let mut rest = args.to_vec();
    rest.remove(at);
    if args[at] == "help" && rest.len() == 1 {
        if let Some(cmd) = COMMANDS
            .iter()
            .find(|c| c.name == rest[0] || c.name.starts_with(&format!("{} ", rest[0])))
        {
            println!("{}", cmd.usage);
            return Err(0);
        }
    }
    let mut name = args[at].to_owned();
    if let Some((top, subs)) = SUBCOMMANDS.iter().find(|(top, _)| *top == args[at]) {
        let usage = COMMANDS
            .iter()
            .find(|c| c.name.starts_with(top))
            .map_or(USAGE, |c| c.usage);
        match first_word(&rest) {
            Some(sub) if subs.contains(&rest[sub]) => name = format!("{top} {}", rest.remove(sub)),
            _ if rest.iter().any(|w| *w == "--help" || *w == "-h") => {
                println!("{usage}");
                return Err(0);
            }
            _ if *top == "proxy" => {}
            Some(sub) => {
                eprintln!(
                    "rvr {top}: {} is not one of its commands, {}.{}\n{usage}",
                    rest[sub],
                    subs.join(", "),
                    rvr_recipe::meant(rest[sub], subs.iter().copied())
                );
                return Err(2);
            }
            None => {
                eprintln!("rvr {top}: give one of {}.\n{usage}", subs.join(", "));
                return Err(2);
            }
        }
    }
    let Some(command) = named(&name) else {
        return Err(wrong(&name, "it is not a command"));
    };
    if command.name != "help" && rest.iter().any(|w| *w == "--help" || *w == "-h") {
        println!("{}", command.usage);
        return Err(0);
    }
    options::read(command, &rest)
        .map(|options| (command, options))
        .map_err(|why| wrong(command.name, &why))
}

/// Entry points exposed for `cargo fuzz` targets (compiled only under `--cfg fuzzing`).
#[cfg(fuzzing)]
#[doc(hidden)]
pub mod fuzzing {
    /// Parses CLI arguments through `read_words` without executing any command.
    pub fn words(args: &[&str]) {
        let _ = super::read_words(args);
    }

    /// Parses an HTTP `multipart/byteranges` response body for a request of `asked` bytes.
    pub fn multipart(content_type: &str, answer: &[u8], asked: u64) {
        if let Some(boundary) = hep_root::remote::multipart::parse_boundary(content_type) {
            let _ = hep_root::remote::multipart::parse_parts(answer, &boundary, asked);
        }
    }
}

/// Finds the index of the first non-flag token in `args`, skipping any preceding flags and their values.
fn first_word(args: &[&str]) -> Option<usize> {
    let mut at = 0;
    while let Some(word) = args.get(at) {
        if !word.starts_with('-') {
            return Some(at);
        }
        let takes = COMMANDS
            .iter()
            .flat_map(|c| c.flags)
            .filter(|(flag, _, short)| flag == word || *short == Some(*word))
            .map(|(_, takes, _)| *takes)
            .next();
        at += match takes {
            Some(Value) => 2,
            Some(Kinds) if args.get(at + 1).is_some_and(|next| options::kinds(next)) => 2,
            _ => 1,
        };
    }
    None
}

/// Handles bare `rvr` invocations (no subcommand): prints usage, version, or a flag error.
fn bare(args: &[&str]) -> u8 {
    match args {
        [] | ["-h"] | ["--help"] => {
            println!("{USAGE}\n\n{}", samples::USAGE);
            0
        }
        ["--version"] => {
            println!(
                "rvr {} (reads and writes rowver {}; commit {})",
                env!("CARGO_PKG_VERSION"),
                rowver::VERSION,
                press::commit()
            );
            0
        }
        _ => {
            let own = ["--version", "--help", "-h"];
            let why = match args.iter().find(|flag| !own.contains(flag)) {
                Some(flag) => format!("{flag} is not a top-level flag (rvr alone takes --version or --help/-h): specify a subcommand first"),
                None if args[1..].contains(&args[0]) => format!("{} was specified more than once", args[0]),
                None => "pass either --version or --help/-h, not both".to_owned(),
            };
            eprintln!("rvr: {why}\n{USAGE}");
            2
        }
    }
}

/// Returns how many leading positional arguments of `name` are `.rvr` files to recover before dispatch
/// (SPEC §8.12). `validate` and `empty` recover each file individually to report per-file failures.
fn opened(name: &str) -> usize {
    match name {
        "diff" => 2,
        "derive" | "dump" | "header" | "reproduce" | "refill" | "tool" => 1,
        _ => 0,
    }
}

/// Recovers any interrupted in-place update journal on `file` and reports the outcome to stderr.
pub(crate) fn restored(file: &Path) -> Result<(), String> {
    rowver::change::restore(file)
        .map(|restored| told(file, restored))
        .map_err(|e| rowver::plain(file, &e))
}

/// Acquires an exclusive writer lock on `file`, recovering any interrupted journal and reporting it to stderr.
pub(crate) fn locked(file: &Path) -> Result<rowver::change::Locked, String> {
    let locked = rowver::change::Locked::take(file).map_err(|e| rowver::plain(file, &e))?;
    told(file, locked.restored());
    Ok(locked)
}

/// Prints a stderr status message describing any rollback journal recovery performed on `file` (SPEC §8.12).
fn told(file: &Path, restored: Restored) {
    let real = rowver::change::resolved(file);
    let shown = real.display();
    match restored {
        Restored::PutBack => eprintln!("Reverted {shown}: an incomplete update was rolled back."),
        Restored::PutBackWithoutLock => eprintln!("Reverted {shown} (without file lock support on this filesystem): an incomplete update was rolled back."),
        Restored::LetGo => eprintln!("Removed stale journal {shown}-journal: the incomplete update had not modified {shown}, so the file is unchanged."),
        Restored::Finished => eprintln!("Removed completed journal {shown}-journal: the update to {shown} had already finished."),
        Restored::NoFile => eprintln!("Removed orphan journal {shown}-journal: {shown} no longer exists."),
        Restored::Nothing => {}
    }
}

/// Prints a notice if `file` had to be rewritten anew and renamed into place instead of edited in place.
pub(crate) fn anew(file: &Path, locked: &rowver::change::Locked) {
    if let Some(why) = locked.anew() {
        told_anew(file, &why, false);
    }
}

/// Prints whether `file` was (or would be, for `rvr status`) rewritten anew because in-place editing is unavailable.
pub(crate) fn told_anew(file: &Path, why: &str, would: bool) {
    let done = if would {
        "rvr press would write it anew and move it over"
    } else {
        "wrote it anew and moved it over"
    };
    println!(
        "{} cannot be changed in place ({why}): {done}.",
        file.display()
    );
}

/// Debug-only test hook: waits up to 60s while the file named by `RVR_HOLD` exists (SPEC §8.12).
pub(crate) fn hold() {
    #[cfg(debug_assertions)]
    if let Some(hold) = std::env::var_os("RVR_HOLD") {
        eprintln!("Holding the first of its locks, as RVR_HOLD asks.");
        let until = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while Path::new(&hold).exists() && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}

/// Dispatches a parsed command and its options, returning the process exit code.
fn command_run(name: &str, options: &Options) -> u8 {
    let words = options.plain();
    for file in words.iter().take(opened(name)) {
        if let Err(why) = restored(Path::new(file)) {
            report(name, Err(why));
            // `rvr diff` reserves exit code 1 for differences; unreadable files exit 2.
            return if name == "diff" { 2 } else { 1 };
        }
    }
    match name {
        "new" => report("new", new::main(words[0]).map(|()| 0)),
        "samples expand" | "samples resolve" | "samples check" | "samples plan" => {
            samples::main(name, options)
        }
        "branches" => branches::main(options),
        "try" => trying::main(options),
        "press" => press::main(options),
        "status" => status::main(options),
        "derive" => derive::main(options),
        "validate" => validate(&words, options.has("--complete")),
        "dump" => {
            let all = options.has("--all");
            let mut parts: Vec<&str> = options.flags.iter().map(|(flag, _)| *flag).collect();
            parts.retain(|part| *part != "--all");
            match parts.iter().find(|part| **part != "--columns") {
                Some(part) if all => wrong("dump", &format!("--all prints every value of the columns, and {part} prints no column: give --all alone or with --columns")),
                _ => report("dump", dump::main(words[0], &parts, all).map(|()| 0)),
            }
        }
        "header" => header(words[0]),
        "diff" if options.has("--rows") => rowdiff::main(
            words[0],
            words[1],
            options.value("--key"),
            options.value("--sample"),
        ),
        "diff" if options.has("--key") || options.has("--sample") => wrong(
            "diff",
            "--key and --sample compare events, which only rvr diff A B --rows does: add --rows",
        ),
        "diff" => diff::main(words[0], words[1]),
        "reproduce" => reproduce::main(options),
        "empty" => empty::empty_main(options),
        "refill" => empty::refill_main(options),
        "tool" => tool::main(options),
        "key new" | "key show" | "key trust" => key::main(name, &words),
        "proxy" | "proxy init" => proxy::main(name, options),
        _ => {
            println!("{USAGE}\n\n{}", samples::USAGE);
            0
        }
    }
}

/// Returns true when both stdin and stderr are interactive terminals.
pub(crate) fn at_terminal() -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
}

/// Prompts `question` on stderr and returns true if the user answers `y` or `yes`.
pub(crate) fn yes(question: &str) -> Result<bool, String> {
    eprint!("{question}");
    let mut answer = String::new();
    std::io::stdin()
        .read_line(&mut answer)
        .map_err(|e| format!("the answer could not be read ({})", rowver::described(&e)))?;
    Ok(["y", "yes"]
        .iter()
        .any(|yes| answer.trim().eq_ignore_ascii_case(yes)))
}

/// Unwraps a command exit code, or prints `rvr <command>: <error>` to stderr and returns 1.
pub(crate) fn report(command: &str, result: Result<u8, String>) -> u8 {
    result.unwrap_or_else(|error| {
        eprintln!("rvr {command}: {error}");
        1
    })
}

/// Prints a file's raw header bytes to stdout, then validates the header (exiting 1 if invalid).
fn header(file: &str) -> u8 {
    let text = match rowver::rvr::header_text(file) {
        Ok(text) => text,
        Err(e) => return report("header", Err(rowver::plain(file, &e))),
    };
    if let Err(why) = out("header", &text) {
        eprintln!("{why}");
        return 1;
    }
    match rowver::rvr::Reader::inspect(file).map(|(_, checked)| checked) {
        Ok(Ok(())) => 0,
        Ok(Err(why)) => report(
            "header",
            Err(format!(
                "{file}: its header is printed as the file holds it, but it fails its checks: {}",
                rowver::words(Path::new(file), &why)
            )),
        ),
        Err(e) => report("header", Err(rowver::plain(file, &e))),
    }
}

/// Validates each file in `words` (including derived columns), failing on holes or empty files when `complete` is set.
fn validate(words: &[&str], complete: bool) -> u8 {
    let mut status = 0;
    for file in words {
        match checked(file, complete) {
            Ok(held) => println!("{file}: valid, {held}"),
            Err(why) => {
                eprintln!("{file}: INVALID: {why}");
                status = 1;
            }
        }
    }
    status
}

/// Validates `file` and formats its one-line summary, or returns the validation error.
fn checked(file: &str, complete: bool) -> Result<String, String> {
    let summary = rowver::change::restore(file)
        .and_then(|restored| {
            told(Path::new(file), restored);
            rowver::rvr::validate_file(file)
        })
        .map_err(|e| match e {
            rowver::Error::Io(e) => rowver::plain_it(&e),
            e => rowver::words(Path::new(file), &e),
        })?;
    let derived = match (summary.derived, summary.empty) {
        (0, _) => String::new(),
        (n, true) => format!("{n} derived (evaluated once refilled), "),
        (n, false) => format!("{n} derived, "),
    };
    let signed = match summary.header.get("signature") {
        Some(signature) => key::signer(signature["key"].as_str().unwrap_or_default()),
        None => "not signed".into(),
    };
    let read = match entries_read(&summary.header["made"]) {
        (1, 1) => "read its 1 entry, ".to_owned(),
        (read, total) if read == total => {
            format!("read all {} entries, ", rowver::rvr::grouped(total))
        }
        (read, total) => format!(
            "read {} of {}, ",
            rowver::rvr::grouped(read),
            samples::some(total as usize, "entry", "entries")
        ),
    };
    let holes = rowver::rvr::holes(&summary.header);
    let empty = if summary.empty {
        "empty (rvr refill presses its columns again), "
    } else {
        ""
    };
    let said = format!("{derived}{read}{}{empty}{signed}", holed(&holes));
    // With `--complete`, reject empty files or files containing holes.
    if complete && summary.empty {
        return Err(format!("it is empty, and --complete asks for its columns ({said}): rvr refill presses them again"));
    }
    if complete && !holes.is_empty() {
        return Err(format!("it has holes, and --complete asks for none ({said}): rvr status lists them, rvr press --fill reads them again"));
    }
    Ok(format!(
        "{}, {}, {said}",
        samples::some(summary.rows, "row", "rows"),
        samples::some(summary.columns, "column", "columns")
    ))
}

/// Sums `(events_read, events_total)` across all samples in a validated `made` section.
pub(crate) fn entries_read(made: &serde_json::Value) -> (u64, u64) {
    let samples = made["files"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(_, sample)| &sample["metadata"]);
    samples.fold((0, 0), |(read, total), metadata| {
        (
            read + metadata["events_read"].as_u64().unwrap_or(0),
            total + metadata["events_total"].as_u64().unwrap_or(0),
        )
    })
}

/// Formats hole counts grouped by kind (e.g. `"1 hole (gone), "` or `"4 holes (3 unreachable, 1 damaged), "`).
fn holed(holes: &[rowver::rvr::Hole]) -> String {
    let mut kinds: Vec<(&str, usize)> = Vec::new();
    for hole in holes {
        match kinds.iter_mut().find(|(kind, _)| *kind == hole.kind) {
            Some((_, n)) => *n += 1,
            None => kinds.push((&hole.kind, 1)),
        }
    }
    match kinds[..] {
        [] => String::new(),
        [(kind, _)] => format!("{} ({kind}), ", samples::some(holes.len(), "hole", "holes")),
        _ => {
            let each: Vec<String> = kinds
                .iter()
                .map(|(kind, n)| format!("{n} {kind}"))
                .collect();
            format!("{} holes ({}), ", holes.len(), each.join(", "))
        }
    }
}

#[cfg(test)]
mod tests {
    /// Every command and each of its flags is in its own usage and in what rvr --help prints.
    // SPEC 5.1.3
    #[test]
    fn every_command_and_flag_is_in_both_usages() {
        let help = format!("{}\n\n{}", super::USAGE, super::samples::USAGE);
        for command in super::COMMANDS {
            let named = format!("rvr {}", command.name);
            assert!(
                command.usage.contains(&named) && help.contains(&named),
                "{named}"
            );
            for (flag, _, _) in command.flags {
                assert!(
                    command.usage.contains(flag) && help.contains(flag),
                    "{named} {flag}"
                );
            }
        }
    }

    /// A short flag is in its command's usage, and in rvr's, beside its long one.
    // SPEC 5.1.2
    #[test]
    fn every_short_flag_is_in_the_usage_beside_its_long_one() {
        for command in super::COMMANDS {
            for (name, _, short) in command.flags {
                if let Some(short) = short {
                    let beside = format!("[{name} | {short}]");
                    assert!(
                        command.usage.contains(&beside) && super::USAGE.contains(&beside),
                        "{}: {beside}",
                        command.name
                    );
                }
            }
        }
    }
}
