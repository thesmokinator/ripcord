//! S3 integration test against a local moto/MinIO endpoint.
//!
//! Skipped unless `RIPCORD_MOTO_TEST=1`. Start a local moto server with:
//!
//! ```sh
//! docker run --rm -p 5050:5000 motoserver/moto
//! ```
//!
//! and run the test with:
//!
//! ```sh
//! RIPCORD_MOTO_TEST=1 cargo test --test s3_integration
//! ```
//!
//! The endpoint defaults to `http://127.0.0.1:5050` (host port 5050
//! avoids the macOS AirPlay receiver on 5000) and can be
//! overridden with `RIPCORD_MOTO_ENDPOINT`. Credentials are fixed
//! test-only values (`test`/`test`), accepted by moto and suitable for
//! a disposable local MinIO as well.
//!
//! Covers single-part PUT/HEAD/GET, multipart upload with several
//! parts and parallel workers, and encrypted streaming upload with a
//! full restore whose SHA-256 matches the source.

use ripcord::config::{Config, Destination, FolderSource, Mode, Plan, Settings};
use ripcord::dest::ProgressHandle;
use ripcord::run::{restore_plan, run_plan, verify_plan};
use ripcord::s3::{sha256_file, S3Client};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Fixed test-only credentials for the local moto/MinIO endpoint.
const ACCESS_KEY: &str = "test";
const SECRET_KEY: &str = "test";

/// Returns the configured endpoint, defaulting to a local moto server.
fn endpoint() -> String {
    std::env::var("RIPCORD_MOTO_ENDPOINT")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "http://127.0.0.1:5050".to_string())
        .trim_end_matches('/')
        .to_string()
}

/// Unique lowercase bucket name per run, so repeated runs never clash.
fn unique_bucket(tag: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("ripcord-moto-{tag}-{}-{nanos}", std::process::id())
}

/// Creates a bucket on the local server (path-style, us-east-1).
fn create_bucket(endpoint: &str, bucket: &str) {
    let url = format!("{endpoint}/{bucket}");
    let resp = ureq::put(&url)
        .set("Content-Type", "application/xml")
        .send_bytes(b"")
        .unwrap_or_else(|e| panic!("cannot create bucket {bucket} at {url}: {e}"));
    assert!(
        (200..300).contains(&resp.status()),
        "unexpected status creating bucket {bucket}: {}",
        resp.status()
    );
}

/// Client pointed at the given bucket on the local endpoint.
fn client(endpoint: &str, bucket: &str, prefix: &str) -> S3Client {
    S3Client {
        endpoint: endpoint.to_string(),
        bucket: bucket.to_string(),
        region: "us-east-1".to_string(),
        prefix: prefix.to_string(),
        access_key: ACCESS_KEY.to_string(),
        secret_key: SECRET_KEY.to_string(),
        session_token: None,
        server_side_encryption: None,
        agent: ureq::Agent::new(),
    }
}

/// Fresh temporary directory for a test section.
fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ripcord-s3-it-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Writes a deterministic pseudo-random-ish pattern of `size` bytes.
fn write_pattern(path: &Path, size: usize) -> Vec<u8> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let mut data = vec![0u8; size];
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    for chunk in data.chunks_mut(8) {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let bytes = state.to_le_bytes();
        chunk.copy_from_slice(&bytes[..chunk.len()]);
    }
    std::fs::write(path, &data).unwrap();
    data
}

#[test]
fn moto_s3_integration() {
    if std::env::var("RIPCORD_MOTO_TEST").as_deref() != Ok("1") {
        eprintln!(
            "skipping moto S3 integration test: set RIPCORD_MOTO_TEST=1 and start moto \
             (docker run --rm -p 5050:5000 motoserver/moto)"
        );
        return;
    }

    let endpoint = endpoint();
    let root = temp_dir("all");
    // Keep multipart resume state and destination locks out of the
    // operator's cache directory.
    std::env::set_var("XDG_CACHE_HOME", root.join("cache"));
    std::env::set_var("RIPCORD_MOTO_ACCESS_KEY", ACCESS_KEY);
    std::env::set_var("RIPCORD_MOTO_SECRET_KEY", SECRET_KEY);
    std::env::set_var("RIPCORD_MOTO_PASSPHRASE", "correct horse battery staple");
    std::env::set_var("RIPCORD_S3_UPLOAD_WORKERS", "4");
    // Keep scrypt fast in debug test builds (as the other encrypted
    // engine/CLI tests do) without affecting the code path under test.
    std::env::set_var("RIPCORD_ENCRYPT_LOG_N", "10");

    // --- Single-part PUT + HEAD + GET roundtrip ---
    std::env::set_var("RIPCORD_S3_MULTIPART_THRESHOLD_MB", "64");
    let single_bucket = unique_bucket("single");
    create_bucket(&endpoint, &single_bucket);
    let single = client(&endpoint, &single_bucket, "prefix");
    let small_path = root.join("small.txt");
    let small = b"hello from the moto integration test".to_vec();
    std::fs::write(&small_path, &small).unwrap();
    single.put_file("hello.txt", &small_path).unwrap();
    assert_eq!(
        single.head_size("hello.txt").unwrap(),
        Some(small.len() as u64)
    );
    assert_eq!(single.get_bytes("hello.txt").unwrap().as_deref(), Some(small.as_slice()));
    assert_eq!(single.head_size("missing.txt").unwrap(), None);

    // --- Multipart upload with several parts (parallel workers on) ---
    std::env::set_var("RIPCORD_S3_MULTIPART_THRESHOLD_MB", "1");
    let multi_bucket = unique_bucket("multi");
    create_bucket(&endpoint, &multi_bucket);
    let multi = client(&endpoint, &multi_bucket, "");
    let big_size = 33 * 1024 * 1024 + 123;
    let big_path = root.join("big.bin");
    write_pattern(&big_path, big_size);
    let progress_events: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
    let events = Arc::clone(&progress_events);
    let progress: ProgressHandle = Arc::new(move |bytes| {
        events.lock().unwrap().push(bytes);
    });
    multi.put_file_progress("big.bin", &big_path, Some(progress)).unwrap();
    // Parts are 16 MiB: 33 MiB is split into three parts, and the
    // callback fires once per completed part with cumulative bytes.
    let events = progress_events.lock().unwrap().clone();
    assert!(events.len() >= 3, "expected at least 3 part progress events, got {events:?}");
    assert_eq!(events.last().copied(), Some(big_size as u64));
    assert_eq!(multi.head_size("big.bin").unwrap(), Some(big_size as u64));
    let downloaded = root.join("big.download");
    multi.get_to_file("big.bin", &downloaded).unwrap();
    assert_eq!(
        sha256_file(&downloaded).unwrap(),
        sha256_file(&big_path).unwrap(),
        "multipart roundtrip content mismatch"
    );

    // --- Encrypted streaming upload + restore hash equality ---
    // A 0 MiB threshold makes even a small file take the streaming
    // encryption -> multipart path, keeping the debug-build crypto
    // cost small while still exercising that code path.
    std::env::set_var("RIPCORD_S3_MULTIPART_THRESHOLD_MB", "0");
    let enc_bucket = unique_bucket("enc");
    create_bucket(&endpoint, &enc_bucket);
    let src_dir = root.join("enc-src");
    let enc_size = 256 * 1024 + 7;
    let enc_file = src_dir.join("big-secret.bin");
    write_pattern(&enc_file, enc_size);
    let expected_hash = sha256_file(&enc_file).unwrap();

    let cfg = Config {
        destinations: vec![Destination::S3 {
            id: "s3".to_string(),
            bucket: enc_bucket,
            region: "us-east-1".to_string(),
            prefix: String::new(),
            endpoint: Some(endpoint),
            access_key_env: "RIPCORD_MOTO_ACCESS_KEY".to_string(),
            secret_key_env: "RIPCORD_MOTO_SECRET_KEY".to_string(),
            session_token_env: None,
            server_side_encryption: None,
        }],
        plans: vec![Plan {
            name: "enc".to_string(),
            destination: "s3".to_string(),
            mode: Mode::Incremental,
            sources: vec!["docs".to_string()],
            encrypt: true,
            passphrase_env: Some("RIPCORD_MOTO_PASSPHRASE".to_string()),
            exclude: vec![],
            include_hidden: None,
            evict_after_copy: None,
            download_timeout_secs: None,
        }],
        sources: vec![FolderSource {
            id: "docs".to_string(),
            kind: None,
            path: src_dir,
        }],
        settings: Settings::default(),
    };
    let plan = cfg.plans[0].clone();
    // Threshold 0 MiB: put_encrypted_stream feeds MultipartUpload
    // directly via encrypt_streaming, with no staging copy.
    let report = run_plan(&cfg, &plan, false, false, true).unwrap();
    assert_eq!(report.errors, 0, "encrypted run reported errors");
    assert_eq!(report.copied, 1);
    assert!(verify_plan(&cfg, &plan, None, true, true).unwrap().is_empty());

    let out_dir = root.join("enc-restored");
    let restored = restore_plan(&cfg, &plan, &out_dir, None, None, true, true).unwrap();
    assert_eq!(restored, 1);
    let restored_file = out_dir.join("docs/big-secret.bin");
    assert!(restored_file.is_file(), "restored file not found at {}", restored_file.display());
    assert_eq!(
        sha256_file(&restored_file).unwrap(),
        expected_hash,
        "encrypted restore hash mismatch"
    );

    let _ = std::fs::remove_dir_all(&root);
}
