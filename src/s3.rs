//! Minimal S3 (and S3-compatible) client with SigV4 signing.
//!
//! Implements just what ripcord needs — `HEAD`, `PUT`, `GET`, `DELETE`,
//! `CopyObject` and `ListObjectsV2` — without pulling in the full AWS SDK.
//! Any S3-compatible endpoint (Backblaze B2, Wasabi, R2, MinIO, a NAS'
//| S3 gateway, ...) works through the `endpoint` configuration setting.

use anyhow::{Context, Result};
use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::Path;

type HmacSha256 = Hmac<Sha256>;

/// Maximum attempts for a retriable S3 request. Deliberately generous:
/// provider throttling (HTTP 503 SlowDown) often clears only after
/// tens of seconds, and a backup run should ride it out.
pub const MAX_ATTEMPTS: usize = 8;

/// Default size above which uploads switch to multipart (64 MiB).
/// Override with `RIPCORD_S3_MULTIPART_THRESHOLD_MB` (mebibytes).
pub const MULTIPART_THRESHOLD_DEFAULT: u64 = 64 * 1024 * 1024;
const MIN_PART_SIZE: u64 = 16 * 1024 * 1024;
const MAX_PARTS: u64 = 9000;

/// A failed S3 attempt, classified for retry decisions.
#[derive(Debug)]
pub(crate) enum Fail {
    /// Transient failure (network error, HTTP 408/429/5xx): retry,
    /// honouring the server-provided `Retry-After` delay when present.
    Retriable(String, Option<std::time::Duration>),
    /// Permanent failure (other HTTP 4xx, local I/O): do not retry.
    Fatal(String),
}

/// Parses a `Retry-After` header value: delta-seconds or HTTP-date.
fn parse_retry_after(value: &str) -> Option<std::time::Duration> {
    let value = value.trim();
    if let Ok(secs) = value.parse::<u64>() {
        return Some(std::time::Duration::from_secs(secs));
    }
    let when = chrono::DateTime::parse_from_rfc2822(value).ok()?;
    let delta = when.signed_duration_since(chrono::Utc::now());
    if delta.num_seconds() > 0 {
        Some(std::time::Duration::from_secs(delta.num_seconds() as u64))
    } else {
        Some(std::time::Duration::ZERO)
    }
}

/// Maps a ureq error to a classified failure for `ctx` (e.g. "PUT key").
fn classify(err: ureq::Error, ctx: &str) -> Fail {
    match err {
        ureq::Error::Status(code, resp) => {
            let retry_after = resp.header("Retry-After").and_then(parse_retry_after);
            let snippet = resp.into_string().unwrap_or_default();
            let snippet: String = snippet.chars().take(400).collect();
            let msg = format!("S3 {ctx} failed: HTTP {code}: {snippet}");
            if code == 408 || code == 429 || code >= 500 {
                Fail::Retriable(msg, retry_after)
            } else {
                Fail::Fatal(msg)
            }
        }
        e => Fail::Retriable(format!("S3 {ctx} failed: {e}"), None),
    }
}

/// Classifies a classified-failure message into a short cause kind for
/// log analysis (`http_503`, `broken_pipe`, `timeout`, …). The cause
/// sits at the *end* of ureq's messages (after the URL), which is why
/// log snippets keep the tail, not the head.
fn error_kind(msg: &str) -> String {
    if let Some(pos) = msg.find("HTTP ") {
        let digits: String = msg[pos + 5..].chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.len() == 3 {
            return format!("http_{digits}");
        }
    }
    let low = msg.to_ascii_lowercase();
    if low.contains("broken pipe") {
        "broken_pipe".to_string()
    } else if low.contains("connection reset") {
        "connection_reset".to_string()
    } else if low.contains("connection refused") {
        "connection_refused".to_string()
    } else if low.contains("timed out") || low.contains("timeout") {
        "timeout".to_string()
    } else if low.contains("failed to lookup") || low.contains("dns") {
        "dns".to_string()
    } else if low.contains("network error") {
        "network".to_string()
    } else if low.contains("tls") || low.contains("ssl") || low.contains("certificate") {
        "tls".to_string()
    } else {
        "other".to_string()
    }
}

/// Last `n` chars of `s` (error causes live at the end of messages).
fn tail_chars(s: &str, n: usize) -> String {
    s.chars().rev().take(n).collect::<String>().chars().rev().collect()
}

/// Runs `op` with retry-on-retriable semantics: production defaults
/// (8 attempts, 500 ms exponential backoff capped at 60 s plus jitter;
/// a server `Retry-After` delay, capped at 180 s, takes precedence).
fn run_with_retry<T, F>(op: F) -> Result<T>
where
    F: FnMut() -> std::result::Result<T, Fail>,
{
    run_with_retry_cfg(op, MAX_ATTEMPTS, std::time::Duration::from_millis(500))
}

fn run_with_retry_cfg<T, F>(
    mut op: F,
    max_attempts: usize,
    base: std::time::Duration,
) -> Result<T>
where
    F: FnMut() -> std::result::Result<T, Fail>,
{
    let mut attempt = 0usize;
    loop {
        attempt += 1;
        match op() {
            Ok(v) => return Ok(v),
            Err(Fail::Fatal(m)) => anyhow::bail!("{m}"),
            Err(Fail::Retriable(m, retry_after)) => {
                if attempt >= max_attempts {
                    anyhow::bail!("{m} (after {attempt} attempts)");
                }
                let exp = base.checked_mul(1u32 << (attempt - 1).min(16)).unwrap_or(base);
                let backoff = match retry_after {
                    Some(d) => d.min(std::time::Duration::from_secs(180)),
                    None => exp.min(std::time::Duration::from_secs(60)),
                };
                let capped = backoff;
                let jitter_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| (d.subsec_nanos() % 250) as u64)
                    .unwrap_or(0);
                std::thread::sleep(capped + std::time::Duration::from_millis(jitter_ms));
            }
        }
    }
}

/// Plans a multipart upload: returns `(part_size, part_count)` when
/// `size` exceeds `threshold`, else `None` (single-part PUT). Part size
/// is at least 16 MiB and grows so the count never exceeds 9 000.
pub fn multipart_plan(size: u64, threshold: u64) -> Option<(u64, u64)> {
    if size <= threshold {
        return None;
    }
    let mib = 1024 * 1024;
    let mut part = size.div_ceil(MAX_PARTS);
    part = part.max(MIN_PART_SIZE);
    part = part.div_ceil(mib) * mib;
    let count = size.div_ceil(part);
    Some((part, count))
}

/// Upper bound on the stored size of an age ciphertext for
/// `plaintext_size` bytes of input: the age header plus one 64-byte
/// authentication tag per 64 KiB chunk, generously bounded. Shared by
/// upload planning and the stored-size sanity check so both agree on
/// what "plausible ciphertext size" means.
pub(crate) fn ciphertext_upper_bound(plaintext_size: u64) -> u64 {
    let chunks = plaintext_size / 65536 + 1;
    plaintext_size
        .saturating_add(8192)
        .saturating_add(64u64.saturating_mul(chunks))
}

/// Multipart threshold from `RIPCORD_S3_MULTIPART_THRESHOLD_MB`.
pub(crate) fn multipart_threshold() -> u64 {
    match std::env::var("RIPCORD_S3_MULTIPART_THRESHOLD_MB") {
        Ok(v) => v.trim().parse::<u64>().map(|mb| mb * 1024 * 1024).unwrap_or(MULTIPART_THRESHOLD_DEFAULT),
        Err(_) => MULTIPART_THRESHOLD_DEFAULT,
    }
}

/// Escapes XML text content.
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Percent-encodes one URI segment (RFC 3986 unreserved set kept).
pub fn uri_encode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Encodes a full key path, preserving `/` separators.
pub fn uri_encode_key(key: &str) -> String {
    key.split('/').map(uri_encode_segment).collect::<Vec<_>>().join("/")
}

/// Computes the hex SHA-256 of a file.
pub fn sha256_file(path: &Path) -> Result<String> {
    let mut f = std::fs::File::open(path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Computes the hex SHA-256 of bytes.
pub fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

fn hmac(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

/// Derives the SigV4 signing key.
fn signing_key(secret: &str, date: &str, region: &str) -> Vec<u8> {
    let k_date = hmac(format!("AWS4{secret}").as_bytes(), date.as_bytes());
    let k_region = hmac(&k_date, region.as_bytes());
    let k_service = hmac(&k_region, b"s3");
    hmac(&k_service, b"aws4_request")
}

/// Canonical query string per SigV4: encode each key/value, then
/// sort by the encoded pair (sorting raw values first gives a
/// different order whenever encoding changes the leading byte).
fn canonical_query_string(query: &[(String, String)]) -> String {
    let mut encoded: Vec<(String, String)> = query
        .iter()
        .map(|(k, v)| (uri_encode_segment(k), uri_encode_segment(v)))
        .collect();
    encoded.sort();
    encoded
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

/// Builds the `Authorization` header value for a signed request.
///
/// `headers` must be `(name, value)` pairs with lowercase names, already
/// including `host`, `x-amz-content-sha256` and `x-amz-date`; they are
/// sorted here as SigV4 requires.
#[allow(clippy::too_many_arguments)]
pub fn authorization_header(
    method: &str,
    canonical_uri: &str,
    query: &[(String, String)],
    headers: &[(String, String)],
    payload_hash: &str,
    access_key: &str,
    secret_key: &str,
    region: &str,
    amz_date: &str,
    date_stamp: &str,
) -> String {
    let canonical_query = canonical_query_string(query);
    let mut sorted_headers: Vec<(String, String)> = headers.to_vec();
    sorted_headers.sort();
    let canonical_headers = sorted_headers
        .iter()
        .map(|(k, v)| format!("{k}:{}\n", v.trim()))
        .collect::<String>();
    let signed_headers = sorted_headers.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>().join(";");
    let canonical_request = format!(
        "{method}\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}"
    );
    let scope = format!("{date_stamp}/{region}/s3/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        sha256_hex(canonical_request.as_bytes())
    );
    let key = signing_key(secret_key, date_stamp, region);
    let signature = hex::encode(hmac(&key, string_to_sign.as_bytes()));
    format!("AWS4-HMAC-SHA256 Credential={access_key}/{scope}, SignedHeaders={signed_headers}, Signature={signature}")
}

/// An S3 client bound to one bucket.
///
/// `Debug` is implemented manually to redact credentials: the
/// derived form would print `access_key`, `secret_key` and any
/// session token if the client were ever logged accidentally.
#[derive(Clone)]
pub struct S3Client {
    /// Base endpoint without trailing slash, e.g. `https://s3.eu-central-1.amazonaws.com`.
    pub endpoint: String,
    /// Bucket name.
    pub bucket: String,
    /// Region.
    pub region: String,
    /// Key prefix (no leading/trailing slash normalization guarantees).
    pub prefix: String,
    /// Access key id.
    pub access_key: String,
    /// Secret access key.
    pub secret_key: String,
    /// Optional session token.
    pub session_token: Option<String>,
    /// Optional server-side encryption header value, e.g. `AES256`.
    pub server_side_encryption: Option<String>,
    /// Shared HTTP agent: pooling + keep-alive, so requests reuse warm
    /// TCP/TLS connections instead of paying a full handshake each.
    pub agent: ureq::Agent,
}

impl std::fmt::Debug for S3Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3Client")
            .field("endpoint", &self.endpoint)
            .field("bucket", &self.bucket)
            .field("region", &self.region)
            .field("prefix", &self.prefix)
            .field("credentials", &"<redacted>")
            .field("server_side_encryption", &self.server_side_encryption)
            .finish()
    }
}

/// Parallel part-upload worker count from
/// `RIPCORD_S3_UPLOAD_WORKERS` (default 4, clamp 1..=16).
fn upload_workers() -> usize {
    std::env::var("RIPCORD_S3_UPLOAD_WORKERS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(4)
        .clamp(1, 16)
}

/// Maximum age of local multipart state: resume JSON older than this is
/// not resumed, and staged ciphertext / staging temporaries older than
/// this are cleaned up as stale.
pub(crate) const RESUME_MAX_AGE_SECS: u64 = 7 * 86_400;

/// Persisted resume state for one multipart upload (local cache file).
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct ResumeState {
    /// Full destination key.
    pub key: String,
    /// Server-side upload id.
    pub upload_id: String,
    /// Part size in bytes.
    pub part_size: u64,
    /// Source fingerprint (size:mtime-secs:content-sha256) this
    /// state belongs to. The content hash is essential: size+mtime
    /// alone collide for same-size edits within one second (or with
    /// a preserved timestamp) and would silently mix parts from two
    /// different file versions into one resumed upload.
    pub fingerprint: String,
    /// Unix seconds when the upload was created.
    pub created_unix: u64,
    /// Completed parts as `(part_number, etag)` pairs.
    pub parts: Vec<(u64, String)>,
}

/// Where/how to persist resume state for an upload.
pub struct ResumeSpec {
    /// State file path.
    pub path: std::path::PathBuf,
    /// Source fingerprint the state is valid for.
    pub fingerprint: String,
}

fn persist_resume_state(path: &Path, state: &ResumeState) -> Result<()> {
    use std::io::Write as _;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let (tmp, mut f) = crate::dest::create_temp_sibling(&parent, ".ripcord-resume-")?;
    let result = (|| -> Result<()> {
        f.write_all(serde_json::to_string(state)?.as_bytes())?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Resume identity of a source file: size, mtime (seconds) and the
/// SHA-256 of its content (see `ResumeState::fingerprint`).
fn resume_fingerprint(size: u64, mtime_secs: u64, content_sha256: &str) -> String {
    format!("{size}:{mtime_secs}:{content_sha256}")
}

/// Whether server-reported resumed parts are consistent with a
/// `part_size` multipart layout of a single file version: strictly
/// increasing part numbers ≥ 1, every part except the last exactly
/// `part_size`, and the last between 1 and `part_size` bytes. An
/// empty list is plausible (nothing uploaded yet).
fn resumed_parts_plausible(parts: &[(u64, String, u64)], part_size: u64) -> bool {
    if parts.is_empty() {
        return true;
    }
    let mut sorted: Vec<(u64, u64)> = parts.iter().map(|(n, _, s)| (*n, *s)).collect();
    sorted.sort_by_key(|(n, _)| *n);
    if sorted.iter().any(|(n, _)| *n == 0) {
        return false;
    }
    if sorted.windows(2).any(|w| w[1].0 <= w[0].0) {
        return false;
    }
    let last = sorted.len() - 1;
    for (i, (_, size)) in sorted.iter().enumerate() {
        if i < last {
            if *size != part_size {
                return false;
            }
        } else if *size == 0 || *size > part_size {
            return false;
        }
    }
    true
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Directory holding local multipart state: resume JSON, staged
/// ciphertext and their temporaries.
fn multipart_dir() -> std::path::PathBuf {
    crate::photos::cache_dir().join("multipart")
}

/// Removes stale ciphertext staging leftovers (`*.cipher` and
/// `.ripcord-cipher-*` entries) from [`multipart_dir`]. Best-effort:
/// fresh entries and unrelated files are never touched.
pub(crate) fn cleanup_stale_ciphertext_staging() {
    cleanup_stale_ciphertext_staging_in(&multipart_dir());
}

/// Testable core of [`cleanup_stale_ciphertext_staging`]: removes the
/// matching entries in `dir` whose mtime is at least
/// [`RESUME_MAX_AGE_SECS`] old. Entries whose metadata or mtime cannot
/// be read are kept: never delete what cannot be proven stale.
fn cleanup_stale_ciphertext_staging_in(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.ends_with(".cipher") && !name.starts_with(".ripcord-cipher-") {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let stale = metadata
            .modified()
            .map(|t| {
                t.elapsed()
                    .map(|d| d.as_secs() >= RESUME_MAX_AGE_SECS)
                    .unwrap_or(false)
            })
            .unwrap_or(false);
        if !stale {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            let _ = std::fs::remove_dir_all(&path);
        } else {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// A streaming multipart upload session with parallel part upload.
///
/// Bytes written through [`std::io::Write`] are buffered into
/// `part_size` parts and handed to a small worker pool through a
/// bounded channel (backpressure in `write`); [`MultipartUpload::finish`]
/// flushes the final partial part, drains the pool, and completes the
/// upload with parts listed in ascending part-number order.
/// `on_progress` receives cumulative uploaded bytes as parts finish.
///
/// With a [`ResumeSpec`], completed parts are persisted to a local
/// state file and the server-side upload is kept open on failure, so a
/// later run of the same (unchanged) source file resumes instead of
/// restarting — plain uploads only in practice: encrypted streams use
/// a fresh random age stream per attempt and cannot resume parts.
///
/// Dropping the session without `finish` leaves the upload incomplete;
/// call [`MultipartUpload::abort`] on error paths if it should be
/// discarded immediately.
pub(crate) struct MultipartUpload {
    client: S3Client,
    key: String,
    upload_id: String,
    part_size: u64,
    buffer: Vec<u8>,
    next_number: u64,
    tx: Option<std::sync::mpsc::SyncSender<(u64, Vec<u8>)>>,
    results_rx: Option<std::sync::mpsc::Receiver<(u64, String)>>,
    workers: Vec<std::thread::JoinHandle<()>>,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    error: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    uploaded: std::sync::Arc<std::sync::atomic::AtomicU64>,
    on_progress: Option<crate::dest::ProgressHandle>,
    resumed_parts: Vec<(u64, String)>,
    skip_parts: std::collections::HashSet<u64>,
    resume_state: Option<std::sync::Arc<std::sync::Mutex<ResumeState>>>,
    resume_path: Option<std::path::PathBuf>,
}

impl MultipartUpload {
    /// Creates (or resumes, when `resume` matches a live server-side
    /// upload) a multipart upload. `extra` headers (e.g. content type,
    /// SSE) are sent on the create request and apply to the completed
    /// object.
    pub fn new(
        client: S3Client,
        key: &str,
        extra: &[(String, String)],
        part_size: u64,
        on_progress: Option<crate::dest::ProgressHandle>,
        resume: Option<ResumeSpec>,
    ) -> Result<Self> {
        // Resume attempt: a fresh-enough local state whose upload the
        // server still knows. Server part list is authoritative.
        let mut resumed_parts: Vec<(u64, String)> = Vec::new();
        let mut skip_parts: std::collections::HashSet<u64> = std::collections::HashSet::new();
        let mut upload_id_opt: Option<String> = None;
        let mut state_arc: Option<std::sync::Arc<std::sync::Mutex<ResumeState>>> = None;
        if let Some(spec) = &resume {
            if let Ok(text) = std::fs::read_to_string(&spec.path) {
                if let Ok(st) = serde_json::from_str::<ResumeState>(&text) {
                    let fresh = now_unix().saturating_sub(st.created_unix) < RESUME_MAX_AGE_SECS;
                    if fresh
                        && st.part_size == part_size
                        && st.fingerprint == spec.fingerprint
                        && st.key == key
                    {
                        match client.list_parts(key, &st.upload_id) {
                            Ok(server_parts) if resumed_parts_plausible(&server_parts, part_size) => {
                                for (n, etag, _size) in server_parts {
                                    skip_parts.insert(n);
                                    resumed_parts.push((n, etag));
                                }
                                upload_id_opt = Some(st.upload_id.clone());
                                state_arc = Some(std::sync::Arc::new(std::sync::Mutex::new(st)));
                            }
                            // Server state implausible for this part
                            // layout (mixed versions) or gone: discard
                            // the old upload below and start fresh.
                            _ => {
                                // Upload expired/gone server-side: discard it.
                                let _ = client.request(
                                    "DELETE", key,
                                    &[("uploadId".to_string(), st.upload_id.clone())],
                                    &[], &sha256_hex(b""), None, None,
                                );
                            }
                        }
                    }
                }
            }
        }
        let upload_id = match upload_id_opt {
            Some(id) => id,
            None => {
                let resp = client.request(
                    "POST", key,
                    &[("uploads".to_string(), String::new())],
                    extra, &sha256_hex(b""), None, None,
                )?;
                let xml = resp.into_string().unwrap_or_default();
                let id = extract_first(&xml, "UploadId").with_context(|| {
                    format!("S3 CreateMultipartUpload for {key} returned no UploadId: {xml}")
                })?;
                if let Some(spec) = &resume {
                    let st = ResumeState {
                        key: key.to_string(),
                        upload_id: id.clone(),
                        part_size,
                        fingerprint: spec.fingerprint.clone(),
                        created_unix: now_unix(),
                        parts: Vec::new(),
                    };
                    let _ = persist_resume_state(&spec.path, &st);
                    state_arc = Some(std::sync::Arc::new(std::sync::Mutex::new(st)));
                }
                id
            }
        };

        // Bound total in-flight + queued part memory (~512 MiB worst
        // case): reduce parallelism for very large parts.
        let requested = upload_workers();
        let by_memory = ((256 * 1024 * 1024) / part_size.max(1)) as usize;
        let effective = requested.min(by_memory.max(1)).max(1);
        let (tx, rx) = std::sync::mpsc::sync_channel::<(u64, Vec<u8>)>(effective * 2);
        let (res_tx, res_rx) = std::sync::mpsc::channel::<(u64, String)>();
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let error = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
        let uploaded = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let task_rx = std::sync::Arc::new(std::sync::Mutex::new(rx));
        let resume_path: Option<std::path::PathBuf> =
            resume.as_ref().map(|s| s.path.clone());
        let mut workers = Vec::new();
        for _ in 0..effective {
            let rx = std::sync::Arc::clone(&task_rx);
            let res = res_tx.clone();
            let client_w = client.clone();
            let key_w = key.to_string();
            let upload_id_w = upload_id.clone();
            let cancel_w = std::sync::Arc::clone(&cancel);
            let error_w = std::sync::Arc::clone(&error);
            let uploaded_w = std::sync::Arc::clone(&uploaded);
            let progress_w = on_progress.clone();
            let state_w = state_arc.clone();
            let path_w = resume_path.clone();
            workers.push(std::thread::spawn(move || loop {
                let part = match rx.lock() {
                    Ok(guard) => guard.recv(),
                    Err(_) => break,
                };
                let Ok((number, bytes)) = part else {
                    break;
                };
                if cancel_w.load(std::sync::atomic::Ordering::Relaxed) {
                    continue;
                }
                let resp = client_w.request(
                    "PUT", &key_w,
                    &[
                        ("partNumber".to_string(), number.to_string()),
                        ("uploadId".to_string(), upload_id_w.clone()),
                    ],
                    &[], &sha256_hex(&bytes), None, Some(&bytes),
                );
                match resp {
                    Ok(r) => {
                        let etag = r.header("ETag").unwrap_or("").to_string();
                        let total = uploaded_w.fetch_add(
                            bytes.len() as u64,
                            std::sync::atomic::Ordering::Relaxed,
                        ) + bytes.len() as u64;
                        if let Some(cb) = &progress_w {
                            cb(total);
                        }
                        if let (Some(state), Some(path)) = (&state_w, &path_w) {
                            if let Ok(mut guard) = state.lock() {
                                guard.parts.push((number, etag.clone()));
                                let _ = persist_resume_state(path, &guard);
                            }
                        }
                        let _ = res.send((number, etag));
                    }
                    Err(e) => {
                        if let Ok(mut slot) = error_w.lock() {
                            if slot.is_none() {
                                *slot = Some(format!("{e:#}"));
                            }
                        }
                        cancel_w.store(true, std::sync::atomic::Ordering::Relaxed);
                        break;
                    }
                }
            }));
        }
        drop(res_tx);
        Ok(MultipartUpload {
            client,
            key: key.to_string(),
            upload_id,
            part_size,
            buffer: Vec::with_capacity(part_size as usize),
            next_number: 0,
            tx: Some(tx),
            results_rx: Some(res_rx),
            workers,
            cancel,
            error,
            uploaded,
            on_progress,
            resumed_parts,
            skip_parts,
            resume_state: state_arc,
            resume_path,
        })
    }

    fn abort_delete(&self) {
        let _ = self.client.request(
            "DELETE", &self.key,
            &[("uploadId".to_string(), self.upload_id.clone())],
            &[], &sha256_hex(b""), None, None,
        );
    }

    /// The first worker failure, if any — this is the real cause behind
    /// a cancellation, unlike the generic "cancelled" message.
    fn failure_error(&self) -> std::io::Error {
        let msg = self
            .error
            .lock()
            .ok()
            .and_then(|s| s.clone())
            .unwrap_or_else(|| "multipart upload cancelled".to_string());
        std::io::Error::new(std::io::ErrorKind::BrokenPipe, msg)
    }

    /// Stops the workers and joins them. With resume state the
    /// server-side upload and its local state file are kept so a later
    /// run can resume; without one the upload is deleted server-side.
    /// Returns the first worker error, if any, so callers can surface
    /// the real cause instead of a generic cancellation.
    pub fn abort(&mut self) -> Option<String> {
        self.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        self.tx.take();
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
        if self.resume_state.is_none() {
            self.abort_delete();
            if let Some(p) = &self.resume_path {
                let _ = std::fs::remove_file(p);
            }
        }
        self.error.lock().ok().and_then(|s| s.clone())
    }

    /// Flushes the final partial part (if any), drains the worker pool,
    /// and completes the upload. On any part failure the first worker
    /// error is returned; the server-side upload is aborted unless it
    /// is resumable (then it is left open for the next run).
    pub fn finish(mut self) -> Result<()> {
        if !self.buffer.is_empty() {
            let part = std::mem::take(&mut self.buffer);
            self.next_number += 1;
            let number = self.next_number;
            if let Some(tx) = &self.tx {
                let _ = tx.send((number, part));
            }
        }
        self.tx.take();
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
        if let Some(msg) = self.error.lock().map(|s| s.clone()).unwrap_or_default() {
            if self.resume_state.is_none() {
                self.abort_delete();
            }
            anyhow::bail!("{msg}");
        }
        let mut parts: Vec<(u64, String)> = std::mem::take(&mut self.resumed_parts);
        if let Some(rx) = self.results_rx.take() {
            parts.extend(rx);
        }
        parts.sort_by_key(|(number, _)| *number);
        parts.dedup_by_key(|(number, _)| *number);
        if parts.is_empty() {
            self.abort_delete();
            anyhow::bail!("multipart upload for {} finished with no parts", self.key);
        }
        let mut xml =
            String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?><CompleteMultipartUpload>");
        for (number, etag) in &parts {
            xml.push_str(&format!(
                "<Part><PartNumber>{number}</PartNumber><ETag>{}</ETag></Part>",
                xml_escape(etag)
            ));
        }
        xml.push_str("</CompleteMultipartUpload>");
        let resp = self.client.request(
            "POST", &self.key,
            &[("uploadId".to_string(), self.upload_id.clone())],
            &[], &sha256_hex(xml.as_bytes()), None, Some(xml.as_bytes()),
        )?;
        let body = resp.into_string().unwrap_or_default();
        if body.contains("<Error>") {
            anyhow::bail!("S3 CompleteMultipartUpload for {} failed: {body}", self.key);
        }
        if let Some(p) = &self.resume_path {
            let _ = std::fs::remove_file(p);
        }
        Ok(())
    }
}

impl std::io::Write for MultipartUpload {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(self.failure_error());
        }
        self.buffer.extend_from_slice(buf);
        while self.buffer.len() >= self.part_size as usize {
            if self.cancel.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(self.failure_error());
            }
            let part: Vec<u8> = self.buffer.drain(..self.part_size as usize).collect();
            self.next_number += 1;
            let number = self.next_number;
            if self.skip_parts.contains(&number) {
                // Already uploaded by a previous attempt: account the
                // bytes and move on without re-sending.
                let total = self.uploaded.fetch_add(
                    part.len() as u64,
                    std::sync::atomic::Ordering::Relaxed,
                ) + part.len() as u64;
                if let Some(cb) = &self.on_progress {
                    cb(total);
                }
                continue;
            }
            let tx = self
                .tx
                .as_ref()
                .expect("part sender is taken only by finish/abort");
            tx.send((number, part)).map_err(|_| self.failure_error())?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl S3Client {
    /// Builds the full key for a destination-relative path.
    pub fn key_for(&self, rel: &str) -> String {
        let rel = rel.trim_start_matches('/');
        if self.prefix.is_empty() {
            rel.to_string()
        } else {
            format!("{}/{}", self.prefix.trim_matches('/'), rel)
        }
    }

    fn url_for(&self, key: &str) -> String {
        format!(
            "{}/{}/{}",
            self.endpoint.trim_end_matches('/'),
            uri_encode_segment(&self.bucket),
            uri_encode_key(key)
        )
    }

    fn host(&self) -> String {
        let e = self.endpoint.trim_end_matches('/');
        e.split("://").nth(1).unwrap_or(e).split('/').next().unwrap_or(e).to_string()
    }

    /// Signs and performs a request. `payload_hash` signs the body;
    /// `body_file` streams the request body from disk when `Some`.
    /// Signs and performs a request with retry-on-transient-failure.
    /// `payload_hash` signs the body; `body_file` streams the request
    /// body from disk when `Some`.
    #[allow(clippy::too_many_arguments)]
    fn request(
        &self,
        method: &str,
        key: &str,
        query: &[(String, String)],
        extra_headers: &[(String, String)],
        payload_hash: &str,
        body_file: Option<&Path>,
        body_bytes: Option<&[u8]>,
    ) -> Result<ureq::Response> {
        let log_key = if query.is_empty() {
            key.to_string()
        } else {
            format!(
                "{}?{}",
                key,
                query
                    .iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect::<Vec<_>>()
                    .join("&")
            )
        };
        let body_bytes_len: Option<u64> = body_bytes
            .map(|b| b.len() as u64)
            .or_else(|| body_file.and_then(|p| std::fs::metadata(p).ok()).map(|m| m.len()));
        let mut attempt = 0usize;
        run_with_retry(|| {
            attempt += 1;
            let started = std::time::Instant::now();
            let result = self.request_once(
                method, key, query, extra_headers, payload_hash, body_file, body_bytes,
            );
            let ms = started.elapsed().as_millis() as u64;
            match &result {
                Ok(_) => crate::log::debug(
                    "s3_attempt",
                    serde_json::json!({"method": method, "key": log_key, "attempt": attempt, "ms": ms, "bytes": body_bytes_len, "outcome": "ok"}),
                ),
                Err(Fail::Retriable(m, _)) => crate::log::debug(
                    "s3_attempt",
                    serde_json::json!({"method": method, "key": log_key, "attempt": attempt, "ms": ms, "bytes": body_bytes_len, "outcome": "retryable", "error_kind": error_kind(m), "error": tail_chars(m, 240)}),
                ),
                Err(Fail::Fatal(m)) => crate::log::warn(
                    "s3_attempt_failed",
                    serde_json::json!({"method": method, "key": log_key, "attempt": attempt, "ms": ms, "bytes": body_bytes_len, "error_kind": error_kind(m), "error": tail_chars(m, 300)}),
                ),
            }
            result
        })
    }

    /// Signs an S3 request with SigV4: builds the signed header list
    /// (host, payload hash, date, optional session token, extra
    /// headers) and the `Authorization` value derived from it.
    #[allow(clippy::too_many_arguments)]
    fn sign(
        &self,
        method: &str,
        canonical_uri: &str,
        query: &[(String, String)],
        extra_headers: &[(String, String)],
        payload_hash: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> (Vec<(String, String)>, String) {
        let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
        let date_stamp = now.format("%Y%m%d").to_string();
        let mut headers: Vec<(String, String)> = vec![
            ("host".to_string(), self.host()),
            ("x-amz-content-sha256".to_string(), payload_hash.to_string()),
            ("x-amz-date".to_string(), amz_date.clone()),
        ];
        if let Some(token) = &self.session_token {
            headers.push(("x-amz-security-token".to_string(), token.clone()));
        }
        for (k, v) in extra_headers {
            headers.push((k.to_lowercase(), v.clone()));
        }
        let auth = authorization_header(
            method,
            canonical_uri,
            query,
            &headers,
            payload_hash,
            &self.access_key,
            &self.secret_key,
            &self.region,
            &amz_date,
            &date_stamp,
        );
        (headers, auth)
    }

    #[allow(clippy::too_many_arguments)]
    fn request_once(
        &self,
        method: &str,
        key: &str,
        query: &[(String, String)],
        extra_headers: &[(String, String)],
        payload_hash: &str,
        body_file: Option<&Path>,
        body_bytes: Option<&[u8]>,
    ) -> std::result::Result<ureq::Response, Fail> {
        let canonical_uri = format!("/{}/{}", uri_encode_segment(&self.bucket), uri_encode_key(key));
        let (headers, auth) = self.sign(
            method,
            &canonical_uri,
            query,
            extra_headers,
            payload_hash,
            chrono::Utc::now(),
        );
        let mut url = self.url_for(key);
        if !query.is_empty() {
            let qs = query
                .iter()
                .map(|(k, v)| format!("{}={}", uri_encode_segment(k), uri_encode_segment(v)))
                .collect::<Vec<_>>()
                .join("&");
            url = format!("{url}?{qs}");
        }
        let mut req = match method {
            "GET" => self.agent.get(&url),
            "HEAD" => self.agent.head(&url),
            "PUT" => self.agent.put(&url),
            "POST" => self.agent.post(&url),
            "DELETE" => self.agent.delete(&url),
            other => return Err(Fail::Fatal(format!("unsupported S3 method {other}"))),
        };
        for (k, v) in &headers {
            if k != "host" {
                req = req.set(k, v);
            }
        }
        req = req.set("Authorization", &auth);
        let resp = if let Some(path) = body_file {
            let file = std::fs::File::open(path)
                .map_err(|e| Fail::Fatal(format!("cannot open {}: {e}", path.display())))?;
            let len = file
                .metadata()
                .map_err(|e| Fail::Fatal(format!("cannot stat {}: {e}", path.display())))?
                .len();
            req.set("Content-Length", &len.to_string()).send(file)
        } else if let Some(bytes) = body_bytes {
            req.send_bytes(bytes)
        } else {
            req.call()
        };
        resp.map_err(|e| classify(e, &format!("{method} {key}")))
    }

    /// Returns the size of an object, or `None` when it does not exist.
    pub fn head_size(&self, rel_key: &str) -> Result<Option<u64>> {
        let key = self.key_for(rel_key);
        match self.request("HEAD", &key, &[], &[], &sha256_hex(b""), None, None) {
            Ok(resp) => Ok(resp.header("Content-Length").and_then(|v| v.parse::<u64>().ok())),
            Err(e) => {
                let msg = format!("{e:#}");
                if msg.contains("HTTP 404") {
                    Ok(None)
                } else {
                    Err(e)
                }
            }
        }
    }

    /// Lists parts of an in-progress multipart upload:
    /// `(part_number, etag, size)` triples in server order.
    pub fn list_parts(&self, key: &str, upload_id: &str) -> Result<Vec<(u64, String, u64)>> {
        // ListParts is paginated (1000 parts per page by default):
        // follow IsTruncated/NextPartNumberMarker until exhausted.
        let mut out = Vec::new();
        let mut marker: Option<String> = None;
        loop {
            let mut query = vec![("uploadId".to_string(), upload_id.to_string())];
            if let Some(m) = &marker {
                query.push(("part-number-marker".to_string(), m.clone()));
            }
            let resp = self.request("GET", key, &query, &[], &sha256_hex(b""), None, None)?;
            let xml = resp.into_string().unwrap_or_default();
            for segment in xml.split("<Part>") {
                let Some(number) = extract_first(segment, "PartNumber")
                    .and_then(|v| v.trim().parse::<u64>().ok())
                else {
                    continue;
                };
                let etag = extract_first(segment, "ETag").unwrap_or_default();
                let size = extract_first(segment, "Size")
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    .unwrap_or(0);
                out.push((number, etag, size));
            }
            let truncated = extract_first(&xml, "IsTruncated")
                .map(|v| v.trim() == "true")
                .unwrap_or(false);
            if !truncated {
                break;
            }
            let next = extract_first(&xml, "NextPartNumberMarker")
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty());
            match next {
                Some(m) if marker.as_deref() != Some(m.as_str()) => marker = Some(m),
                _ => anyhow::bail!("S3 ListParts for {key} is truncated but has no usable NextPartNumberMarker"),
            }
        }
        out.sort_by_key(|(n, _, _)| *n);
        out.dedup_by_key(|(n, _, _)| *n);
        Ok(out)
    }

    /// Local resume-state location for a multipart upload of `key`
    /// (full key) for source fingerprint `fingerprint`.
    pub fn resume_path_for(&self, key: &str, fingerprint: &str) -> ResumeSpec {
        ResumeSpec {
            path: multipart_dir().join(format!("{}.json", self.resume_digest(key, fingerprint))),
            fingerprint: fingerprint.to_string(),
        }
    }

    /// Local staging location for the ciphertext of a multipart upload
    /// of `key` (full key) for source fingerprint `fingerprint`: the
    /// same digest as [`S3Client::resume_path_for`] with a `.cipher`
    /// extension, so ciphertext and resume state of one upload always
    /// live next to each other.
    // Wired into the encrypted upload path by the follow-up task.
    #[allow(dead_code)]
    pub(crate) fn staging_path_for(&self, key: &str, fingerprint: &str) -> std::path::PathBuf {
        multipart_dir().join(format!("{}.cipher", self.resume_digest(key, fingerprint)))
    }

    /// Stable digest identifying one source version of an upload:
    /// endpoint, bucket, key and source fingerprint.
    fn resume_digest(&self, key: &str, fingerprint: &str) -> String {
        sha256_hex(
            format!("{}|{}|{}|{}", self.endpoint, self.bucket, key, fingerprint).as_bytes(),
        )
    }

    /// Uploads a local file to a destination-relative key. Files above
    /// the multipart threshold use S3 multipart upload (with per-part
    /// retry); smaller files use a single PUT.
    pub fn put_file(&self, rel_key: &str, local_path: &Path) -> Result<()> {
        self.put_file_progress(rel_key, local_path, None)
    }

    /// Like [`S3Client::put_file`], reporting cumulative uploaded bytes
    /// through `progress` (per completed part for multipart uploads;
    /// once at the end for single-part uploads). Multipart uploads are
    /// resumable: completed parts are persisted locally and a later
    /// run of the same unchanged source file skips re-uploading them.
    pub fn put_file_progress(
        &self,
        rel_key: &str,
        local_path: &Path,
        progress: Option<crate::dest::ProgressHandle>,
    ) -> Result<()> {
        let key = self.key_for(rel_key);
        let mut extra = vec![("content-type".to_string(), "binary/octet-stream".to_string())];
        if let Some(sse) = &self.server_side_encryption {
            extra.push(("x-amz-server-side-encryption".to_string(), sse.clone()));
        }
        let metadata = std::fs::metadata(local_path)
            .with_context(|| format!("cannot stat {}", local_path.display()))?;
        let size = metadata.len();
        if let Some((part_size, _count)) = multipart_plan(size, multipart_threshold()) {
            let mtime_secs = metadata
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            // Content hash in the fingerprint: a same-size edit
            // within the same second (or with a preserved timestamp)
            // must never resume parts of the previous version.
            let content_sha256 = sha256_file(local_path)?;
            let fingerprint = resume_fingerprint(size, mtime_secs, &content_sha256);
            let resume = self.resume_path_for(&key, &fingerprint);
            let mut session = MultipartUpload::new(
                self.clone(), &key, &extra, part_size, progress, Some(resume),
            )?;
            let result = (|| -> Result<()> {
                let mut reader = std::io::BufReader::new(
                    std::fs::File::open(local_path)
                        .with_context(|| format!("cannot open {}", local_path.display()))?,
                );
                std::io::copy(&mut reader, &mut session)?;
                Ok(())
            })();
            return match result {
                Ok(()) => session.finish(),
                Err(e) => {
                    let cause = session.abort();
                    Err(match cause {
                        Some(c) if !format!("{e:#}").contains(&c) => {
                            e.context(format!("multipart worker error: {c}"))
                        }
                        _ => e,
                    })
                }
            };
        }
        let payload_hash = sha256_file(local_path)?;
        self.request("PUT", &key, &[], &extra, &payload_hash, Some(local_path), None)?;
        if let Some(cb) = progress {
            cb(size);
        }
        Ok(())
    }

    /// Uploads in-memory bytes to a destination-relative key.
    pub fn put_bytes(&self, rel_key: &str, bytes: &[u8]) -> Result<()> {
        let key = self.key_for(rel_key);
        let payload_hash = sha256_hex(bytes);
        self.request("PUT", &key, &[], &[], &payload_hash, None, Some(bytes))?;
        Ok(())
    }

    /// Downloads an object fully into memory (state/manifest sized).
    pub fn get_bytes(&self, rel_key: &str) -> Result<Option<Vec<u8>>> {
        let key = self.key_for(rel_key);
        match self.request("GET", &key, &[], &[], &sha256_hex(b""), None, None) {
            Ok(resp) => {
                let mut buf = Vec::new();
                let mut reader = resp.into_reader();
                reader.read_to_end(&mut buf).context("reading S3 object")?;
                Ok(Some(buf))
            }
            Err(e) => {
                // Match the HTTP status specifically (as head_size
                // does): an error body merely mentioning "404" must
                // not be mistaken for a missing object.
                let msg = format!("{e:#}");
                if msg.contains("HTTP 404") {
                    Ok(None)
                } else {
                    Err(e)
                }
            }
        }
    }

    /// Downloads an object to a local file (streaming).
    pub fn get_to_file(&self, rel_key: &str, dest: &Path) -> Result<()> {
        self.get_to_file_progress(rel_key, dest, None)
    }

    /// Downloads an object to a local file, reporting cumulative
    /// downloaded bytes through `progress` as chunks arrive (live
    /// per-file restore progress).
    pub fn get_to_file_progress(
        &self,
        rel_key: &str,
        dest: &Path,
        progress: Option<crate::dest::ProgressHandle>,
    ) -> Result<()> {
        use std::io::Write;
        let key = self.key_for(rel_key);
        let resp = self.request("GET", &key, &[], &[], &sha256_hex(b""), None, None)?;
        let expected = resp
            .header("Content-Length")
            .and_then(|v| v.trim().parse::<u64>().ok());
        let mut reader = resp.into_reader();
        let mut out = std::fs::File::create(dest)
            .with_context(|| format!("cannot create {}", dest.display()))?;
        let mut buf = [0u8; 256 * 1024];
        let mut total: u64 = 0;
        loop {
            let n = match reader.read(&mut buf) {
                Ok(n) => n,
                Err(e) => {
                    // A body that ends early surfaces here with a
                    // generic transport error; if we know the
                    // advertised length, report it as a truncated
                    // download with the byte counts instead.
                    if let Some(exp) = expected.filter(|&exp| total < exp) {
                        crate::dest::ensure_complete_download(Some(exp), total, &key)?;
                    }
                    return Err(e).context("S3 download failed");
                }
            };
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n])
                .with_context(|| format!("cannot write {}", dest.display()))?;
            total += n as u64;
            if let Some(cb) = &progress {
                cb(total);
            }
        }
        crate::dest::ensure_complete_download(expected, total, &key)
    }

    /// Deletes an object.
    pub fn delete(&self, rel_key: &str) -> Result<()> {
        let key = self.key_for(rel_key);
        self.request("DELETE", &key, &[], &[], &sha256_hex(b""), None, None)?;
        Ok(())
    }

    /// Copies an object server-side.
    pub fn copy(&self, src_rel: &str, dst_rel: &str) -> Result<()> {
        let src_key = self.key_for(src_rel);
        let dst_key = self.key_for(dst_rel);
        let source = format!("/{}/{}", uri_encode_segment(&self.bucket), uri_encode_key(&src_key));
        let resp = self.request(
            "PUT", &dst_key, &[],
            &[("x-amz-copy-source".to_string(), source)],
            &sha256_hex(b""), None, None,
        )?;
        // S3 CopyObject can report failure with HTTP 200 and an
        // embedded <Error> document (unlike most operations).
        // Callers may delete the source right after a copy, so a
        // lied-about success here would lose data.
        let body = resp.into_string().unwrap_or_default();
        if body.contains("<Error>") || body.contains("<Code>") {
            anyhow::bail!("S3 CopyObject {src_key} -> {dst_key} failed: {body}");
        }
        Ok(())
    }

    /// Lists all keys under a destination-relative prefix (relative keys
    /// are returned, without the configured bucket prefix).
    pub fn list_keys(&self, rel_prefix: &str) -> Result<Vec<String>> {
        let full_prefix = self.key_for(rel_prefix);
        let mut out = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let mut query: Vec<(String, String)> = vec![
                ("list-type".to_string(), "2".to_string()),
                ("prefix".to_string(), full_prefix.clone()),
                ("max-keys".to_string(), "1000".to_string()),
            ];
            if let Some(t) = &token {
                query.push(("continuation-token".to_string(), t.clone()));
            }
            // ListObjectsV2 is signed against the bucket root URI.
            let resp = self.request_list(&query)?;
            let xml = resp.into_string().unwrap_or_default();
            for key in extract_all(&xml, "Key") {
                if let Some(rel) = key.strip_prefix(self.prefix.trim_matches('/')) {
                    let rel = rel.trim_start_matches('/');
                    if !rel.is_empty() {
                        out.push(rel.to_string());
                    }
                } else if self.prefix.is_empty() {
                    out.push(key);
                }
            }
            let truncated = extract_first(&xml, "IsTruncated").map(|v| v == "true").unwrap_or(false);
            if !truncated {
                break;
            }
            token = extract_first(&xml, "NextContinuationToken");
            if token.is_none() {
                break;
            }
        }
        Ok(out)
    }

    fn request_list(&self, query: &[(String, String)]) -> Result<ureq::Response> {
        let mut attempt = 0usize;
        run_with_retry(|| {
            attempt += 1;
            let started = std::time::Instant::now();
            let payload_hash = sha256_hex(b"");
            let canonical_uri = format!("/{}/", uri_encode_segment(&self.bucket));
            let (headers, auth) = self.sign(
                "GET",
                &canonical_uri,
                query,
                &[],
                &payload_hash,
                chrono::Utc::now(),
            );
            let qs = query
                .iter()
                .map(|(k, v)| format!("{}={}", uri_encode_segment(k), uri_encode_segment(v)))
                .collect::<Vec<_>>()
                .join("&");
            let url = format!("{}/{}/?{}", self.endpoint.trim_end_matches('/'), uri_encode_segment(&self.bucket), qs);
            let mut req = self.agent.get(&url);
            for (k, v) in &headers {
                if k != "host" {
                    req = req.set(k, v);
                }
            }
            req = req.set("Authorization", &auth);
            let result = req.call().map_err(|e| classify(e, "list buckets"));
            let ms = started.elapsed().as_millis() as u64;
            match &result {
                Ok(_) => crate::log::debug(
                    "s3_attempt",
                    serde_json::json!({"method": "GET", "key": "(list)", "attempt": attempt, "ms": ms, "outcome": "ok"}),
                ),
                Err(Fail::Retriable(m, _)) => crate::log::debug(
                    "s3_attempt",
                    serde_json::json!({"method": "GET", "key": "(list)", "attempt": attempt, "ms": ms, "outcome": "retryable", "error_kind": error_kind(m), "error": tail_chars(m, 240)}),
                ),
                Err(Fail::Fatal(m)) => crate::log::warn(
                    "s3_attempt_failed",
                    serde_json::json!({"method": "GET", "key": "(list)", "attempt": attempt, "ms": ms, "error_kind": error_kind(m), "error": tail_chars(m, 300)}),
                ),
            }
            result
        })
    }
}

/// Extracts the text of every `<tag>...</tag>` occurrence.
fn extract_all(xml: &str, tag: &str) -> Vec<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find(&open) {
        let after = &rest[start + open.len()..];
        if let Some(end) = after.find(&close) {
            out.push(xml_unescape(&after[..end]));
            rest = &after[end + close.len()..];
        } else {
            break;
        }
    }
    out
}

fn extract_first(xml: &str, tag: &str) -> Option<String> {
    extract_all(xml, tag).into_iter().next()
}

/// Unescapes the five predefined XML entities.
fn xml_unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_query_sorts_by_encoded_key() {
        // SigV4 sorts by the URI-encoded key/value: DEL (0x7F)
        // encodes to %7F, which sorts before '~' (0x7E) once encoded,
        // the opposite of the raw-byte order.
        let q = canonical_query_string(&[
            ("a~".to_string(), "1".to_string()),
            ("a\u{7f}".to_string(), "2".to_string()),
        ]);
        assert_eq!(q, "a%7F=2&a~=1");
    }

    #[test]
    fn get_bytes_does_not_treat_error_body_mentioning_404_as_missing() {
        let (port, server) = serve_once_status(
            403,
            "Forbidden",
            "<?xml version=\"1.0\"?><Error><Message>requested 404 records are forbidden</Message></Error>",
        );
        let mut client = dummy_client();
        client.endpoint = format!("http://127.0.0.1:{port}");
        let err = client.get_bytes("some/key").unwrap_err();
        server.join().unwrap();
        assert!(format!("{err:#}").contains("403"), "{err:#}");
    }

    #[test]
    fn uri_encoding() {
        assert_eq!(uri_encode_key("a/b c/d+e.pdf"), "a/b%20c/d%2Be.pdf");
        assert_eq!(uri_encode_segment("backet"), "backet");
    }

    #[test]
    fn authorization_header_is_deterministic() {
        let headers = vec![
            ("host".to_string(), "iam.amazonaws.com".to_string()),
            ("x-amz-content-sha256".to_string(), sha256_hex(b"")),
            ("x-amz-date".to_string(), "20150830T123600Z".to_string()),
        ];
        let build = || {
            authorization_header(
                "GET", "/", &[],
                &headers, &sha256_hex(b""),
                "AKIDEXAMPLE", "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
                "us-east-1", "20150830T123600Z", "20150830",
            )
        };
        let auth = build();
        assert_eq!(auth, build(), "signing must be deterministic");
        assert!(auth.starts_with("AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/s3/aws4_request"));
        let sig = auth.rsplit("Signature=").next().unwrap();
        assert_eq!(sig.len(), 64);
        assert!(sig.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn xml_extraction() {
        let xml = "<ListBucketResult><Contents><Key>a/b &amp; c.txt</Key></Contents><IsTruncated>false</IsTruncated></ListBucketResult>";
        assert_eq!(extract_all(xml, "Key"), vec!["a/b & c.txt".to_string()]);
        assert_eq!(extract_first(xml, "IsTruncated").unwrap(), "false");
    }

    #[test]
    fn multipart_plan_sizes() {
        let mib = 1024 * 1024;
        // Below threshold: single-part.
        assert!(multipart_plan(10 * mib, MULTIPART_THRESHOLD_DEFAULT).is_none());
        let gib = 1024 * 1024 * 1024;
        // 50 GiB -> minimum part size.
        let (part, count) = multipart_plan(50 * gib, MULTIPART_THRESHOLD_DEFAULT).unwrap();
        assert_eq!(part, 16 * mib);
        assert_eq!(count, 3200);
        // 300 GiB and 5 TiB -> part size grows, count stays under the cap.
        for size in [300 * gib, 5 * 1024 * gib] {
            let (part, count) = multipart_plan(size, MULTIPART_THRESHOLD_DEFAULT).unwrap();
            assert!(part >= 16 * mib, "part={part}");
            assert!(count <= 9000, "count={count}");
            assert_eq!(count, size.div_ceil(part));
        }
        // Zero threshold forces multipart for any non-empty file.
        let (part, count) = multipart_plan(20 * mib, 0).unwrap();
        assert_eq!(part, 16 * mib);
        assert_eq!(count, 2);
    }

    #[test]
    fn ciphertext_upper_bound_covers_real_age_overhead() {
        std::env::set_var("RIPCORD_ENCRYPT_LOG_N", "10");
        let dir = std::env::temp_dir().join(format!("ripcord-bound-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("plain.bin");
        std::fs::write(&src, vec![7u8; 300 * 1024]).unwrap();
        let enc = dir.join("plain.age");
        crate::encrypt::encrypt_file("pw", &src, &enc).unwrap();
        let plain = 300 * 1024u64;
        let cipher = std::fs::metadata(&enc).unwrap().len();
        assert!(cipher >= plain);
        assert!(cipher <= ciphertext_upper_bound(plain));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn error_kind_classifies_causes() {
        assert_eq!(error_kind("S3 PUT k failed: HTTP 503: SlowDown"), "http_503");
        assert_eq!(error_kind("S3 PUT k failed: HTTP 500: boom"), "http_500");
        assert_eq!(
            error_kind("S3 PUT https://x/y?partNumber=9 failed: Network Error: Broken pipe (os error 32)"),
            "broken_pipe"
        );
        assert_eq!(error_kind("... Connection reset by peer (os error 104)"), "connection_reset");
        assert_eq!(error_kind("... read timed out"), "timeout");
        assert_eq!(error_kind("... Timeout"), "timeout");
        assert_eq!(error_kind("... Connection refused (os error 61)"), "connection_refused");
        assert_eq!(error_kind("... failed to lookup address"), "dns");
        assert_eq!(error_kind("something else"), "other");
        // Tail keeps the cause that head-truncation would lose.
        let long = format!("{}: Network Error: Broken pipe (os error 32)", "x".repeat(500));
        assert!(tail_chars(&long, 40).contains("Broken pipe"));
    }

    #[test]
    fn parse_retry_after_values() {
        assert_eq!(parse_retry_after("30"), Some(std::time::Duration::from_secs(30)));
        assert_eq!(parse_retry_after(" 5 "), Some(std::time::Duration::from_secs(5)));
        // HTTP-date in the past clamps to zero; garbage -> None.
        assert_eq!(
            parse_retry_after("Wed, 21 Oct 2015 07:28:00 GMT"),
            Some(std::time::Duration::ZERO)
        );
        assert_eq!(parse_retry_after("soon"), None);
    }

    #[test]
    fn retry_recovers_from_transient_failures() {
        use std::cell::Cell;
        let calls = Cell::new(0);
        let result = run_with_retry_cfg(
            || {
                let n = calls.get() + 1;
                calls.set(n);
                if n < 3 {
                    Err(Fail::Retriable("transient".to_string(), None))
                } else {
                    Ok(n)
                }
            },
            5,
            std::time::Duration::from_millis(1),
        )
        .unwrap();
        assert_eq!(result, 3);
    }

    #[test]
    fn retry_stops_immediately_on_fatal() {
        use std::cell::Cell;
        let calls = Cell::new(0);
        let result = run_with_retry_cfg(
            || {
                calls.set(calls.get() + 1);
                Err::<(), Fail>(Fail::Fatal("HTTP 403".to_string()))
            },
            5,
            std::time::Duration::from_millis(1),
        );
        assert!(result.is_err());
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn retry_exhausts_attempts() {
        let result = run_with_retry_cfg(
            || Err::<(), Fail>(Fail::Retriable("always down".to_string(), None)),
            3,
            std::time::Duration::from_millis(1),
        );
        let msg = format!("{:#}", result.unwrap_err());
        assert!(msg.contains("after 3 attempts"), "{msg}");
    }

    #[test]
    fn get_to_file_progress_reports_truncated_download() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;
        // One-shot HTTP server: advertises Content-Length 100 but
        // sends only 40 bytes, then closes the connection.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let mut received = Vec::new();
            // Read request headers (terminated by a blank line).
            while !received.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = stream.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                received.extend_from_slice(&buf[..n]);
            }
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
            stream.write_all(&[7u8; 40]).unwrap();
            stream.flush().unwrap();
            drop(stream);
        });
        let mut client = dummy_client();
        client.endpoint = format!("http://127.0.0.1:{port}");
        let dir = std::env::temp_dir()
            .join(format!("ripcord-s3-trunc-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("partial.bin");
        let err = client.get_to_file_progress("some/key.bin", &dest, None).unwrap_err();
        server.join().unwrap();
        let msg = format!("{err:#}");
        assert!(msg.contains("truncated download"), "{msg}");
        assert!(msg.contains("100"), "{msg}");
        assert!(msg.contains("40"), "{msg}");
    }

    /// One-shot HTTP server responding to a single request with the
    /// given body (and a correct Content-Length). Returns the port
    /// and the server thread handle.
    fn serve_once(body: &'static str) -> (u16, std::thread::JoinHandle<()>) {
        serve_once_status(200, "OK", body)
    }

    fn serve_once_status(
        status: u16,
        reason: &'static str,
        body: &'static str,
    ) -> (u16, std::thread::JoinHandle<()>) {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let mut received = Vec::new();
            while !received.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = stream.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                received.extend_from_slice(&buf[..n]);
            }
            let resp = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(resp.as_bytes()).unwrap();
            stream.flush().unwrap();
            drop(stream);
        });
        (port, handle)
    }

    #[test]
    fn copy_rejects_200_response_with_error_body() {
        let (port, server) = serve_once(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Error><Code>AccessDenied</Code><Message>copy rejected</Message></Error>",
        );
        let mut client = dummy_client();
        client.endpoint = format!("http://127.0.0.1:{port}");
        let err = client.copy("src.bin", "dst.bin").unwrap_err();
        server.join().unwrap();
        let msg = format!("{err:#}");
        assert!(msg.contains("CopyObject"), "{msg}");
        assert!(msg.contains("AccessDenied"), "{msg}");
    }

    #[test]
    fn copy_accepts_success_result_body() {
        let (port, server) = serve_once(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><CopyObjectResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><ETag>\"abc\"</ETag><LastModified>2026-01-01T00:00:00.000Z</LastModified></CopyObjectResult>",
        );
        let mut client = dummy_client();
        client.endpoint = format!("http://127.0.0.1:{port}");
        client.copy("src.bin", "dst.bin").unwrap();
        server.join().unwrap();
    }

    #[test]
    fn resume_fingerprint_includes_content_hash() {
        assert_eq!(
            resume_fingerprint(123, 45, "abc123"),
            "123:45:abc123"
        );
        // Same size+mtime, different content -> different fingerprint.
        assert_ne!(
            resume_fingerprint(123, 45, "abc123"),
            resume_fingerprint(123, 45, "def456")
        );
    }

    #[test]
    fn resumed_parts_plausible_checks_sizes_and_order() {
        let p = |n: u64, s: u64| (n, "etag".to_string(), s);
        assert!(resumed_parts_plausible(&[], 100));
        assert!(resumed_parts_plausible(&[p(1, 100)], 100));
        assert!(resumed_parts_plausible(&[p(1, 100), p(2, 100), p(3, 40)], 100));
        // Non-final part with wrong size: mixed versions/layouts.
        assert!(!resumed_parts_plausible(&[p(1, 50), p(2, 100)], 100));
        // Oversized or zero part.
        assert!(!resumed_parts_plausible(&[p(1, 101)], 100));
        assert!(!resumed_parts_plausible(&[p(1, 100), p(2, 0)], 100));
        // Duplicate / zero part numbers.
        assert!(!resumed_parts_plausible(&[p(1, 100), p(1, 100)], 100));
        assert!(!resumed_parts_plausible(&[p(0, 100)], 100));
    }

    #[test]
    fn list_parts_follows_pagination() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 8192];
                let mut received = Vec::new();
                while !received.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = stream.read(&mut buf).unwrap();
                    if n == 0 {
                        break;
                    }
                    received.extend_from_slice(&buf[..n]);
                }
                let req = String::from_utf8_lossy(&received).to_string();
                let body = if req.contains("part-number-marker") {
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListPartsResult><Bucket>b</Bucket><Key>k</Key><UploadId>u</UploadId><IsTruncated>false</IsTruncated><Part><PartNumber>2</PartNumber><ETag>\"e2\"</ETag><Size>50</Size></Part></ListPartsResult>"
                } else {
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListPartsResult><Bucket>b</Bucket><Key>k</Key><UploadId>u</UploadId><IsTruncated>true</IsTruncated><NextPartNumberMarker>1</NextPartNumberMarker><Part><PartNumber>1</PartNumber><ETag>\"e1\"</ETag><Size>100</Size></Part></ListPartsResult>"
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(resp.as_bytes()).unwrap();
                stream.flush().unwrap();
                drop(stream);
            }
        });
        let mut client = dummy_client();
        client.endpoint = format!("http://127.0.0.1:{port}");
        let parts = client.list_parts("k", "u").unwrap();
        // Assert before joining: against a non-paginating client the
        // server thread is still blocked on the second accept.
        assert_eq!(parts.len(), 2, "{parts:?}");
        assert_eq!(parts[0], (1, "\"e1\"".to_string(), 100));
        assert_eq!(parts[1], (2, "\"e2\"".to_string(), 50));
        server.join().unwrap();
    }

    #[test]
    fn debug_output_redacts_credentials() {
        let mut client = dummy_client();
        client.access_key = "AKIA-ACCESS-KEY-VALUE".to_string();
        client.secret_key = "SUPER-SECRET-KEY-VALUE".to_string();
        client.session_token = Some("SESSION-TOKEN-VALUE".to_string());
        let debugged = format!("{client:?}");
        assert!(!debugged.contains("SUPER-SECRET-KEY-VALUE"), "{debugged}");
        assert!(!debugged.contains("SESSION-TOKEN-VALUE"), "{debugged}");
        assert!(!debugged.contains("AKIA-ACCESS-KEY-VALUE"), "{debugged}");
        assert!(debugged.contains("127.0.0.1:9"), "{debugged}");
    }

    fn dummy_client() -> S3Client {
        S3Client {
            endpoint: "http://127.0.0.1:9".to_string(),
            bucket: "b".to_string(),
            region: "us-east-1".to_string(),
            prefix: String::new(),
            access_key: "ak".to_string(),
            secret_key: "sk".to_string(),
            session_token: None,
            server_side_encryption: None,
            agent: ureq::Agent::new(),
        }
    }

    fn dummy_session(error: Option<String>) -> MultipartUpload {
        MultipartUpload {
            client: dummy_client(),
            key: "k".to_string(),
            upload_id: "u".to_string(),
            part_size: 16,
            buffer: Vec::new(),
            next_number: 0,
            tx: None,
            results_rx: None,
            workers: Vec::new(),
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
            error: std::sync::Arc::new(std::sync::Mutex::new(error)),
            uploaded: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            on_progress: None,
            resumed_parts: Vec::new(),
            skip_parts: std::collections::HashSet::new(),
            resume_state: None,
            resume_path: None,
        }
    }

    #[test]
    fn cancelled_write_embeds_worker_error() {
        use std::io::Write as _;
        let mut session = dummy_session(Some("S3 PUT k failed: HTTP 500 boom".to_string()));
        let err = session.write(b"data").unwrap_err();
        assert!(err.to_string().contains("HTTP 500 boom"), "{err}");
    }

    #[test]
    fn abort_returns_worker_error() {
        // Resume state present -> abort() skips the server DELETE, so
        // the test needs no network; the returned cause is the point.
        let with_resume = |mut session: MultipartUpload| {
            session.resume_state = Some(std::sync::Arc::new(std::sync::Mutex::new(
                ResumeState {
                    key: "k".to_string(),
                    upload_id: "u".to_string(),
                    part_size: 16,
                    fingerprint: "f".to_string(),
                    created_unix: 0,
                    parts: Vec::new(),
                },
            )));
            session
        };
        let mut session = with_resume(dummy_session(Some("S3 PUT k failed: HTTP 500 boom".to_string())));
        let cause = session.abort();
        assert_eq!(cause.as_deref(), Some("S3 PUT k failed: HTTP 500 boom"));
        let mut clean = with_resume(dummy_session(None));
        assert_eq!(clean.abort(), None);
    }

    #[test]
    fn resume_path_is_deterministic_per_fingerprint() {
        let client = dummy_client();
        let a = client.resume_path_for("bucket/key", "123:45");
        let b = client.resume_path_for("bucket/key", "123:45");
        let c = client.resume_path_for("bucket/key", "999:45");
        assert_eq!(a.path, b.path);
        assert_ne!(a.path, c.path);
        assert_eq!(a.fingerprint, "123:45");
    }

    #[test]
    fn staging_path_is_deterministic_and_fingerprint_sensitive() {
        let client = dummy_client();
        let a = client.staging_path_for("bucket/key", "123:45:abc");
        let b = client.staging_path_for("bucket/key", "123:45:abc");
        let c = client.staging_path_for("bucket/key", "123:45:def");
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(a.extension().unwrap(), "cipher");
        let state = client.resume_path_for("bucket/key", "123:45:abc");
        assert_eq!(a.with_extension("json"), state.path);
    }

    #[test]
    fn cleanup_removes_only_old_ciphertext_entries() {
        let dir = std::env::temp_dir().join(format!("ripcord-cipher-cleanup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let old_cipher = dir.join("a.cipher");
        let old_tmp = dir.join(".ripcord-cipher-1-2");
        let fresh_cipher = dir.join("b.cipher");
        let unrelated = dir.join("state.json");
        for p in [&old_cipher, &old_tmp, &fresh_cipher, &unrelated] {
            std::fs::write(p, b"x").unwrap();
        }
        let old =
            std::time::SystemTime::now() - std::time::Duration::from_secs(RESUME_MAX_AGE_SECS + 60);
        for p in [&old_cipher, &old_tmp, &unrelated] {
            std::fs::OpenOptions::new()
                .write(true)
                .open(p)
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(old))
                .unwrap();
        }
        cleanup_stale_ciphertext_staging_in(&dir);
        assert!(!old_cipher.exists());
        assert!(!old_tmp.exists());
        assert!(fresh_cipher.exists());
        assert!(unrelated.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
