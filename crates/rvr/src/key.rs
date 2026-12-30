//! `rvr key`: manages the user's Ed25519 signing key and trusted public keys.
//!
//! Stores the signing key at `<config>/key` (64 lowercase hex characters, mode 0600) and trusted
//! public keys at `<config>/trusted` (`<hex_key> <name>` per line, ignoring blank and `#` lines).
//! `<config>` resolves to `$RVR_CONFIG`, `$XDG_CONFIG_HOME/rvr` (if absolute), or `~/.config/rvr`.

use std::path::{Path, PathBuf};

pub const USAGE: &str = "usage:
  rvr key new [NAME]                       make your signing key; every press signs from then on
  rvr key show                             your public key, to give to whoever reads your files
  rvr key trust KEY NAME...                trust files signed by KEY, as NAME's (its words joined)";

/// Returns the rvr config directory, ignoring empty env vars and non-absolute `XDG_CONFIG_HOME`.
fn folder() -> Result<PathBuf, String> {
    let set = |name: &str| {
        std::env::var_os(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    if let Some(dir) = set("RVR_CONFIG") {
        return Ok(dir);
    }
    if let Some(dir) = set("XDG_CONFIG_HOME").filter(|dir| dir.is_absolute()) {
        return Ok(dir.join("rvr"));
    }
    let home = crate::samples::resolve::home().ok_or("HOME is not set to a full path, so rvr cannot find ~/.config/rvr: set HOME, or RVR_CONFIG to the folder to keep your key in")?;
    Ok(home.join(".config/rvr"))
}

/// Reads `path` as UTF-8 text, returning `Ok(None)` if the file does not exist.
fn held(path: &Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(rowver::plain_io(path, &e)),
    }
}

/// Loads the user's 32-byte Ed25519 secret key, or `Ok(None)` if none has been created yet.
pub fn secret() -> Result<Option<[u8; 32]>, String> {
    let path = folder()?.join("key");
    let Some(text) = held(&path)? else {
        return Ok(None);
    };
    rowver::sign::bytes(text.trim()).map(Some).map_err(|_| {
        format!("{} is not an rvr key (one line of 64 lowercase hexadecimal characters): move it away and run rvr key new", path.display())
    })
}

/// Formats a shortened 16-character prefix of a hex public key for display.
pub fn short(key: &str) -> String {
    format!("{}…", &key[..16.min(key.len())])
}

/// Loads all `(public_key_hex, owner_name)` entries from `<config>/trusted`.
fn trusted() -> Result<Vec<(String, String)>, String> {
    let text = held(&folder()?.join("trusted"))?.unwrap_or_default();
    Ok(text
        .lines()
        .filter(|line| !line.trim().is_empty() && !line.trim_start().starts_with('#'))
        .map(|line| {
            let (key, name) = line.trim().split_once(' ').unwrap_or((line.trim(), ""));
            (key.to_owned(), name.trim().to_owned())
        })
        .collect())
}

/// Trust classification of a hex public key.
enum Owner {
    You,
    Trusted(String),
    Unknown,
}

/// Looks up whether `key` belongs to the local secret key, a trusted entry, or is unknown.
fn owner(key: &str) -> Owner {
    let own = secret().ok().flatten();
    if own.is_some_and(|own| rowver::sign::public_key(&own) == key) {
        return Owner::You;
    }
    let mut trusted = trusted().unwrap_or_default().into_iter();
    match trusted.find(|(k, _)| k == key) {
        Some((_, name)) => Owner::Trusted(name),
        None => Owner::Unknown,
    }
}

/// Formats a human-readable signer status phrase for `key`.
pub fn signer(key: &str) -> String {
    match owner(key) {
        Owner::You => "signed by you".into(),
        Owner::Trusted(name) => format!("signed by {name} (trusted)"),
        Owner::Unknown => format!(
            "signed by key {}, which you do not trust yet (rvr key trust {key} NAME)",
            short(key)
        ),
    }
}

/// Formats a human-readable owner description for a signature made by `key`.
pub fn whose(key: &str) -> String {
    match owner(key) {
        Owner::You => format!("your own key {}", short(key)),
        Owner::Trusted(name) => format!("{name} (trusted)"),
        Owner::Unknown => format!("key {}, which you do not trust", short(key)),
    }
}

/// Describes how re-signing a file with `signer` changes its previous signature (`was`).
pub fn resigned(signer: Option<&[u8; 32]>, was: Option<&str>) -> String {
    let mine = signer.map(|secret| short(&rowver::sign::public_key(secret)));
    match (mine, was) {
        (Some(mine), Some(was)) => format!("signed with your key {mine}, which replaces the signature of {}", whose(was)),
        (Some(mine), None) => format!("signed with your key {mine}; it was not signed before"),
        (None, Some(was)) => format!("no longer signed: it was signed by {}, and you have no key to sign it again (rvr key new makes one)", whose(was)),
        (None, None) => "not signed, as it was not before".into(),
    }
}

/// Reads 32 random bytes from `/dev/urandom`.
fn random() -> Result<[u8; 32], String> {
    use std::io::Read;
    let mut bytes = [0; 32];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|e| format!("/dev/urandom cannot be read to make a key ({}): run rvr key new on a computer that has it", rowver::described(&e)))?;
    Ok(bytes)
}

/// Generates a new Ed25519 signing key without overwriting any existing key (writes to a temporary
/// mode-0600 file and hard-links it into place, falling back to `create_new` when hard links fail).
fn new(name: Option<&str>) -> Result<(), String> {
    let dir = folder()?;
    let path = dir.join("key");
    let have = || {
        format!("You already have a key ({}); every press signs with it. To start again, move it away first.", path.display())
    };
    if path.exists() {
        return Err(have());
    }
    std::fs::create_dir_all(&dir).map_err(|e| rowver::plain_io(&dir, &e))?;
    let secret = random()?;
    let text = format!("{}\n", rowver::rvr::hex(&secret));
    // Create a new mode-0600 file and sync it to disk; fails if the path already exists.
    let fresh = |at: &Path| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        use std::io::Write;
        options
            .open(at)
            .and_then(|mut f| f.write_all(text.as_bytes()).and_then(|()| f.sync_all()))
    };
    let beside = dir.join(format!(".key.{}", &rowver::rvr::hex(&random()?)[..12]));
    let written = fresh(&beside)
        .map_err(|e| rowver::plain_io(&beside, &e))
        .and_then(|()| match std::fs::hard_link(&beside, &path) {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(have()),
            Err(_) => match fresh(&path) {
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(have()),
                made => made.map_err(|e| rowver::plain_io(&path, &e)),
            },
            Ok(()) => Ok(()),
        });
    let _ = std::fs::remove_file(&beside);
    written?;
    let public = rowver::sign::public_key(&secret);
    println!(
        "Made your key {} (keep it private). Every file you press is signed with it from now on.",
        path.display()
    );
    println!("Your public key, for whoever reads your files:\n  {public}");
    println!(
        "They trust your files with:\n  rvr key trust {public} {}",
        name.unwrap_or("YOUR_NAME")
    );
    Ok(())
}

/// Prints the user's hex public key.
fn show() -> Result<(), String> {
    match secret()? {
        Some(secret) => println!("{}", rowver::sign::public_key(&secret)),
        None => return Err("You have no key yet: run rvr key new.".into()),
    }
    Ok(())
}

/// Adds `key` under `name` to `<config>/trusted`, refusing to overwrite an existing different name.
fn trust(key: &str, name: &str) -> Result<(), String> {
    rowver::sign::bytes::<32>(key).map_err(|_| format!("{key:?} is not a public key: one is 64 lowercase hexadecimal characters, as rvr key show prints it"))?;
    let dir = folder()?;
    let path = dir.join("trusted");
    match trusted()?.into_iter().find(|(k, _)| k == key) {
        Some((_, whose)) if whose == name => {
            println!(
                "{} is trusted already, as {whose}'s: nothing to change.",
                short(key)
            );
            return Ok(());
        }
        Some((_, whose)) => {
            return Err(format!("{} is trusted already, as {whose}'s, and is left so: to trust it as {name}'s, take its line out of {} and trust it again", short(key), path.display()));
        }
        None => {}
    }
    std::fs::create_dir_all(&dir).map_err(|e| rowver::plain_io(&dir, &e))?;
    use std::io::Write;
    // Prepend a newline if an existing hand-edited file does not end with one.
    let ended = std::fs::read(&path).map_or(true, |held| held.is_empty() || held.ends_with(b"\n"));
    std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(&path)
        .and_then(|mut f| writeln!(f, "{}{key} {name}", if ended { "" } else { "\n" }))
        .map_err(|e| rowver::plain_io(&path, &e))?;
    println!("Files signed by {} now say they are {name}'s.", short(key));
    Ok(())
}

/// Dispatches `rvr key new|show|trust` and returns the CLI exit status.
pub fn main(name: &str, words: &[&str]) -> u8 {
    let result = match (name, words) {
        ("key new", owner) => new(owner.first().copied()),
        ("key show", _) => show(),
        (_, [key, owner @ ..]) if !owner.is_empty() => trust(key, &owner.join(" ")),
        _ => Err("rvr key trust takes a key and its owner's name".into()),
    };
    crate::report(name, result.map(|()| 0))
}
