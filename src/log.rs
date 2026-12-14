//! Operational logging to a local JSONL file.
//!
//! The log is a diagnostic aid (especially for diagnosing intermittent
//! upload failures such as broken pipes): one JSON object per line with
//! timestamp, level, event name, and structured fields. It must never
//! contain credentials: callers only pass operational metadata
//! (operation, key, attempt, timings, error messages). For encrypted
//! plans callers log HMAC object names instead of plaintext paths.
//! The log directory and file are created owner-only (0700/0600) on
//! Unix because they can contain personal file paths.
//!
//! - Location: `~/Library/Logs/ripcord/ripcord.log` on macOS
//!   (XDG state dir elsewhere), overridable via `RIPCORD_LOG_DIR` or
//!   `[settings] log_dir`.
//! - Rotation: 10 MiB per file, keeps `.1` and `.2` backups.
//! - `info`/`warn`/`error` always write once initialized (the binary
//!   initializes in `main`); `debug` additionally requires
//!   `RIPCORD_S3_DEBUG=1` and carries per-attempt S3 detail.
//! - All operations are best-effort: logging failures are ignored and
//!   logging never initialized from library tests is a no-op.

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const MAX_BYTES: u64 = 10 * 1024 * 1024;

/// Open log file state.
struct LogState {
    file: Option<File>,
    path: PathBuf,
    size: u64,
    max_bytes: u64,
}

static LOGGER: Mutex<Option<LogState>> = Mutex::new(None);

/// Resolves the log directory: explicit argument, then
/// `RIPCORD_LOG_DIR`, then the platform default.
fn resolve_dir(explicit: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit {
        if !p.as_os_str().is_empty() {
            return p.to_path_buf();
        }
    }
    if let Ok(v) = std::env::var("RIPCORD_LOG_DIR") {
        if !v.trim().is_empty() {
            return PathBuf::from(v);
        }
    }
    default_log_dir()
}

/// Platform default log directory (before the `ripcord` subdir is added
/// by callers via the file name).
fn default_log_dir() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        crate::config::home_dir().join("Library/Logs/ripcord")
    }
    #[cfg(not(target_os = "macos"))]
    {
        if let Ok(x) = std::env::var("XDG_STATE_HOME") {
            if !x.is_empty() {
                return PathBuf::from(x).join("ripcord/logs");
            }
        }
        crate::config::home_dir().join(".local/state/ripcord/logs")
    }
}

/// Opens (creating if needed) the log file owner-only on Unix:
/// logs can contain personal file paths, so they must not be
/// readable by other local users under a permissive umask.
fn open_log_file(path: &Path) -> Option<File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let file = opts.open(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Some(file)
}

fn open_state(path: PathBuf) -> Option<LogState> {
    if let Some(parent) = path.parent() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::create_dir_all(parent).ok()?;
            let _ = std::fs::set_permissions(
                parent,
                std::fs::Permissions::from_mode(0o700),
            );
        }
        #[cfg(not(unix))]
        {
            std::fs::create_dir_all(parent).ok()?;
        }
    }
    let file = open_log_file(&path)?;
    let size = file.metadata().map(|m| m.len()).unwrap_or(0);
    Some(LogState { file: Some(file), path, size, max_bytes: MAX_BYTES })
}

fn backup_path(path: &Path, n: usize) -> PathBuf {
    PathBuf::from(format!("{}.{n}", path.display()))
}

/// Rotates `ripcord.log` -> `.1` -> `.2` (dropping the oldest), then
/// opens a fresh current file.
fn rotate(state: &mut LogState) {
    state.file.take();
    let _ = std::fs::remove_file(backup_path(&state.path, 2));
    let _ = std::fs::rename(backup_path(&state.path, 1), backup_path(&state.path, 2));
    let _ = std::fs::rename(&state.path, backup_path(&state.path, 1));
    match open_log_file(&state.path) {
        Some(f) => {
            state.file = Some(f);
            state.size = 0;
        }
        None => {
            state.size = 0;
        }
    }
}

fn write_line(state: &mut LogState, line: &str) {
    let need = line.len() as u64 + 1;
    if state.size > 0 && state.size + need > state.max_bytes {
        rotate(state);
    }
    if let Some(file) = state.file.as_mut() {
        if file.write_all(line.as_bytes()).is_ok() && file.write_all(b"\n").is_ok() {
            state.size += need;
            let _ = file.flush();
        }
    }
}

/// Initializes (or re-points) the logger. Safe to call multiple times;
/// a call with the already-active directory is a no-op.
pub fn init(explicit_dir: Option<PathBuf>) {
    let dir = resolve_dir(explicit_dir.as_deref());
    let path = dir.join("ripcord.log");
    let mut guard = LOGGER.lock().unwrap();
    if let Some(state) = guard.as_ref() {
        if state.path == path {
            return;
        }
    }
    *guard = open_state(path);
}

/// Whether per-attempt debug logging is enabled
/// (`RIPCORD_S3_DEBUG=1` or `true`).
pub fn debug_enabled() -> bool {
    matches!(
        std::env::var("RIPCORD_S3_DEBUG").as_deref(),
        Ok("1") | Ok("true")
    )
}

fn emit(level: &str, event: &str, fields: serde_json::Value) {
    let mut map = serde_json::Map::new();
    map.insert(
        "ts".to_string(),
        serde_json::Value::String(chrono::Utc::now().to_rfc3339()),
    );
    map.insert("level".to_string(), serde_json::Value::String(level.to_string()));
    map.insert("event".to_string(), serde_json::Value::String(event.to_string()));
    match fields {
        serde_json::Value::Object(other) => {
            for (k, v) in other {
                map.insert(k, v);
            }
        }
        other => {
            map.insert("value".to_string(), other);
        }
    }
    let line = serde_json::Value::Object(map).to_string();
    if let Ok(mut guard) = LOGGER.lock() {
        if let Some(state) = guard.as_mut() {
            write_line(state, &line);
        }
    }
}

/// Logs an informational event.
pub fn info(event: &str, fields: serde_json::Value) {
    emit("info", event, fields);
}

/// Logs a warning event.
pub fn warn(event: &str, fields: serde_json::Value) {
    emit("warn", event, fields);
}

/// Logs an error event.
pub fn error(event: &str, fields: serde_json::Value) {
    emit("error", event, fields);
}

/// Logs a debug event (only when `RIPCORD_S3_DEBUG` enables it).
pub fn debug(event: &str, fields: serde_json::Value) {
    if debug_enabled() {
        emit("debug", event, fields);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tempdir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir()
            .join(format!("ripcord-log-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn write_line_rotates_at_limit() {
        let dir = tempdir("rotate");
        let path = dir.join("ripcord.log");
        std::fs::write(&path, "x".repeat(150)).unwrap();
        let file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        let mut state = LogState {
            file: Some(file),
            path: path.clone(),
            size: 150,
            max_bytes: 200,
        };
        write_line(&mut state, &"y".repeat(80));
        assert!(backup_path(&path, 1).exists(), "rotated backup should exist");
        let current = std::fs::read_to_string(&path).unwrap();
        assert!(current.contains(&"y".repeat(80)), "{current}");
        assert!(!current.contains(&"x".repeat(150)), "old content rotated away");
    }

    #[test]
    fn init_writes_jsonl_and_debug_gate() {
        let dir = tempdir("init");
        init(Some(dir.clone()));
        info("run_start", serde_json::json!({"plan": "p1", "run_id": "r1"}));
        warn("test_warn", serde_json::json!({"detail": "hello"}));
        let text = std::fs::read_to_string(dir.join("ripcord.log")).unwrap();
        assert!(text.contains("\"event\":\"run_start\""), "{text}");
        assert!(text.contains("\"plan\":\"p1\""), "{text}");
        assert!(text.contains("\"level\":\"warn\""), "{text}");
        // Debug off by default: nothing emitted.
        debug("s3_attempt", serde_json::json!({"detail": "hidden"}));
        let text2 = std::fs::read_to_string(dir.join("ripcord.log")).unwrap();
        assert!(!text2.contains("hidden"), "{text2}");
        std::env::set_var("RIPCORD_S3_DEBUG", "1");
        debug("s3_attempt", serde_json::json!({"detail": "shown"}));
        std::env::remove_var("RIPCORD_S3_DEBUG");
        let text3 = std::fs::read_to_string(dir.join("ripcord.log")).unwrap();
        assert!(text3.contains("shown"), "{text3}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let dir_mode = std::fs::metadata(&dir).unwrap().permissions().mode();
            assert_eq!(dir_mode & 0o777, 0o700, "log dir must be owner-only");
            let file_mode = std::fs::metadata(dir.join("ripcord.log"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(file_mode & 0o777, 0o600, "log file must be owner-only");
        }
    }
}
