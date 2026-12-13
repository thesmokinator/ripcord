//! Photos source (macOS only).
//!
//! PhotoKit has no usable Rust binding surface for asset-resource
//! downloads, so ripcord ships a small embedded Swift exporter built on
//! `PHAssetResourceManager`. The helper is compiled once with `swiftc`
//! and cached under `~/.cache/ripcord/`; a configured
//! `settings.photos_helper_path` (typically the binary inside a bundle
//! created by `ripcord helper-app`, which owns the Photos TCC consent)
//! takes precedence.
//!
//! Exported originals are staged in a temporary directory and deleted
//! as the engine copies them. This needs temporary disk roughly equal to
//! the size of one item at a time for the staging files themselves, but
//! the staging directory accumulates until consumed — see README.

use anyhow::{Context, Result};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use crate::source::{SourceFile, SourceItem, SourceProvider};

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
    var r = s.replacingOccurrences(of: "\\", with: "\\\\")
    r = r.replacingOccurrences(of: "\"", with: "\\\"")
    r = r.replacingOccurrences(of: "\n", with: "\\n")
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
pub fn ensure_exporter(configured: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = configured {
        if p.exists() {
            return Ok(p.to_path_buf());
        }
        anyhow::bail!("configured photos_helper_path {} does not exist", p.display());
    }
    #[cfg(not(target_os = "macos"))]
    {
        anyhow::bail!("Photos exporter is macOS-only");
    }
    #[cfg(target_os = "macos")]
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

/// The Photos source provider.
pub struct PhotosProvider {
    /// Configured helper path, if any.
    pub helper_path: Option<PathBuf>,
}

impl PhotosProvider {
    /// Creates a provider.
    pub fn new(helper_path: Option<PathBuf>) -> Self {
        PhotosProvider { helper_path }
    }

    fn run_export(&self) -> std::result::Result<PathBuf, String> {
        let exporter = ensure_exporter(self.helper_path.as_deref()).map_err(|e| format!("{e:#}"))?;
        let staging = std::env::temp_dir().join(format!(
            "ripcord-photos-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&staging).map_err(|e| format!("cannot create staging dir: {e}"))?;
        let output = std::process::Command::new(&exporter)
            .arg("--out")
            .arg(&staging)
            .output()
            .map_err(|e| format!("cannot run Photos exporter {}: {e}", exporter.display()))?;
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        if !output.status.success() {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(format!(
                "Photos exporter failed (exit {}): {}",
                output.status,
                stderr.lines().rev().take(3).collect::<Vec<_>>().join(" | ")
            ));
        }
        // Progress went to stderr; keep the tail for the run report.
        if !stderr.is_empty() {
            eprintln!("[photos] {}", stderr.lines().last().unwrap_or(""));
        }
        Ok(staging)
    }
}

impl SourceProvider for PhotosProvider {
    fn label(&self) -> &str {
        "Photos"
    }

    fn items(&self) -> Box<dyn Iterator<Item = SourceItem> + '_> {
        #[cfg(not(target_os = "macos"))]
        {
            return Box::new(std::iter::once(SourceItem::Error {
                label: "Photos".to_string(),
                rel: "Photos".to_string(),
                message: "the Photos source is macOS-only".to_string(),
            }));
        }
        #[cfg(target_os = "macos")]
        {
            match self.run_export() {
                Ok(staging) => {
                    let manifest_path = staging.join("manifest.jsonl");
                    let entries: Vec<ExportEntry> = match std::fs::read_to_string(&manifest_path) {
                        Ok(text) => text
                            .lines()
                            .filter(|l| !l.trim().is_empty())
                            .filter_map(|l| serde_json::from_str(l).ok())
                            .collect(),
                        Err(e) => {
                            let _ = std::fs::remove_dir_all(&staging);
                            return Box::new(std::iter::once(SourceItem::Error {
                                label: "Photos".to_string(),
                                rel: "Photos".to_string(),
                                message: format!("cannot read Photos export manifest: {e}"),
                            }));
                        }
                    };
                    let items: Vec<SourceItem> = entries
                        .into_iter()
                        .map(|entry| {
                            let mtime = if entry.mtime > 0 {
                                Some(UNIX_EPOCH + Duration::from_secs(entry.mtime as u64))
                            } else {
                                None
                            };
                            SourceItem::File(SourceFile {
                                source_label: "Photos".to_string(),
                                rel: entry.rel,
                                local_path: entry.file.clone(),
                                size: entry.size,
                                mtime,
                                downloaded: false,
                                materialize: false,
                                temp_path: Some(entry.file),
                            })
                        })
                        .collect();
                    // Staging directory is removed by the engine after the
                    // run via the temp files' Drop; also try now-ish later.
                    let _ = staging;
                    Box::new(items.into_iter())
                }
                Err(message) => Box::new(std::iter::once(SourceItem::Error {
                    label: "Photos".to_string(),
                    rel: "Photos".to_string(),
                    message,
                })),
            }
        }
    }
}

/// Creates a `RipcordHelper.app` bundle embedding the compiled exporter.
/// The bundle owns the Photos TCC consent: run its executable once and
/// grant access in System Settings, then point
/// `settings.photos_helper_path` at `Contents/MacOS/RipcordHelper`.
pub fn create_helper_app(out_dir: &Path, configured: Option<&Path>) -> Result<PathBuf> {
    let exporter = ensure_exporter(configured)?;
    let app = out_dir.join("RipcordHelper.app");
    let macos = app.join("Contents/MacOS");
    let resources = app.join("Contents/Resources");
    std::fs::create_dir_all(&macos)?;
    std::fs::create_dir_all(&resources)?;
    let dest_bin = macos.join("RipcordHelper");
    std::fs::copy(&exporter, &dest_bin)
        .with_context(|| format!("cannot copy exporter to {}", dest_bin.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dest_bin, std::fs::Permissions::from_mode(0o755))?;
    }
    let plist = r##"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//Encoding//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleExecutable</key>
    <string>RipcordHelper</string>
    <key>CFBundleIdentifier</key>
    <string>com.ripcord.helper</string>
    <key>CFBundleName</key>
    <string>Ripcord Helper</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>0.1.0</string>
    <key>LSMinimumSystemVersion</key>
    <string>13.0</string>
    <key>LSUIElement</key>
    <true/>
    <key>NSPhotoLibraryUsageDescription</key>
    <string>Ripcord accesses your Photos library to back up the original photos and videos.</string>
</dict>
</plist>
"##;
    std::fs::write(app.join("Contents/Info.plist"), plist)?;
    // Best-effort ad-hoc signing; a failure only affects TCC attribution.
    let _ = std::process::Command::new("/usr/bin/codesign")
        .arg("--force")
        .arg("--sign")
        .arg("-")
        .arg("--deep")
        .arg(&app)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    Ok(app)
}

/// Writes a line to stderr (progress output; stdout stays machine-readable).
pub fn progress(msg: &str) {
    let _ = writeln!(std::io::stderr(), "{msg}");
}
