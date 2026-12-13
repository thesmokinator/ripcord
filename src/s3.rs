//! Minimal S3 (and S3-compatible) client with SigV4 signing.
//!
//! Implements just what ripcord needs — `HEAD`, `PUT`, `GET`, `DELETE`,
//! `CopyObject` and `ListObjectsV2` — without pulling in the full AWS SDK.
//! Any S3-compatible endpoint (Backblaze B2, Wasabi, R2, MinIO, a NAS'
//| S3 gateway, ...) works through the `endpoint` configuration setting.

use anyhow::{bail, Context, Result};
use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::Path;

type HmacSha256 = Hmac<Sha256>;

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
            "GET" => ureq::get(&url),
            "HEAD" => ureq::head(&url),
            "PUT" => ureq::put(&url),
            "DELETE" => ureq::delete(&url),
            other => bail!("unsupported S3 method {other}"),
        };
        for (k, v) in &headers {
            if k != "host" {
                req = req.set(k, v);
            }
        }
        req = req.set("Authorization", &auth);
        let resp = if let Some(path) = body_file {
            let file = std::fs::File::open(path)
                .with_context(|| format!("cannot open {}", path.display()))?;
            let len = file.metadata()?.len();
            req.set("Content-Length", &len.to_string()).send(file)
        } else if let Some(bytes) = body_bytes {
            req.send_bytes(bytes)
        } else {
            req.call()
        };
        match resp {
            Ok(r) => Ok(r),
            Err(ureq::Error::Status(code, r)) => {
                // Surface the request-id / body snippet for diagnosis.
                let snippet = r.into_string().unwrap_or_default();
                let snippet: String = snippet.chars().take(400).collect();
                Err(anyhow::anyhow!("S3 {method} {key} failed: HTTP {code}: {snippet}"))
            }
            Err(e) => Err(anyhow::anyhow!("S3 {method} {key} failed: {e}")),
        }
    }

    /// Returns the size of an object, or `None` when it does not exist.
    pub fn head_size(&self, rel_key: &str) -> Result<Option<u64>> {
        let key = self.key_for(rel_key);
        let now = chrono::Utc::now();
        let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
        let date_stamp = now.format("%Y%m%d").to_string();
        let payload_hash = sha256_hex(b"");
        let canonical_uri = format!("/{}/{}", uri_encode_segment(&self.bucket), uri_encode_key(&key));
        let headers = vec![
            ("host".to_string(), self.host()),
            ("x-amz-content-sha256".to_string(), payload_hash.clone()),
            ("x-amz-date".to_string(), amz_date.clone()),
        ];
        let auth = authorization_header(
            "HEAD", &canonical_uri, &[], &headers, &payload_hash,
            &self.access_key, &self.secret_key, &self.region, &amz_date, &date_stamp,
        );
        let url = self.url_for(&key);
        let mut req = ureq::head(&url)
            .set("x-amz-content-sha256", &payload_hash)
            .set("x-amz-date", &amz_date)
            .set("Authorization", &auth);
        if let Some(token) = &self.session_token {
            req = req.set("x-amz-security-token", token);
        }
        match req.call() {
            Ok(resp) => {
                let len = resp.header("Content-Length").and_then(|v| v.parse::<u64>().ok());
                Ok(len)
            }
            Err(ureq::Error::Status(404, _)) => Ok(None),
            Err(ureq::Error::Status(code, r)) => {
                let snippet = r.into_string().unwrap_or_default();
                bail!("S3 HEAD {rel_key} failed: HTTP {code}: {}", snippet.chars().take(300).collect::<String>())
            }
            Err(e) => Err(anyhow::anyhow!("S3 HEAD {rel_key} failed: {e}")),
        }
    }

    /// Uploads a local file to a destination-relative key.
    pub fn put_file(&self, rel_key: &str, local_path: &Path) -> Result<()> {
        let key = self.key_for(rel_key);
        let payload_hash = sha256_file(local_path)?;
        let mut extra = vec![("content-type".to_string(), "binary/octet-stream".to_string())];
        if let Some(sse) = &self.server_side_encryption {
            extra.push(("x-amz-server-side-encryption".to_string(), sse.clone()));
        }
        self.request("PUT", &key, &[], &extra, &payload_hash, Some(local_path), None)?;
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
        let mut req = ureq::get(&url)
            .set("x-amz-content-sha256", &payload_hash)
            .set("x-amz-date", &amz_date)
            .set("Authorization", &auth);
        if let Some(token) = &self.session_token {
            req = req.set("x-amz-security-token", token);
        }
        match req.call() {
            Ok(r) => Ok(r),
            Err(ureq::Error::Status(code, r)) => {
                let snippet = r.into_string().unwrap_or_default();
                bail!("S3 list failed: HTTP {code}: {}", snippet.chars().take(300).collect::<String>())
            }
            Err(e) => Err(anyhow::anyhow!("S3 list failed: {e}")),
        }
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
}
