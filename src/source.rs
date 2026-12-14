//! Backup sources: plain folders and the personal iCloud Drive folder
//! (`~/Library/Mobile Documents/com~apple~CloudDocs`).
//!
//! iCloud items are always materialized (downloaded) before copying —
//! by the engine, via [`materialize`], so progress stays visible during
//! long downloads: `NSFileManager` triggers on both candidate paths,
//! a checked `brctl download` retry on the parent folder, and a
//! fail-fast stall limit (60 s without any change) instead of waiting
//! out the full per-file timeout. Failures become error records in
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
    /// Whether the item had to be downloaded from iCloud.
    pub downloaded: bool,
    /// Whether the engine must materialize this item before copying
    /// (iCloud Drive items). Materialization is engine-driven so the
    /// progress reporter can show the in-flight download.
    pub materialize: bool,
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
    /// Best-effort kickoff of bulk work before enumeration (iCloud
    /// Drive: recursive download request so the daemon fetches in
    /// parallel while the engine copies). Failures are not fatal here:
    /// per-item materialization surfaces real errors.
    fn kickoff_downloads(&self) {}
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

/// Like `rel_string`, but returns `None` when any path component is
/// not valid UTF-8: such names cannot round-trip through the
/// manifest's string paths unambiguously (distinct byte sequences
/// would collapse to the same replacement-character path), so the
/// caller records an error instead of backing up a renamed file.
fn rel_string_checked(root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(root).unwrap_or(path);
    let mut s = String::new();
    for c in rel.components() {
        if !s.is_empty() {
            s.push('/');
        }
        s.push_str(c.as_os_str().to_str()?);
    }
    Some(s)
}

fn metadata_of(path: &Path) -> (u64, Option<SystemTime>) {
    match std::fs::metadata(path) {
        Ok(m) => (m.len(), m.modified().ok()),
        Err(_) => (0, None),
    }
}

/// Cached directory scan: `(files, enumeration errors)`.
type ScanResult = (Vec<PathBuf>, Vec<String>);

/// Collects regular files under `root`, sorted by path. Symlinks to
/// files are followed; broken symlinks and unreadable entries are
/// reported through the returned error list by the caller. Unless
/// `include_hidden`, dotfiles and dot-directories are pruned during
/// the walk (their subtrees are never descended into).
fn collect_files(root: &Path, include_hidden: bool) -> (Vec<PathBuf>, Vec<String>) {
    let mut files = Vec::new();
    let mut errors = Vec::new();
    let walker = walkdir::WalkDir::new(root).follow_links(false).into_iter();
    let filtered = walker.filter_entry(move |entry| {
        if include_hidden || entry.depth() == 0 {
            return true;
        }
        !entry.file_name().to_string_lossy().starts_with('.')
    });
    for entry in filtered {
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
    /// Whether dotfiles/dot-directories are included.
    pub include_hidden: bool,
    scan: std::sync::OnceLock<ScanResult>,
}

impl FolderProvider {
    fn scan(&self) -> &ScanResult {
        self.scan.get_or_init(|| collect_files(&self.root, self.include_hidden))
    }

    /// Creates a provider for `root` under destination folder `id`.
    pub fn new(id: String, root: PathBuf, include_hidden: bool) -> Self {
        FolderProvider { id, root, include_hidden, scan: std::sync::OnceLock::new() }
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
            let Some(rel_tail) = rel_string_checked(&self.root, &p) else {
                return SourceItem::Error {
                    label: self.id.clone(),
                    rel: format!("{}/{}", self.id, rel_string(&self.root, &p)),
                    message: format!(
                        "filename is not valid UTF-8 and cannot be backed up unambiguously: {}",
                        p.display()
                    ),
                };
            };
            let rel = format!("{}/{}", self.id, rel_tail);
            let (size, mtime) = metadata_of(&p);
            SourceItem::File(SourceFile {
                source_label: self.id.clone(),
                rel,
                local_path: p,
                size,
                mtime,
                downloaded: false,
                materialize: false,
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
    /// Whether dotfiles/dot-directories are included.
    pub include_hidden: bool,
    /// Suppress stderr warnings (e.g. kickoff failures).
    pub quiet: bool,
    scan: std::sync::OnceLock<ScanResult>,
}

impl ICloudDriveProvider {
    /// Provider rooted at the standard personal iCloud Drive location.
    pub fn new(home: &Path, timeout_secs: u64, include_hidden: bool, quiet: bool) -> Self {
        ICloudDriveProvider {
            root: home.join("Library/Mobile Documents/com~apple~CloudDocs"),
            timeout: Duration::from_secs(timeout_secs.max(1)),
            include_hidden,
            quiet,
            scan: std::sync::OnceLock::new(),
        }
    }

    fn scan(&self) -> &ScanResult {
        self.scan.get_or_init(|| collect_files(&self.root, self.include_hidden))
    }
}

/// Returns true when `path` is an iCloud placeholder (`name.ext.icloud`).
fn is_placeholder(path: &Path) -> bool {
    path.extension().map(|e| e == "icloud").unwrap_or(false)
}

/// Returns the placeholder path (`name.ext.icloud`) for a real path.
fn placeholder_path_for(real: &Path) -> PathBuf {
    let name = real.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    real.with_file_name(format!("{name}.icloud"))
}

/// Splits an item path into `(real_path, placeholder_path)`, whichever
/// form the input takes.
fn split_real_placeholder(path: &Path) -> (PathBuf, PathBuf) {
    if is_placeholder(path) {
        (placeholder_real_path(path), path.to_path_buf())
    } else {
        (path.to_path_buf(), placeholder_path_for(path))
    }
}

/// Returns the real path for a placeholder path.
fn placeholder_real_path(path: &Path) -> PathBuf {
    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let real = name.strip_suffix(".icloud").unwrap_or(&name);
    path.with_file_name(real)
}

/// Options for [`materialize`].
#[derive(Debug, Clone)]
pub struct MaterializeOpts {
    /// Hard per-file timeout.
    pub timeout: Duration,
    /// Fail (after one `brctl` retry) when nothing changes for this long.
    pub stall_limit: Duration,
}

impl Default for MaterializeOpts {
    fn default() -> Self {
        MaterializeOpts {
            timeout: Duration::from_secs(300),
            stall_limit: Duration::from_secs(60),
        }
    }
}

/// Runs `/usr/bin/brctl download <path>` and checks exit status/stderr.
pub fn brctl_download(path: &Path) -> Result<()> {
    let output = std::process::Command::new("/usr/bin/brctl")
        .arg("download")
        .arg(path)
        .output()
        .with_context(|| format!("cannot run /usr/bin/brctl download {}", path.display()))?;
    if !output.status.success() {
        anyhow::bail!(
            "brctl download {} failed ({}): {}",
            path.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

/// Progress callback invoked while an iCloud download is in flight:
/// `(real_path, materialized_bytes_so_far, expected_total_size)`.
type ProgressCb<'a> = dyn FnMut(&Path, u64, Option<u64>) + 'a;

/// Materializes one iCloud item: triggers the download (NSFileManager on
/// both the real and placeholder paths), polls with progress callbacks,
/// and fails fast when nothing changes for `stall_limit` (one checked
/// `brctl` retry on the parent folder in between) instead of waiting
/// out the full hard timeout. Returns `(real_path, was_downloaded)`.
pub fn materialize<'a>(
    path: &Path,
    timeout: Duration,
    on_progress: Option<&'a mut ProgressCb<'a>>,
) -> Result<(PathBuf, bool)> {
    let opts = MaterializeOpts { timeout, stall_limit: Duration::from_secs(60) };
    materialize_with(path, &opts, on_progress)
}

fn materialize_with<'a>(
    path: &Path,
    opts: &MaterializeOpts,
    mut on_progress: Option<&'a mut ProgressCb<'a>>,
) -> Result<(PathBuf, bool)> {
    let (real, placeholder) = split_real_placeholder(path);
    let status0 = crate::macos::downloading_status(&real);
    if !placeholder.exists()
        && real.is_file()
        && (status0.as_deref() != Some("notDownloaded") || !crate::macos::is_ubiquitous(&real))
    {
        return Ok((real, false));
    }

    // Trigger phase: ask Foundation on both candidate paths and keep
    // every error — silent failure here used to mean a blind wait.
    let mut trigger_errors: Vec<String> = Vec::new();
    let mut tried: Vec<PathBuf> = Vec::new();
    for cand in [real.clone(), placeholder.clone()] {
        if tried.contains(&cand) {
            continue;
        }
        tried.push(cand.clone());
        if let Err(e) = crate::macos::start_download(&cand) {
            trigger_errors.push(format!("{}: {e:#}", cand.display()));
        }
    }

    let start = std::time::Instant::now();
    let mut last_change = std::time::Instant::now();
    let mut last_sig: Option<(bool, Option<u64>, Option<String>)> = None;
    let mut brctl_attempted = false;
    // Best-known expected total size: Foundation may report the logical
    // size before/without materialization; keep the maximum seen, but
    // ignore values that are merely the placeholder's own small size.
    let placeholder_len = std::fs::metadata(&placeholder).map(|m| m.len()).unwrap_or(0);
    let mut expected: Option<u64> = None;
    loop {
        let ph_exists = placeholder.exists();
        let real_size = std::fs::metadata(&real).ok().filter(|m| m.is_file()).map(|m| m.len());
        let status = crate::macos::downloading_status(&real);
        if let Some(cand) = crate::macos::expected_file_size(&real)
            .or_else(|| crate::macos::expected_file_size(&placeholder))
        {
            if cand > placeholder_len {
                expected = Some(expected.map_or(cand, |e| e.max(cand)));
            }
        }
        let sig = (ph_exists, real_size, status.clone());
        if last_sig.as_ref() != Some(&sig) {
            last_sig = Some(sig);
            last_change = std::time::Instant::now();
        }
        if let Some(cb) = on_progress.as_deref_mut() {
            cb(&real, real_size.unwrap_or(0), expected);
        }
        let ready = match status.as_deref() {
            Some("downloaded") => !ph_exists && real.is_file(),
            Some(_) => false,
            // No status available: the placeholder disappearing (the
            // file provider materializes atomically) means completion.
            None => !ph_exists && real.is_file(),
        };
        if ready {
            return Ok((real, true));
        }
        if start.elapsed() > opts.timeout {
            anyhow::bail!(
                "iCloud download timed out after {}s for {} (errors: [{}])",
                opts.timeout.as_secs(),
                real.display(),
                trigger_errors.join("; ")
            );
        }
        if last_change.elapsed() > opts.stall_limit {
            if !brctl_attempted {
                brctl_attempted = true;
                let parent = real.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| PathBuf::from("."));
                match brctl_download(&parent) {
                    Ok(()) => {
                        last_change = std::time::Instant::now();
                    }
                    Err(e) => {
                        anyhow::bail!(
                            "iCloud download failed for {}: no progress for {}s; \
                             NSFileManager errors: [{}]; brctl fallback failed: {e:#}",
                            real.display(),
                            opts.stall_limit.as_secs(),
                            trigger_errors.join("; ")
                        );
                    }
                }
            } else {
                anyhow::bail!(
                    "iCloud download stalled for {}s (total {}s) for {}: \
                     placeholder_present={ph_exists} status={status:?} errors: [{}]",
                    opts.stall_limit.as_secs(),
                    start.elapsed().as_secs(),
                    real.display(),
                    trigger_errors.join("; ")
                );
            }
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

impl SourceProvider for ICloudDriveProvider {
    fn label(&self) -> &str {
        "Files"
    }

    fn count_hint(&self) -> Option<usize> {
        Some(self.scan().0.len())
    }

    fn kickoff_downloads(&self) {
        // Ask the file-provider daemon to fetch the whole tree in
        // parallel; per-item materialization in the engine still
        // verifies each file before it is copied.
        if let Err(e) = crate::macos::start_download(&self.root) {
            match brctl_download(&self.root) {
                Ok(()) => {}
                Err(e2) => {
                    if !self.quiet {
                        eprintln!(
                            "[Files] warning: could not request iCloud downloads for {}: \
                             NSFileManager: {e:#}; brctl: {e2:#}",
                            self.root.display()
                        );
                    }
                }
            }
        }
    }

    fn items(&self) -> Box<dyn Iterator<Item = SourceItem> + '_> {
        let root = self.root.clone();
        let (files_owned, errors_owned) = self.scan();
        let files = files_owned.clone();
        let error_items = errors_owned.clone().into_iter().map(|message| SourceItem::Error {
            label: "Files".to_string(),
            rel: "Files".to_string(),
            message,
        });
        let file_items = files.into_iter().map(move |p| {
            // The destination name always derives from the real path,
            // even while only the placeholder exists. Materialization
            // itself is engine-driven so progress stays visible and
            // stalls fail fast instead of waiting out the timeout.
            let real = if is_placeholder(&p) {
                placeholder_real_path(&p)
            } else {
                p.clone()
            };
            let Some(rel_tail) = rel_string_checked(&root, &real) else {
                return SourceItem::Error {
                    label: "Files".to_string(),
                    rel: format!("Files/{}", rel_string(&root, &real)),
                    message: format!(
                        "filename is not valid UTF-8 and cannot be backed up unambiguously: {}",
                        real.display()
                    ),
                };
            };
            let rel = format!("Files/{}", rel_tail);
            let (mut size, mut mtime) = metadata_of(&real);
            if !real.is_file() {
                // Not materialized: placeholder metadata (size + mtime)
                // lets the engine skip unchanged files without
                // downloading them first.
                if let Some((sz, mt)) = crate::macos::ubiquitous_metadata(&p) {
                    if sz > 0 {
                        size = sz;
                    }
                    if mtime.is_none() {
                        mtime = mt;
                    }
                }
            }
            SourceItem::File(SourceFile {
                source_label: "Files".to_string(),
                rel,
                local_path: p,
                size,
                mtime,
                downloaded: false,
                materialize: true,
                temp_path: None,
            })
        });
        Box::new(error_items.chain(file_items))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tempdir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ripcord-src-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    #[test]
    fn rel_string_checked_rejects_non_utf8_components() {
        use std::os::unix::ffi::OsStrExt as _;
        let root = PathBuf::from("/root");
        let bad = root.join(std::ffi::OsStr::from_bytes(&[0xff, b'.', b't']));
        assert!(rel_string_checked(&root, &bad).is_none());
        let good = root.join("a/b.txt");
        assert_eq!(rel_string_checked(&root, &good).as_deref(), Some("a/b.txt"));
    }

    // APFS refuses non-UTF-8 names entirely, so this integration
    // case can only run on Linux filesystems that allow them.
    #[cfg(target_os = "linux")]
    #[test]
    fn folder_provider_rejects_non_utf8_names_as_errors() {
        use std::os::unix::ffi::OsStrExt as _;
        let dir = tempdir("nonutf8");
        std::fs::write(dir.join("ok.txt"), "ok").unwrap();
        let bad_name = std::ffi::OsStr::from_bytes(&[0xff, b'.', b't', b'x', b't']);
        std::fs::write(dir.join(bad_name), "bad").unwrap();
        let provider = FolderProvider::new("docs".to_string(), dir.clone(), false);
        let items: Vec<SourceItem> = provider.items().collect();
        let mut files = 0;
        let mut errors = 0;
        for item in &items {
            match item {
                SourceItem::File(f) => {
                    files += 1;
                    assert_eq!(f.rel, "docs/ok.txt");
                }
                SourceItem::Error { message, .. } => {
                    errors += 1;
                    assert!(message.contains("not valid UTF-8"), "{message}");
                }
            }
        }
        assert_eq!(files, 1);
        assert_eq!(errors, 1);
    }

    #[test]
    fn materialize_fast_path_for_present_file() {
        let dir = tempdir("present");
        let real = dir.join("real.txt");
        std::fs::write(&real, b"already here").unwrap();
        let opts = MaterializeOpts {
            timeout: Duration::from_secs(5),
            stall_limit: Duration::from_millis(200),
        };
        let (path, downloaded) = materialize_with(&real, &opts, None).unwrap();
        assert_eq!(path, real);
        assert!(!downloaded);
    }

    #[test]
    fn materialize_missing_file_fails_fast_instead_of_timing_out() {
        let dir = tempdir("missing");
        // Only the placeholder exists; the real file never appears.
        std::fs::write(dir.join("ghost.txt.icloud"), b"placeholder").unwrap();
        let opts = MaterializeOpts {
            timeout: Duration::from_secs(30),
            stall_limit: Duration::from_millis(250),
        };
        let start = std::time::Instant::now();
        let result = materialize_with(&dir.join("ghost.txt.icloud"), &opts, None);
        let elapsed = start.elapsed();
        let err = result.expect_err("missing file must fail");
        let msg = format!("{err:#}");
        assert!(
            elapsed < Duration::from_secs(10),
            "stall detection must fail fast, took {elapsed:?}: {msg}"
        );
        assert!(
            msg.contains("stalled") || msg.contains("brctl") || msg.contains("no progress"),
            "error should explain the stall/fallback: {msg}"
        );
    }
}
