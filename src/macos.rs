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
