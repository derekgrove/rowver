//! Press progress display. On a terminal, a background thread redraws per-sample progress bars
//! at up to 5 Hz from atomic counters updated per chunk, printing retry/hole messages above the
//! bars; when stdout is not a terminal, prints one summary line per completed file instead.

use rowver::parallel::lock;
use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Redraw interval, resize-poll cadence, max line width, `(min, max)` bar width, and max visible bars.
const EVERY: Duration = Duration::from_millis(200);
const RESIZED: u32 = 10;
const LINE: usize = 79;
const WIDE: (usize, usize) = (10, 20);
const SHOWN: usize = 10;

/// Shared atomic progress counters updated by worker threads during a press.
pub struct Counts {
    /// `(name, chosen_entries)` for each sample.
    samples: Vec<(String, u64)>,
    /// Per-sample processed entry counts (read or accounted for by holes) and started flags.
    done: Vec<AtomicU64>,
    begun: Vec<AtomicBool>,
    kept: AtomicU64,
    /// Total bytes read across all input files.
    pub bytes: Arc<AtomicU64>,
    holes: AtomicUsize,
    /// Whether live terminal progress bars are currently active.
    drawn: AtomicBool,
}

impl Counts {
    /// Records `entries` processed (read or holed) and `kept` events retained for `sample`.
    pub fn ran(&self, sample: usize, entries: u64, kept: u64) {
        self.done[sample].fetch_add(entries, Ordering::Relaxed);
        self.kept.fetch_add(kept, Ordering::Relaxed);
    }

    /// Increments the total hole count.
    pub fn holed(&self) {
        self.holes.fetch_add(1, Ordering::Relaxed);
    }

    /// Marks `sample` as having started reading at least one file.
    pub fn begin(&self, sample: usize) {
        self.begun[sample].store(true, Ordering::Relaxed);
    }
}

/// Active terminal bar state: counters, start time, terminal `(rows, cols)`, and last rendered line widths.
struct Drawn {
    counts: Arc<Counts>,
    started: Instant,
    size: (usize, usize),
    lines: Vec<usize>,
}

/// Global handle to the active terminal progress bars, if any.
static DRAWN: Mutex<Option<Drawn>> = Mutex::new(None);

/// Prints a completed file's summary line (when live bars are inactive) together with any hole
/// lines in one atomic write so concurrent workers never interleave between a file and its holes.
pub fn file(counts: &Counts, line: &str, hole_lines: &str) {
    if counts.drawn.load(Ordering::Relaxed) {
        if !hole_lines.is_empty() {
            say(hole_lines);
        }
    } else if hole_lines.is_empty() {
        say(line);
    } else {
        say(&format!("{line}\n{hole_lines}"));
    }
}

/// Prints `line` cleanly above any active progress bars (panicking on broken stdout like `println!`).
pub fn say(line: &str) {
    let mut drawn = lock(&DRAWN);
    let mut out = std::io::stdout().lock();
    let written = match drawn.as_mut() {
        Some(drawn) => {
            let cleared = clear(drawn);
            write!(out, "{cleared}{line}\n{}", draw(drawn))
        }
        None => writeln!(out, "{line}"),
    };
    if let Err(e) = written.and_then(|()| out.flush()) {
        panic!("failed printing to stdout: {e}");
    }
}

/// Builds ANSI escape sequences to move up over the last drawn frame and clear to end of screen.
fn clear(drawn: &Drawn) -> String {
    let columns = drawn.size.1.max(1);
    let rows: usize = drawn
        .lines
        .iter()
        .map(|wide| wide.div_ceil(columns).max(1))
        .sum();
    match rows {
        0 => String::new(),
        rows => format!("\x1b[{rows}A\x1b[J"),
    }
}

/// Computes `(name_width, bar_width)` so every sample bar fits within `line` columns.
fn widths(samples: &[(&str, u64)], line: usize) -> (usize, usize) {
    let numbers = samples
        .iter()
        .map(|(_, chosen)| 2 * rowver::rvr::grouped(*chosen).len() + 3);
    let numbers = numbers.max().unwrap_or(0);
    let names = samples.iter().map(|(name, _)| name.chars().count());
    let longest = names.max().unwrap_or(0);
    let room = line.saturating_sub(2 + 2 + 1 + 4 + 2 + numbers);
    let name = longest.min(room.saturating_sub(WIDE.0));
    (name, room.saturating_sub(name).clamp(WIDE.0, WIDE.1))
}

/// Renders a progress bar of width `wide` and percentage for `done` of `chosen`, reaching full/100% only when complete.
pub fn cells(done: u64, chosen: u64, wide: usize) -> (String, f64) {
    let (full, percent) = if done < chosen {
        let part = done as f64 / chosen as f64;
        let full = (part * wide as f64).floor() as usize;
        (
            full.min(wide.saturating_sub(1)),
            (part * 100.0).floor().min(99.0),
        )
    } else {
        (wide, 100.0)
    };
    let cells = "█".repeat(full) + &"░".repeat(wide - full);
    (cells, percent)
}

/// Formats one sample's progress line with truncated name, bar, percentage, and entry counts.
fn bar(name: &str, done: u64, chosen: u64, (width, wide): (usize, usize)) -> String {
    let (cells, percent) = cells(done, chosen, wide);
    let mut name = name.to_string();
    if name.chars().count() > width {
        name = name.chars().take(width.saturating_sub(1)).collect();
        name.push('…');
    }
    let (done, chosen) = (
        rowver::rvr::grouped(done.min(chosen)),
        rowver::rvr::grouped(chosen),
    );
    format!("  {name:width$}  {cells} {percent:>3.0}%  {done} / {chosen}")
}

/// Renders the current progress frame and records each line's display width for subsequent clearing.
fn draw(drawn: &mut Drawn) -> String {
    let frame = frame(drawn);
    drawn.lines = frame.lines().map(|line| line.chars().count()).collect();
    frame
}

/// Snapshot of one sample's progress for rendering a frame.
struct Sample<'a> {
    name: &'a str,
    done: u64,
    chosen: u64,
    /// True once any file of this sample has started reading.
    begun: bool,
}

impl Sample<'_> {
    fn under_way(&self) -> bool {
        self.begun && self.done < self.chosen
    }
}

/// Formats all visible progress bars and the summary footer line.
fn frame(drawn: &Drawn) -> String {
    let counts = &drawn.counts;
    let seconds = drawn.started.elapsed().as_secs_f64();
    let (rows, columns) = drawn.size;
    let line = LINE.min(columns.saturating_sub(1));
    let fits = |text: String| -> String { text.chars().take(line).collect() };
    // Omit samples with zero selected entries.
    let samples: Vec<Sample> = counts
        .samples
        .iter()
        .zip(counts.done.iter().zip(&counts.begun))
        .filter(|((_, chosen), _)| *chosen > 0)
        .map(|((name, chosen), (done, begun))| {
            let done = done.load(Ordering::Relaxed).min(*chosen);
            Sample {
                name,
                done,
                chosen: *chosen,
                begun: begun.load(Ordering::Relaxed) || done > 0,
            }
        })
        .collect();
    // When more samples exist than fit on screen, show active samples first, then pending ones,
    // and summarize the rest on one line; compute column widths over all samples so bars stay aligned.
    let room = SHOWN.min(rows.saturating_sub(5)).max(1);
    let shown: Vec<&Sample> = if samples.len() > room {
        let under_way = samples.iter().filter(|sample| sample.under_way());
        let to_come = samples.iter().filter(|sample| !sample.begun);
        under_way.chain(to_come).take(room - 1).collect()
    } else {
        samples.iter().collect()
    };
    let named: Vec<(&str, u64)> = samples.iter().map(|s| (s.name, s.chosen)).collect();
    let fit = widths(&named, line);
    let mut text = String::from("\n");
    for sample in &shown {
        text += &fits(bar(sample.name, sample.done, sample.chosen, fit));
        text.push('\n');
    }
    if samples.len() > shown.len() {
        let hidden = |sample: &&Sample| !shown.iter().any(|shown| std::ptr::eq(*shown, *sample));
        let rest: Vec<&Sample> = samples.iter().filter(hidden).collect();
        let waiting = rest.iter().filter(|sample| !sample.begun).count();
        let going = rest.iter().filter(|sample| sample.under_way()).count();
        let more = rest.len();
        text += &fits(format!(
            "  and {more} more: {} done, {waiting} to come, {going} under way",
            more - waiting - going
        ));
        text.push('\n');
    }
    let bytes = counts.bytes.load(Ordering::Relaxed) as f64;
    let rate = if seconds > 1.0 {
        format!(" · {:.0} MB/s", bytes / 1e6 / seconds)
    } else {
        String::new()
    };
    let holes = match counts.holes.load(Ordering::Relaxed) {
        0 => String::new(),
        n => format!(" · {}", crate::samples::some(n, "hole", "holes")),
    };
    let kept = rowver::rvr::grouped(counts.kept.load(Ordering::Relaxed));
    text + &format!(
        "\n{}\n",
        fits(format!(
            "  {kept} kept so far{holes}{rate} · {}",
            elapsed(seconds)
        ))
    )
}

/// Queries terminal `(rows, columns)` via `stty size`, falling back to `LINES`/`COLUMNS` or `(24, 80)`.
fn size() -> (usize, usize) {
    let asked = || -> Option<(usize, usize)> {
        let tty = std::fs::File::open("/dev/tty").ok()?;
        let said = std::process::Command::new("stty")
            .arg("size")
            .stdin(tty)
            .output()
            .ok()?;
        let said = String::from_utf8(said.stdout).ok()?;
        let mut size = said
            .split_whitespace()
            .map(|n| n.parse::<usize>().ok().filter(|n| *n > 0));
        Some((size.next()??, size.next()??))
    };
    let given = |name: &str, or| {
        std::env::var(name)
            .ok()
            .and_then(|n| n.parse::<usize>().ok())
            .filter(|n| *n > 0)
            .unwrap_or(or)
    };
    asked().unwrap_or_else(|| (given("LINES", 24), given("COLUMNS", 80)))
}

/// Formats an elapsed duration in seconds (e.g., `14.2 s` or `2 min 14 s`).
pub fn elapsed(seconds: f64) -> String {
    match seconds.round() as u64 {
        0..60 => format!("{seconds:.1} s"),
        whole => format!("{} min {} s", whole / 60, whole % 60),
    }
}

/// Guard owning a press's progress counters and optional background terminal-redraw thread.
pub struct Display {
    /// Shared counters updated by workers.
    pub counts: Arc<Counts>,
    /// Background redraw thread and shutdown channel.
    drawer: Option<(std::thread::JoinHandle<()>, Sender<()>)>,
}

impl Display {
    /// Starts progress tracking (and live bars on capable terminals) for `(name, chosen, done)` samples.
    pub fn start(samples: Vec<(String, u64, u64)>, kept: u64, holes: usize) -> Self {
        let counts = Arc::new(Counts {
            done: samples
                .iter()
                .map(|(_, _, done)| AtomicU64::new(*done))
                .collect(),
            begun: samples.iter().map(|_| AtomicBool::new(false)).collect(),
            samples: samples
                .into_iter()
                .map(|(name, chosen, _)| (name, chosen))
                .collect(),
            kept: AtomicU64::new(kept),
            bytes: Default::default(),
            holes: AtomicUsize::new(holes),
            drawn: AtomicBool::new(false),
        });
        // Enable live bars only on interactive non-dumb terminals with enough room when `RVR_TRACE` is unset.
        let quiet = std::env::var_os("RVR_TRACE").is_none()
            && std::env::var("TERM").map_or(true, |t| t != "dumb");
        let mut drawn = lock(&DRAWN);
        let size = (std::io::stdout().is_terminal() && quiet && drawn.is_none()).then(size);
        let drawer = size
            .filter(|(rows, columns)| *rows > 6 && *columns > 40)
            .map(|size| {
                counts.drawn.store(true, Ordering::Relaxed);
                *drawn = Some(Drawn {
                    counts: counts.clone(),
                    started: Instant::now(),
                    size,
                    lines: Vec::new(),
                });
                let (stop, stopped) = std::sync::mpsc::channel::<()>();
                let drawer = std::thread::spawn(move || {
                    for frame in 1.. {
                        redraw((frame % RESIZED == 0).then(self::size));
                        if !matches!(stopped.recv_timeout(EVERY), Err(RecvTimeoutError::Timeout)) {
                            break;
                        }
                    }
                });
                (drawer, stop)
            });
        Display { counts, drawer }
    }
}

/// Clears and redraws the progress bars in one write, updating terminal dimensions when `size` is `Some`.
fn redraw(size: Option<(usize, usize)>) {
    let mut drawn = lock(&DRAWN);
    if let Some(drawn) = drawn.as_mut() {
        if let Some(size) = size {
            drawn.size = size;
        }
        let frame = clear(drawn) + &draw(drawn);
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(frame.as_bytes()).and_then(|()| out.flush());
    }
}

impl Drop for Display {
    /// Stops the redraw thread, draws a final frame, and leaves it visible on the terminal.
    fn drop(&mut self) {
        if let Some((drawer, stop)) = self.drawer.take() {
            drop(stop);
            let _ = drawer.join();
            redraw(None);
            *lock(&DRAWN) = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // SPEC 7.7.2
    #[test]
    fn a_bar_is_full_only_when_its_sample_is_read_and_every_line_fits_80_columns() {
        let fit = widths(&[("DY", 100_000)], LINE);
        assert_eq!(fit, (2, 20));
        assert_eq!(
            bar("DY", 0, 0, fit),
            format!("  DY  {} 100%  0 / 0", "█".repeat(20))
        );
        let most = bar("DY", 99_999, 100_000, fit);
        assert!(most.contains("99%") && most.contains('░'), "{most}");
        // Long names shrink the bar width before truncating the name itself.
        let named = "DYJetsToLL_M-50_amcatnloFXFX";
        let fit = widths(&[(named, 195_510_810)], LINE);
        let long = bar(named, 195_510_810, 195_510_810, fit);
        assert!(
            long.contains(named) && long.contains("100%") && fit.1 < WIDE.1,
            "{long}"
        );
        assert!(
            long.chars().count() <= LINE,
            "{} columns: {long}",
            long.chars().count()
        );
        let longer = "TTTo2L2Nu_TuneCP5_13TeV-powheg-pythia8";
        let fit = widths(&[(longer, 195_510_810)], LINE);
        let cut = bar(longer, 1, 195_510_810, fit);
        assert!(
            cut.contains('…') && cut.chars().count() <= LINE && fit.1 == WIDE.0,
            "{cut}"
        );
        assert_eq!(
            (elapsed(14.24), elapsed(134.0)),
            ("14.2 s".to_string(), "2 min 14 s".to_string())
        );
    }

    // SPEC 7.7.2
    #[test]
    fn bars_fit_the_terminal_and_leave_out_what_the_press_does_not_read() {
        let samples: Vec<(String, u64)> = (0..13)
            .map(|i| (format!("sample_{i}"), if i == 0 { 0 } else { 1_000 }))
            .collect();
        let done = [0, 1_000, 1_000, 500, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let counts = Arc::new(Counts {
            done: done.iter().map(|d| AtomicU64::new(*d)).collect(),
            begun: done.iter().map(|_| AtomicBool::new(false)).collect(),
            samples,
            kept: AtomicU64::new(7),
            bytes: Default::default(),
            holes: AtomicUsize::new(1),
            drawn: AtomicBool::new(true),
        });
        let drawn = |size| {
            let mut drawn = Drawn {
                counts: counts.clone(),
                started: Instant::now(),
                size,
                lines: Vec::new(),
            };
            let text = draw(&mut drawn);
            (text, drawn.lines.len())
        };
        let (text, lines) = drawn((50, 120));
        assert_eq!(text.lines().count(), lines, "{text}");
        // `sample_0` has 0 chosen entries (omitted); among the remaining 12, active then pending samples are shown.
        assert!(
            !text.contains("sample_0 ") && text.contains("sample_3") && text.contains("sample_11"),
            "{text}"
        );
        assert!(!text.contains("sample_12"), "{text}");
        assert!(
            text.contains("and 3 more: 2 done, 1 to come, 0 under way"),
            "{text}"
        );
        assert!(text.contains("7 kept so far · 1 hole"), "{text}");
        // Respect both narrow column widths and short terminal heights.
        let (narrow, lines) = drawn((50, 40));
        assert_eq!(narrow.lines().count(), lines, "{narrow}");
        assert!(
            narrow.lines().all(|line| line.chars().count() < 40),
            "{narrow}"
        );
        let (short, lines) = drawn((8, 120));
        assert!(lines < 8 && short.lines().count() == lines, "{short}");
    }
}
