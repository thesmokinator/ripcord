//! Backup sources: plain folders and the personal iCloud Drive folder
//! (`~/Library/Mobile Documents/com~apple~CloudDocs`).
//!
//! iCloud items are always materialized (downloaded) before copying:
//! placeholder files (`name.ext.icloud`) and evicted items trigger a
//! download via `NSFileManager` (falling back to `brctl download`), with
//! polling until the real file appears. Failures become error records in
//! the run manifest instead of aborting the run.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// One file to back up, materialized and ready to read.
pub struct SourceFile {
    /// Source label (`Files` for iCloud Drive, folder source id otherwise).
    pub source_label: String,
    /// Destination-relative path with `/` separators.
    pub rel: String,
    /// Local readable path (for iCloud items: after materialization).
    pub local_path: PathBuf,
    /// File size in bytes.
    pub size: u64,
    /// Source modification time, when available.
    pub mtime: Option<SystemTime>,
    /// Whether the file had to be downloaded from iCloud.
    pub downloaded: bool,
    /// Temporary exported file to delete on drop (Photos provider).
    pub temp_path: Option<PathBuf>,
}

impl Drop for SourceFile {
    fn drop(&mut self) {
        if let Some(p) = &self.temp_path {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// One enumerated source item: a file or an enumeration/materialization
/// error (recorded in the manifest, run continues).
pub enum SourceItem {
    /// A ready-to-copy file.
    File(SourceFile),
    /// An item that could not be read/downloaded.
    Error {
        /// Source label.
        label: String,
        /// Destination-relative path.
        rel: String,
        /// Human-readable error.
        message: String,
    },
}

/// A source of backup items.
pub trait SourceProvider {
    /// Human-readable source label stored in manifests.
    fn label(&self) -> &str;
    /// Enumerates items (materializing iCloud/Photos content lazily).
    fn items(&self) -> Box<dyn Iterator<Item = SourceItem> + '_>;
    /// Number of items to expect, when cheaply known upfront (used for
    /// progress display). `None` means unknown/indeterminate.
    fn count_hint(&self) -> Option<usize> {
        None
    }
}

fn rel_string(root: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    let mut s = String::new();
    for c in rel.components() {
        if !s.is_empty() {
            s.push('/');
        }
        s.push_str(&c.as_os_str().to_string_lossy());
    }
    s
}

fn metadata_of(path: &Path) -> (u64, Option<SystemTime>) {
    match std::fs::metadata(path) {
        Ok(m) => (m.len(), m.modified().ok()),
        Err(_) => (0, None),
    }
}

/// Collects regular files under `root`, sorted by path. Symlinks to
/// files are followed; broken symlinks and unreadable entries are
/// reported through the returned error list by the caller.
fn collect_files(root: &Path) -> (Vec<PathBuf>, Vec<String>) {
    let mut files = Vec::new();
    let mut errors = Vec::new();
    for entry in walkdir::WalkDir::new(root).follow_links(false) {
        match entry {
            Ok(e) => {
                if e.file_type().is_file() {
                    files.push(e.into_path());
                } else if e.file_type().is_symlink() {
                    let p = e.into_path();
                    if p.is_file() {
                        files.push(p);
                    } else {
                        errors.push(format!("broken symlink: {}", p.display()));
                    }
                }
            }
            Err(err) => errors.push(format!("cannot read: {err}")),
        }
    }
    files.sort();
    (files, errors)
}

/// A plain folder source.
pub struct FolderProvider {
    /// Source id; used as the destination top-level folder and label.
    pub id: String,
    /// Folder to back up.
    pub root: PathBuf,
    scan: std::sync::OnceLock<(Vec<PathBuf>, Vec<String>)>,
}

impl FolderProvider {
    fn scan(&self) -> &(Vec<PathBuf>, Vec<String>) {
        self.scan.get_or_init(|| collect_files(&self.root))
    }

    /// Creates a provider for `root` under destination folder `id`.
    pub fn new(id: String, root: PathBuf) -> Self {
        FolderProvider { id, root, scan: std::sync::OnceLock::new() }
    }
}

impl SourceProvider for FolderProvider {
    fn label(&self) -> &str {
        &self.id
    }

    fn count_hint(&self) -> Option<usize> {
        Some(self.scan().0.len())
    }

    fn items(&self) -> Box<dyn Iterator<Item = SourceItem> + '_> {
        let (files, errors) = self.scan();
        let files = files.clone();
        let error_items = errors.clone().into_iter().map(|message| SourceItem::Error {
            label: self.id.clone(),
            rel: self.id.clone(),
            message,
        });
        let file_items = files.into_iter().map(move |p| {
            let rel = format!("{}/{}", self.id, rel_string(&self.root, &p));
            let (size, mtime) = metadata_of(&p);
            SourceItem::File(SourceFile {
                source_label: self.id.clone(),
                rel,
                local_path: p,
                size,
                mtime,
                downloaded: false,
                temp_path: None,
            })
        });
        Box::new(error_items.chain(file_items))
    }
}

/// The personal iCloud Drive folder.
pub struct ICloudDriveProvider {
    /// `com~apple~CloudDocs` root.
    pub root: PathBuf,
    /// Per-file download timeout.
    pub timeout: Duration,
    scan: std::sync::OnceLock<(Vec<PathBuf>, Vec<String>)>,
}

impl ICloudDriveProvider {
    /// Provider rooted at the standard personal iCloud Drive location.
    pub fn new(home: &Path, timeout_secs: u64) -> Self {
        ICloudDriveProvider {
            root: home.join("Library/Mobile Documents/com~apple~CloudDocs"),
            timeout: Duration::from_secs(timeout_secs.max(1)),
            scan: std::sync::OnceLock::new(),
        }
    }

    /// Provider rooted at an explicit folder (tests / nonstandard setups).
    pub fn with_root(root: PathBuf, timeout_secs: u64) -> Self {
        ICloudDriveProvider {
            root,
            timeout: Duration::from_secs(timeout_secs.max(1)),
            scan: std::sync::OnceLock::new(),
        }
    }

    fn scan(&self) -> &(Vec<PathBuf>, Vec<String>) {
        self.scan.get_or_init(|| collect_files(&self.root))
    }
}

/// Returns true when `path` is an iCloud placeholder (`name.ext.icloud`).
fn is_placeholder(path: &Path) -> bool {
    path.extension().map(|e| e == "icloud").unwrap_or(false)
}

/// Returns the real path for a placeholder path.
fn placeholder_real_path(path: &Path) -> PathBuf {
    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let real = name.strip_suffix(".icloud").unwrap_or(&name);
    path.with_file_name(real)
}

/// Waits until `path` is fully materialized or `timeout` elapses.
fn wait_until_downloaded(path: &Path, placeholder: &Path, timeout: Duration) -> Result<()> {
    let start = std::time::Instant::now();
    let mut last_size: Option<u64> = None;
    let mut stable_checks = 0u32;
    loop {
        let placeholder_gone = !placeholder.exists();
        let real_exists = path.exists() && path.is_file();
        // When Foundation can report status, trust it over heuristics.
        let status = crate::macos::downloading_status(path);
        let ready = match &status {
            Some(s) if s == "downloaded" => placeholder_gone && real_exists,
            Some(_) => false,
            None => {
                if placeholder_gone && real_exists {
                    let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
                    if Some(size) == last_size {
                        stable_checks += 1;
                    } else {
                        stable_checks = 0;
                        last_size = Some(size);
                    }
                    stable_checks >= 2 && size > 0 || stable_checks >= 4
                } else {
                    false
                }
            }
        };
        if ready {
            return Ok(());
        }
        if start.elapsed() > timeout {
            anyhow::bail!(
                "timed out after {}s waiting for iCloud download of {}",
                timeout.as_secs(),
                path.display()
            );
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

/// Materializes one iCloud item. Returns `(real_path, was_downloaded)`.
fn materialize(path: &Path, timeout: Duration) -> Result<(PathBuf, bool)> {
    let (real, placeholder) = if is_placeholder(path) {
        (placeholder_real_path(path), path.to_path_buf())
    } else {
        (path.to_path_buf(), placeholder_real_path(path))
    };
    let status = crate::macos::downloading_status(&real);
    let needs_download = placeholder.exists() || matches!(status.as_deref(), Some("notDownloaded") | Some("downloading"));
    if !needs_download {
        // Not a placeholder and (per Foundation, when available) already
        // downloaded. Files newly created locally may report no status;
        // treat them as present.
        if real.exists() {
            return Ok((real, false));
        }
    }
    // Trigger the download: NSFileManager first, brctl as fallback.
    if let Err(e) = crate::macos::start_download(&real) {
        let _ = std::process::Command::new("/usr/bin/brctl")
            .arg("download")
            .arg(&real)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .with_context(|| format!("brctl download fallback failed after: {e}"))?;
    }
    wait_until_downloaded(&real, &placeholder, timeout)
        .with_context(|| format!("iCloud download failed for {}", real.display()))?;
    Ok((real, true))
}

impl SourceProvider for ICloudDriveProvider {
    fn label(&self) -> &str {
        "Files"
    }

    fn count_hint(&self) -> Option<usize> {
        Some(self.scan().0.len())
    }

    fn items(&self) -> Box<dyn Iterator<Item = SourceItem> + '_> {
        let root = self.root.clone();
        let timeout = self.timeout;
        let (files_owned, errors_owned) = self.scan();
        let files = files_owned.clone();
        let error_items = errors_owned.clone().into_iter().map(|message| SourceItem::Error {
            label: "Files".to_string(),
            rel: "Files".to_string(),
            message,
        });
        let file_items = files.into_iter().map(move |p| {
            let entry_rel = format!("Files/{}", rel_string(&root, &p));
            match materialize(&p, timeout) {
                Ok((real, downloaded)) => {
                    // Recompute the relative path from the real file so
                    // placeholders map to their true destination name.
                    let rel = format!("Files/{}", rel_string(&root, &real));
                    let (size, mtime) = metadata_of(&real);
                    SourceItem::File(SourceFile {
                        source_label: "Files".to_string(),
                        rel,
                        local_path: real,
                        size,
                        mtime,
                        downloaded,
                        temp_path: None,
                    })
                }
                Err(e) => SourceItem::Error {
                    label: "Files".to_string(),
                    rel: entry_rel,
                    message: format!("{e:#}"),
                },
            }
        });
        Box::new(error_items.chain(file_items))
    }
}

/// `Desktop`/`Documents` redirection check: when iCloud Desktop &
/// Documents is enabled, those folders live inside `com~apple~CloudDocs`
/// and must not be backed up twice. This helper lists the canonical
/// `~/Desktop` and `~/Documents` paths when they are symlinks (or
/// redirections) into the iCloud root, so callers can exclude them from
/// folder sources.
pub fn icloud_redirected_folders(home: &Path) -> Vec<PathBuf> {
    let cloud = home.join("Library/Mobile Documents/com~apple~CloudDocs");
    let mut out = Vec::new();
    for name in ["Desktop", "Documents"] {
        let p = home.join(name);
        if let Ok(target) = std::fs::read_link(&p) {
            let resolved = if target.is_absolute() {
                target
            } else {
                p.parent().unwrap_or(home).join(target)
            };
            if resolved.starts_with(&cloud) {
                out.push(p);
            }
        }
    }
    out
}
