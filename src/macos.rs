//! macOS-only Foundation helpers for iCloud materialization.
//!
//! `start_download` asks `NSFileManager` to fetch a ubiquitous item;
//! `downloading_status` reports `downloaded` / `downloading` /
//! `notDownloaded` when Foundation can answer. On non-macOS targets both
//! are no-ops (the caller falls back to `brctl`, also macOS-only, and
//! then to file-presence heuristics).

use std::path::Path;

/// Requests that iCloud download the item at `path`.
#[cfg(target_os = "macos")]
pub fn start_download(path: &Path) -> anyhow::Result<()> {
    use anyhow::Context;
    use objc2_foundation::{NSFileManager, NSURL};
    let mgr = NSFileManager::defaultManager();
    let url = NSURL::from_file_path(path)
        .with_context(|| format!("cannot build URL for {}", path.display()))?;
    mgr.startDownloadingUbiquitousItemAtURL_error(&url)
        .map_err(|e| anyhow::anyhow!("startDownloadingUbiquitousItem failed: {e}"))?;
    Ok(())
}

/// Reports the ubiquitous downloading status, normalized to
/// `downloaded` / `notDownloaded` (and `current` mapped to `downloaded`),
/// if Foundation can answer for this URL.
#[cfg(target_os = "macos")]
pub fn downloading_status(path: &Path) -> Option<String> {
    use objc2::Message;
    use objc2_foundation::{
        NSArray, NSString, NSURL, NSURLUbiquitousItemDownloadingStatusCurrent,
        NSURLUbiquitousItemDownloadingStatusDownloaded, NSURLUbiquitousItemDownloadingStatusKey,
        NSURLUbiquitousItemDownloadingStatusNotDownloaded,
    };
    let url = NSURL::from_file_path(path)?;
    // Foundation's resource-key/status statics are immutable constants.
    unsafe {
        let key = NSURLUbiquitousItemDownloadingStatusKey.retain();
        let keys = NSArray::from_retained_slice(&[key]);
        let values = url.resourceValuesForKeys_error(&keys).ok()?;
        let obj = values.objectForKey(NSURLUbiquitousItemDownloadingStatusKey)?;
        let ns: &NSString = obj.downcast_ref()?;
        let raw = ns.to_string();
        if raw == NSURLUbiquitousItemDownloadingStatusDownloaded.to_string()
            || raw == NSURLUbiquitousItemDownloadingStatusCurrent.to_string()
        {
            Some("downloaded".to_string())
        } else if raw == NSURLUbiquitousItemDownloadingStatusNotDownloaded.to_string() {
            Some("notDownloaded".to_string())
        } else {
            Some(raw)
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub fn start_download(_path: &Path) -> anyhow::Result<()> {
    anyhow::bail!("iCloud downloads are macOS-only")
}

/// Whether `path` is a ubiquitous (iCloud-managed) item at all. Plain
/// local files report a `notDownloaded` ubiquitous status, so callers
/// must not treat that alone as "needs download".
#[cfg(target_os = "macos")]
pub fn is_ubiquitous(path: &Path) -> bool {
    use objc2_foundation::{NSFileManager, NSURL};
    let Some(url) = NSURL::from_file_path(path) else {
        return false;
    };
    NSFileManager::defaultManager().isUbiquitousItemAtURL(&url)
}

#[cfg(not(target_os = "macos"))]
pub fn is_ubiquitous(_path: &Path) -> bool {
    false
}

/// Metadata (logical size, modification time) of an iCloud item that
/// may not be materialized yet. Sources, in order: Foundation resource
/// values on the real path; resource values on the placeholder path
/// (only when they report more than the placeholder file's own
/// physical size — otherwise they describe the placeholder itself);
/// finally the `.icloud` placeholder plist itself (legacy format).
/// Lets the engine skip unchanged files without downloading them.
#[cfg(target_os = "macos")]
pub fn ubiquitous_metadata(path: &Path) -> Option<(u64, Option<std::time::SystemTime>)> {
    let (real, placeholder) = split_real_placeholder(path);
    let mut size: Option<u64> = None;
    let mut mtime: Option<std::time::SystemTime> = None;
    if let Some((s, m)) = resource_metadata(&real) {
        if s > 0 {
            size = Some(s);
        }
        mtime = m;
    }
    if size.is_none() {
        if let Some((s, m)) = resource_metadata(&placeholder) {
            let phys_len =
                std::fs::metadata(&placeholder).map(|md| md.len()).unwrap_or(0);
            if s > phys_len {
                size = Some(s);
                if mtime.is_none() {
                    mtime = m;
                }
            }
        }
    }
    if size.is_none() || mtime.is_none() {
        if let Some((s, m)) = placeholder_plist_metadata(&placeholder) {
            if size.is_none() && s > 0 {
                size = Some(s);
            }
            if mtime.is_none() {
                mtime = m;
            }
        }
    }
    let size = size?;
    Some((size, mtime))
}

#[cfg(target_os = "macos")]
fn resource_metadata(path: &Path) -> Option<(u64, Option<std::time::SystemTime>)> {
    use objc2::Message;
    use objc2_foundation::{
        NSArray, NSDate, NSNumber, NSURL, NSURLContentModificationDateKey, NSURLFileSizeKey,
    };
    let url = NSURL::from_file_path(path)?;
    // Foundation's resource-key statics are immutable constants.
    unsafe {
        let keys = NSArray::from_retained_slice(&[
            NSURLFileSizeKey.retain(),
            NSURLContentModificationDateKey.retain(),
        ]);
        let values = url.resourceValuesForKeys_error(&keys).ok()?;
        let size = values
            .objectForKey(NSURLFileSizeKey)
            .and_then(|o| o.downcast_ref::<NSNumber>().map(|n| n.unsignedLongLongValue()))
            .unwrap_or(0);
        let mtime = match values.objectForKey(NSURLContentModificationDateKey) {
            Some(obj) => obj
                .downcast_ref::<NSDate>()
                .and_then(date_to_system_time),
            None => None,
        };
        if size > 0 || mtime.is_some() {
            Some((size, mtime))
        } else {
            None
        }
    }
}

/// Parses a legacy `.icloud` placeholder plist for its logical size
/// and modification date.
#[cfg(target_os = "macos")]
fn placeholder_plist_metadata(placeholder: &Path) -> Option<(u64, Option<std::time::SystemTime>)> {
    use objc2_foundation::{
        NSData, NSDictionary, NSDate, NSNumber, NSPropertyListMutabilityOptions,
        NSPropertyListSerialization, NSString,
    };
    let bytes = std::fs::read(placeholder).ok()?;
    let plist = unsafe {
        let data = NSData::dataWithBytes_length(
            bytes.as_ptr() as *const std::ffi::c_void,
            bytes.len(),
        );
        NSPropertyListSerialization::propertyListWithData_options_format_error(
            &data,
            NSPropertyListMutabilityOptions::Immutable,
            std::ptr::null_mut(),
        )
        .ok()?
    };
    let dict = plist.downcast_ref::<NSDictionary>()?;
    let size_key = NSString::from_str("NSURLFileSizeKey");
    let size = dict
        .objectForKey(&size_key)
        .and_then(|o| o.downcast_ref::<NSNumber>().map(|n| n.unsignedLongLongValue()))
        .unwrap_or(0);
    let date_key = NSString::from_str("NSURLContentModificationDateKey");
    let mtime = match dict.objectForKey(&date_key) {
        Some(obj) => obj
            .downcast_ref::<NSDate>()
            .and_then(date_to_system_time),
        None => None,
    };
    if size > 0 || mtime.is_some() {
        Some((size, mtime))
    } else {
        None
    }
}

#[cfg(target_os = "macos")]
fn date_to_system_time(date: &objc2_foundation::NSDate) -> Option<std::time::SystemTime> {
    let secs = date.timeIntervalSince1970();
    if !secs.is_finite() {
        return None;
    }
    if secs >= 0.0 {
        Some(
            std::time::UNIX_EPOCH
                .checked_add(std::time::Duration::from_secs_f64(secs))?,
        )
    } else {
        std::time::UNIX_EPOCH.checked_sub(std::time::Duration::from_secs_f64(-secs))
    }
}

/// Evicts the local copy of a ubiquitous item (data stays in iCloud).
#[cfg(target_os = "macos")]
pub fn evict(path: &Path) -> anyhow::Result<()> {
    use anyhow::Context;
    use objc2_foundation::{NSFileManager, NSURL};
    let url = NSURL::from_file_path(path)
        .with_context(|| format!("cannot build URL for {}", path.display()))?;
    NSFileManager::defaultManager()
        .evictUbiquitousItemAtURL_error(&url)
        .map_err(|e| anyhow::anyhow!("evictUbiquitousItem failed: {e}"))?;
    Ok(())
}

#[cfg(not(target_os = "macos"))]
pub fn evict(_path: &Path) -> anyhow::Result<()> {
    anyhow::bail!("iCloud eviction is macOS-only")
}

#[cfg(not(target_os = "macos"))]
pub fn ubiquitous_metadata(_path: &Path) -> Option<(u64, Option<std::time::SystemTime>)> {
    None
}

/// Splits an item path into `(real_path, placeholder_path)`, whichever
/// form the input takes.
#[cfg(target_os = "macos")]
fn split_real_placeholder(path: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    if let Some(real_name) = name.strip_suffix(".icloud") {
        (path.with_file_name(real_name), path.to_path_buf())
    } else {
        (
            path.to_path_buf(),
            path.with_file_name(format!("{name}.icloud")),
        )
    }
}

/// Best-effort logical size of a ubiquitous item that may not be
/// downloaded yet, from `NSURLFileSizeKey` / `NSURLTotalFileSizeKey`.
/// Returns the maximum positive value reported, if any. Callers should
/// sanity-check the result (e.g. against a placeholder's physical size)
/// before treating it as the expected download total.
#[cfg(target_os = "macos")]
pub fn expected_file_size(path: &Path) -> Option<u64> {
    use objc2::Message;
    use objc2_foundation::{
        NSArray, NSNumber, NSURL, NSURLFileSizeKey, NSURLTotalFileSizeKey,
    };
    let url = NSURL::from_file_path(path)?;
    // Foundation's resource-key statics are immutable constants.
    unsafe {
        let keys = NSArray::from_retained_slice(&[
            NSURLFileSizeKey.retain(),
            NSURLTotalFileSizeKey.retain(),
        ]);
        let values = url.resourceValuesForKeys_error(&keys).ok()?;
        let mut best: Option<u64> = None;
        for key in [NSURLFileSizeKey, NSURLTotalFileSizeKey] {
            if let Some(obj) = values.objectForKey(key) {
                if let Some(num) = obj.downcast_ref::<NSNumber>() {
                    let v = num.unsignedLongLongValue();
                    if v > 0 {
                        best = Some(best.map_or(v, |b| b.max(v)));
                    }
                }
            }
        }
        best
    }
}

#[cfg(not(target_os = "macos"))]
pub fn expected_file_size(_path: &Path) -> Option<u64> {
    None
}

#[cfg(not(target_os = "macos"))]
pub fn downloading_status(_path: &Path) -> Option<String> {
    None
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn placeholder_plist_metadata_parses_size_and_date() {
        let dir = std::env::temp_dir()
            .join(format!("ripcord-macos-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let placeholder = dir.join("big.bin.icloud");
        std::fs::write(
            &placeholder,
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>NSURLFileSizeKey</key>
    <integer>52428800</integer>
    <key>NSURLContentModificationDateKey</key>
    <date>2026-01-02T03:04:05Z</date>
</dict>
</plist>
"#,
        )
        .unwrap();
        let (size, mtime) = placeholder_plist_metadata(&placeholder).expect("plist metadata");
        assert_eq!(size, 52_428_800);
        let expected = chrono::DateTime::parse_from_rfc3339("2026-01-02T03:04:05Z")
            .unwrap()
            .timestamp();
        assert_eq!(
            mtime.unwrap().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs(),
            expected as u64
        );
        // And through the public entry point.
        let (size2, _) = ubiquitous_metadata(&placeholder).expect("ubiquitous metadata");
        assert_eq!(size2, 52_428_800);
    }
}
