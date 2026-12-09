//! Storage over HTTPS: any `root://`, `davs://` or `https://` location, through `hep-root`'s
//! remote HTTPS/WebDAV client (`wlcg-doors`, `voms-proxy`, `grid-trust`, redirects, and
//! `multipart/byteranges`). Adds WebDAV PROPFIND folder listings, press-wide outage detection
//! (`Watch`), interruptible retry waits (`patiently`), and `RVR_TRACE` / `RVR_STATS` hooks.

use crate::holes::{Failed, Fault, Seen};
use hep_root::remote::{
    resolve_url, RemoteClient, RemoteEvent, RemoteFailure, RemoteFile, RemoteOptions,
};
use hep_root::ByteSource;
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// One file in a listed folder.
#[derive(Debug, Clone)]
pub struct Entry {
    /// Its name as the listing spells it, percent-encoded as in a URL.
    pub name: String,
    pub bytes: u64,
}

/// The HTTPS door and path of a storage location, or why it has none.
pub fn door(url: &str) -> Result<(String, String), String> {
    let rest = ["root://", "davs://", "https://"]
        .iter()
        .find_map(|s| url.strip_prefix(s))
        .ok_or_else(|| format!("{url:?} is not a storage URL (root://, davs:// or https://)"))?;
    let resolved = resolve_url(url, None).map_err(|err| match err {
        hep_root::Error::Unsupported(_) if url.starts_with("root://") => {
            let authority = rest.split('/').next().unwrap_or(rest);
            let host = authority
                .split(':')
                .next()
                .unwrap_or(authority)
                .to_ascii_lowercase();
            format!(
                "{host} has no WebDAV door in the WLCG registry ({}), and rvr reads storage over HTTPS only: name its files by an https:// or davs:// URL of a door that serves them, or copy them somewhere that has one",
                wlcg_doors::snapshot().taken
            )
        }
        other => other.to_string(),
    })?;
    let after_scheme = resolved
        .url
        .strip_prefix("https://")
        .ok_or_else(|| format!("{url:?} is not a storage URL (root://, davs:// or https://)"))?;
    let (authority, raw_path) =
        after_scheme.split_at(after_scheme.find('/').unwrap_or(after_scheme.len()));
    let path = format!("/{}", raw_path.trim_start_matches('/'));
    Ok((format!("https://{authority}"), path))
}

/// The HTTPS URL a storage location is read from: its door's, and its path there.
pub fn https(at: &str) -> Result<String, String> {
    door(at).map(|(origin, path)| format!("{origin}{path}"))
}

/// The text inside the first `<…:name>` or `<name>` element of `xml`.
fn element<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let mut at = 0;
    while let Some(found) = xml[at..].find(name) {
        let start = at + found;
        let before = xml[..start].chars().last();
        let after = xml[start + name.len()..].chars().next();
        if matches!(before, Some(':') | Some('<'))
            && matches!(after, Some('>') | Some(' ') | Some('/'))
        {
            let open = xml[start..].find('>')? + start + 1;
            if xml[start..open].ends_with("/>") {
                return Some("");
            }
            let close = xml[open..].find("</")? + open;
            return Some(&xml[open..close]);
        }
        at = start + name.len();
    }
    None
}

/// The files (not folders) of a PROPFIND answer, sorted by name.
fn entries(xml: &str) -> Vec<Entry> {
    let mut entries = Vec::new();
    for block in xml.split("response>").filter(|b| b.contains("href>")) {
        let Some(href) = element(block, "href") else {
            continue;
        };
        if element(block, "resourcetype").is_some_and(|t| t.contains("collection")) {
            continue;
        }
        let href = unescaped(href.trim());
        let name = href
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or(&href);
        let bytes = element(block, "getcontentlength")
            .or_else(|| element(block, "size"))
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0);
        entries.push(Entry {
            name: name.to_owned(),
            bytes,
        });
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    entries
}

/// XML text with its entities and character references (`&amp;`, `&#38;`, `&#x26;`) decoded.
fn unescaped(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let reference = |name: &str| match name {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            // Digits alone, of a character XML allows (never 0).
            _ => match name.strip_prefix("#x") {
                Some(hex) => hex
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit())
                    .then(|| u32::from_str_radix(hex, 16).ok())
                    .flatten(),
                None => name
                    .strip_prefix('#')
                    .filter(|digits| digits.bytes().all(|b| b.is_ascii_digit()))
                    .and_then(|digits| digits.parse().ok()),
            }
            .and_then(char::from_u32)
            .filter(|c| *c != '\0'),
        };
        match rest
            .find(';')
            .and_then(|end| Some((reference(&rest[1..end])?, end)))
        {
            Some((decoded, end)) => {
                out.push(decoded);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out + rest
}

/// A URL's percent-encoded name decoded, if it decodes to UTF-8.
pub(crate) fn decoded(name: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(name.len());
    let mut rest = name.as_bytes();
    while let Some((&first, after)) = rest.split_first() {
        rest = after;
        if first != b'%' {
            bytes.push(first);
            continue;
        }
        let hex = std::str::from_utf8(rest.get(..2)?)
            .ok()
            .filter(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()))?;
        bytes.push(u8::from_str_radix(hex, 16).ok()?);
        rest = &rest[2..];
    }
    String::from_utf8(bytes).ok()
}

// Storage under load refuses requests for minutes at a time (EOS answers 403), so a press asks
// again for about 13 minutes before it gives up on a request; resolve and check, for 50 s.
/// The seconds a press waits between tries of a request that failed at a busy storage.
pub const READING: &[u64] = &[5, 15, 30, 60, 120, 240, 300];
/// The seconds `rvr samples` waits between tries of a listing or a digest.
pub const ASKING: &[u64] = &[5, 15, 30];

/// What a read answers when it stops waiting because another input failed.
pub const STOPPED: &str = "Another input failed";

/// The seconds a press waits with no answer from any storage before it asks about the network.
pub const QUIET: u32 = 120;
/// The seconds after a first probe that found no door before the network is asked again.
pub const AGAIN: u32 = 15;
/// The seconds the doors asked are given to take a connection.
const REACH: u32 = 5;

/// A second of waiting; in a debug build, `RVR_SECOND_MS` milliseconds when set, for the tests.
pub fn second() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("RVR_SECOND_MS")
        .ok()
        .and_then(|ms| ms.parse().ok())
    {
        return Duration::from_millis(ms);
    }
    Duration::from_secs(1)
}

/// What the reads of one press share while they wait: `stop` ends every wait.
#[derive(Default)]
pub struct Watch {
    pub stop: AtomicBool,
    /// For a press, what tells the network gone from one storage down.
    heard: Option<Heard>,
}

/// What a press heard: when it began and, in milliseconds after that, when a storage last
/// answered, and how many answers there were; the doors (see `Last`); the one read asking about
/// the network; and why the network was taken to be gone.
struct Heard {
    quiet: Duration,
    again: Duration,
    began: Instant,
    answer: AtomicU64,
    answers: AtomicU64,
    last: Mutex<Last>,
    asking: AtomicBool,
    gone: std::sync::OnceLock<String>,
}

/// Each door by whether its own last reply was an answer, with its addresses (looked up once, when
/// it first answers); and when (in milliseconds after the press began) a probe last found no door
/// that takes a connection, with how many answers there were.
#[derive(Default)]
struct Last {
    doors: std::collections::BTreeMap<String, (bool, Option<Vec<std::net::SocketAddr>>)>,
    doubt: Option<(u64, u64)>,
}

impl Watch {
    /// A press's watch: the network asked about after `quiet` with no answer, and again after `again`.
    pub fn press(quiet: Duration, again: Duration) -> Self {
        let heard = Heard {
            quiet,
            again,
            began: Instant::now(),
            answer: Default::default(),
            answers: Default::default(),
            last: Default::default(),
            asking: AtomicBool::new(false),
            gone: Default::default(),
        };
        Watch {
            stop: AtomicBool::new(false),
            heard: Some(heard),
        }
    }

    /// Whether this watch belongs to a press (where unresolved DNS names wait like busy doors).
    fn in_press(&self) -> bool {
        self.heard.is_some()
    }

    /// Record whether `door` (`host:port`, when it is a known storage door) answered a request.
    pub fn note(&self, door: Option<&str>, answered: bool) {
        self.answered(door, answered);
    }

    /// A server at `host` (`host:port`) answered.
    #[cfg(test)]
    pub fn heard_from(&self, host: &str) {
        self.answered(Some(host), true);
    }

    fn answered(&self, door: Option<&str>, answered: bool) {
        let Some(heard) = &self.heard else {
            return;
        };
        if answered {
            heard
                .answer
                .fetch_max(heard.began.elapsed().as_millis() as u64, Ordering::Relaxed);
            heard.answers.fetch_add(1, Ordering::Relaxed);
        }
        let Some(door) = door else {
            return;
        };
        let lock = || heard.last.lock().unwrap_or_else(|e| e.into_inner());
        let look_up = {
            let mut last = lock();
            if !last.doors.contains_key(door) {
                last.doors.insert(door.to_owned(), Default::default());
            }
            let (was, addresses) = last.doors.get_mut(door).expect("just put there");
            *was = answered;
            let first = answered && addresses.is_none();
            if first {
                *addresses = Some(Vec::new());
            }
            first
        };
        // Looked up once it has answered (its name resolves then), outside the lock.
        if look_up {
            use std::net::ToSocketAddrs;
            let found: Vec<_> = door
                .to_socket_addrs()
                .map(Iterator::collect)
                .unwrap_or_default();
            if let Some((_, addresses)) = lock().doors.get_mut(door) {
                *addresses = Some(found);
            }
        }
    }

    /// Whether the network is gone, asked by a read that waits; when it is, every wait stops.
    pub fn lost(&self) -> bool {
        let Some(heard) = &self.heard else {
            return false;
        };
        if heard.gone.get().is_some() {
            return true;
        }
        if heard.asking.swap(true, Ordering::AcqRel) {
            return false;
        }
        // Let go however `ask` ends.
        struct Asking<'a>(&'a AtomicBool);
        impl Drop for Asking<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _asking = Asking(&heard.asking);
        self.ask(heard)
    }

    /// Once no storage has answered for `quiet`, the doors that answered are asked: those whose
    /// last reply was an answer or, when every one fails, all of them. When none takes a
    /// connection twice, `again` apart, with no answer meanwhile, the press stops: the network is
    /// gone, or, when every door that answered is of one site, that site down cannot be told from it.
    fn ask(&self, heard: &Heard) -> bool {
        let now = || heard.began.elapsed().as_millis() as u64;
        let answers = heard.answers.load(Ordering::Relaxed);
        if now().saturating_sub(heard.answer.load(Ordering::Relaxed))
            < heard.quiet.as_millis() as u64
        {
            return false;
        }
        let (names, addresses, one_site): (Vec<String>, Vec<std::net::SocketAddr>, bool) = {
            let last = heard.last.lock().unwrap_or_else(|e| e.into_inner());
            // A doubt stands only while nothing has answered since.
            let doubt = last.doubt.filter(|(_, then)| *then == answers);
            if doubt
                .is_some_and(|(at, _)| now().saturating_sub(at) < heard.again.as_millis() as u64)
            {
                return false;
            }
            let known: Vec<_> = last
                .doors
                .iter()
                .filter(|(_, (_, addresses))| addresses.is_some())
                .collect();
            let up: Vec<_> = known.iter().copied().filter(|(_, (up, _))| *up).collect();
            // One site when every door that answered is of it (SPEC §7.4.5), though only those up may be asked.
            let sites: BTreeSet<String> = known.iter().map(|(door, _)| domain(door)).collect();
            let one_site = sites.len() == 1;
            let asked = match (up.is_empty(), known.is_empty()) {
                (false, _) => up,
                (true, false) => known,
                (true, true) => return false,
            };
            let names: Vec<String> = asked.iter().map(|(door, _)| (*door).clone()).collect();
            let addresses = asked
                .iter()
                .flat_map(|(_, (_, addresses))| addresses.iter().flatten().copied())
                .collect();
            (names, addresses, one_site)
        };
        let found = reachable(&names, &addresses, second() * REACH);
        let mut last = heard.last.lock().unwrap_or_else(|e| e.into_inner());
        // A door that connects, or an answer while it was asked, says the network works.
        if found || heard.answers.load(Ordering::Relaxed) > answers {
            last.doubt = None;
            heard.answer.fetch_max(now(), Ordering::Relaxed);
            return false;
        }
        if last.doubt.filter(|(_, then)| *then == answers).is_none() {
            last.doubt = Some((now(), answers));
            return false;
        }
        let said = match one_site {
            true => format!(
                "no storage has answered, and the doors asked, all at one site, take no connection now ({}): rvr cannot tell that site down from the network gone, so it stops and keeps what it read",
                names.join(", ")
            ),
            false => format!(
                "no storage has answered, and none that answered earlier in this press takes a connection now ({}): the network seems to be gone",
                names.join(", ")
            ),
        };
        let _ = heard.gone.set(said);
        self.stop.store(true, Ordering::Release);
        true
    }

    /// Why the network was taken to be gone, if it was.
    pub fn gone(&self) -> Option<String> {
        self.heard
            .as_ref()
            .and_then(|heard| heard.gone.get().cloned())
    }
}

/// The `host:port` of an `https://` URL as `door` gives it.
pub fn host_port(url: &str) -> Option<String> {
    let authority = url
        .strip_prefix("https://")?
        .split('/')
        .next()?
        .to_ascii_lowercase();
    match authority.contains(':') {
        true => Some(authority),
        false => Some(format!("{authority}:443")),
    }
}

/// The site a door (`host:port`) is at, as the WLCG door list groups its doors: the list's own
/// site for a door it lists; else the longest site the list names that its host is, or ends in
/// after a `.`; else a site of its own, its host (docs/SPEC.md §7.4.5).
fn domain(door: &str) -> String {
    type Sites = (HashMap<(String, u16), String>, BTreeSet<String>);
    static SITES: std::sync::OnceLock<Sites> = std::sync::OnceLock::new();
    let (doors, sites) = SITES.get_or_init(|| {
        let listed = &wlcg_doors::snapshot().doors;
        let doors = listed
            .iter()
            .map(|d| ((d.host.to_ascii_lowercase(), d.port), d.site.clone()))
            .collect();
        (
            doors,
            listed.iter().map(|d| d.site.to_ascii_lowercase()).collect(),
        )
    });
    let (host, port) = door.rsplit_once(':').map_or((door, None), |(host, port)| {
        (host, port.parse::<u16>().ok())
    });
    let host = host.to_ascii_lowercase();
    if let Some(site) = port.and_then(|port| doors.get(&(host.clone(), port))) {
        return site.clone();
    }
    let within = |site: &&String| {
        host == **site
            || host
                .strip_suffix(site.as_str())
                .is_some_and(|rest| rest.ends_with('.'))
    };
    sites
        .iter()
        .filter(within)
        .max_by_key(|site| site.len())
        .cloned()
        .unwrap_or(host)
}

/// Whether any of `addresses`, or of the addresses `names` (`host:port`) have now, takes a TCP
/// connection within `within`, every one asked at once.
fn reachable(names: &[String], addresses: &[std::net::SocketAddr], within: Duration) -> bool {
    use std::net::ToSocketAddrs;
    let (said, answers) = std::sync::mpsc::channel();
    let connect = move |address: std::net::SocketAddr, said: std::sync::mpsc::Sender<bool>| {
        std::thread::spawn(move || {
            let _ = said.send(std::net::TcpStream::connect_timeout(&address, within).is_ok());
        });
    };
    for &address in addresses {
        connect(address, said.clone());
    }
    // A name looked up again, in case its addresses moved; one slow to resolve is left to finish.
    for name in names {
        let (name, said) = (name.clone(), said.clone());
        std::thread::spawn(move || {
            let fresh = name.to_socket_addrs().into_iter().flatten();
            for address in fresh {
                connect(address, said.clone());
            }
        });
    }
    drop(said);
    let until = Instant::now() + within;
    while let Some(left) = until.checked_duration_since(Instant::now()) {
        match answers.recv_timeout(left) {
            Ok(true) => return true,
            Ok(false) => continue,
            Err(_) => return false,
        }
    }
    false
}

/// `ask` until it succeeds, retrying after each of `waits` while `passing` says it may and the watch runs.
pub fn patiently<T, E>(
    waits: &[u64],
    watch: &Watch,
    what: &str,
    passing: impl Fn(&E) -> Option<String>,
    mut ask: impl FnMut() -> Result<T, E>,
) -> Result<T, E> {
    let mut left = waits.iter().enumerate();
    loop {
        let error = match ask() {
            Ok(answer) => return Ok(answer),
            Err(error) => error,
        };
        let (Some(why), Some((tried, wait))) = (passing(&error), left.next()) else {
            return Err(error);
        };
        crate::progress::say(&format!(
            "  waiting {wait} s to ask again for {what} ({} of {} tries made): {why}",
            tried + 1,
            waits.len() + 1
        ));
        for _ in 0..*wait {
            if watch.stop.load(Ordering::Acquire) || watch.lost() {
                return Err(error);
            }
            std::thread::sleep(second());
        }
    }
}

/// How long `waits` waits in all, in words.
pub fn waited(waits: &[u64]) -> String {
    let seconds: u64 = waits.iter().sum();
    match seconds {
        0..120 => format!("{} tries over {seconds} s", waits.len() + 1),
        _ => format!(
            "{} tries over {} minutes",
            waits.len() + 1,
            (seconds + 30) / 60
        ),
    }
}

/// A remote read, retried while it fails with `Error::Remote`; `STOPPED` once the watch stops.
pub fn read_again<T>(
    waits: &[u64],
    watch: &Watch,
    shown: &str,
    read: impl FnMut() -> hep_root::Result<T>,
) -> hep_root::Result<T> {
    let name = shown.rsplit('/').next().unwrap_or(shown);
    let passing = |e: &hep_root::Error| match e {
        hep_root::Error::Remote(why) => Some(
            why.strip_prefix(&format!("{shown}: "))
                .unwrap_or(why)
                .into(),
        ),
        _ => None,
    };
    patiently(waits, watch, name, passing, read).map_err(|e| match e {
        _ if watch.stop.load(Ordering::Acquire) => hep_root::Error::Remote(STOPPED.into()),
        hep_root::Error::Remote(why) if !waits.is_empty() => {
            hep_root::Error::Remote(format!("{why} ({})", waited(waits)))
        }
        e => e,
    })
}

/// What storage that refuses a request without a grid proxy needs.
const UNPROXIED: &str =
    "it needs a grid proxy, and there is none usable (rvr proxy says why, and what to run)";

/// Last structured failure emitted by `hep-root`'s observer on the calling thread (`HEAD`/`PROPFIND`).
#[derive(Clone, Debug)]
struct ObservedFailure {
    kind: RemoteFailure,
    retryable: bool,
    message: String,
}

thread_local! {
    static LAST_FAILURE: RefCell<Option<ObservedFailure>> = const { RefCell::new(None) };
    /// `(asked_label, shown_filename, bytes)` of an in-flight single-range GET on this thread, for `RVR_TRACE`.
    static ACTIVE_GET: RefCell<Option<(String, String, u64)>> = const { RefCell::new(None) };
}

fn clear_last_failure() {
    LAST_FAILURE.with(|cell| *cell.borrow_mut() = None);
}

fn take_last_failure() -> Option<ObservedFailure> {
    LAST_FAILURE.with(|cell| cell.borrow_mut().take())
}

struct ActiveGetGuard;

impl ActiveGetGuard {
    fn enter(asked: String, shown: &str, bytes: u64) -> Self {
        let name = shown.rsplit('/').next().unwrap_or("").to_owned();
        ACTIVE_GET.with(|cell| *cell.borrow_mut() = Some((asked, name, bytes)));
        ActiveGetGuard
    }
}

impl Drop for ActiveGetGuard {
    fn drop(&mut self) {
        ACTIVE_GET.with(|cell| *cell.borrow_mut() = None);
    }
}

/// Strip a leading sanitized URL prefix (`"https://...: "`) from a `hep-root` error string.
fn strip_url_prefix(raw: &str) -> &str {
    let after_scheme = raw.find("://").map_or(0, |i| i + 3);
    raw[after_scheme..]
        .find(": ")
        .map_or(raw, |i| &raw[after_scheme + i + 2..])
}

/// Clean inner detail out of a `hep-root` transport/I/O error string (no rustls doc URLs or OS error numbers).
fn clean_detail(raw: &str) -> String {
    let body = strip_url_prefix(raw);
    let inner = match (body.find('('), body.rfind(')')) {
        (Some(open), Some(close)) if close > open => &body[open + 1..close],
        _ => body,
    };
    let no_link = inner
        .split(": https://")
        .next()
        .unwrap_or(inner)
        .split(": http://")
        .next()
        .unwrap_or(inner)
        .trim();
    match no_link.rsplit_once(" (os error ") {
        Some((words, number)) if number.ends_with(')') => words.trim().to_owned(),
        _ => no_link.to_owned(),
    }
}

/// What a `hep-root` [`RemoteFailure`] means for its file (`Fault`).
fn fault_of_remote(kind: &RemoteFailure) -> Fault {
    match kind {
        RemoteFailure::NotFound => Fault::Gone,
        RemoteFailure::Unauthorized | RemoteFailure::Forbidden { used_proxy: false } => Fault::Save,
        RemoteFailure::Forbidden { used_proxy: true } => Fault::Refused,
        RemoteFailure::TlsCertificateRejected | RemoteFailure::TlsError => Fault::Save,
        _ => Fault::Unreachable,
    }
}

/// Plain-English description of a `hep-root` [`RemoteFailure`], preserving rvr's error contract.
fn describe_failure(kind: &RemoteFailure, proxied: bool, raw: &str) -> String {
    match kind {
        RemoteFailure::NotFound => "it no longer exists".into(),
        RemoteFailure::Unauthorized if !proxied => {
            format!("its storage answered 401: {UNPROXIED}")
        }
        RemoteFailure::Unauthorized => "its storage answered 401".into(),
        RemoteFailure::Forbidden { used_proxy: false } => {
            format!("its storage answered 403: {UNPROXIED}")
        }
        RemoteFailure::Forbidden { used_proxy: true } => "its storage answered 403".into(),
        RemoteFailure::RetryableStatus(code @ (301 | 302 | 303 | 307 | 308)) => {
            format!("its storage redirected more than four times ({code})")
        }
        RemoteFailure::RetryableStatus(code) => format!("its storage answered {code}"),
        RemoteFailure::UnexpectedStatus(code @ 300..=399) => {
            let body = strip_url_prefix(raw);
            if let Some(mid) = body
                .strip_prefix("storage answered HTTP ")
                .and_then(|s| s.strip_suffix(" without a Location header"))
            {
                format!("its storage answered {} without saying where to go", mid.trim())
            } else {
                format!("its storage answered {code} without saying where to go")
            }
        }
        RemoteFailure::UnexpectedStatus(code) => {
            let body = strip_url_prefix(raw);
            if body.contains("ignored Range header") {
                format!("got status {code} (the storage ignored the range)")
            } else {
                format!("its storage answered {code}")
            }
        }
        RemoteFailure::PlainHttpRedirect { origin } => format!(
            "the door sent rvr to {origin}, a plain HTTP server, and rvr reads only over https (docs/SPEC.md §7.2.4): the storage's admins can say its https address"
        ),
        RemoteFailure::TlsCertificateRejected => strip_url_prefix(raw).to_owned(),
        RemoteFailure::TlsError => {
            let body = strip_url_prefix(raw);
            body.strip_prefix("TLS error: ").unwrap_or(body).to_owned()
        }
        RemoteFailure::Timeout => "it did not answer in time".into(),
        RemoteFailure::Dns => "its storage's name could not be looked up".into(),
        RemoteFailure::Transport => {
            let body = strip_url_prefix(raw);
            if body.contains("disallowed URI scheme") || body.contains("exceeded ") {
                return body.to_owned();
            }
            let detail = clean_detail(raw);
            let cut_short = body.contains("failed reading ")
                || body.contains("truncated")
                || body.contains("interrupted during");
            if cut_short {
                format!("its storage's answer ended before every byte asked came ({detail})")
            } else if detail.starts_with("ConnectionFailed") {
                format!("its storage did not take the connection ({detail})")
            } else {
                format!("the connection to its storage broke ({detail})")
            }
        }
        _ => strip_url_prefix(raw).to_owned(),
    }
}

/// Whether a [`RemoteFailure`] may pass when asked again (returning why in plain words).
fn passing_failure(
    kind: &RemoteFailure,
    retryable: bool,
    watch: &Watch,
    proxied: bool,
    raw: &str,
) -> Option<String> {
    let may_pass = match kind {
        RemoteFailure::Forbidden { used_proxy: true } => true,
        RemoteFailure::RetryableStatus(_) | RemoteFailure::Timeout => true,
        RemoteFailure::Dns => watch.in_press(),
        RemoteFailure::Transport => retryable,
        _ => false,
    };
    may_pass.then(|| describe_failure(kind, proxied, raw))
}

/// A file's size and adler32, as its storage reports them.
pub type Digest = (Option<u64>, Option<String>);

/// HTTPS to storage doors with the grid proxy, backed by `hep_root::remote::RemoteClient`; folder
/// listings are kept.
pub struct Storage {
    client: RemoteClient,
    /// Known storage doors (`host:port`) opened through this storage, for `Watch` probes.
    doors: Arc<Mutex<HashSet<String>>>,
    /// Each folder's listing, made by the first read to ask for it while the others wait.
    listed: super::Once<String, Result<Vec<Entry>, String>>,
    pub proxy: Option<String>,
    /// How long a listing or digest that failed waits before it is asked again (`ASKING`).
    pub waits: &'static [u64],
    /// What ends those waits early (a press's, which stops when an input fails).
    pub watch: Arc<Watch>,
}

impl Storage {
    /// Construct storage with default `ASKING` retry waits and a non-press `Watch`.
    pub fn new(proxy: Option<&str>, ca: Option<&str>) -> Result<Self, String> {
        Self::with_watch(proxy, ca, ASKING, Arc::new(Watch::default()))
    }

    /// Construct storage wired to `watch` and retry schedule `waits`.
    pub fn with_watch(
        proxy: Option<&str>,
        ca: Option<&str>,
        waits: &'static [u64],
        watch: Arc<Watch>,
    ) -> Result<Self, String> {
        let doors: Arc<Mutex<HashSet<String>>> = Default::default();
        let obs_watch = watch.clone();
        let obs_doors = doors.clone();
        let observer = Arc::new(move |event: &RemoteEvent| match event {
            RemoteEvent::Response {
                url,
                method,
                range_count,
                requested_bytes,
                status,
                ..
            } => {
                let hp = host_port(url);
                let door = hp.as_deref().filter(|h| {
                    obs_doors
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .contains(*h)
                });
                obs_watch.note(door, true);
                if *method == "GET" && *range_count >= 1 && std::env::var_os("RVR_TRACE").is_some()
                {
                    let (asked, name, bytes) = if *range_count == 1 {
                        ACTIVE_GET.with(|cell| {
                            cell.borrow().clone().unwrap_or_else(|| {
                                (
                                    "1 range".to_owned(),
                                    url.rsplit('/').next().unwrap_or("").to_owned(),
                                    *requested_bytes,
                                )
                            })
                        })
                    } else {
                        (
                            format!("{range_count} ranges"),
                            url.rsplit('/').next().unwrap_or("").to_owned(),
                            *requested_bytes,
                        )
                    };
                    eprintln!("  GET {asked} ({bytes} bytes) of {name}: {status}");
                }
            }
            RemoteEvent::Failure {
                url,
                kind,
                retryable,
                message,
            } => {
                LAST_FAILURE.with(|cell| {
                    *cell.borrow_mut() = Some(ObservedFailure {
                        kind: kind.clone(),
                        retryable: *retryable,
                        message: message.clone(),
                    });
                });
                match kind {
                    RemoteFailure::PlainHttpRedirect { .. } => obs_watch.note(None, true),
                    RemoteFailure::NotFound
                    | RemoteFailure::Unauthorized
                    | RemoteFailure::Forbidden { .. }
                    | RemoteFailure::RetryableStatus(_)
                    | RemoteFailure::UnexpectedStatus(_) => {}
                    _ => {
                        let hp = host_port(url);
                        let door = hp.as_deref().filter(|h| {
                            obs_doors
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .contains(*h)
                        });
                        obs_watch.note(door, false);
                    }
                }
                let transport_failure = matches!(
                    kind,
                    RemoteFailure::PlainHttpRedirect { .. }
                        | RemoteFailure::TlsCertificateRejected
                        | RemoteFailure::TlsError
                        | RemoteFailure::Timeout
                        | RemoteFailure::Dns
                        | RemoteFailure::Transport
                );
                if transport_failure && std::env::var_os("RVR_TRACE").is_some() {
                    ACTIVE_GET.with(|cell| {
                        if let Some((asked, name, bytes)) = cell.borrow().as_ref() {
                            eprintln!(
                                "  GET {asked} ({bytes} bytes) of {name}: failed: {}",
                                describe_failure(kind, false, message)
                            );
                        }
                    });
                }
            }
            _ => {}
        });

        let mut options = RemoteOptions::new()
            .with_max_ranges_per_request(256)
            .with_retry_delays(Vec::new())
            .with_observer(observer);
        options = match proxy {
            Some(p) => options.with_proxy(p),
            None => options.without_proxy(),
        };
        if let Some(dir) = ca {
            options = options.with_ca_dir(dir);
        }
        let client = RemoteClient::new(options).map_err(|e| match proxy {
            Some(p) => format!("the grid proxy {p} could not be read: {e}"),
            None => e.to_string(),
        })?;
        Ok(Storage {
            client,
            doors,
            listed: Default::default(),
            proxy: proxy.map(str::to_owned),
            waits,
            watch,
        })
    }

    fn note_door(&self, https_url: &str) {
        if let Some(hp) = host_port(https_url) {
            self.doors
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(hp);
        }
    }

    /// The files of a storage folder (not its folders), listed once and then remembered.
    pub fn list(&self, folder: &str) -> Result<Vec<Entry>, String> {
        self.listed.get(folder.to_owned(), || self.list_now(folder))
    }

    fn list_now(&self, folder: &str) -> Result<Vec<Entry>, String> {
        let (origin, path) = door(folder)?;
        let path = format!("{}/", path.trim_end_matches('/'));
        let body = r#"<?xml version="1.0" encoding="utf-8"?><D:propfind xmlns:D="DAV:"><D:prop><D:resourcetype/><D:getcontentlength/></D:prop></D:propfind>"#;
        let at = format!("{origin}{path}");
        self.note_door(&at);
        let proxied = self.proxy.is_some();
        let headers = [("Depth", "1"), ("Content-Type", "application/xml")];

        let reply: Result<String, Result<ObservedFailure, String>> = patiently(
            self.waits,
            &self.watch,
            folder,
            |err: &Result<ObservedFailure, String>| match err {
                Ok(obs) => {
                    let retryable = obs.retryable
                        || (obs.kind == RemoteFailure::Transport
                            && obs.message.contains("failed reading "));
                    passing_failure(&obs.kind, retryable, &self.watch, proxied, &obs.message)
                }
                Err(_) => None,
            },
            || {
                clear_last_failure();
                match self
                    .client
                    .request_text("PROPFIND", &at, &headers, Some(body))
                {
                    Ok((_, status, text)) if status / 100 == 2 => Ok(text),
                    Ok((_, status, _)) => Err(Err(format!(
                        "{folder} could not be listed: its storage answered {status}, not with a \
                         listing. Try again later; if it persists, the folder may have moved."
                    ))),
                    Err(e) => Err(match take_last_failure() {
                        Some(obs) => Ok(obs),
                        None => Err(format!("{folder} could not be listed: {e}")),
                    }),
                }
            },
        );
        if reply.is_err() && self.watch.stop.load(Ordering::Acquire) {
            return Err(format!("{folder}: {STOPPED}"));
        }
        let text = match reply {
            Ok(text) => text,
            Err(Err(said)) => return Err(said),
            Err(Ok(obs)) => {
                return Err(match &obs.kind {
                    RemoteFailure::NotFound => format!("the folder {folder} does not exist"),
                    RemoteFailure::Unauthorized if !proxied => {
                        format!("{folder} refused the listing (401): {UNPROXIED}.")
                    }
                    RemoteFailure::Unauthorized => format!(
                        "{folder} refused the listing (401): it did not accept the grid proxy. Check it with rvr proxy, and make a new one with rvr proxy init."
                    ),
                    RemoteFailure::Forbidden { used_proxy: false } => {
                        format!("{folder} refused the listing (403): {UNPROXIED}.")
                    }
                    RemoteFailure::Forbidden { used_proxy: true } => format!(
                        "{folder} refused the listing (403, {}). Either the grid proxy does not give access there, or the storage is refusing requests while it is busy, as EOS does under heavy load: if rvr proxy shows a valid proxy, try again later.",
                        waited(self.waits)
                    ),
                    kind => format!(
                        "{folder} could not be listed: {}",
                        describe_failure(kind, proxied, &obs.message)
                    ),
                });
            }
        };
        Ok(entries(&text))
    }

    /// A storage file's size and adler32 as its storage reports them, without reading it.
    pub fn digest(&self, shown: &str) -> Result<Digest, Failed> {
        let https = https(shown).map_err(|why| Failed::new(Fault::Unreachable, why))?;
        self.digest_at(shown, &https)
    }

    /// Ask a storage file's size and adler32 via one `HEAD` at its already-resolved HTTPS URL.
    pub fn digest_at(&self, shown: &str, https: &str) -> Result<Digest, Failed> {
        self.note_door(https);
        let proxied = self.proxy.is_some();
        let reply: Result<Digest, ObservedFailure> = patiently(
            self.waits,
            &self.watch,
            shown,
            |obs: &ObservedFailure| {
                passing_failure(&obs.kind, obs.retryable, &self.watch, proxied, &obs.message)
            },
            || {
                clear_last_failure();
                match self.client.head(https) {
                    Ok(info) => Ok((info.len, info.adler32)),
                    Err(e) => Err(take_last_failure().unwrap_or_else(|| ObservedFailure {
                        kind: RemoteFailure::Transport,
                        retryable: false,
                        message: e.to_string(),
                    })),
                }
            },
        );
        if reply.is_err() && self.watch.stop.load(Ordering::Acquire) {
            return Err(Failed::new(Fault::Stopped, format!("{shown}: {STOPPED}")));
        }
        reply.map_err(|obs| {
            let fault = fault_of_remote(&obs.kind);
            let why = match &obs.kind {
                RemoteFailure::NotFound => format!("{shown} no longer exists"),
                kind => format!(
                    "{shown} could not be asked: {}",
                    describe_failure(kind, proxied, &obs.message)
                ),
            };
            Failed::new(fault, why)
        })
    }
}

/// Sync a monotonically increasing `hep-root` counter into a shared `RVR_STATS` accumulator.
fn sync_counter(target: &AtomicU64, synced: &AtomicU64, current: u64) {
    let mut prev = synced.load(Ordering::Acquire);
    while current > prev {
        match synced.compare_exchange_weak(prev, current, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => {
                target.fetch_add(current - prev, Ordering::Relaxed);
                return;
            }
            Err(actual) => prev = actual,
        }
    }
}

/// Thin `ByteSource` adapter over `hep_root::remote::RemoteFile` connecting `hep-root` failures,
/// wire-byte counters, and multipart fallbacks to rvr's `Seen`, `Watch`, and `RVR_STATS`.
pub struct HttpsFile {
    inner: RemoteFile,
    shown: String,
    proxied: bool,
    /// What its last failed request said, shared with whoever reads through it.
    pub seen: Arc<Seen>,
    wire: Arc<AtomicU64>,
    fallbacks: Arc<AtomicU64>,
    synced_wire: AtomicU64,
    synced_fallbacks: AtomicU64,
    watch: Arc<Watch>,
}

impl HttpsFile {
    pub fn new(storage: &Storage, at: &str, len: u64) -> Result<Self, String> {
        let https = https(at)?;
        Self::reading(storage, at, &https, len)
    }

    /// The file named `shown`, read from the HTTPS URL `https` (its door's, as `https` gives it).
    pub fn reading(storage: &Storage, shown: &str, https: &str, len: u64) -> Result<Self, String> {
        storage.note_door(https);
        let inner = storage
            .client
            .open_with_len(https, len)
            .map_err(|e| e.to_string())?;
        Ok(HttpsFile {
            inner,
            shown: shown.to_owned(),
            proxied: storage.proxy.is_some(),
            seen: Default::default(),
            wire: Default::default(),
            fallbacks: Default::default(),
            synced_wire: AtomicU64::new(0),
            synced_fallbacks: AtomicU64::new(0),
            watch: storage.watch.clone(),
        })
    }

    /// The same, noting its failed requests in `seen`.
    pub fn seeing(mut self, seen: &Arc<Seen>) -> Self {
        self.seen = seen.clone();
        self
    }

    /// Record HTTP response body wire bytes and single-range fallbacks in the supplied counters.
    pub fn counting(mut self, wire: &Arc<AtomicU64>, fallbacks: &Arc<AtomicU64>) -> Self {
        self.wire = wire.clone();
        self.fallbacks = fallbacks.clone();
        self
    }

    fn sync_stats(&self) {
        sync_counter(&self.wire, &self.synced_wire, self.inner.wire_bytes());
        sync_counter(
            &self.fallbacks,
            &self.synced_fallbacks,
            self.inner.multipart_fallbacks(),
        );
    }

    /// Translate a `hep-root` error using `RemoteFile::last_failure()` into rvr's retryable
    /// (`Error::Remote`) vs non-retryable (`Error::Io` / `Error::SourceChanged`) convention.
    fn map_error(&self, err: hep_root::Error) -> hep_root::Error {
        let Some(kind) = self.inner.last_failure() else {
            return err;
        };
        let raw = err.to_string();
        if matches!(err, hep_root::Error::SourceChanged(_)) && kind != RemoteFailure::NotFound {
            // Remote file shrank mid-read: report as SourceChanged (Fault::Changed) without overwriting `seen`.
            return err;
        }
        self.seen.note(fault_of_remote(&kind));
        if kind == RemoteFailure::NotFound {
            return hep_root::Error::SourceChanged(format!("{} no longer exists", self.shown));
        }
        let transport_retryable =
            !raw.contains("disallowed URI scheme") && !raw.contains("exceeded ");
        if let Some(why) =
            passing_failure(&kind, transport_retryable, &self.watch, self.proxied, &raw)
        {
            hep_root::Error::Remote(format!("{}: {why}", self.shown))
        } else {
            let why = describe_failure(&kind, self.proxied, &raw);
            hep_root::Error::Io(std::io::Error::other(format!("{}: {why}", self.shown)))
        }
    }
}

impl ByteSource for HttpsFile {
    fn len(&self) -> u64 {
        self.inner.len()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> hep_root::Result<()> {
        if buf.is_empty() {
            return Ok(());
        }
        let range = format!("bytes={offset}-{}", offset + buf.len() as u64 - 1);
        let _guard = ActiveGetGuard::enter(range, &self.shown, buf.len() as u64);
        let res = self.inner.read_at(offset, buf);
        self.sync_stats();
        res.map_err(|e| self.map_error(e))
    }

    fn describe(&self) -> String {
        self.shown.clone()
    }

    fn read_ranges(&self, ranges: &[(u64, usize)]) -> hep_root::Result<Vec<Vec<u8>>> {
        let _guard = match ranges {
            &[(offset, len)] if len > 0 => Some(ActiveGetGuard::enter(
                format!("bytes={offset}-{}", offset + len as u64 - 1),
                &self.shown,
                len as u64,
            )),
            _ => None,
        };
        let res = self.inner.read_ranges(ranges);
        self.sync_stats();
        res.map_err(|e| self.map_error(e))
    }
}

/// The tests' HTTPS storage (tests/storage), for the tests below.
#[cfg(test)]
#[allow(dead_code)]
#[path = "../../tests/storage/server.rs"]
mod server;

#[cfg(test)]
mod tests {
    use super::*;

    /// A file of `bytes` on the test storage, as a press reads it.
    fn served(bytes: usize) -> (server::Server, Storage) {
        let server = server::Server::start();
        server.put("/f.root", vec![7; bytes]);
        let storage = Storage::new(
            None,
            Some(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/tls/authority"
            )),
        )
        .unwrap();
        (server, storage)
    }

    // SPEC 7.2.4
    #[test]
    fn a_location_to_a_plain_http_server_fails_at_once_and_names_it() {
        let (server, storage) = served(100);
        // A port that answers in plain HTTP whatever it is sent, as a pool without TLS there does.
        let plain = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = plain.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for mut stream in plain.incoming().flatten() {
                let _ = std::io::Read::read(&mut stream, &mut [0; 4096]);
                let _ = std::io::Write::write_all(
                    &mut stream,
                    b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        let location = format!("http://127.0.0.1:{port}/f.root");
        let sent = location.clone();
        server.script(move |_| server::Answer::Redirect(sent.clone()));
        let started = Instant::now();
        let failed = storage.digest(&server.url("/f.root")).unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "asked again: {:?}, {}",
            started.elapsed(),
            failed.why
        );
        assert!(
            failed
                .why
                .contains(&format!("http://127.0.0.1:{port}, a plain HTTP server"))
                && failed.why.contains("only over https"),
            "{}",
            failed.why
        );
        assert!(
            matches!(failed.fault, Fault::Unreachable),
            "a hole of its file, not a press stopped"
        );
    }

    // SPEC 7.2.5
    #[test]
    fn many_ranges_are_asked_256_a_request_six_at_once() {
        let (server, storage) = served(40 << 20);
        let file =
            HttpsFile::reading(&storage, "f.root", &server.url("/f.root"), 40 << 20).unwrap();
        // Every answer held until six requests are in: a seventh at once would show.
        server.script(|_| {
            server::Answer::Together(
                6,
                Box::new(server::Answer::Late(
                    Duration::from_millis(50),
                    Box::new(server::Answer::Serve),
                )),
            )
        });
        let ranges: Vec<(u64, usize)> = (0..2000).map(|i| (i * 20_000, 100)).collect();
        let read = file.read_ranges(&ranges).unwrap();
        assert!(read
            .iter()
            .all(|r| r.len() == 100 && r.iter().all(|b| *b == 7)));
        let mut asked: Vec<usize> = server.taken().iter().map(server::Request::ranges).collect();
        asked.sort_unstable();
        assert_eq!(asked, [208, 256, 256, 256, 256, 256, 256, 256]);
        assert_eq!(server.most_at_once(), 6);
    }

    // SPEC 7.2.5
    #[test]
    fn a_storage_that_refuses_several_ranges_is_asked_one_joined_range_a_request_from_then_on() {
        let (server, storage) = served(40 << 20);
        server.multipart(false);
        let file =
            HttpsFile::reading(&storage, "f.root", &server.url("/f.root"), 40 << 20).unwrap();
        let ranges: Vec<(u64, usize)> = (0..2000).map(|i| (i * 20_000, 100)).collect();
        assert_eq!(file.read_ranges(&ranges).unwrap().len(), 2000);
        let asked = server.taken();
        let after: Vec<_> = asked.iter().filter(|r| r.ranges() == 1).collect();
        // Joined across gaps of up to 64 KiB, each at most 32 MiB: two, one gap of 19,900 bytes between.
        let spans: Vec<u64> = after
            .iter()
            .map(|r| {
                let (a, b) = r.range.as_deref().unwrap().split_once('-').unwrap();
                b.parse::<u64>().unwrap() - a.parse::<u64>().unwrap() + 1
            })
            .collect();
        assert_eq!(spans.len(), 2, "{asked:?}");
        assert!(
            spans.iter().all(|s| *s <= 32 << 20)
                && spans.iter().sum::<u64>() == 1999 * 20_000 + 100 - 19_900,
            "{spans:?}"
        );
        // Later reads ask one range a request, without trying several again.
        let far = [(0, 10), (1 << 20, 10)];
        assert_eq!(file.read_ranges(&far).unwrap().len(), 2);
        assert!(server.taken().iter().all(|r| r.ranges() == 1));
    }

    // SPEC 7.2.5
    #[test]
    fn one_part_answering_every_range_is_taken_unless_it_holds_far_more() {
        let (server, storage) = served(40 << 20);
        server.script(|_| server::Answer::OnePart);
        let file =
            HttpsFile::reading(&storage, "f.root", &server.url("/f.root"), 40 << 20).unwrap();
        let near = [(0, 100), (300_000, 100)];
        assert_eq!(file.read_ranges(&near).unwrap()[1], vec![7; 100]);
        assert_eq!(server.taken().len(), 1, "taken as it is");
        // 30 MiB for 200 bytes is more than twice them and 1 MiB: asked one at a time.
        let far = [(0, 100), (30 << 20, 100)];
        assert_eq!(file.read_ranges(&far).unwrap()[1], vec![7; 100]);
        let asked: Vec<usize> = server.taken().iter().map(server::Request::ranges).collect();
        assert_eq!(asked, [2, 1, 1]);
    }

    // SPEC 7.2.5
    #[test]
    fn an_answer_not_laid_out_as_the_parts_asked_is_asked_one_range_a_request_from_then_on() {
        for answer in [server::Answer::Placeless, server::Answer::Garbled] {
            let (server, storage) = served(40 << 20);
            server.script(move |_| answer.clone());
            let file =
                HttpsFile::reading(&storage, "f.root", &server.url("/f.root"), 40 << 20).unwrap();
            let far = [(0, 100), (30 << 20, 100)];
            assert_eq!(file.read_ranges(&far).unwrap()[1], vec![7; 100]);
            assert_eq!(file.read_ranges(&far).unwrap()[0], vec![7; 100]);
            let asked: Vec<usize> = server.taken().iter().map(server::Request::ranges).collect();
            assert_eq!(asked, [2, 1, 1, 1, 1]);
        }
        // One cut short as it came fails, to be asked again as a busy storage is.
        let (server, storage) = served(40 << 20);
        server.script(|_| server::Answer::Short);
        let file =
            HttpsFile::reading(&storage, "f.root", &server.url("/f.root"), 40 << 20).unwrap();
        assert!(matches!(
            file.read_ranges(&[(0, 100), (30 << 20, 100)]),
            Err(hep_root::Error::Remote(_))
        ));
    }

    // SPEC 6.2.6, 7.4.1
    #[test]
    fn a_listing_cut_short_as_it_came_is_asked_again() {
        let (server, mut storage) = served(1);
        storage.waits = &[0];
        let asked = std::sync::atomic::AtomicUsize::new(0);
        server.script(move |_| match asked.fetch_add(1, Ordering::SeqCst) {
            0 => server::Answer::Short,
            _ => server::Answer::Serve,
        });
        assert_eq!(storage.list(&server.url("/")).unwrap().len(), 1);
        let (server, mut storage) = served(1);
        storage.waits = &[0];
        server.script(|_| server::Answer::Short);
        let failed = storage.list(&server.url("/")).unwrap_err();
        assert!(
            failed.contains(
                "could not be listed: its storage's answer ended before every byte asked came ("
            ) && !failed.contains("https://docs.rs"),
            "{failed}"
        );
    }

    // SPEC 7.4.3
    #[test]
    fn storage_that_refuses_a_request_without_a_proxy_says_it_needs_one() {
        let (server, storage) = served(100);
        server.script(|_| server::Answer::Status(403));
        let failed = storage.digest(&server.url("/f.root")).unwrap_err();
        assert!(
            failed.why.ends_with(&format!("answered 403: {UNPROXIED}"))
                && matches!(failed.fault, Fault::Save),
            "{}",
            failed.why
        );
        assert_eq!(
            storage.list(&server.url("/")).unwrap_err(),
            format!(
                "{} refused the listing (403): {UNPROXIED}.",
                server.url("/")
            )
        );
        server.script(|_| server::Answer::Status(401));
        let file = HttpsFile::reading(&storage, "f.root", &server.url("/f.root"), 100).unwrap();
        let said = file.read_ranges(&[(0, 10)]).unwrap_err().to_string();
        assert!(
            said.ends_with(&format!("answered 401: {UNPROXIED}")),
            "{said}"
        );
    }

    // SPEC 6.2.3
    #[test]
    fn a_folder_whose_listing_is_over_ten_mib_is_listed_whole() {
        let (server, storage) = served(1);
        for i in 0..70_000 {
            server.put(
                &format!("/big/file_with_a_long_name_{i:06}.root"),
                Vec::new(),
            );
        }
        let found = storage.list(&server.url("/big")).unwrap();
        assert_eq!(
            (found.len(), found[69_999].name.as_str()),
            (70_000, "file_with_a_long_name_069999.root")
        );
    }

    // SPEC 6.2.3
    #[test]
    fn listing_keeps_files_by_resourcetype() {
        let xml = r#"<D:multistatus xmlns:D="DAV:">
<D:response><D:href>/store/collections/</D:href><D:propstat><D:prop><D:resourcetype><D:collection/></D:resourcetype></D:prop></D:propstat></D:response>
<D:response><D:href>/store/collections/sub/</D:href><D:propstat><D:prop><D:resourcetype><D:collection/></D:resourcetype></D:prop></D:propstat></D:response>
<D:response><D:href>/store/collections/collection_2024.root</D:href><D:propstat><D:prop><D:resourcetype/><D:getcontentlength>12</D:getcontentlength></D:prop></D:propstat></D:response>
<D:response><D:href> /store/collections/spaced_empty.root </D:href><D:propstat><D:prop><D:resourcetype /><D:getcontentlength>5</D:getcontentlength></D:prop></D:propstat></D:response>
<D:response><D:href>/store/collections/x&amp;y&#38;z&#x26;&amp.root&#0;&#+38;</D:href><D:propstat><D:prop><D:resourcetype/><D:getcontentlength>1</D:getcontentlength></D:prop></D:propstat></D:response>
<D:response><D:href>/store/collections/a%2Bb%20c.root</D:href><D:propstat><D:prop><D:resourcetype></D:resourcetype><D:getcontentlength>7</D:getcontentlength><D:getlastmodified>Thu, 25 Jun 2026 23:05:06 GMT</D:getlastmodified></D:prop></D:propstat></D:response>
</D:multistatus>"#;
        let found = entries(xml);
        let names: Vec<&str> = found.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "a%2Bb%20c.root",
                "collection_2024.root",
                "spaced_empty.root",
                "x&y&z&&amp.root&#0;&#+38;"
            ]
        );
        assert_eq!(
            (
                decoded("%e2%82%ac.root").as_deref(),
                decoded("50%.root"),
                decoded("%ff.root"),
                decoded("x%+1.root")
            ),
            (Some("€.root"), None, None, None)
        );
        assert_eq!(found[0].bytes, 7);
        assert_eq!(found[2].bytes, 5);
    }

    /// A read that fails its first `failing` tries with `error`, counting its tries.
    fn flaky(
        failing: usize,
        error: fn() -> hep_root::Error,
        tries: &std::cell::Cell<usize>,
    ) -> impl FnMut() -> hep_root::Result<()> + '_ {
        move || {
            tries.set(tries.get() + 1);
            match tries.get() <= failing {
                true => Err(error()),
                false => Ok(()),
            }
        }
    }

    // SPEC 7.4.1, 7.4.4
    #[test]
    fn a_read_refused_by_a_busy_storage_is_asked_again_until_the_waits_run_out() {
        let shown = "https://door.example/f.root";
        let busy = || {
            hep_root::Error::Remote(
                "https://door.example/f.root: its storage answered 403 Forbidden".into(),
            )
        };
        let never = Watch::default();
        let tries = std::cell::Cell::new(0);
        assert!(read_again(&[0, 0, 0], &never, shown, flaky(2, busy, &tries)).is_ok());
        assert_eq!(tries.get(), 3);

        let tries = std::cell::Cell::new(0);
        let error = read_again(&[0, 0], &never, shown, flaky(9, busy, &tries)).unwrap_err();
        assert_eq!(tries.get(), 3);
        let said = error.to_string();
        assert!(said.ends_with("403 Forbidden (3 tries over 0 s)"), "{said}");

        // A failure waiting does not mend is not asked again.
        let lasting = || hep_root::Error::Io(std::io::Error::other("UnknownIssuer"));
        let tries = std::cell::Cell::new(0);
        assert!(read_again(&[0, 0], &never, shown, flaky(1, lasting, &tries)).is_err());
        assert_eq!(tries.get(), 1);

        // Another input failing ends the waiting.
        let stop = Watch::default();
        stop.stop.store(true, Ordering::Relaxed);
        let tries = std::cell::Cell::new(0);
        let error = read_again(&[1, 1], &stop, shown, flaky(9, busy, &tries)).unwrap_err();
        assert_eq!(
            (tries.get(), error.to_string().ends_with(STOPPED)),
            (1, true)
        );
    }

    // SPEC 7.4.1, 7.4.3
    #[test]
    fn a_refusal_is_asked_again_only_where_it_may_pass() {
        let resolve = Watch::default();
        let press = Watch::press(Duration::ZERO, Duration::ZERO);
        assert!(passing_failure(
            &RemoteFailure::Forbidden { used_proxy: true },
            true,
            &resolve,
            true,
            ""
        )
        .is_some());
        assert!(
            passing_failure(
                &RemoteFailure::Forbidden { used_proxy: false },
                false,
                &resolve,
                false,
                ""
            )
            .is_none(),
            "no proxy: it needs one"
        );
        assert!(passing_failure(
            &RemoteFailure::RetryableStatus(503),
            true,
            &resolve,
            false,
            ""
        )
        .is_some());
        assert!(passing_failure(&RemoteFailure::Unauthorized, false, &resolve, true, "").is_none());
        assert!(passing_failure(&RemoteFailure::NotFound, false, &resolve, true, "").is_none());
        assert!(passing_failure(&RemoteFailure::TlsError, false, &resolve, true, "").is_none());
        assert!(passing_failure(
            &RemoteFailure::PlainHttpRedirect {
                origin: "http://x".into()
            },
            false,
            &resolve,
            true,
            ""
        )
        .is_none());
        assert!(passing_failure(
            &RemoteFailure::Transport,
            false,
            &resolve,
            true,
            "disallowed URI scheme"
        )
        .is_none());
        assert!(passing_failure(&RemoteFailure::Dns, true, &resolve, true, "").is_none());
        assert!(passing_failure(&RemoteFailure::Dns, true, &press, true, "").is_some());
    }

    // SPEC 7.4.1, 7.4.5
    #[test]
    fn the_network_is_gone_only_when_no_host_that_answered_can_be_reached() {
        assert_eq!(
            host_port("https://eos.example:9000/store/f.root").as_deref(),
            Some("eos.example:9000")
        );
        assert_eq!(
            host_port("https://Door.Example").as_deref(),
            Some("door.example:443")
        );
        assert_eq!(
            (
                domain("cmseos.fnal.gov:9000"),
                domain("eos.cms.rcac.purdue.edu:9000")
            ),
            ("fnal.gov".into(), "purdue.edu".into())
        );
        assert_eq!(
            (domain("127.0.0.1:0"), domain("[::1]:0")),
            ("127.0.0.1".into(), "[::1]".into())
        );
        // A door not on the list is at the longest site the list names that its host is or ends
        // in, as EOS's disk servers are at its door's; else a site of its own, by its host.
        assert_eq!(
            (domain("cmseos.fnal.gov:443"), domain("CMSEOS.fnal.gov:1")),
            ("fnal.gov".into(), "fnal.gov".into())
        );
        assert_eq!(
            (
                domain("cmseos-fst12.fnal.gov:1094"),
                domain("Other.FNAL.gov:9000")
            ),
            ("fnal.gov".into(), "fnal.gov".into())
        );
        assert_eq!(
            (domain("nowhere.example.org:443"), domain("notfnal.gov:443")),
            ("nowhere.example.org".into(), "notfnal.gov".into())
        );
        // As the door list groups them: two doors under ac.uk are two sites, as it says.
        assert_eq!(
            (
                domain("antares.stfc.ac.uk:9000"),
                domain("ceph-dev-gw4.gridpp.rl.ac.uk:1094")
            ),
            ("stfc.ac.uk".into(), "rl.ac.uk".into())
        );
        // A door that takes connections, and two that never do (port 0).
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let door = listener.local_addr().unwrap().to_string();
        let (closed, shut) = ("127.0.0.1:0", "[::1]:0");
        let busy = || {
            hep_root::Error::Remote("https://door.example/f.root: its storage answered 503".into())
        };
        let shown = "https://door.example/f.root";
        let watch = |quiet| Watch::press(quiet, Duration::ZERO);
        // Something answered moments ago: the network is not asked about.
        let recent = watch(Duration::from_secs(60));
        recent.heard_from(&door);
        assert!(!recent.lost());
        // No door that answered: no telling the network from one storage down, and the files
        // become holes after their waits.
        let (silent, tries) = (watch(Duration::ZERO), std::cell::Cell::new(0));
        assert!(read_again(&[0, 0], &silent, shown, flaky(9, busy, &tries)).is_err());
        assert!(!silent.lost() && silent.gone().is_none() && tries.get() == 3);
        // One site whose doors all fail and take no connection, twice: that site down cannot be
        // told from the network gone, so the press stops and keeps what it read.
        let cut = watch(Duration::ZERO);
        cut.heard_from(closed);
        cut.note(Some(closed), false);
        assert!(!cut.lost(), "a first probe that finds none is asked again");
        assert!(cut.lost());
        let why = cut.gone().unwrap();
        assert!(why.contains("the doors asked, all at one site, take no connection now (127.0.0.1:0): rvr cannot tell that site down from the network gone"), "{why}");
        // Doors that never answered have no addresses to ask: no telling either.
        let never = watch(Duration::ZERO);
        never.note(Some(closed), false);
        never.note(Some(shut), false);
        assert!(!never.lost() && !never.lost() && never.gone().is_none());
        // A door that answered and takes a connection says the network works.
        let works = watch(Duration::ZERO);
        works.heard_from(&door);
        works.note(Some(closed), false);
        assert!(!works.lost() && !works.stop.load(Ordering::Acquire));
        // Two doors of one site (one host not on the list, two ports), both failing, whose name no
        // longer resolves: that site down cannot be told from the network gone, so the press stops
        // and keeps what it read.
        let site = watch(Duration::ZERO);
        for door in ["door.site.example:0", "door.site.example:1"] {
            site.heard_from(door);
            site.note(Some(door), false);
        }
        assert!(!site.lost(), "a first probe that finds none is asked again");
        assert!(site.lost() && site.gone().unwrap().contains("cannot tell that site down"));
        // Two doors of two sites, both failing, neither taking a connection twice: the network
        // is gone, and a wait ends then. An answer between two probes would have cleared the first.
        let gone = watch(Duration::ZERO);
        for door in [closed, shut] {
            gone.heard_from(door);
            gone.note(Some(door), false);
        }
        assert!(!gone.lost(), "a first probe that finds none is asked again");
        gone.heard_from(closed);
        gone.note(Some(closed), false);
        assert!(!gone.lost(), "an answer since: asked again from the start");
        let (tries, started) = (std::cell::Cell::new(0), Instant::now());
        assert!(read_again(&[30, 30], &gone, shown, flaky(9, busy, &tries)).is_err());
        assert!(started.elapsed() < Duration::from_secs(10) && tries.get() == 1);
        assert!(gone.stop.load(Ordering::Acquire));
        let why = gone.gone().unwrap();
        assert!(
            why.contains("none that answered earlier in this press takes a connection now (")
                && why.contains(closed),
            "{why}"
        );
        drop(listener);
    }

    // SPEC 6.2.6, 7.4.1
    #[test]
    fn waits_are_said_in_seconds_or_minutes() {
        assert_eq!(waited(ASKING), "4 tries over 50 s");
        assert_eq!(waited(READING), "8 tries over 13 minutes");
    }

    // SPEC 7.2.5
    #[test]
    fn step_down_on_too_many_ranges_keeps_multipart_and_counts_wire_bytes() {
        let (server, storage) = served(40 << 20);
        server.script(|req| match req.ranges() > 64 {
            true => server::Answer::Status(400),
            false => server::Answer::Serve,
        });
        let (wire, fallbacks) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
        let file = HttpsFile::reading(&storage, "f.root", &server.url("/f.root"), 40 << 20)
            .unwrap()
            .counting(&wire, &fallbacks);
        let ranges: Vec<(u64, usize)> = (0..200).map(|i| (i * 20_000, 100)).collect();
        let read = file.read_ranges(&ranges).unwrap();
        assert_eq!(read.len(), 200);
        assert_eq!(fallbacks.load(Ordering::Relaxed), 0);
        assert!(wire.load(Ordering::Relaxed) > 200 * 100);
        let mut first_asked: Vec<usize> =
            server.taken().iter().map(server::Request::ranges).collect();
        first_asked.sort_unstable();
        // Tried 200 -> 400, stepped down to 64 -> probed 64, then fetched [64, 64, 8] concurrently.
        assert_eq!(first_asked, [8, 64, 64, 64, 200]);
        // Subsequent call starts at 64 directly without retrying 256.
        let second = file.read_ranges(&ranges).unwrap();
        assert_eq!(second.len(), 200);
        let mut next_asked: Vec<usize> =
            server.taken().iter().map(server::Request::ranges).collect();
        next_asked.sort_unstable();
        assert_eq!(next_asked, [8, 64, 64, 64]);
        assert_eq!(fallbacks.load(Ordering::Relaxed), 0);
    }

    // SPEC 7.2.5
    #[test]
    fn oversized_single_part_falls_back_for_that_batch_only() {
        let (server, storage) = served(40 << 20);
        let dense_ok = Arc::new(AtomicBool::new(false));
        let flag = dense_ok.clone();
        server.script(move |_| match flag.load(Ordering::Relaxed) {
            false => server::Answer::OnePart,
            true => server::Answer::Serve,
        });
        let (wire, fallbacks) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
        let file = HttpsFile::reading(&storage, "f.root", &server.url("/f.root"), 40 << 20)
            .unwrap()
            .counting(&wire, &fallbacks);
        let sparse = [(0, 100), (30 << 20, 100)];
        assert_eq!(file.read_ranges(&sparse).unwrap().len(), 2);
        assert_eq!(fallbacks.load(Ordering::Relaxed), 1);
        assert_eq!(
            server
                .taken()
                .iter()
                .map(server::Request::ranges)
                .collect::<Vec<_>>(),
            [2, 1, 1]
        );
        // Next dense batch still uses multipart rather than sticking at single-range.
        dense_ok.store(true, Ordering::Relaxed);
        let dense = [(0, 100), (1000, 100)];
        assert_eq!(file.read_ranges(&dense).unwrap().len(), 2);
        assert_eq!(fallbacks.load(Ordering::Relaxed), 1);
        assert_eq!(
            server
                .taken()
                .iter()
                .map(server::Request::ranges)
                .collect::<Vec<_>>(),
            [2]
        );
    }
}
