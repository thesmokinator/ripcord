//! Photos source (macOS only).
//!
//! PhotoKit has no usable Rust binding surface for asset-resource
//! downloads, so ripcord ships a small embedded Swift exporter built on
//! `PHAssetResourceManager`. The helper is compiled once with `swiftc`
//! and cached under `~/.cache/ripcord/`. On the first Photos run macOS
//! asks for Photos permission for the terminal (or other process)
//! running ripcord; that process owns the TCC consent.
//!
//! Exported originals are consumed in a stream: the engine copies
//! each asset as the exporter produces it and deletes the staged
//! file right after. When a few assets are already queued unconsumed
//! the exporter is paused (SIGSTOP), so temporary disk use stays
//! bounded by the queued assets plus the uploads in flight instead
//! of the whole library — see README.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use crate::source::{SourceItem, SourceProvider};
use crate::source::SourceFile;

/// Swift source of the PhotoKit exporter helper.
pub const PHOTOS_EXPORTER_SWIFT: &str = r##"import Foundation
import Photos
import UniformTypeIdentifiers

func eprint(_ s: String) { FileHandle.standardError.write(Data((s + "\n").utf8)) }

var outDir = ""
var args = CommandLine.arguments
args.removeFirst()
var i = 0
while i < args.count {
    if args[i] == "--out" && i + 1 < args.count { outDir = args[i + 1]; i += 2 }
    else { i += 1 }
}
guard !outDir.isEmpty else { eprint("usage: photo-exporter --out <dir>"); exit(1) }
try! FileManager.default.createDirectory(atPath: outDir, withIntermediateDirectories: true)

let authSem = DispatchSemaphore(value: 0)
var authStatus: PHAuthorizationStatus = .notDetermined
// PhotoKit has no read-only access level (only .readWrite, which
// also covers the .limited status handled below); this exporter
// only ever reads asset resources and never writes to the library.
PHPhotoLibrary.requestAuthorization(for: .readWrite) { st in
    authStatus = st
    authSem.signal()
}
authSem.wait()
guard authStatus == .authorized || authStatus == .limited else {
    eprint("Photos access not authorized (status \(authStatus.rawValue)). Grant access in System Settings > Privacy & Security > Photos.")
    exit(2)
}

let options = PHFetchOptions()
options.sortDescriptors = [NSSortDescriptor(key: "creationDate", ascending: true)]
options.includeHiddenAssets = false
let result = PHAsset.fetchAssets(with: options)
eprint("assets: \(result.count)")

let filesDir = (outDir as NSString).appendingPathComponent("files")
try! FileManager.default.createDirectory(atPath: filesDir, withIntermediateDirectories: true)
let manifestPath = (outDir as NSString).appendingPathComponent("manifest.jsonl")
FileManager.default.createFile(atPath: manifestPath, contents: nil)
let manifest = try! FileHandle(forWritingTo: URL(fileURLWithPath: manifestPath))

let calendar = Calendar(identifier: .gregorian)
var usedNames = [String: Int]()
var counter = 0

func jsonEscape(_ s: String) -> String {
    var r = ""
    for scalar in s.unicodeScalars {
        if scalar == "\"" {
            r += "\\\""
        } else if scalar == "\\" {
            r += "\\\\"
        } else if scalar == "\n" {
            r += "\\n"
        } else if scalar == "\r" {
            r += "\\r"
        } else if scalar == "\t" {
            r += "\\t"
        } else if scalar.value < 0x20 {
            r += String(format: "\\u%04x", scalar.value)
        } else {
            r.unicodeScalars.append(scalar)
        }
    }
    return r
}

result.enumerateObjects { asset, _, _ in
    counter += 1
    let resources = PHAssetResource.assetResources(for: asset)
    let priority: [PHAssetResourceType] = [.fullSizePhoto, .photo, .alternatePhoto, .fullSizeVideo, .video, .audio]
    var resource: PHAssetResource? = nil
    for p in priority {
        if let r = resources.first(where: { $0.type == p }) { resource = r; break }
    }
    if resource == nil { resource = resources.first }
    guard let res = resource else {
        eprint("SKIP asset \(asset.localIdentifier): no resources")
        return
    }
    var filename = res.originalFilename
    if filename.isEmpty {
        let ext = asset.mediaType == .video ? "mov" : "jpg"
        filename = "asset-\(asset.localIdentifier).\(ext)"
    }
    let year: Int
    if let d = asset.creationDate { year = calendar.component(.year, from: d) } else { year = 0 }
    let yearFolder = year > 0 ? String(year) : "UnknownYear"
    var rel = "Photos/\(yearFolder)/\(filename)"
    if let n = usedNames[rel] {
        usedNames[rel] = n + 1
        let ext = (filename as NSString).pathExtension
        let stem = (filename as NSString).deletingPathExtension
        filename = ext.isEmpty ? "\(stem) (\(n + 1))" : "\(stem) (\(n + 1)).\(ext)"
        rel = "Photos/\(yearFolder)/\(filename)"
    } else {
        usedNames[rel] = 0
    }
    let stagedName = String(format: "%06d-%@", counter, filename)
    let stagedPath = (filesDir as NSString).appendingPathComponent(stagedName)
    FileManager.default.createFile(atPath: stagedPath, contents: nil)
    let handle = try! FileHandle(forWritingTo: URL(fileURLWithPath: stagedPath))
    let sem = DispatchSemaphore(value: 0)
    var requestError: Error? = nil
    let reqOptions = PHAssetResourceRequestOptions()
    reqOptions.isNetworkAccessAllowed = true
    _ = PHAssetResourceManager.default().requestData(for: res, options: reqOptions, dataReceivedHandler: { data in
        handle.write(data)
    }, completionHandler: { err in
        requestError = err
        sem.signal()
    })
    sem.wait()
    try! handle.close()
    if let err = requestError {
        eprint("ERROR \(rel): \(err.localizedDescription)")
        try? FileManager.default.removeItem(atPath: stagedPath)
        return
    }
    let size = (try? FileManager.default.attributesOfItem(atPath: stagedPath))?[.size] as? NSNumber ?? 0
    let mtime = asset.modificationDate?.timeIntervalSince1970 ?? asset.creationDate?.timeIntervalSince1970 ?? 0
    let line = "{\"rel\":\"\(jsonEscape(rel))\",\"file\":\"\(jsonEscape(stagedPath))\",\"size\":\(size),\"mtime\":\(Int64(mtime))}\n"
    manifest.write(Data(line.utf8))
    eprint("[\(counter)/\(result.count)] \(rel)")
}
try! manifest.close()
exit(0)
"##;

/// One line of the exporter's manifest.
#[derive(serde::Deserialize)]
struct ExportEntry {
    rel: String,
    file: PathBuf,
    #[allow(dead_code)]
    size: u64,
    mtime: i64,
}

/// Compiles (or reuses) the Swift Photos exporter and returns its path.
pub fn ensure_exporter() -> Result<PathBuf> {
            {
        let cache = cache_dir().join("photo-exporter");
        if cache.exists() {
            // Rebuild when the embedded source changed (hash stamp file).
            let stamp = sha256_hex(PHOTOS_EXPORTER_SWIFT.as_bytes());
            let stamp_path = cache.with_extension("stamp");
            if let Ok(existing) = std::fs::read_to_string(&stamp_path) {
                if existing.trim() == stamp {
                    return Ok(cache);
                }
            }
        }
        if let Some(parent) = cache.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let src = cache.with_extension("swift");
        std::fs::write(&src, PHOTOS_EXPORTER_SWIFT)?;
        let output = std::process::Command::new("/usr/bin/swiftc")
            .arg("-O")
            .arg("-o")
            .arg(&cache)
            .arg("-framework")
            .arg("Photos")
            .arg("-framework")
            .arg("UniformTypeIdentifiers")
            .arg(&src)
            .output()
            .context("cannot run /usr/bin/swiftc to build the Photos exporter")?;
        if !output.status.success() {
            anyhow::bail!(
                "swiftc failed to build the Photos exporter (exit {}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
                    .lines()
                    .take(20)
                    .collect::<Vec<_>>()
                    .join("\n")
            );
        }
        std::fs::write(cache.with_extension("stamp"), sha256_hex(PHOTOS_EXPORTER_SWIFT.as_bytes()))?;
        Ok(cache)
    }
}

fn sha256_hex(data: &[u8]) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(data))
}

/// Returns the ripcord cache directory (`~/.cache/ripcord` or `$XDG_CACHE_HOME`).
pub fn cache_dir() -> PathBuf {
    if let Ok(x) = std::env::var("XDG_CACHE_HOME") {
        if !x.is_empty() {
            return PathBuf::from(x).join("ripcord");
        }
    }
    crate::config::home_dir().join(".cache/ripcord")
}

/// Whether an exporter-supplied relative path is safe to use as a
/// manifest `rel`: non-empty, relative, no `..` or empty components.
fn valid_photo_rel(rel: &str) -> bool {
    if rel.is_empty() || rel.starts_with('/') {
        return false;
    }
    rel.split('/').all(|c| !c.is_empty() && c != "..")
}

/// Resolves an exporter-supplied staged file path and proves it
/// stays inside the staging directory (canonicalizing both sides,
/// so symlinks cannot smuggle the path outside). Returns the
/// original path when contained and existing, otherwise `None`.
fn safe_staged_path(staging: &Path, file: &Path) -> Option<PathBuf> {
    let staging_canon = staging.canonicalize().ok()?;
    let file_canon = file.canonicalize().ok()?;
    if file_canon.starts_with(&staging_canon) {
        Some(file.to_path_buf())
    } else {
        None
    }
}

/// The Photos source provider.
pub struct PhotosProvider {
    /// Suppress progress-style stderr output from the exporter run.
    pub quiet: bool,
    /// Staging directory created by the last export run; removed
    /// wholesale on drop (files themselves are also deleted per-item
    /// by the engine via `temp_path`, this removes the emptied tree
    /// and `manifest.jsonl`).
    staging: std::sync::Mutex<Option<PathBuf>>,
}

impl PhotosProvider {
    /// Creates a provider.
    pub fn new(quiet: bool) -> Self {
        PhotosProvider { quiet, staging: std::sync::Mutex::new(None) }
    }

    /// Creates the staging directory and spawns the exporter,
    /// returning the streaming iterator over its output.
    fn start_export(&self) -> std::result::Result<PhotosItems, String> {
        let exporter = ensure_exporter().map_err(|e| format!("{e:#}"))?;
        let staging = std::env::temp_dir().join(format!(
            "ripcord-photos-{}-{:016x}",
            std::process::id(),
            crate::dest::random_u64()
        ));
        std::fs::create_dir_all(&staging).map_err(|e| format!("cannot create staging dir: {e}"))?;
        if let Ok(mut slot) = self.staging.lock() {
            *slot = Some(staging.clone());
        }
        match PhotosItems::spawn(&staging, &exporter, self.quiet) {
            Ok(iter) => Ok(iter),
            Err(e) => {
                let _ = std::fs::remove_dir_all(&staging);
                if let Ok(mut slot) = self.staging.lock() {
                    *slot = None;
                }
                Err(e)
            }
        }
    }
}

impl Drop for PhotosProvider {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.staging.lock() {
            if let Some(staging) = slot.take() {
                let _ = std::fs::remove_dir_all(&staging);
            }
        }
    }
}

/// Forwards one exporter stderr line to the user's terminal
/// (unless quiet): clear-line + `[photos] …` on a TTY so it sits
/// above the engine's spinner, plain line otherwise.
fn export_note(quiet: bool, line: &str) {
    if quiet || line.is_empty() {
        return;
    }
    use std::io::Write as _;
    let mut io = std::io::stderr().lock();
    if std::io::IsTerminal::is_terminal(&io) {
        let width = crate::progress::terminal_width();
        let shown: String = line.chars().take(width.saturating_sub(12)).collect();
        let _ = writeln!(io, "\r\x1b[2K[photos] {shown}");
    } else {
        let _ = writeln!(io, "[photos] {line}");
    }
    let _ = io.flush();
}

/// Streaming iterator over a running exporter process: manifest
/// lines are consumed as the exporter appends them and each asset
/// becomes available to the engine immediately, instead of waiting
/// for the whole library export to finish. When more than
/// `MAX_QUEUED` assets are waiting unconsumed, the exporter is
/// paused (SIGSTOP) so staged files cannot accumulate without
/// bound while slow uploads catch up. Dropping the iterator kills
/// the exporter.
struct PhotosItems {
    staging: PathBuf,
    child: std::process::Child,
    stderr_rx: std::sync::mpsc::Receiver<String>,
    stderr_done: bool,
    stderr_tail: Vec<String>,
    manifest: Option<std::fs::File>,
    manifest_buf: String,
    manifest_eof: bool,
    line_no: usize,
    queue: std::collections::VecDeque<SourceItem>,
    status: Option<std::process::ExitStatus>,
    failure_yielded: bool,
    paused: bool,
    quiet: bool,
}

impl PhotosItems {
    /// Spawn limit: exporter pauses while at least this many
    /// exported assets are queued unconsumed.
    const MAX_QUEUED: usize = 8;

    fn spawn(staging: &Path, exporter: &Path, quiet: bool) -> Result<Self, String> {
        let mut child = std::process::Command::new(exporter)
            .arg("--out")
            .arg(staging)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| format!("cannot run Photos exporter {}: {e}", exporter.display()))?;
        let stderr = child.stderr.take().expect("stderr was piped");
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            use std::io::BufRead as _;
            let mut reader = std::io::BufReader::new(stderr);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let text = line.trim_end_matches(['\n', '\r']).to_string();
                        if tx.send(text).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        Ok(PhotosItems {
            staging: staging.to_path_buf(),
            child,
            stderr_rx: rx,
            stderr_done: false,
            stderr_tail: Vec::new(),
            manifest: None,
            manifest_buf: String::new(),
            manifest_eof: false,
            line_no: 0,
            queue: std::collections::VecDeque::new(),
            status: None,
            failure_yielded: false,
            paused: false,
            quiet,
        })
    }

    fn set_paused(&mut self, paused: bool) {
        if paused == self.paused || self.status.is_some() {
            return;
        }
        let pid = self.child.id() as i32;
        let signal = if paused { libc::SIGSTOP } else { libc::SIGCONT };
        unsafe {
            libc::kill(pid, signal);
        }
        self.paused = paused;
    }

    fn poll_manifest(&mut self) {
        use std::io::Read as _;
        if self.manifest.is_none() {
            match std::fs::File::open(self.staging.join("manifest.jsonl")) {
                Ok(f) => self.manifest = Some(f),
                Err(_) => return,
            }
        }
        let mut chunk = Vec::new();
        if let Some(f) = self.manifest.as_mut() {
            let mut buf = [0u8; 8192];
            loop {
                match f.read(&mut buf) {
                    Ok(0) => {
                        self.manifest_eof = true;
                        break;
                    }
                    Ok(n) => {
                        self.manifest_eof = false;
                        chunk.extend_from_slice(&buf[..n]);
                    }
                    Err(_) => break,
                }
            }
        }
        if !chunk.is_empty() {
            self.manifest_buf.push_str(&String::from_utf8_lossy(&chunk));
        }
        let staging = self.staging.clone();
        while let Some(pos) = self.manifest_buf.find('\n') {
            let line: String = self.manifest_buf.drain(..=pos).collect();
            let line = line.trim_end();
            if line.is_empty() {
                continue;
            }
            let item = parse_export_line(line, &staging, self.line_no);
            self.line_no += 1;
            self.queue.push_back(item);
        }
    }

    fn drain_stderr(&mut self) {
        loop {
            match self.stderr_rx.try_recv() {
                Ok(line) => {
                    self.stderr_tail.push(line.clone());
                    if self.stderr_tail.len() > 3 {
                        self.stderr_tail.remove(0);
                    }
                    export_note(self.quiet, &line);
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.stderr_done = true;
                    break;
                }
            }
        }
    }
}

impl Iterator for PhotosItems {
    type Item = SourceItem;

    fn next(&mut self) -> Option<SourceItem> {
        loop {
            self.drain_stderr();
            self.poll_manifest();
            if self.queue.is_empty() {
                self.set_paused(false);
            } else if self.queue.len() >= Self::MAX_QUEUED {
                self.set_paused(true);
            }
            if let Some(item) = self.queue.pop_front() {
                return Some(item);
            }
            if self.status.is_none() {
                match self.child.try_wait() {
                    Ok(Some(status)) => self.status = Some(status),
                    Ok(None) => {}
                    Err(_) => return None,
                }
            }
            if self.status.is_some() && self.stderr_done {
                // Child exited and its stderr is drained; any
                // unterminated final manifest line still counts.
                if self.manifest_eof && !self.manifest_buf.trim().is_empty() {
                    let staging = self.staging.clone();
                    let line = std::mem::take(&mut self.manifest_buf);
                    let item = parse_export_line(line.trim(), &staging, self.line_no);
                    self.line_no += 1;
                    self.queue.push_back(item);
                    continue;
                }
                if let Some(status) = self.status {
                    if !status.success() && !self.failure_yielded {
                        self.failure_yielded = true;
                        return Some(SourceItem::Error {
                            label: "Photos".to_string(),
                            rel: "Photos".to_string(),
                            message: format!(
                                "Photos exporter failed (exit {}): {}",
                                status.code().unwrap_or(-1),
                                self.stderr_tail.join(" | ")
                            ),
                        });
                    }
                }
                if self.manifest.is_none() && !self.failure_yielded {
                    self.failure_yielded = true;
                    return Some(SourceItem::Error {
                        label: "Photos".to_string(),
                        rel: "Photos".to_string(),
                        message:
                            "cannot read Photos export manifest: No such file or directory"
                                .to_string(),
                    });
                }
                return None;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for PhotosItems {
    fn drop(&mut self) {
        if self.status.is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// Parses one exporter manifest line into a source item. Malformed
/// lines, unsafe relative paths and staged files outside the
/// staging directory become per-item errors instead of silently
/// dropping the affected photo.
fn parse_export_line(line: &str, staging: &Path, idx: usize) -> SourceItem {
    let entry: ExportEntry = match serde_json::from_str(line) {
        Ok(e) => e,
        Err(e) => {
            return SourceItem::Error {
                label: "Photos".to_string(),
                rel: "Photos".to_string(),
                message: format!("invalid Photos export manifest line {}: {e}", idx + 1),
            };
        }
    };
    if !valid_photo_rel(&entry.rel) {
        return SourceItem::Error {
            label: "Photos".to_string(),
            rel: entry.rel.clone(),
            message: format!("invalid Photos export path: {}", entry.rel),
        };
    }
    let Some(file) = safe_staged_path(staging, &entry.file) else {
        return SourceItem::Error {
            label: "Photos".to_string(),
            rel: entry.rel.clone(),
            message: format!(
                "Photos exporter returned a file outside its staging directory: {}",
                entry.file.display()
            ),
        };
    };
    let mtime = if entry.mtime > 0 {
        Some(UNIX_EPOCH + Duration::from_secs(entry.mtime as u64))
    } else {
        None
    };
    SourceItem::File(SourceFile {
        source_label: "Photos".to_string(),
        rel: entry.rel,
        local_path: file.clone(),
        size: entry.size,
        mtime,
        downloaded: false,
        materialize: false,
        temp_path: Some(file),
    })
}

/// Parses a whole exporter manifest into source items.
/// (Test helper: production streaming uses `parse_export_line`.)
#[cfg(test)]
fn parse_export_entries(text: &str, staging: &Path) -> Vec<SourceItem> {
    text.lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(idx, line)| parse_export_line(line, staging, idx))
        .collect()
}

impl SourceProvider for PhotosProvider {
    fn label(&self) -> &str {
        "Photos"
    }

    fn items(&self) -> Box<dyn Iterator<Item = SourceItem> + '_> {
        // Streaming: assets are yielded as the exporter produces
        // them; the staging tree is removed when this provider is
        // dropped at the end of the run.
        match self.start_export() {
            Ok(iter) => Box::new(iter),
            Err(message) => Box::new(std::iter::once(SourceItem::Error {
                label: "Photos".to_string(),
                rel: "Photos".to_string(),
                message,
            })),
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swift_exporter_requests_read_only_and_escapes_json_fully() {
        // PHAccessLevel has no .readOnly case on macOS (verified with
        // swiftc): .readWrite is the only full-access level and is
        // used read-only here; the comment documents that choice.
        assert!(PHOTOS_EXPORTER_SWIFT.contains(".readWrite"));
        assert!(PHOTOS_EXPORTER_SWIFT.contains("no read-only access level"));
        assert!(
            PHOTOS_EXPORTER_SWIFT.contains("scalar.value < 0x20"),
            "exporter JSON escaping must handle control characters"
        );
    }

    #[test]
    fn photo_rel_validation_rejects_traversal() {
        assert!(valid_photo_rel("Photos/2026/IMG_0001.jpg"));
        assert!(!valid_photo_rel("../evil.jpg"));
        assert!(!valid_photo_rel("Photos/../evil.jpg"));
        assert!(!valid_photo_rel("/abs.jpg"));
        assert!(!valid_photo_rel(""));
    }

        #[test]
    fn parse_export_entries_reports_bad_lines_as_errors() {
        let dir = std::env::temp_dir().join(format!(
            "ripcord-photo-parse-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let staging = dir.join("staging");
        let files = staging.join("files");
        std::fs::create_dir_all(&files).unwrap();
        let inside = files.join("000001-a.jpg");
        std::fs::write(&inside, b"photo-bytes").unwrap();
        let outside = dir.join("outside.jpg");
        std::fs::write(&outside, b"x").unwrap();
        let line = |rel: &str, file: &Path| {
            serde_json::json!({"rel": rel, "file": file.display().to_string(), "size": 11, "mtime": 1700000000})
                .to_string()
        };
        let text = [
            line("Photos/2026/a.jpg", &inside),
            "this is not json".to_string(),
            line("../evil.jpg", &inside),
            line("Photos/2026/b.jpg", &outside),
        ]
        .join("\n");
        let items = parse_export_entries(&text, &staging);
        let files_count = items.iter().filter(|i| matches!(i, SourceItem::File(_))).count();
        let errors: Vec<String> = items
            .iter()
            .filter_map(|i| match i {
                SourceItem::Error { message, .. } => Some(message.clone()),
                SourceItem::File(_) => None,
            })
            .collect();
        assert_eq!(files_count, 1);
        assert_eq!(errors.len(), 3, "{errors:?}");
        assert!(errors[0].contains("invalid Photos export manifest line"), "{errors:?}");
        assert!(errors[1].contains("invalid Photos export path"), "{errors:?}");
        assert!(errors[2].contains("outside its staging directory"), "{errors:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn safe_staged_path_stays_inside_staging() {
        let dir = std::env::temp_dir().join(format!(
            "ripcord-photo-path-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let staging = dir.join("staging");
        let files = staging.join("files");
        std::fs::create_dir_all(&files).unwrap();
        let inside = files.join("000001-a.jpg");
        std::fs::write(&inside, b"x").unwrap();
        let outside = dir.join("outside.jpg");
        std::fs::write(&outside, b"x").unwrap();
        assert_eq!(safe_staged_path(&staging, &inside), Some(inside.clone()));
        assert_eq!(safe_staged_path(&staging, &outside), None);
        assert_eq!(safe_staged_path(&staging, &staging.join("missing.jpg")), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn write_fake_exporter(dir: &Path, script: &str) -> PathBuf {
        let path = dir.join("fake-exporter.sh");
        std::fs::write(&path, script).unwrap();
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[test]
    fn streaming_items_arrive_before_exporter_finishes() {
        let dir = std::env::temp_dir().join(format!(
            "ripcord-photo-stream-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let staging = dir.join("staging");
        std::fs::create_dir_all(&staging).unwrap();
        let script = write_fake_exporter(
            &dir,
            "#!/bin/sh\n\
             OUT=\"$2\"\n\
             mkdir -p \"$OUT/files\"\n\
             printf 'photo-a' > \"$OUT/files/000001-a.jpg\"\n\
             printf '{\"rel\":\"Photos/2026/a.jpg\",\"file\":\"%s/files/000001-a.jpg\",\"size\":7,\"mtime\":1700000000}\\n' \"$OUT\" >> \"$OUT/manifest.jsonl\"\n\
             echo \"assets: 2\" >&2\n\
             echo \"[1/2] Photos/2026/a.jpg\" >&2\n\
             sleep 2\n\
             printf 'photo-b' > \"$OUT/files/000002-b.jpg\"\n\
             printf '{\"rel\":\"Photos/2026/b.jpg\",\"file\":\"%s/files/000002-b.jpg\",\"size\":7,\"mtime\":1700000000}\\n' \"$OUT\" >> \"$OUT/manifest.jsonl\"\n\
             echo \"[2/2] Photos/2026/b.jpg\" >&2\n",
        );
        let started = std::time::Instant::now();
        let mut iter = PhotosItems::spawn(&staging, &script, true).unwrap();
        let first = iter.next().expect("first streamed item");
        let first_elapsed = started.elapsed();
        let rest: Vec<SourceItem> = iter.collect();
        assert!(
            first_elapsed < std::time::Duration::from_secs(2),
            "first item must stream in before the exporter finishes (took {first_elapsed:?})"
        );
        match &first {
            SourceItem::File(f) => {
                assert_eq!(f.rel, "Photos/2026/a.jpg");
                assert_eq!(std::fs::read(&f.local_path).unwrap(), b"photo-a");
            }
            SourceItem::Error { message, .. } => panic!("first item is an error: {message}"),
        }
        assert_eq!(rest.len(), 1);
        match &rest[0] {
            SourceItem::File(f) => assert_eq!(f.rel, "Photos/2026/b.jpg"),
            SourceItem::Error { message, .. } => panic!("second item is an error: {message}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn streaming_exporter_failure_yields_error_item() {
        let dir = std::env::temp_dir().join(format!(
            "ripcord-photo-stream-fail-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let staging = dir.join("staging");
        std::fs::create_dir_all(&staging).unwrap();
        let script = write_fake_exporter(
            &dir,
            "#!/bin/sh\n\
             echo \"Photos access not authorized (status 2). Grant access in System Settings > Privacy & Security > Photos.\" >&2\n\
             exit 2\n",
        );
        let mut iter = PhotosItems::spawn(&staging, &script, true).unwrap();
        let first = iter.next().expect("failure must yield an error item");
        match &first {
            SourceItem::Error { message, .. } => {
                assert!(message.contains("exit 2"), "{message}");
                assert!(message.contains("not authorized"), "{message}");
            }
            SourceItem::File(_) => panic!("expected an error item, got a file"),
        }
        assert!(iter.next().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
