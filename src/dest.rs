//! Destination storage abstraction.
//!
//! A `Store` hides whether the destination is a mounted folder (local
//! disk, NAS, SMB/NFS share) or an S3 bucket. All keys are
//! destination-relative paths using `/` separators. Folder stores refuse
//! any key that would escape the destination root.

use anyhow::{bail, Context, Result};
use std::fs::File;
use std::io::Write;
use std::path::{Component, Path, PathBuf};

/// A destination object store.
pub trait Store {
    /// Returns the size of an object, or `None` if absent.
    fn head_size(&self, rel: &str) -> Result<Option<u64>>;
    /// Uploads/copies a local file to `rel`, optionally preserving mtime
    /// (folder destinations only).
    fn put_file(&self, rel: &str, local: &Path, mtime: Option<std::time::SystemTime>) -> Result<()>;
    /// Stores in-memory bytes at `rel`.
    fn put_bytes(&self, rel: &str, bytes: &[u8]) -> Result<()>;
    /// Fetches an object fully into memory (state/manifest sized).
    fn get_bytes(&self, rel: &str) -> Result<Option<Vec<u8>>>;
    /// Downloads an object to a local file (streaming).
    fn download_to(&self, rel: &str, dest: &Path) -> Result<()>;
    /// Deletes an object (missing objects are not an error).
    fn delete(&self, rel: &str) -> Result<()>;
    /// Copies an object within the destination. Folder stores prefer a
    /// hard link and fall back to a copy.
    fn copy(&self, src_rel: &str, dst_rel: &str) -> Result<()>;
    /// Lists destination-relative file keys under a prefix.
    fn list(&self, rel_prefix: &str) -> Result<Vec<String>>;
    /// Returns the subset of `keys` that exists at the destination.
    /// Default: sequential `head_size`. Object stores override with a
    /// parallel pool — existence checks are read-only and latency-bound,
    /// so this hides round-trip time without changing semantics.
    /// `counter`, when given, is incremented once per checked key
    /// (found or not) for live progress display.
    fn head_many(
        &self,
        keys: &[String],
        _workers: usize,
        counter: Option<&std::sync::atomic::AtomicUsize>,
    ) -> std::collections::HashSet<String> {
        keys.iter()
            .filter(|k| {
                let exists = self.head_size(k).ok().flatten().is_some();
                if let Some(c) = counter {
                    c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                exists
            })
            .cloned()
            .collect()
    }
    /// Whether this store is a mounted folder (hard-link capable).
    fn is_folder(&self) -> bool {
        false
    }
}

/// Joins `rel` onto `root`, rejecting absolute paths and `..` escapes.
pub fn safe_join(root: &Path, rel: &str) -> Result<PathBuf> {
    let mut out = root.to_path_buf();
    for part in rel.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            bail!("refusing destination path with '..': {rel}");
        }
        out.push(part);
    }
    Ok(out)
}

/// Validates that a path has no `..` components (used before joining).
pub fn ensure_safe_rel(rel: &str) -> Result<()> {
    if rel.starts_with('/') {
        bail!("refusing absolute destination path: {rel}");
    }
    for part in rel.split('/') {
        if part == ".." {
            bail!("refusing destination path with '..': {rel}");
        }
    }
    Ok(())
}

/// A folder destination on a mounted filesystem.
#[derive(Debug, Clone)]
pub struct FolderStore {
    /// Destination root folder.
    pub root: PathBuf,
}

impl FolderStore {
    /// Creates a folder store, creating the root if needed.
    pub fn new(root: PathBuf) -> Result<Self> {
        std::fs::create_dir_all(&root)
            .with_context(|| format!("cannot create destination {}", root.display()))?;
        Ok(FolderStore { root })
    }

    fn path(&self, rel: &str) -> Result<PathBuf> {
        ensure_safe_rel(rel)?;
        safe_join(&self.root, rel)
    }
}

impl Store for FolderStore {
    fn head_size(&self, rel: &str) -> Result<Option<u64>> {
        let p = self.path(rel)?;
        match std::fs::metadata(&p) {
            Ok(m) if m.is_file() => Ok(Some(m.len())),
            _ => Ok(None),
        }
    }

    fn put_file(&self, rel: &str, local: &Path, mtime: Option<std::time::SystemTime>) -> Result<()> {
        let dest = self.path(rel)?;
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // Write to a sibling temp file, then rename: atomic on the same
        // filesystem and safe against interruption mid-copy.
        let tmp = dest.with_extension(format!("ripcord-tmp-{}", std::process::id()));
        std::fs::copy(local, &tmp)
            .with_context(|| format!("cannot copy {} -> {}", local.display(), dest.display()))?;
        if let Some(t) = mtime {
            let ft = filetime::FileTime::from_system_time(t);
            let _ = filetime::set_file_times(&tmp, ft, ft);
        }
        std::fs::rename(&tmp, &dest)
            .with_context(|| format!("cannot finalize {}", dest.display()))?;
        Ok(())
    }

    fn put_bytes(&self, rel: &str, bytes: &[u8]) -> Result<()> {
        let dest = self.path(rel)?;
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = dest.with_extension(format!("ripcord-tmp-{}", std::process::id()));
        {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(bytes)?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, &dest)?;
        Ok(())
    }

    fn get_bytes(&self, rel: &str) -> Result<Option<Vec<u8>>> {
        let p = self.path(rel)?;
        if p.is_file() {
            Ok(Some(std::fs::read(&p)?))
        } else {
            Ok(None)
        }
    }

    fn download_to(&self, rel: &str, dest: &Path) -> Result<()> {
        let src = self.path(rel)?;
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(&src, dest)
            .with_context(|| format!("cannot copy {} -> {}", src.display(), dest.display()))?;
        Ok(())
    }

    fn delete(&self, rel: &str) -> Result<()> {
        let p = self.path(rel)?;
        if p.exists() {
            std::fs::remove_file(&p)?;
        }
        Ok(())
    }

    fn copy(&self, src_rel: &str, dst_rel: &str) -> Result<()> {
        let src = self.path(src_rel)?;
        let dst = self.path(dst_rel)?;
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if dst.exists() {
            return Ok(());
        }
        match std::fs::hard_link(&src, &dst) {
            Ok(()) => Ok(()),
            Err(_) => {
                std::fs::copy(&src, &dst)
                    .with_context(|| format!("cannot copy {} -> {}", src.display(), dst.display()))?;
                Ok(())
            }
        }
    }

    fn is_folder(&self) -> bool {
        true
    }

    fn list(&self, rel_prefix: &str) -> Result<Vec<String>> {
        let base = self.path(rel_prefix)?;
        let mut out = Vec::new();
        if !base.exists() {
            return Ok(out);
        }
        let files: Vec<PathBuf> = if base.is_file() {
            vec![base.clone()]
        } else {
            walkdir::WalkDir::new(&base)
                .follow_links(false)
                .into_iter()
                .filter_map(|e| e.ok())
                .filter(|e| e.file_type().is_file())
                .map(|e| e.into_path())
                .collect()
        };
        for f in files {
            if let Ok(rel) = f.strip_prefix(&self.root) {
                let mut s = String::new();
                for c in rel.components() {
                    if let Component::Normal(part) = c {
                        if !s.is_empty() {
                            s.push('/');
                        }
                        s.push_str(&part.to_string_lossy());
                    }
                }
                out.push(s);
            }
        }
        out.sort();
        Ok(out)
    }
}

/// An S3 destination.
pub struct S3Store {
    /// Underlying client.
    pub client: crate::s3::S3Client,
}

impl Store for S3Store {
    fn head_size(&self, rel: &str) -> Result<Option<u64>> {
        self.client.head_size(rel)
    }
    fn put_file(&self, rel: &str, local: &Path, _mtime: Option<std::time::SystemTime>) -> Result<()> {
        self.client.put_file(rel, local)
    }
    fn put_bytes(&self, rel: &str, bytes: &[u8]) -> Result<()> {
        self.client.put_bytes(rel, bytes)
    }
    fn get_bytes(&self, rel: &str) -> Result<Option<Vec<u8>>> {
        self.client.get_bytes(rel)
    }
    fn download_to(&self, rel: &str, dest: &Path) -> Result<()> {
        self.client.get_to_file(rel, dest)
    }
    fn delete(&self, rel: &str) -> Result<()> {
        self.client.delete(rel)
    }
    fn copy(&self, src_rel: &str, dst_rel: &str) -> Result<()> {
        self.client.copy(src_rel, dst_rel)
    }
    fn list(&self, rel_prefix: &str) -> Result<Vec<String>> {
        self.client.list_keys(rel_prefix)
    }

    fn head_many(
        &self,
        keys: &[String],
        workers: usize,
        counter: Option<&std::sync::atomic::AtomicUsize>,
    ) -> std::collections::HashSet<String> {
        let tick = |counter: Option<&std::sync::atomic::AtomicUsize>| {
            if let Some(c) = counter {
                c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        };
        let workers = workers.clamp(1, 64).max(1);
        if keys.len() <= 1 || workers == 1 {
            return keys
                .iter()
                .filter(|k| {
                    let exists = self.client.head_size(k).ok().flatten().is_some();
                    tick(counter);
                    exists
                })
                .cloned()
                .collect();
        }
        let chunk = keys.len().div_ceil(workers);
        std::thread::scope(|scope| {
            let (tx, rx) = std::sync::mpsc::channel::<String>();
            for part in keys.chunks(chunk) {
                let tx = tx.clone();
                let client = &self.client;
                scope.spawn(move || {
                    for key in part {
                        if client.head_size(key).ok().flatten().is_some() {
                            let _ = tx.send(key.clone());
                        }
                        tick(counter);
                    }
                });
            }
            drop(tx);
            rx.into_iter().collect()
        })
    }
}

/// An advisory file lock guarding one plan destination during a run.
pub struct PlanLock {
    _file: File,
}

impl PlanLock {
    /// Tries to acquire the lock at `lock_path` without blocking.
    pub fn try_acquire(lock_path: &Path) -> Result<Self> {
        if let Some(parent) = lock_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(lock_path)
            .with_context(|| format!("cannot open lock file {}", lock_path.display()))?;
        use fs2::FileExt;
        file.try_lock_exclusive()
            .with_context(|| format!("another ripcord run holds {}", lock_path.display()))?;
        Ok(PlanLock { _file: file })
    }
}
