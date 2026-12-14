//! Hand-rolled progress reporting for long-running backup operations.
//!
//! Design notes:
//!
//! - Output always goes to **stderr**, so stdout stays available for
//!   `--json` results and pipelines.
//! - On a terminal, a spinner line is redrawn in place by a small ticker
//!   thread (it keeps animating while a single item — e.g. one slow
//!   iCloud download — is in flight).
//! - When stderr is not a terminal (redirected to a file or a pipe), no
//!   thread runs; instead a plain status line is emitted every 100 items
//!   or at most every 10 seconds, whichever comes first.
//! - `--quiet` disables all progress output.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Spinner animation frames (braille).
const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Mutable progress state shared with the ticker thread.
struct Inner {
    /// Plan name.
    plan: String,
    /// Current phase (`enumerating`, `backing up`).
    phase: String,
    /// Current source label.
    source: String,
    /// Total items in the current source, when known upfront.
    total: Option<usize>,
    /// Items processed in the current source.
    done: usize,
    /// Items downloaded from iCloud in the current source.
    downloaded: usize,
    /// Plaintext bytes copied in the current source.
    bytes_copied: u64,
    /// Items that errored in the current source.
    errors: usize,
    /// Relative path of the item being processed (for display).
    current: String,
    /// Extra status note, e.g. an in-flight iCloud download.
    note: String,
    /// Run start time.
    started: Instant,
    /// Last non-TTY line emission.
    last_line_emit: Instant,
    /// Set when finished; the ticker thread exits.
    finished: bool,
    /// Terminal width in columns (TTY rendering cap).
    width: usize,
    /// Objects checked so far in the current pre-check (shared with the
    /// parallel HEAD workers via fetch-add).
    verify_counter: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    /// Total objects in the current pre-check.
    verify_total: usize,
    /// Worker count of the current pre-check.
    verify_workers: usize,
    /// Total size of the file currently being processed, when known.
    file_size: Option<u64>,
    /// Bytes processed so far for the current file (downloaded,
    /// encrypted, or uploaded depending on phase; shared counter).
    file_done: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// When the current file started processing (for rate/ETA).
    file_started_at: Option<Instant>,
    /// Arrow for the live file segment: `↓` downloading, `↑` encrypting/uploading.
    file_direction: &'static str,
}

/// Formats a byte count with binary units.
pub fn human_bytes(n: u64) -> String {
    const UNITS: &[&str] = &["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = n as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{n} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Formats an elapsed duration as `MM:SS` (or `H:MM:SS` beyond an hour).
pub fn fmt_elapsed(d: Duration) -> String {
    let secs = d.as_secs();
    if secs >= 3600 {
        format!("{}:{:02}:{:02}", secs / 3600, (secs % 3600) / 60, secs % 60)
    } else {
        format!("{:02}:{:02}", secs / 60, secs % 60)
    }
}

fn truncate_tail(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    if max_chars <= 3 {
        return s.chars().take(max_chars).collect();
    }
    let skip = s.chars().count() - (max_chars - 3);
    let tail: String = s.chars().skip(skip).collect();
    format!("…{tail}")
}

/// Truncates from the end, keeping the beginning.
fn truncate_end(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

/// Terminal width in columns for stderr, via `ioctl(TIOCGWINSZ)`,
/// falling back to `$COLUMNS`, then 100.
fn terminal_width() -> usize {
    #[cfg(unix)]
    unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        if libc::ioctl(libc::STDERR_FILENO, libc::TIOCGWINSZ, &mut ws) == 0 && ws.ws_col > 0 {
            return ws.ws_col as usize;
        }
    }
    if let Ok(cols) = std::env::var("COLUMNS") {
        if let Ok(n) = cols.trim().parse::<usize>() {
            if n > 0 {
                return n;
            }
        }
    }
    100
}

/// Live progress parts for the file currently being processed:
/// `(core, rate, eta)` like
/// `("↑ 25.0 MiB/100.0 MiB (25%)", Some("5.0 MiB/s"), Some("ETA 00:15"))`,
/// when a file size is known.
fn file_progress_parts(inner: &Inner) -> Option<(String, Option<String>, Option<String>)> {
    let total = inner.file_size?;
    if total == 0 {
        return None;
    }
    let done = inner.file_done.load(std::sync::atomic::Ordering::Relaxed);
    let pct = (done.saturating_mul(100) / total).min(100);
    let core = format!(
        "{} {}/{} ({pct}%)",
        inner.file_direction,
        human_bytes(done),
        human_bytes(total)
    );
    let mut rate: Option<String> = None;
    let mut eta: Option<String> = None;
    if let Some(t0) = inner.file_started_at {
        let elapsed = t0.elapsed().as_secs_f64();
        if elapsed >= 0.5 && done > 0 {
            let r = done as f64 / elapsed;
            if r > 0.0 {
                rate = Some(format!("{}/s", human_bytes(r as u64)));
                if done < total {
                    let eta_secs = ((total - done) as f64 / r) as u64;
                    eta = Some(format!("ETA {}", fmt_elapsed(Duration::from_secs(eta_secs))));
                }
            }
        }
    }
    Some((core, rate, eta))
}

/// Renders the one-line progress status for the current state.
fn render(inner: &Inner, tty: bool) -> String {
    let total = inner
        .total
        .map(|t| t.to_string())
        .unwrap_or_else(|| "…".to_string());
    let elapsed = fmt_elapsed(inner.started.elapsed());
    let mut tail = String::new();
    if !inner.current.is_empty() {
        tail.push_str(&format!(" · {}", inner.current));
    }
    if !inner.note.is_empty() {
        tail.push_str(&format!(" · {}", inner.note));
    }
    if let Some((core, _, _)) = file_progress_parts(inner) {
        tail.push_str(&format!(" · {core}"));
    }
    if tty {
        if inner.phase == "verifying" {
            let frame = SPINNER[(inner.started.elapsed().as_millis() / 120) as usize % SPINNER.len()];
            let line = format!(
                "{frame} [{}] verifying {}/{} · {} workers · {}",
                inner.plan,
                inner.verify_counter.load(std::sync::atomic::Ordering::Relaxed),
                inner.verify_total,
                inner.verify_workers,
                elapsed
            );
            let limit = if inner.width > 1 { inner.width - 1 } else { usize::MAX };
            return truncate_end(&line, limit);
        }
        // Compact format: `⠙ [plan] Source done/total · ↑done/total · rate · ETA · file · ↓dl · ✗err · bytes · time`
        // Optional segments are added only while they fit the terminal
        // width (minus one column, so the line never wraps); the file
        // segment is truncated from the left, preserving its end.
        let frame = SPINNER[(inner.started.elapsed().as_millis() / 120) as usize % SPINNER.len()];
        let limit = if inner.width > 1 { inner.width - 1 } else { usize::MAX };
        let mut line = format!(
            "{frame} [{}] {} {}/{}",
            inner.plan, inner.source, inner.done, total
        );
        // Segment priority (highest first): live file progress, then
        // the (left-truncated) path, note, counters, global bytes, and
        // finally elapsed — so a long path can never crowd out the
        // progress information. Everything is capped at width-1.
        let elapsed_reserve = elapsed.chars().count() + 3;
        let push_seg = |line: &mut String, seg: &str, reserve: usize| -> bool {
            if line.chars().count() + 3 + seg.chars().count() + reserve <= limit {
                line.push_str(" · ");
                line.push_str(seg);
                true
            } else {
                false
            }
        };
        if let Some((core, rate, eta)) = file_progress_parts(inner) {
            push_seg(&mut line, &core, elapsed_reserve);
            if let Some(rate) = &rate {
                push_seg(&mut line, rate, elapsed_reserve);
            }
            if let Some(eta) = &eta {
                push_seg(&mut line, eta, elapsed_reserve);
            }
        }
        if !inner.current.is_empty() {
            let avail = limit.saturating_sub(line.chars().count() + elapsed_reserve);
            if avail > 6 {
                let disp = truncate_tail(&inner.current, avail - 3);
                push_seg(&mut line, &disp, elapsed_reserve);
            }
        }
        if !inner.note.is_empty() {
            let note = inner.note.clone();
            push_seg(&mut line, &note, elapsed_reserve);
        }
        if inner.downloaded > 0 {
            let seg = format!("↓{}", inner.downloaded);
            push_seg(&mut line, &seg, elapsed_reserve);
        }
        if inner.errors > 0 {
            let seg = format!("✗{}", inner.errors);
            push_seg(&mut line, &seg, elapsed_reserve);
        }
        let global = human_bytes(inner.bytes_copied);
        push_seg(&mut line, &global, elapsed_reserve);
        push_seg(&mut line, &elapsed, 0);
        if line.chars().count() > limit {
            line = truncate_end(&line, limit);
        }
        line
    } else if inner.phase == "verifying" {
        format!(
            "[{}] verifying: {}/{} workers={} elapsed={}",
            inner.plan,
            inner.verify_counter.load(std::sync::atomic::Ordering::Relaxed),
            inner.verify_total,
            inner.verify_workers,
            elapsed
        )
    } else if inner.phase == "deep verifying" {
        format!(
            "[{}] deep verifying: {}/{} verified_bytes={} errors={} elapsed={}{}",
            inner.plan,
            inner.done,
            total,
            inner.bytes_copied,
            inner.errors,
            elapsed,
            tail
        )
    } else if inner.phase == "restoring" {
        format!(
            "[{}] restoring: {}/{} restored_bytes={} errors={} elapsed={}{}",
            inner.plan,
            inner.done,
            total,
            inner.bytes_copied,
            inner.errors,
            elapsed,
            tail
        )
    } else {
        format!(
            "[{}] {} {}: {}/{} downloaded={} copied_bytes={} errors={} elapsed={}{}",
            inner.plan,
            inner.phase,
            inner.source,
            inner.done,
            total,
            inner.downloaded,
            inner.bytes_copied,
            inner.errors,
            elapsed,
            tail
        )
    }
}

/// Applies one processed item to the counters.
fn bump(inner: &mut Inner, rel: &str, downloaded: bool, copied_bytes: u64, is_error: bool) {
    if inner.phase == "enumerating" {
        inner.phase = "backing up".to_string();
    }
    inner.done += 1;
    if downloaded {
        inner.downloaded += 1;
    }
    inner.bytes_copied += copied_bytes;
    if is_error {
        inner.errors += 1;
    }
    inner.current = rel.to_string();
    inner.note = String::new();
    inner.file_size = None;
    inner.file_done.store(0, std::sync::atomic::Ordering::Relaxed);
    inner.file_started_at = None;
    inner.file_direction = "↑";
}

/// Progress reporter for one plan run.
pub struct Progress {
    inner: Arc<Mutex<Inner>>,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
    tty: bool,
    quiet: bool,
}

impl Progress {
    /// Creates a reporter for `plan`. On a TTY a ticker thread animates
    /// the spinner; otherwise status lines are emitted periodically from
    /// [`Progress::item`]. `quiet` disables output entirely.
    pub fn new(plan: &str, quiet: bool) -> Self {
        use std::io::IsTerminal;
        let tty = std::io::stderr().is_terminal() && !quiet;
        let inner = Arc::new(Mutex::new(Inner {
            plan: plan.to_string(),
            phase: "starting".to_string(),
            source: String::new(),
            total: None,
            done: 0,
            downloaded: 0,
            bytes_copied: 0,
            errors: 0,
            current: String::new(),
            note: String::new(),
            started: Instant::now(),
            last_line_emit: Instant::now(),
            finished: false,
            width: if tty { terminal_width() } else { 100 },
            verify_counter: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            verify_total: 0,
            verify_workers: 0,
            file_size: None,
            file_done: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            file_started_at: None,
            file_direction: "↑",
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let handle = if tty {
            let inner_t = Arc::clone(&inner);
            let stop_t = Arc::clone(&stop);
            Some(std::thread::spawn(move || loop {
                std::thread::sleep(Duration::from_millis(120));
                if stop_t.load(Ordering::Relaxed) {
                    break;
                }
                // Render under the state lock, but write to stderr
                // only after releasing it: callers of info_line/item
                // hold the state lock while preparing output, so
                // holding stderr here and then taking the state lock
                // would invert the lock order and could deadlock.
                let (line, finished) = match inner_t.lock() {
                    Ok(state) => {
                        if state.finished {
                            (None, true)
                        } else {
                            (Some(render(&state, true)), false)
                        }
                    }
                    Err(_) => (None, false),
                };
                if finished {
                    break;
                }
                if let Some(line) = line {
                    let mut io = std::io::stderr().lock();
                    let _ = write!(io, "\r\x1b[2K{line}");
                    let _ = io.flush();
                }
            }))
        } else {
            None
        };
        Progress { inner, stop, handle, tty, quiet }
    }

    /// Marks the start of the parallel existence pre-check. Workers
    /// advance the shared counter returned by
    /// [`Progress::verify_counter`] so the spinner shows live progress
    /// instead of a frozen line during the check.
    pub fn verifying_start(&mut self, total: usize, workers: usize) {
        if self.quiet {
            return;
        }
        let mut inner = self.inner.lock().unwrap();
        inner.phase = "verifying".to_string();
        inner.verify_total = total;
        inner.verify_workers = workers;
        inner.verify_counter.store(0, std::sync::atomic::Ordering::Relaxed);
        let line = if !self.tty {
            inner.last_line_emit = Instant::now();
            Some(render(&inner, false))
        } else {
            None
        };
        drop(inner);
        if let Some(line) = line {
            eprintln!("{line}");
        }
    }

    /// Shared counter incremented by pre-check workers per checked key.
    pub fn verify_counter(&self) -> std::sync::Arc<std::sync::atomic::AtomicUsize> {
        self.inner.lock().unwrap().verify_counter.clone()
    }

    /// Resets the shared counters for a new phase/source and, for
    /// non-TTY output, emits an initial status line so the user sees
    /// what is about to happen before any item is processed.
    fn begin_phase(&mut self, phase: &str, source: &str, total: Option<usize>) {
        if self.quiet {
            return;
        }
        let mut inner = self.inner.lock().unwrap();
        inner.phase = phase.to_string();
        inner.source = source.to_string();
        inner.total = total;
        inner.done = 0;
        inner.downloaded = 0;
        inner.bytes_copied = 0;
        inner.errors = 0;
        inner.current = String::new();
        inner.note = String::new();
        inner.file_size = None;
        inner.file_done.store(0, std::sync::atomic::Ordering::Relaxed);
        inner.file_started_at = None;
        inner.file_direction = "↑";
        inner.verify_total = 0;
        inner.verify_workers = 0;
        inner.verify_counter.store(0, std::sync::atomic::Ordering::Relaxed);
        let line = if !self.tty {
            inner.last_line_emit = Instant::now();
            Some(render(&inner, false))
        } else {
            None
        };
        drop(inner);
        if let Some(line) = line {
            eprintln!("{line}");
        }
    }

    /// Marks the start of a source: resets per-source counters and, for
    /// non-TTY output, emits an initial status line.
    pub fn enumerating(&mut self, source: &str, total: Option<usize>) {
        self.begin_phase("enumerating", source, total);
    }

    /// Marks the start of a restore: the phase stays `restoring` for
    /// the whole operation (unlike `enumerating`, which transitions to
    /// `backing up` on the first item), and `source` is the literal
    /// label the TTY line shows (`[plan] restoring 12/498 ...`).
    pub fn restoring_start(&mut self, total: usize) {
        self.begin_phase("restoring", "restoring", Some(total));
    }

    /// Marks the start of a deep (content) verification: like
    /// `restoring`, the phase is preserved across items and the TTY
    /// line reads `[plan] deep verifying done/total ...`.
    pub fn deep_verifying_start(&mut self, total: usize) {
        self.begin_phase("deep verifying", "deep verifying", Some(total));
    }

    /// Records one processed item and (off-TTY) emits a status line
    /// every 100 items, every 10 seconds, and on the final item.
    pub fn item(&mut self, rel: &str, downloaded: bool, copied_bytes: u64, is_error: bool) {
        if self.quiet {
            return;
        }
        let mut inner = self.inner.lock().unwrap();
        bump(&mut inner, rel, downloaded, copied_bytes, is_error);
        let is_final = inner.total == Some(inner.done) && inner.done > 0;
        let line = if !self.tty
            && (is_final
                || inner.done % 100 == 0
                || inner.last_line_emit.elapsed() >= Duration::from_secs(10))
        {
            inner.last_line_emit = Instant::now();
            Some(render(&inner, false))
        } else {
            None
        };
        drop(inner);
        if let Some(line) = line {
            eprintln!("{line}");
        }
    }

    /// Writes a persistent informational line: above the spinner on a
    /// TTY (redrawn underneath on the next tick), plain line otherwise.
    pub fn info_line(&mut self, msg: &str) {
        if self.quiet {
            return;
        }
        // Compute the (possibly truncated) line under the state
        // lock, then release it before taking stderr's lock: the
        // ticker takes them in the opposite nesting if we are not
        // careful, which deadlocks.
        let shown = {
            let inner = self.inner.lock().unwrap();
            if self.tty {
                let limit = if inner.width > 1 { inner.width - 1 } else { usize::MAX };
                truncate_end(msg, limit)
            } else {
                msg.to_string()
            }
        };
        let mut io = std::io::stderr().lock();
        if self.tty {
            let _ = write!(io, "\r\x1b[2K{shown}\n");
        } else {
            let _ = writeln!(io, "{shown}");
        }
        let _ = io.flush();
    }

    /// Records a failed item and reports it immediately: on a TTY the
    /// error is written as a persistent line above the spinner (which
    /// the ticker redraws underneath); off-TTY it is printed as its own
    /// line. Errors also remain in the final report and the manifest.
    pub fn error(&mut self, rel: &str, downloaded: bool, message: &str) {
        if self.quiet {
            return;
        }
        let plan = {
            let mut inner = self.inner.lock().unwrap();
            bump(&mut inner, rel, downloaded, 0, true);
            inner.plan.clone()
        };
        self.info_line(&format!("✗ [{plan}] {rel}: {message}"));
    }

    /// Marks the start of work on one file: shown path plus, when the
    /// size is known (`size > 0`), a live `↑ done/total · rate · ETA`
    /// segment driven by [`Progress::file_progress`].
    pub fn file_started(&mut self, rel: &str, size: u64) {
        self.file_started_dir(rel, size, "↑");
    }

    /// Like [`Progress::file_started`] for a download/restore: the
    /// live segment points down (`↓ done/total · rate · ETA`) and is
    /// driven by the counter behind [`Progress::file_progress_handle`].
    pub fn download_started(&mut self, rel: &str, size: u64) {
        self.file_started_dir(rel, size, "↓");
    }

    fn file_started_dir(&mut self, rel: &str, size: u64, direction: &'static str) {
        if self.quiet {
            return;
        }
        let mut inner = self.inner.lock().unwrap();
        inner.current = rel.to_string();
        inner.note = String::new();
        inner.file_direction = direction;
        if size > 0 {
            inner.file_size = Some(size);
            inner.file_done.store(0, std::sync::atomic::Ordering::Relaxed);
            inner.file_started_at = Some(Instant::now());
        } else {
            inner.file_size = None;
            inner.file_started_at = None;
        }
    }

    /// Shareable handle for reporting live per-file bytes from other
    /// threads (parallel multipart workers): stores into the same
    /// atomic counter the spinner reads.
    pub fn file_progress_handle(&self) -> crate::dest::ProgressHandle {
        let inner = Arc::clone(&self.inner);
        let quiet = self.quiet;
        Arc::new(move |done: u64| {
            if quiet {
                return;
            }
            inner
                .lock()
                .unwrap()
                .file_done
                .store(done, std::sync::atomic::Ordering::Relaxed);
        })
    }

    /// Reports an in-flight iCloud download: when the expected total
    /// size is known, the live `↓ done/total · rate · ETA` segment
    /// carries the information (no note); otherwise fall back to a
    /// `downloading from iCloud · X so far` note. Cleared by the next
    /// [`Progress::item`] call.
    pub fn waiting(&mut self, rel: &str, downloaded_bytes: u64, expected_size: Option<u64>) {
        if self.quiet {
            return;
        }
        let mut inner = self.inner.lock().unwrap();
        inner.current = rel.to_string();
        inner.file_direction = "↓";
        inner
            .file_done
            .store(downloaded_bytes, std::sync::atomic::Ordering::Relaxed);
        match expected_size.filter(|s| *s > 0) {
            Some(expected) => {
                if inner.file_started_at.is_none() {
                    inner.file_started_at = Some(Instant::now());
                }
                inner.file_size = Some(expected);
                inner.note = String::new();
            }
            None => {
                inner.note = match downloaded_bytes {
                    bytes if bytes > 0 => {
                        format!("downloading from iCloud · {} so far", human_bytes(bytes))
                    }
                    _ => "downloading from iCloud".to_string(),
                };
            }
        };
    }

    /// Stops the ticker and clears the spinner line (TTY only).
    pub fn finish(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Ok(mut inner) = self.inner.lock() {
            inner.finished = true;
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        if self.tty {
            eprint!("\r\x1b[2K");
            let _ = std::io::stderr().flush();
        }
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        // Best effort: signal the ticker to exit; an explicit finish()
        // is preferred because it also clears the spinner line.
        self.stop.store(true, Ordering::Relaxed);
        if let Ok(mut inner) = self.inner.lock() {
            inner.finished = true;
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_inner() -> Inner {
        Inner {
            plan: "drive-b2".to_string(),
            phase: "backing up".to_string(),
            source: "Files".to_string(),
            total: Some(4231),
            done: 1204,
            downloaded: 37,
            bytes_copied: 812_000_000,
            errors: 1,
            current: "Files/Documents/contratto.pdf".to_string(),
            note: "downloading from iCloud · 12.0 MiB so far".to_string(),
            started: Instant::now(),
            last_line_emit: Instant::now(),
            finished: false,
            width: 200,
            verify_counter: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(320)),
            verify_total: 495,
            verify_workers: 4,
            file_size: None,
            file_done: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            file_started_at: None,
            file_direction: "↑",
        }
    }

    #[test]
    fn human_bytes_units() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(1536), "1.5 KiB");
        assert_eq!(human_bytes(2 * 1024 * 1024), "2.0 MiB");
    }

    #[test]
    fn elapsed_format() {
        assert_eq!(fmt_elapsed(Duration::from_secs(42)), "00:42");
        assert_eq!(fmt_elapsed(Duration::from_secs(3661)), "1:01:01");
    }

    #[test]
    fn render_shows_counters_and_current() {
        let line = render(&sample_inner(), true);
        assert!(line.contains("[drive-b2] Files 1204/4231"), "{line}");
        assert!(line.contains("contratto.pdf"), "{line}");
        assert!(line.contains("downloading from iCloud"), "{line}");
        assert!(line.contains("↓37"), "{line}");
        assert!(line.contains("✗1"), "{line}");
        assert!(line.contains("774.4 MiB"), "{line}");
        let plain = render(&sample_inner(), false);
        assert!(plain.contains("downloaded=37"), "{plain}");
    }

    #[test]
    fn render_verifying_shows_live_counter() {
        let mut inner = sample_inner();
        inner.phase = "verifying".to_string();
        let line = render(&inner, true);
        assert!(line.contains("[drive-b2] verifying 320/495"), "{line}");
        assert!(line.contains("4 workers"), "{line}");
        let plain = render(&inner, false);
        assert!(plain.contains("verifying: 320/495 workers=4"), "{plain}");
    }

    #[test]
    fn file_progress_parts_show_size_rate_and_eta() {
        let mut inner = sample_inner();
        inner.file_size = Some(100 * 1024 * 1024);
        inner.file_done.store(25 * 1024 * 1024, std::sync::atomic::Ordering::Relaxed);
        inner.file_started_at = Some(Instant::now() - Duration::from_secs(5));
        let (core, rate, eta) = file_progress_parts(&inner).unwrap();
        assert!(core.contains("↑ 25.0 MiB/100.0 MiB (25%)"), "{core}");
        assert!(rate.unwrap().contains("/s"));
        assert!(eta.unwrap().contains("ETA"));
        // No size known -> no parts.
        inner.file_size = None;
        assert!(file_progress_parts(&inner).is_none());
    }

    #[test]
    fn render_prioritizes_file_progress_over_long_path() {
        let mut inner = sample_inner();
        inner.current =
            "Files/Lavoro/Lab Technologies SA/Parallels/Windows 11.pvm/harddisk.hdd/harddisk.hdd.0.{5fbaabe3-6958-40ff-92a7-860e329aab41}.hds"
                .to_string();
        inner.file_size = Some(52 * 1024 * 1024 * 1024);
        inner.file_done.store(1024 * 1024 * 1024, std::sync::atomic::Ordering::Relaxed);
        inner.file_started_at = Some(Instant::now() - Duration::from_secs(10));
        inner.width = 160;
        let line = render(&inner, true);
        assert!(line.chars().count() <= 159, "len={} line={line}", line.chars().count());
        // Live progress survives despite the very long path.
        assert!(line.contains("↑ 1.0 GiB/52.0 GiB (1%)"), "{line}");
        assert!(line.contains("/s"), "{line}");
        assert!(line.contains("ETA"), "{line}");
        // Path shown only as its truncated tail.
        assert!(line.contains("harddisk.hdd"), "{line}");
        assert!(!line.contains("Lab Technologies SA/Parallels/Windows 11.pvm/harddisk.hdd/harddisk"), "{line}");
    }

    #[test]
    fn render_never_exceeds_terminal_width() {
        let mut inner = sample_inner();
        inner.current = format!("Files/{}", "a".repeat(300));
        inner.width = 200;
        let line = render(&inner, true);
        assert!(line.chars().count() <= 199, "len={} line={line}", line.chars().count());
        inner.width = 40;
        let narrow = render(&inner, true);
        assert!(narrow.chars().count() <= 39, "len={} line={narrow}", narrow.chars().count());
        assert!(narrow.contains("1204/4231"), "{narrow}");
    }

    #[test]
    fn render_truncates_long_current_path() {
        let mut inner = sample_inner();
        inner.current = format!("Files/{}", "a".repeat(300));
        let line = render(&inner, true);
        assert!(line.chars().count() <= 199, "len={} line={line}", line.chars().count());
    }

    #[test]
    fn render_restoring_plain_uses_restored_bytes_label() {
        let mut inner = sample_inner();
        inner.phase = "restoring".to_string();
        inner.source = "restoring".to_string();
        inner.total = Some(495);
        inner.done = 12;
        let plain = render(&inner, false);
        assert!(plain.contains("[drive-b2] restoring: 12/495"), "{plain}");
        assert!(plain.contains("restored_bytes=812000000"), "{plain}");
        assert!(!plain.contains("copied_bytes"), "{plain}");
        assert!(!plain.contains("backing up"), "{plain}");
        let tty_line = render(&inner, true);
        assert!(tty_line.contains("[drive-b2] restoring 12/495"), "{tty_line}");
    }

    #[test]
    fn restoring_start_keeps_phase_and_download_started_points_down() {
        let mut p = Progress::new("drive-b2", false);
        p.restoring_start(10);
        p.item("Files/a", false, 5, false);
        {
            let inner = p.inner.lock().unwrap();
            assert_eq!(inner.phase, "restoring");
            assert_eq!(inner.source, "restoring");
            assert_eq!(inner.done, 1);
            assert_eq!(inner.bytes_copied, 5);
        }
        p.download_started("Files/big.bin", 100);
        {
            let inner = p.inner.lock().unwrap();
            assert_eq!(inner.file_direction, "↓");
            assert_eq!(inner.file_size, Some(100));
            assert_eq!(inner.current, "Files/big.bin");
        }
        p.finish();
    }

    #[test]
    fn render_deep_verifying_plain_uses_verified_bytes_label() {
        let mut inner = sample_inner();
        inner.phase = "deep verifying".to_string();
        inner.source = "deep verifying".to_string();
        inner.total = Some(495);
        inner.done = 12;
        let plain = render(&inner, false);
        assert!(plain.contains("[drive-b2] deep verifying: 12/495"), "{plain}");
        assert!(plain.contains("verified_bytes=812000000"), "{plain}");
        assert!(!plain.contains("copied_bytes"), "{plain}");
        let tty_line = render(&inner, true);
        assert!(tty_line.contains("[drive-b2] deep verifying 12/495"), "{tty_line}");
    }

    #[test]
    fn concurrent_progress_calls_do_not_deadlock() {
        // The ticker thread only exists on a TTY (test stderr is not
        // one), so this exercises the shared-state paths from many
        // threads; the lock-order fix itself is structural (no
        // stderr write while holding the state lock).
        let progress = std::sync::Arc::new(Mutex::new(Progress::new("p", false)));
        let mut handles = Vec::new();
        for t in 0..4 {
            let progress = std::sync::Arc::clone(&progress);
            handles.push(std::thread::spawn(move || {
                for i in 0..200 {
                    let mut p = progress.lock().unwrap();
                    p.item(&format!("files/f{t}-{i}"), false, 1, false);
                    p.info_line(&format!("note {t}-{i}"));
                    if i % 50 == 0 {
                        p.error(&format!("files/bad{t}-{i}"), false, "boom");
                    }
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        // Drop (rather than finish()) releases the reporter here.
        drop(progress);
    }

    #[test]
    fn quiet_progress_is_inert() {
        let mut p = Progress::new("p", true);
        p.enumerating("Files", Some(3));
        p.item("Files/a", true, 10, false);
        p.error("Files/b", false, "boom");
        p.finish();
    }
}
