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

/// Maximum attempts for a retriable S3 request.
pub const MAX_ATTEMPTS: usize = 5;

/// Default size above which uploads switch to multipart (64 MiB).
/// Override with `RIPCORD_S3_MULTIPART_THRESHOLD_MB` (mebibytes).
pub const MULTIPART_THRESHOLD_DEFAULT: u64 = 64 * 1024 * 1024;
const MIN_PART_SIZE: u64 = 16 * 1024 * 1024;
const MAX_PARTS: u64 = 9000;

/// A failed S3 attempt, classified for retry decisions.
#[derive(Debug)]
pub(crate) enum Fail {
    /// Transient failure (network error, HTTP 408/429/5xx): retry.
    Retriable(String),
    /// Permanent failure (other HTTP 4xx, local I/O): do not retry.
    Fatal(String),
}

/// Maps a ureq error to a classified failure for `ctx` (e.g. "PUT key").
fn classify(err: ureq::Error, ctx: &str) -> Fail {
    match err {
        ureq::Error::Status(code, resp) => {
            let snippet = resp.into_string().unwrap_or_default();
            let snippet: String = snippet.chars().take(400).collect();
            let msg = format!("S3 {ctx} failed: HTTP {code}: {snippet}");
            if code == 408 || code == 429 || code >= 500 {
                Fail::Retriable(msg)
            } else {
                Fail::Fatal(msg)
            }
        }
        e => Fail::Retriable(format!("S3 {ctx} failed: {e}")),
    }
}

/// Runs `op` with retry-on-retriable semantics: production defaults
/// (5 attempts, 500 ms exponential backoff capped at 8 s, plus jitter).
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
            Err(Fail::Retriable(m)) => {
                if attempt >= max_attempts {
                    anyhow::bail!("{m} (after {attempt} attempts)");
                }
                let exp = base.checked_mul(1u32 << (attempt - 1).min(16)).unwrap_or(base);
                let capped = exp.min(std::time::Duration::from_secs(8));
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
    let mut sorted_query: Vec<(String, String)> = query.to_vec();
    sorted_query.sort();
    let canonical_query = sorted_query
        .iter()
        .map(|(k, v)| format!("{}={}", uri_encode_segment(k), uri_encode_segment(v)))
        .collect::<Vec<_>>()
        .join("&");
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
#[derive(Debug, Clone)]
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

/// A streaming multipart upload session with parallel part upload.
///
/// Bytes written through [`std::io::Write`] are buffered into
/// `part_size` parts and handed to a small worker pool through a
/// bounded channel (backpressure in `write`); [`MultipartUpload::finish`]
/// flushes the final partial part, drains the pool, and completes the
/// upload with parts listed in ascending part-number order.
/// `on_progress` receives cumulative uploaded bytes as parts finish.
///
/// Worker count: `RIPCORD_S3_UPLOAD_WORKERS` (default 4, clamp 1..16),
/// further reduced for very large parts so queued + in-flight part
/// memory stays bounded (~512 MiB worst case). Dropping the session
/// without `finish` leaves the upload incomplete (abort it explicitly
/// via [`MultipartUpload::abort`] on error paths).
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

impl MultipartUpload {
    /// Creates a new multipart upload. `extra` headers (e.g. content
    /// type, SSE) are sent on the create request and apply to the
    /// completed object.
    pub fn new(
        client: S3Client,
        key: &str,
        extra: &[(String, String)],
        part_size: u64,
        on_progress: Option<crate::dest::ProgressHandle>,
    ) -> Result<Self> {
        let resp = client.request(
            "POST", key,
            &[("uploads".to_string(), String::new())],
            extra, &sha256_hex(b""), None, None,
        )?;
        let xml = resp.into_string().unwrap_or_default();
        let upload_id = extract_first(&xml, "UploadId")
            .with_context(|| format!("S3 CreateMultipartUpload for {key} returned no UploadId: {xml}"))?;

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
        })
    }

    fn abort_delete(&self) {
        let _ = self.client.request(
            "DELETE", &self.key,
            &[("uploadId".to_string(), self.upload_id.clone())],
            &[], &sha256_hex(b""), None, None,
        );
    }

    /// Aborts the upload (best effort): workers are cancelled and
    /// joined, uploaded parts are discarded server-side and not billed.
    pub fn abort(&mut self) {
        self.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        self.tx.take();
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
        self.abort_delete();
    }

    /// Flushes the final partial part (if any), drains the worker pool,
    /// and completes the upload. On any part failure the upload is
    /// aborted and the first error is returned.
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
            self.abort_delete();
            anyhow::bail!("{msg}");
        }
        let mut parts: Vec<(u64, String)> = match self.results_rx.take() {
            Some(rx) => rx.into_iter().collect(),
            None => Vec::new(),
        };
        parts.sort_by_key(|(number, _)| *number);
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
        Ok(())
    }
}

impl std::io::Write for MultipartUpload {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "multipart upload cancelled",
            ));
        }
        self.buffer.extend_from_slice(buf);
        while self.buffer.len() >= self.part_size as usize {
            if self.cancel.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "multipart upload cancelled",
                ));
            }
            let part: Vec<u8> = self.buffer.drain(..self.part_size as usize).collect();
            self.next_number += 1;
            let number = self.next_number;
            let tx = self
                .tx
                .as_ref()
                .expect("part sender is taken only by finish/abort");
            tx.send((number, part)).map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::BrokenPipe, "multipart upload workers gone")
            })?;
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
        run_with_retry(|| {
            self.request_once(method, key, query, extra_headers, payload_hash, body_file, body_bytes)
        })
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
        let now = chrono::Utc::now();
        let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
        let date_stamp = now.format("%Y%m%d").to_string();
        let canonical_uri = format!("/{}/{}", uri_encode_segment(&self.bucket), uri_encode_key(key));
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
            &canonical_uri,
            query,
            &headers,
            payload_hash,
            &self.access_key,
            &self.secret_key,
            &self.region,
            &amz_date,
            &date_stamp,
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

    /// Uploads a local file to a destination-relative key. Files above
    /// the multipart threshold use S3 multipart upload (with per-part
    /// retry); smaller files use a single PUT.
    pub fn put_file(&self, rel_key: &str, local_path: &Path) -> Result<()> {
        self.put_file_progress(rel_key, local_path, None)
    }

    /// Like [`S3Client::put_file`], reporting cumulative uploaded bytes
    /// through `progress` (per completed part for multipart uploads;
    /// once at the end for single-part uploads).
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
        let size = std::fs::metadata(local_path)
            .with_context(|| format!("cannot stat {}", local_path.display()))?
            .len();
        if let Some((part_size, _count)) = multipart_plan(size, multipart_threshold()) {
            let mut session =
                MultipartUpload::new(self.clone(), &key, &extra, part_size, progress)?;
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
                    session.abort();
                    Err(e)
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
                let msg = format!("{e:#}");
                if msg.contains("404") {
                    Ok(None)
                } else {
                    Err(e)
                }
            }
        }
    }

    /// Downloads an object to a local file (streaming).
    pub fn get_to_file(&self, rel_key: &str, dest: &Path) -> Result<()> {
        let key = self.key_for(rel_key);
        let resp = self.request("GET", &key, &[], &[], &sha256_hex(b""), None, None)?;
        let mut reader = resp.into_reader();
        let mut out = std::fs::File::create(dest)
            .with_context(|| format!("cannot create {}", dest.display()))?;
        std::io::copy(&mut reader, &mut out).context("S3 download failed")?;
        Ok(())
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
        self.request(
            "PUT", &dst_key, &[],
            &[("x-amz-copy-source".to_string(), source)],
            &sha256_hex(b""), None, None,
        )?;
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
        run_with_retry(|| {
            let now = chrono::Utc::now();
            let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
            let date_stamp = now.format("%Y%m%d").to_string();
            let payload_hash = sha256_hex(b"");
            let canonical_uri = format!("/{}/", uri_encode_segment(&self.bucket));
            let mut headers = vec![
                ("host".to_string(), self.host()),
                ("x-amz-content-sha256".to_string(), payload_hash.clone()),
                ("x-amz-date".to_string(), amz_date.clone()),
            ];
            if let Some(token) = &self.session_token {
                headers.push(("x-amz-security-token".to_string(), token.clone()));
            }
            let auth = authorization_header(
                "GET", &canonical_uri, query, &headers, &payload_hash,
                &self.access_key, &self.secret_key, &self.region, &amz_date, &date_stamp,
            );
            let qs = query
                .iter()
                .map(|(k, v)| format!("{}={}", uri_encode_segment(k), uri_encode_segment(v)))
                .collect::<Vec<_>>()
                .join("&");
            let url = format!("{}/{}/?{}", self.endpoint.trim_end_matches('/'), uri_encode_segment(&self.bucket), qs);
            let mut req = self.agent.get(&url)
                .set("x-amz-content-sha256", &payload_hash)
                .set("x-amz-date", &amz_date)
                .set("Authorization", &auth);
            if let Some(token) = &self.session_token {
                req = req.set("x-amz-security-token", token);
            }
            req.call().map_err(|e| classify(e, "list buckets"))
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
    fn retry_recovers_from_transient_failures() {
        use std::cell::Cell;
        let calls = Cell::new(0);
        let result = run_with_retry_cfg(
            || {
                let n = calls.get() + 1;
                calls.set(n);
                if n < 3 {
                    Err(Fail::Retriable("transient".to_string()))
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
            || Err::<(), Fail>(Fail::Retriable("always down".to_string())),
            3,
            std::time::Duration::from_millis(1),
        );
        let msg = format!("{:#}", result.unwrap_err());
        assert!(msg.contains("after 3 attempts"), "{msg}");
    }
}
