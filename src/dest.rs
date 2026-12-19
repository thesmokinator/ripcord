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

/// Shareable upload-progress callback: cumulative bytes processed.
/// `Arc` so parallel multipart workers can all report through it.
pub type ProgressHandle = std::sync::Arc<dyn Fn(u64) + Send + Sync>;

/// Verifies a completed download against its expected length (when
/// known): a short read is reported as a truncated download with the
/// received/expected byte counts, instead of surfacing later as a
/// misleading decryption or hashing failure.
pub(crate) fn ensure_complete_download(
    expected: Option<u64>,
    actual: u64,
    what: &str,
) -> Result<()> {
    match expected {
        Some(exp) if exp != actual => {
            bail!("truncated download for {what}: received {actual} of {exp} bytes")
        }
        _ => Ok(()),
    }
}

/// Random u64 for unpredictable temporary names: `/dev/urandom`
/// where available, with a time/pid/counter mix as fallback.
pub(crate) fn random_u64() -> u64 {
        {
        use std::io::Read as _;
        if let Ok(mut f) = File::open("/dev/urandom") {
            let mut buf = [0u8; 8];
            if f.read_exact(&mut buf).is_ok() {
                return u64::from_le_bytes(buf);
            }
        }
    }
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    nanos ^ (std::process::id() as u64).rotate_left(32) ^ n.wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

/// Creates a uniquely-named sibling temporary file with `O_EXCL`
/// semantics (never follows a pre-planted symlink) and owner-only
/// permissions on Unix. Returns the path and the open file.
pub(crate) fn create_temp_sibling(dir: &Path, prefix: &str) -> Result<(PathBuf, File)> {
    for _ in 0..100 {
        let path = dir.join(format!("{}{}-{:016x}", prefix, std::process::id(), random_u64()));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        match opts.open(&path) {
            Ok(f) => return Ok((path, f)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("cannot create temporary file in {}", dir.display()))
            }
        }
    }
    bail!("cannot create a unique temporary file in {}", dir.display())
}

/// A currently-unused sibling temporary path (for hard-link targets,
/// which must not exist yet).
pub(crate) fn temp_sibling_path(dir: &Path, prefix: &str) -> PathBuf {
    dir.join(format!("{}{}-{:016x}", prefix, std::process::id(), random_u64()))
}

/// Default encrypted upload via a temporary staging file, removed on
/// every path (success or failure) so interrupted runs cannot leak
/// full-size ciphertext copies.
fn put_encrypted_staged<T: Store + ?Sized>(
    store: &T,
    rel: &str,
    src: &Path,
    passphrase: &str,
    mtime: Option<std::time::SystemTime>,
    on_progress: Option<ProgressHandle>,
) -> Result<()> {
    let (staged, created) = create_temp_sibling(&std::env::temp_dir(), "ripcord-enc-")?;
    drop(created);
    let result = (|| {
        crate::encrypt::encrypt_file(passphrase, src, &staged)?;
        if let Some(cb) = &on_progress {
            if let Ok(m) = std::fs::metadata(src) {
                cb(m.len());
            }
        }
        store.put_file(rel, &staged, mtime)
    })();
    let _ = std::fs::remove_file(&staged);
    result
}

/// Extra free space kept on the staging filesystem beyond the
/// ciphertext itself, so a nearly-full disk cannot turn a resumable
/// upload into a failed run.
const STAGING_SPACE_MARGIN: u64 = 64 * 1024 * 1024;

/// Whether `available` free bytes fit the worst-case ciphertext of
/// `plaintext_size` bytes plus the safety margin.
fn staging_fits(available: u64, plaintext_size: u64) -> bool {
    crate::s3::ciphertext_upper_bound(plaintext_size)
        .saturating_add(STAGING_SPACE_MARGIN)
        <= available
}

/// Free space available for staging in `dir`, creating the directory
/// first. `None` when it cannot be determined (callers then stream).
fn staging_available(dir: &Path) -> Option<u64> {
    std::fs::create_dir_all(dir).ok()?;
    fs2::available_space(dir).ok()
}

/// Whether `err`, or any cause in its chain, is a disk-full error
/// (`ENOSPC` or `EDQUOT`), possibly wrapped in encryption context.
fn is_disk_full(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause.downcast_ref::<std::io::Error>().is_some_and(|io| {
            matches!(
                io.kind(),
                std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded
            )
        })
    })
}

/// Ensures a complete age ciphertext of `src` is staged at `staging`,
/// reusing an existing file only when `passphrase` decrypts it. The
/// caller must pick a `staging` path unique per source version: reuse
/// validates the passphrase, not that `src` is still the same file.
///
/// Returns `Ok(Some(staging))` when a complete ciphertext is available
/// (reused or freshly written), `Ok(None)` when `available` free bytes
/// are insufficient or the disk fills while writing (the caller falls
/// back to streaming), and `Err` for other failures. The staging file
/// is only ever written atomically (temporary sibling + rename), so it
/// never holds a partial ciphertext.
fn ensure_staged_ciphertext(
    src: &Path,
    passphrase: &str,
    plaintext_size: u64,
    staging: &Path,
    available: u64,
) -> Result<Option<PathBuf>> {
    let parent = staging
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    std::fs::create_dir_all(&parent)
        .with_context(|| format!("cannot create staging directory {}", parent.display()))?;
    if staging.exists() {
        if crate::encrypt::can_decrypt_with(staging, passphrase) {
            return Ok(Some(staging.to_path_buf()));
        }
        std::fs::remove_file(staging).with_context(|| {
            format!("cannot discard stale staged ciphertext {}", staging.display())
        })?;
    }
    if !staging_fits(available, plaintext_size) {
        return Ok(None);
    }
    let (tmp, mut out) = create_temp_sibling(&parent, ".ripcord-cipher-")?;
    let written = (|| -> Result<()> {
        crate::encrypt::encrypt_streaming(passphrase, src, &mut out, None)?;
        out.sync_all()?;
        Ok(())
    })();
    drop(out);
    let result = written.and_then(|()| {
        std::fs::rename(&tmp, staging)
            .with_context(|| format!("cannot finalize staged ciphertext {}", staging.display()))
    });
    match result {
        Ok(()) => Ok(Some(staging.to_path_buf())),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            if is_disk_full(&e) {
                Ok(None)
            } else {
                Err(e)
            }
        }
    }
}

/// Sets atime+mtime of `path` to `t` (best effort). Unix: `utimensat`
/// via libc (std's `fs::set_times` is still unstable on stable
/// toolchains); other platforms: no-op.
fn set_file_mtime(path: &Path, t: std::time::SystemTime) {
    use std::os::unix::ffi::OsStrExt;
    let Ok(cpath) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return;
    };
    let (sec, nsec) = t
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| (d.as_secs() as i64, d.subsec_nanos() as i64))
        .unwrap_or((0, 0));
    let times = [
        libc::timespec { tv_sec: sec, tv_nsec: nsec },
        libc::timespec { tv_sec: sec, tv_nsec: nsec },
    ];
    unsafe {
        libc::utimensat(libc::AT_FDCWD, cpath.as_ptr(), times.as_ptr(), 0);
    }
}


/// A destination object store.
pub trait Store {
    /// Returns the size of an object, or `None` if absent.
    fn head_size(&self, rel: &str) -> Result<Option<u64>>;
    /// Uploads/copies a local file to `rel`, optionally preserving mtime
    /// (folder destinations only).
    fn put_file(&self, rel: &str, local: &Path, mtime: Option<std::time::SystemTime>) -> Result<()>;
    /// Uploads a local file reporting cumulative uploaded bytes through
    /// `progress` (per completed part where applicable). Default:
    /// plain `put_file`, then a single final progress call.
    fn put_file_progress(
        &self,
        rel: &str,
        local: &Path,
        mtime: Option<std::time::SystemTime>,
        progress: Option<ProgressHandle>,
    ) -> Result<()> {
        let size = std::fs::metadata(local).map(|m| m.len()).unwrap_or(0);
        self.put_file(rel, local, mtime)?;
        if let Some(cb) = progress {
            cb(size);
        }
        Ok(())
    }
    /// Stores `src` age-encrypted at `rel`, reporting processed
    /// plaintext bytes through `progress` where the implementation
    /// streams. Default: encrypt to a temporary staging file (always
    /// deleted afterwards, success or failure), then `put_file`.
    /// Large-file implementations may stream instead of staging a
    /// second full copy on disk (see `S3Store` / `FolderStore`
    /// overrides); `S3Store` stages when space allows so an interrupted
    /// multipart upload can resume, and streams only as a fallback.
    fn put_encrypted_stream(
        &self,
        rel: &str,
        src: &Path,
        passphrase: &str,
        mtime: Option<std::time::SystemTime>,
        on_progress: Option<ProgressHandle>,
    ) -> Result<()> {
        put_encrypted_staged(self, rel, src, passphrase, mtime, on_progress)
    }
    /// Stores in-memory bytes at `rel`.
    fn put_bytes(&self, rel: &str, bytes: &[u8]) -> Result<()>;
    /// Fetches an object fully into memory (state/manifest sized).
    fn get_bytes(&self, rel: &str) -> Result<Option<Vec<u8>>>;
    /// Downloads an object to a local file (streaming).
    fn download_to(&self, rel: &str, dest: &Path) -> Result<()>;
    /// Downloads an object reporting cumulative downloaded bytes
    /// through `progress` as chunks arrive (live per-file progress
    /// for restores). Default: plain `download_to`, then a single
    /// final progress call with the resulting file size.
    fn download_to_progress(
        &self,
        rel: &str,
        dest: &Path,
        progress: Option<ProgressHandle>,
    ) -> Result<()> {
        self.download_to(rel, dest)?;
        if let Some(cb) = progress {
            if let Ok(m) = std::fs::metadata(dest) {
                cb(m.len());
            }
        }
        Ok(())
    }
    /// Deletes an object (missing objects are not an error).
    fn delete(&self, rel: &str) -> Result<()>;
    /// Copies an object within the destination. Folder stores prefer a
    /// hard link and fall back to a copy.
    fn copy(&self, src_rel: &str, dst_rel: &str) -> Result<()>;
    /// Lists destination-relative file keys under a prefix.
    fn list(&self, rel_prefix: &str) -> Result<Vec<String>>;
    /// Probes `keys`, returning per-key `head_size` results. Default:
    /// sequential `head_size`. Object stores override with a parallel
    /// pool — existence checks are read-only and latency-bound, so
    /// this hides round-trip time without changing semantics.
    /// `counter`, when given, is incremented once per checked key
    /// (found or not) for live progress display.
    fn head_many_detailed(
        &self,
        keys: &[String],
        _workers: usize,
        counter: Option<&std::sync::atomic::AtomicUsize>,
    ) -> std::collections::HashMap<String, Result<Option<u64>>> {
        keys.iter()
            .map(|k| {
                let result = self.head_size(k);
                if let Some(c) = counter {
                    c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                (k.clone(), result)
            })
            .collect()
    }
    /// Returns the subset of `keys` that exists at the destination.
    /// Default: `head_many_detailed`, treating probe errors as
    /// absent (the backup pre-check only needs existence; a failed
    /// probe simply falls back to copying the object).
    fn head_many(
        &self,
        keys: &[String],
        workers: usize,
        counter: Option<&std::sync::atomic::AtomicUsize>,
    ) -> std::collections::HashSet<String> {
        self.head_many_detailed(keys, workers, counter)
            .into_iter()
            .filter(|(_, r)| matches!(r, Ok(Some(_))))
            .map(|(k, _)| k)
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

/// Writes a destination file atomically: creates parent directories,
/// writes to a uniquely-named sibling temp file (O_EXCL, owner-only),
/// syncs, optionally preserves mtime, then renames into place. The
/// temp file is removed on every failure path.
fn write_temp_then_rename<F>(
    dest: &Path,
    mtime: Option<std::time::SystemTime>,
    write_fn: F,
) -> Result<()>
where
    F: FnOnce(&mut File) -> Result<()>,
{
    let parent = dest
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    std::fs::create_dir_all(&parent)?;
    let (tmp, mut out) = create_temp_sibling(&parent, ".ripcord-tmp-")?;
    let result = (|| -> Result<()> {
        write_fn(&mut out)?;
        out.sync_all()?;
        drop(out);
        if let Some(t) = mtime {
            set_file_mtime(&tmp, t);
        }
        std::fs::rename(&tmp, dest)
            .with_context(|| format!("cannot finalize {}", dest.display()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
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
        let joined = safe_join(&self.root, rel)?;
        // Lexical containment is not enough: a symlinked component
        // inside the destination (file or directory) could redirect
        // reads/writes/deletes outside the root. ripcord only ever
        // creates regular files and directories below the root, so
        // refuse to traverse any symlinked component within it.
        // (The root itself is chosen by the operator and may be a
        // symlink to a NAS mount; ancestors above it are not ours
        // to police.)
        if let Ok(rel_path) = joined.strip_prefix(&self.root) {
            let mut cur = self.root.clone();
            for component in rel_path.components() {
                let std::path::Component::Normal(part) = component else {
                    continue;
                };
                cur.push(part);
                if let Ok(md) = std::fs::symlink_metadata(&cur) {
                    if md.file_type().is_symlink() {
                        bail!(
                            "refusing to follow symlinked destination path {}",
                            joined.display()
                        );
                    }
                }
            }
        }
        Ok(joined)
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
        write_temp_then_rename(&dest, mtime, |out| {
            let mut input = File::open(local)
                .with_context(|| format!("cannot open {}", local.display()))?;
            std::io::copy(&mut input, out)
                .with_context(|| format!("cannot copy {} -> {}", local.display(), dest.display()))?;
            Ok(())
        })
    }

    fn put_encrypted_stream(
        &self,
        rel: &str,
        src: &Path,
        passphrase: &str,
        mtime: Option<std::time::SystemTime>,
        on_progress: Option<ProgressHandle>,
    ) -> Result<()> {
        // Stream-encrypt straight into a sibling temp file (no second
        // full-size staging copy), then rename atomically.
        let dest = self.path(rel)?;
        write_temp_then_rename(&dest, mtime, |out| {
            let mut cb = |v: u64| {
                if let Some(f) = &on_progress {
                    f(v);
                }
            };
            crate::encrypt::encrypt_streaming(passphrase, src, out, Some(&mut cb))?;
            Ok(())
        })
    }

    fn put_bytes(&self, rel: &str, bytes: &[u8]) -> Result<()> {
        let dest = self.path(rel)?;
        write_temp_then_rename(&dest, None, |out| {
            out.write_all(bytes)?;
            Ok(())
        })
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

    fn download_to_progress(
        &self,
        rel: &str,
        dest: &Path,
        progress: Option<ProgressHandle>,
    ) -> Result<()> {
        use std::io::{Read, Write};
        let src = self.path(rel)?;
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let expected = std::fs::metadata(&src).map(|m| m.len()).ok();
        let mut input = File::open(&src)
            .with_context(|| format!("cannot open {} -> {}", src.display(), dest.display()))?;
        let mut out = File::create(dest)
            .with_context(|| format!("cannot create {}", dest.display()))?;
        let mut buf = [0u8; 256 * 1024];
        let mut total: u64 = 0;
        loop {
            let n = input
                .read(&mut buf)
                .with_context(|| format!("cannot copy {} -> {}", src.display(), dest.display()))?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n])
                .with_context(|| format!("cannot copy {} -> {}", src.display(), dest.display()))?;
            total += n as u64;
            if let Some(cb) = &progress {
                cb(total);
            }
        }
        ensure_complete_download(
            expected,
            total,
            &format!("{} -> {}", src.display(), dest.display()),
        )
    }

    fn delete(&self, rel: &str) -> Result<()> {
        let p = self.path(rel)?;
        if p.exists() {
            std::fs::remove_file(&p)?;
        }
        Ok(())
    }

    fn copy(&self, src_rel: &str, dst_rel: &str) -> Result<()> {
        use std::io::{Read, Write};
        let src = self.path(src_rel)?;
        let dst = self.path(dst_rel)?;
        let parent = dst
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));
        std::fs::create_dir_all(&parent)?;
        // Overwrite semantics, atomically: link or copy to a unique
        // sibling temp file, then rename over the destination. An
        // existing destination is never silently kept (mirrored
        // deletions rely on the new copy being complete before the
        // source is deleted), and an interrupted copy never leaves
        // a partial file at the destination.
        for _ in 0..10 {
            let tmp = temp_sibling_path(&parent, ".ripcord-link-");
            if std::fs::symlink_metadata(&tmp).is_ok() {
                continue;
            }
            match std::fs::hard_link(&src, &tmp) {
                Ok(()) => {
                    return std::fs::rename(&tmp, &dst).map_err(|e| {
                        let _ = std::fs::remove_file(&tmp);
                        anyhow::Error::new(e).context(format!(
                            "cannot copy {} -> {}",
                            src.display(),
                            dst.display()
                        ))
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => break,
            }
        }
        let (tmp, mut out) = create_temp_sibling(&parent, ".ripcord-tmp-")?;
        let result = (|| -> Result<()> {
            let mut input = File::open(&src)
                .with_context(|| format!("cannot copy {} -> {}", src.display(), dst.display()))?;
            let mut buf = [0u8; 256 * 1024];
            loop {
                let n = input.read(&mut buf).with_context(|| {
                    format!("cannot copy {} -> {}", src.display(), dst.display())
                })?;
                if n == 0 {
                    break;
                }
                out.write_all(&buf[..n]).with_context(|| {
                    format!("cannot copy {} -> {}", src.display(), dst.display())
                })?;
            }
            out.sync_all()?;
            drop(out);
            std::fs::rename(&tmp, &dst)
                .with_context(|| format!("cannot copy {} -> {}", src.display(), dst.display()))?;
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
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
    fn put_file_progress(
        &self,
        rel: &str,
        local: &Path,
        _mtime: Option<std::time::SystemTime>,
        progress: Option<ProgressHandle>,
    ) -> Result<()> {
        self.client.put_file_progress(rel, local, progress)
    }
    fn put_encrypted_stream(
        &self,
        rel: &str,
        src: &Path,
        passphrase: &str,
        mtime: Option<std::time::SystemTime>,
        on_progress: Option<ProgressHandle>,
    ) -> Result<()> {
        let metadata = std::fs::metadata(src)
            .with_context(|| format!("cannot stat {}", src.display()))?;
        let size = metadata.len();
        let Some((part_size, _count)) =
            crate::s3::multipart_plan(size, crate::s3::multipart_threshold())
        else {
            // Small files: staged encryption + single PUT (default).
            return put_encrypted_staged(self, rel, src, passphrase, mtime, on_progress);
        };
        // Large files: stage one complete ciphertext next to the upload's
        // resume state, then upload it through the resumable plain
        // multipart path. An interrupted upload resumes from the parts
        // already stored server-side instead of restarting from zero.
        let mtime_secs = metadata
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let content_sha256 = crate::s3::sha256_file(src)?;
        let fingerprint = crate::s3::resume_fingerprint(size, mtime_secs, &content_sha256);
        let key = self.client.key_for(rel);
        let staging = self.client.staging_path_for(&key, &fingerprint);
        let staged = match staging.parent().and_then(staging_available) {
            Some(available) => {
                ensure_staged_ciphertext(src, passphrase, size, &staging, available)?
            }
            None => None,
        };
        match staged {
            Some(staged) => {
                let result = self.put_file_progress(rel, &staged, mtime, on_progress);
                if result.is_ok() {
                    let _ = std::fs::remove_file(&staged);
                }
                result
            }
            None => {
                crate::log::warn(
                    "encrypted_staging_fallback",
                    serde_json::json!({"key": key, "reason": "staging unavailable: insufficient free space or disk full"}),
                );
                self.stream_encrypted_multipart(rel, src, passphrase, part_size, on_progress)
            }
        }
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
    fn download_to_progress(
        &self,
        rel: &str,
        dest: &Path,
        progress: Option<ProgressHandle>,
    ) -> Result<()> {
        self.client.get_to_file_progress(rel, dest, progress)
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

    fn head_many_detailed(
        &self,
        keys: &[String],
        workers: usize,
        counter: Option<&std::sync::atomic::AtomicUsize>,
    ) -> std::collections::HashMap<String, Result<Option<u64>>> {
        let tick = |counter: Option<&std::sync::atomic::AtomicUsize>| {
            if let Some(c) = counter {
                c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        };
        let workers = workers.clamp(1, 64).max(1);
        if keys.len() <= 1 || workers == 1 {
            return keys
                .iter()
                .map(|k| {
                    let result = self.client.head_size(k);
                    tick(counter);
                    (k.clone(), result)
                })
                .collect();
        }
        let chunk = keys.len().div_ceil(workers);
        std::thread::scope(|scope| {
            let (tx, rx) =
                std::sync::mpsc::channel::<(String, Result<Option<u64>>)>();
            for part in keys.chunks(chunk) {
                let tx = tx.clone();
                let client = &self.client;
                scope.spawn(move || {
                    for key in part {
                        let result = client.head_size(key);
                        let _ = tx.send((key.clone(), result));
                        tick(counter);
                    }
                });
            }
            drop(tx);
            rx.into_iter().collect()
        })
    }
}

impl S3Store {
    /// Encrypts `src` as a stream directly into multipart parts of a
    /// fresh upload: no full-size staging file, bounded memory (one
    /// part), live upload progress from the session callbacks.
    /// Ciphertext size differs from plaintext by <1 KiB, so the
    /// session's uploaded-bytes counter is reported against the
    /// plaintext size.
    fn stream_encrypted_multipart(
        &self,
        rel: &str,
        src: &Path,
        passphrase: &str,
        part_size: u64,
        on_progress: Option<ProgressHandle>,
    ) -> Result<()> {
        let key = self.client.key_for(rel);
        let mut extra = vec![("content-type".to_string(), "binary/octet-stream".to_string())];
        if let Some(sse) = &self.client.server_side_encryption {
            extra.push(("x-amz-server-side-encryption".to_string(), sse.clone()));
        }
        let mut session = crate::s3::MultipartUpload::new(
            self.client.clone(), &key, &extra, part_size, on_progress, None,
        )?;
        let result = crate::encrypt::encrypt_streaming(passphrase, src, &mut session, None);
        match result {
            Ok(_) => session.finish(),
            Err(e) => {
                let cause = session.abort();
                Err(match cause {
                    Some(c) if !format!("{e:#}").contains(&c) => {
                        e.context(format!("multipart worker error: {c}"))
                    }
                    _ => e,
                })
            }
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn tempdir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir()
            .join(format!("ripcord-dest-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn safe_join_rejects_escapes() {
        let root = Path::new("/tmp/ripcord-root");
        assert_eq!(safe_join(root, "a/b.txt").unwrap(), root.join("a/b.txt"));
        assert!(safe_join(root, "../evil").is_err());
        assert!(safe_join(root, "a/../../evil").is_err());
        assert!(ensure_safe_rel("/absolute/path").is_err());
        assert!(ensure_safe_rel("a/b").is_ok());
    }

    #[test]
    fn ensure_complete_download_reports_truncation_with_counts() {
        assert!(ensure_complete_download(Some(100), 100, "k").is_ok());
        assert!(ensure_complete_download(None, 0, "k").is_ok());
        let err = ensure_complete_download(Some(100), 40, "bucket/key.bin").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("truncated download"), "{msg}");
        assert!(msg.contains("bucket/key.bin"), "{msg}");
        assert!(msg.contains("received 40 of 100 bytes"), "{msg}");
    }

    #[test]
    fn folder_download_to_progress_reports_cumulative_bytes() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
        let root = tempdir("dlprogress");
        let store = FolderStore::new(root.clone()).unwrap();
        let payload: Vec<u8> = (0..700_000u32).map(|i| (i % 251) as u8).collect();
        store.put_bytes("big.bin", &payload).unwrap();
        let dest = root.join("out/big-copy.bin");
        let seen = Arc::new(AtomicU64::new(0));
        let seen2 = Arc::clone(&seen);
        let cb: ProgressHandle =
            Arc::new(move |done: u64| seen2.store(done, AtomicOrdering::Relaxed));
        store.download_to_progress("big.bin", &dest, Some(cb)).unwrap();
        assert_eq!(seen.load(AtomicOrdering::Relaxed), payload.len() as u64);
        assert_eq!(std::fs::read(&dest).unwrap(), payload);
    }

        #[test]
    fn folder_store_refuses_symlink_escapes() {
        let root = tempdir("symlinkescape");
        let store = FolderStore::new(root.clone()).unwrap();
        let outside_dir = std::env::temp_dir()
            .join(format!("ripcord-dest-outside-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&outside_dir);
        std::fs::create_dir_all(&outside_dir).unwrap();
        let outside_file = outside_dir.join("secret.txt");
        std::fs::write(&outside_file, "secret").unwrap();

        // A symlink to a file outside the root must not be read or
        // written through.
        std::os::unix::fs::symlink(&outside_file, root.join("link.txt")).unwrap();
        assert!(store.get_bytes("link.txt").is_err());
        assert!(store.put_bytes("link.txt", b"pwned").is_err());
        assert_eq!(std::fs::read(&outside_file).unwrap(), b"secret");

        // A symlinked directory component must not be traversed.
        std::os::unix::fs::symlink(&outside_dir, root.join("dirlink")).unwrap();
        assert!(store.put_bytes("dirlink/new.txt", b"pwned").is_err());
        assert!(!outside_dir.join("new.txt").exists());
        assert!(store.delete("dirlink/secret.txt").is_err());
        assert_eq!(std::fs::read(&outside_file).unwrap(), b"secret");
    }

    #[test]
    fn folder_copy_overwrites_existing_destination() {
        let root = tempdir("copyoverwrite");
        let store = FolderStore::new(root.clone()).unwrap();
        store.put_bytes("src.txt", b"new-content").unwrap();
        store.put_bytes("dst.txt", b"old").unwrap();
        store.copy("src.txt", "dst.txt").unwrap();
        assert_eq!(std::fs::read(root.join("dst.txt")).unwrap(), b"new-content");
        assert_eq!(std::fs::read(root.join("src.txt")).unwrap(), b"new-content");
    }

    #[test]
    fn folder_head_many_detailed_preserves_present_and_missing() {
        let root = tempdir("headdetailed");
        let store = FolderStore::new(root.clone()).unwrap();
        store.put_bytes("a.txt", b"a").unwrap();
        let keys = vec!["a.txt".to_string(), "missing.txt".to_string()];
        let counter = AtomicUsize::new(0);
        let results = store.head_many_detailed(&keys, 4, Some(&counter));
        assert!(matches!(results.get("a.txt"), Some(Ok(Some(1)))));
        assert!(matches!(results.get("missing.txt"), Some(Ok(None))));
        assert_eq!(counter.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn folder_head_many_returns_existing_subset_and_counts() {
        let root = tempdir("headmany");
        let store = FolderStore::new(root.clone()).unwrap();
        store.put_bytes("a.txt", b"a").unwrap();
        store.put_bytes("sub/b.txt", b"b").unwrap();
        let keys = vec![
            "a.txt".to_string(),
            "missing.txt".to_string(),
            "sub/b.txt".to_string(),
        ];
        let counter = AtomicUsize::new(0);
        let found = store.head_many(&keys, 4, Some(&counter));
        let expected: HashSet<String> =
            ["a.txt".to_string(), "sub/b.txt".to_string()].into_iter().collect();
        assert_eq!(found, expected);
        assert_eq!(counter.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn staging_fits_requires_ciphertext_plus_margin() {
        let plain = 10 * 1024 * 1024;
        let need = crate::s3::ciphertext_upper_bound(plain) + STAGING_SPACE_MARGIN;
        assert!(staging_fits(need, plain));
        assert!(!staging_fits(need - 1, plain));
    }

    #[test]
    fn staging_available_creates_missing_dir_and_rejects_files() {
        let dir = tempdir("stagingavailable");
        let missing = dir.join("missing-subdir");
        assert!(staging_available(&missing).is_some());
        assert!(missing.is_dir());
        let file = dir.join("regular-file");
        std::fs::write(&file, b"x").unwrap();
        assert!(staging_available(&file).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn staged_ciphertext_is_reused_and_invalidated() {
        std::env::set_var("RIPCORD_ENCRYPT_LOG_N", "10");
        let dir = tempdir("stagingreuse");
        let src = dir.join("src.bin");
        std::fs::write(&src, vec![3u8; 1024 * 1024]).unwrap();
        let staging = dir.join("stage.cipher");
        let size = 1024 * 1024;
        let first = ensure_staged_ciphertext(&src, "pw", size, &staging, u64::MAX)
            .unwrap()
            .unwrap();
        let hash1 = crate::s3::sha256_file(&first).unwrap();
        let second = ensure_staged_ciphertext(&src, "pw", size, &staging, u64::MAX)
            .unwrap()
            .unwrap();
        assert_eq!(crate::s3::sha256_file(&second).unwrap(), hash1); // reused, not re-encrypted
        let third = ensure_staged_ciphertext(&src, "other", size, &staging, u64::MAX)
            .unwrap()
            .unwrap();
        assert_ne!(crate::s3::sha256_file(&third).unwrap(), hash1); // wrong passphrase => re-encrypted
        assert!(crate::encrypt::can_decrypt_with(&third, "other"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn staged_ciphertext_is_not_created_without_space() {
        let dir = tempdir("stagingspace");
        let src = dir.join("src.bin");
        std::fs::write(&src, b"payload").unwrap();
        let staging = dir.join("stage.cipher");
        let got = ensure_staged_ciphertext(&src, "pw", 7, &staging, 0).unwrap();
        assert!(got.is_none());
        assert!(!staging.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn staged_ciphertext_is_absent_after_failed_encryption() {
        let dir = tempdir("stagingfail");
        let staging = dir.join("stage.cipher");
        let missing = dir.join("does-not-exist.bin");
        assert!(ensure_staged_ciphertext(&missing, "pw", 10, &staging, u64::MAX).is_err());
        assert!(!staging.exists());
        let leftovers: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().collect();
        assert!(leftovers.is_empty(), "temporary ciphertext left behind");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn disk_full_and_quota_exceeded_count_as_space_errors() {
        let full = anyhow::Error::new(std::io::Error::from_raw_os_error(libc::ENOSPC))
            .context("age encryption failed");
        assert!(is_disk_full(&full));
        let quota = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::QuotaExceeded))
            .context("age encryption failed");
        assert!(is_disk_full(&quota));
        let other = anyhow::Error::new(std::io::Error::from_raw_os_error(libc::EACCES))
            .context("age encryption failed");
        assert!(!is_disk_full(&other));
    }
}
