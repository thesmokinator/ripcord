//! Age encryption helpers and encrypted (HMAC) object naming.
//!
//! Encrypted plans store every file as an [age](https://age-encryption.org)
//! ciphertext (scrypt passphrase recipient). File names are replaced by a
//! deterministic HMAC of the plaintext-relative path, so the destination
//! reveals neither names nor content. A generated `RESTORE.md` plus a small
//! standalone `restore.sh` (needing only the standard `age` CLI and
//! `python3`) accompany every encrypted backup, so the backup can be read
//! without ripcord itself.

use anyhow::{Context, Result};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

type HmacSha256 = Hmac<Sha256>;

/// Derives the HMAC key used for encrypted object names from the plan
/// passphrase. Domain-separated so it never collides with other uses.
fn hmac_key(passphrase: &str) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(passphrase.as_bytes())
        .expect("HMAC accepts any key length");
    mac.update(b"ripcord-hmac-names/v1");
    mac.finalize().into_bytes().to_vec()
}

/// Returns the encrypted object name for a plaintext-relative path, e.g.
/// `Files/Documents/contract.pdf` becomes a 64-char hex string.
pub fn encrypted_name(passphrase: &str, rel_path: &Path) -> String {
    let rel = rel_path.to_string_lossy().replace('\\', "/");
    let mut mac =
        HmacSha256::new_from_slice(&hmac_key(passphrase)).expect("HMAC accepts any key length");
    mac.update(rel.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

/// Encrypts the contents of `src` to `dst` using age (scrypt passphrase).
pub fn encrypt_file(passphrase: &str, src: &Path, dst: &Path) -> Result<()> {
    let secret = age::secrecy::SecretString::from(passphrase.to_owned());
    let encryptor = age::Encryptor::with_user_passphrase(secret);
    let mut input = std::fs::File::open(src)
        .with_context(|| format!("cannot open {} for encryption", src.display()))?;
    let mut output = std::fs::File::create(dst)
        .with_context(|| format!("cannot create {}", dst.display()))?;
    let mut writer = encryptor
        .wrap_output(&mut output)
        .context("age encryption setup failed")?;
    std::io::copy(&mut input, &mut writer).context("age encryption failed")?;
    writer.finish().context("age encryption finalization failed")?;
    Ok(())
}

/// Encrypts `src` as an age stream into `writer`, reporting cumulative
/// plaintext bytes read through `on_progress`. Used for large files so
/// encryption flows straight into multipart parts without a full-size
/// staging file on disk. Returns plaintext bytes processed.
pub fn encrypt_streaming<W: Write>(
    passphrase: &str,
    src: &Path,
    writer: &mut W,
    mut on_progress: Option<&mut dyn FnMut(u64)>,
) -> Result<u64> {
    let secret = age::secrecy::SecretString::from(passphrase.to_owned());
    let encryptor = age::Encryptor::with_user_passphrase(secret);
    let mut input = std::fs::File::open(src)
        .with_context(|| format!("cannot open {} for encryption", src.display()))?;
    let mut wrapped = encryptor
        .wrap_output(&mut *writer)
        .context("age encryption setup failed")?;
    let mut total: u64 = 0;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = input.read(&mut buf).context("reading file for encryption")?;
        if n == 0 {
            break;
        }
        wrapped.write_all(&buf[..n]).context("age encryption failed")?;
        total += n as u64;
        if let Some(cb) = on_progress.as_deref_mut() {
            cb(total);
        }
    }
    wrapped.finish().context("age encryption finalization failed")?;
    Ok(total)
}

/// Decrypts an age file at `src` to `dst` using the passphrase.
pub fn decrypt_file(passphrase: &str, src: &Path, dst: &Path) -> Result<()> {
    decrypt_file_progress(passphrase, src, dst, None)
}

/// Decrypts an age file at `src` into `writer`, streaming from disk
/// (the decryptor reads the file directly) so memory use is bounded
/// regardless of object size. Returns plaintext bytes produced and
/// reports the cumulative count through `on_progress`.
fn decrypt_to_writer<W: Write>(
    passphrase: &str,
    src: &Path,
    writer: &mut W,
    on_progress: Option<crate::dest::ProgressHandle>,
) -> Result<u64> {
    use std::io::Read;
    let input = std::fs::File::open(src)
        .with_context(|| format!("cannot open {} for decryption", src.display()))?;
    let decryptor = age::Decryptor::new(input).context("not an age file")?;
    let secret = age::secrecy::SecretString::from(passphrase.to_owned());
    let identity = age::scrypt::Identity::new(secret);
    let mut reader = decryptor
        .decrypt(std::iter::once(&identity as &dyn age::Identity))
        .context("age decryption failed (wrong passphrase?)")?;
    let mut buf = [0u8; 256 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = reader.read(&mut buf).context("age decryption failed")?;
        if n == 0 {
            break;
        }
        writer
            .write_all(&buf[..n])
            .context("age decryption failed")?;
        total += n as u64;
        if let Some(cb) = &on_progress {
            cb(total);
        }
    }
    Ok(total)
}

/// Decrypts an age file at `src` to `dst`, reporting cumulative
/// plaintext bytes written through `on_progress` as chunks are
/// produced (live per-file restore progress for encrypted objects).
pub fn decrypt_file_progress(
    passphrase: &str,
    src: &Path,
    dst: &Path,
    on_progress: Option<crate::dest::ProgressHandle>,
) -> Result<()> {
    let mut output = std::fs::File::create(dst)
        .with_context(|| format!("cannot create {}", dst.display()))?;
    decrypt_to_writer(passphrase, src, &mut output, on_progress)?;
    Ok(())
}

/// Streaming writer feeding a SHA-256 hasher (for deep verification
/// of encrypted objects without materializing the plaintext).
struct HashWriter {
    hasher: Sha256,
}

impl Write for HashWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        use sha2::Digest as _;
        self.hasher.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Decrypts an age file at `src` and returns the SHA-256 hex digest
/// of the plaintext, reporting cumulative plaintext bytes through
/// `on_progress`. Used by deep verification: proves the stored
/// ciphertext decrypts to exactly the bytes hashed at backup time.
pub fn decrypt_file_sha256(
    passphrase: &str,
    src: &Path,
    on_progress: Option<crate::dest::ProgressHandle>,
) -> Result<String> {
    use sha2::Digest as _;
    let mut writer = HashWriter { hasher: Sha256::new() };
    decrypt_to_writer(passphrase, src, &mut writer, on_progress)?;
    Ok(hex::encode(writer.hasher.finalize()))
}

/// Encrypts an in-memory payload (used for manifests) to bytes.
pub fn encrypt_bytes(passphrase: &str, plaintext: &[u8]) -> Result<Vec<u8>> {
    let secret = age::secrecy::SecretString::from(passphrase.to_owned());
    let encryptor = age::Encryptor::with_user_passphrase(secret);
    let mut out = Vec::new();
    let mut writer = encryptor.wrap_output(&mut out).context("age encryption setup failed")?;
    writer.write_all(plaintext).context("age encryption failed")?;
    writer.finish().context("age encryption finalization failed")?;
    Ok(out)
}

/// Decrypts an in-memory age payload to bytes.
pub fn decrypt_bytes(passphrase: &str, ciphertext: &[u8]) -> Result<Vec<u8>> {
    let decryptor = age::Decryptor::new(ciphertext).context("not an age file")?;
    let secret = age::secrecy::SecretString::from(passphrase.to_owned());
    let identity = age::scrypt::Identity::new(secret);
    let mut reader = decryptor
        .decrypt(std::iter::once(&identity as &dyn age::Identity))
        .context("age decryption failed (wrong passphrase?)")?;
    let mut out = Vec::new();
    reader.read_to_end(&mut out).context("age decryption failed")?;
    Ok(out)
}

/// Writes `RESTORE.md` and `restore.sh` next to an encrypted backup.
///
/// Both files are plaintext and contain no secrets: the encrypted manifest
/// still requires the plan passphrase to decrypt.
///
/// `prefix` is the directory (folder destination) or S3 key prefix under
/// which the run lives; it is embedded in the script as the default
/// location of the encrypted `data/` directory.
pub fn write_restore_kit(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::write(dir.join("RESTORE.md"), RESTORE_MD)?;
    let mut script_path: PathBuf = dir.join("restore.sh");
    std::fs::write(&script_path, RESTORE_SH)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perm = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(&script_path, perm)?;
    }
    script_path.pop();
    Ok(())
}

/// Instructions shipped inside every encrypted backup.
pub const RESTORE_MD: &str = r##"# Restoring this backup (no ripcord needed)

This backup was made by ripcord with encryption enabled. File contents
*and* file names are encrypted:

- `data/<hex>` files are [age](https://age-encryption.org) ciphertexts
  (scrypt passphrase recipient). `<hex>` is an HMAC of the original
  relative path — it reveals nothing about the original name.
- `manifest.part-*.jsonl.age` files are the age-encrypted manifest chunks (older backups: a single `manifest.jsonl.age`). Each line is JSON:
  `{"source": "Photos", "rel": "Photos/2024/IMG_0001.HEIC", "name": "<hex>", ...}`.
  Lines with `"status": "reused"` point at an object from an earlier run
  (see `"ref"`); `"status": "error"` entries were not copied.
- `.ripcord/state.json` (plaintext) only records run ids and timestamps.

## Requirements

- The [`age`](https://github.com/FiloSottile/age) command-line tool
- `python3`

## Restore everything

```sh
./restore.sh /path/to/output-directory
```

`restore.sh` will ask for the backup passphrase (via `age`), decrypt the
manifest, then decrypt every referenced object into the output directory
at its original relative path. Set `RIPCORD_PASSPHRASE` in the environment
to avoid the prompt.

## Restore a single file

```sh
age -d data/<hex> > /path/to/output
```

## Notes

- Decrypting a snapshot uses `ref` entries to reuse objects stored by
  earlier runs of the same plan. Keep the whole destination folder
  (all runs) intact, or restore the newest incremental tree instead.
- If you lose the passphrase, this backup is unrecoverable by design.
"##;

/// Standalone restore script shipped inside encrypted backups.
///
/// It depends only on `python3` and the `age` CLI.
pub const RESTORE_SH: &str = r##"#!/bin/sh
# ripcord standalone restore: decrypts manifest.jsonl.age and every
# referenced object into the target directory. Requires python3 and age.
set -eu
OUT="${1:?usage: restore.sh <output-dir>}"
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
export RIPCORD_BACKUP_ROOT="$SCRIPT_DIR"
export RIPCORD_RESTORE_OUT="$OUT"
python3 - <<'PYEOF'
import json, os, subprocess, sys, tempfile

root = os.environ["RIPCORD_BACKUP_ROOT"]
out = os.environ["RIPCORD_RESTORE_OUT"]
os.makedirs(out, exist_ok=True)

data_dir = os.path.join(root, "data")
manifests = []

def manifest_files(directory):
    found = []
    for name in sorted(os.listdir(directory)):
        if name == "manifest.jsonl.age" or (
            name.startswith("manifest.part-") and name.endswith(".jsonl.age")
        ):
            found.append(os.path.join(directory, name))
    return found

manifests += manifest_files(root)
# Snapshot layout: snapshots live in sibling dated folders; each has its
# own manifest chunks and data/, and reuses objects via "ref" relative keys.
for name in sorted(os.listdir(root)):
    subdir = os.path.join(root, name)
    if os.path.isdir(subdir):
        manifests += manifest_files(subdir)

def decrypt_age(src, dst):
    subprocess.run(["age", "-d", "-o", dst, src], check=True)

errors = 0
for manifest in manifests:
    run_dir = os.path.dirname(manifest)
    with tempfile.NamedTemporaryFile(delete=False) as tmp:
        tmp_path = tmp.name
    try:
        decrypt_age(manifest, tmp_path)
        with open(tmp_path, encoding="utf-8") as fh:
            for line in fh:
                line = line.strip()
                if not line:
                    continue
                entry = json.loads(line)
                if entry.get("status") == "error":
                    print(f"SKIPPED (error during backup): {entry.get('rel')}", file=sys.stderr)
                    errors += 1
                    continue
                name = entry.get("name")
                if not name:
                    continue
                ref = entry.get("ref")
                if ref:
                    src = os.path.join(root, ref)
                else:
                    src = os.path.join(run_dir, "data", name)
                if not os.path.isfile(src):
                    # Fall back to the newest run that contains the object.
                    src = os.path.join(data_dir, name)
                dest = os.path.join(out, entry["rel"])
                os.makedirs(os.path.dirname(dest) or out, exist_ok=True)
                try:
                    decrypt_age(src, dest)
                except subprocess.CalledProcessError:
                    print(f"ERROR decrypting {entry['rel']}", file=sys.stderr)
                    errors += 1
    finally:
        os.unlink(tmp_path)

sys.exit(1 if errors else 0)
PYEOF
"##;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_is_deterministic_and_private() {
        let a = encrypted_name("pw", Path::new("Files/a/b.pdf"));
        let b = encrypted_name("pw", Path::new("Files/a/b.pdf"));
        let c = encrypted_name("pw2", Path::new("Files/a/b.pdf"));
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert!(!a.contains("pdf"));
        assert_eq!(a.len(), 64);
    }

    #[test]
    fn encrypt_decrypt_roundtrip() {
        let dir = tempfile_dir();
        let src = dir.join("plain.txt");
        let enc = dir.join("enc.age");
        let dec = dir.join("dec.txt");
        std::fs::write(&src, b"hello ripcord").unwrap();
        encrypt_file("correct horse battery staple", &src, &enc).unwrap();
        decrypt_file("correct horse battery staple", &enc, &dec).unwrap();
        assert_eq!(std::fs::read(&dec).unwrap(), b"hello ripcord");
    }

    #[test]
    fn decrypt_file_progress_reports_plaintext_bytes() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};
        let dir = tempfile_dir();
        let src = dir.join("dec-progress-plain.bin");
        let enc = dir.join("dec-progress-enc.age");
        let dec = dir.join("dec-progress-dec.bin");
        let payload: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&src, &payload).unwrap();
        encrypt_file("pw-dec-progress", &src, &enc).unwrap();
        let seen = Arc::new(AtomicU64::new(0));
        let seen2 = Arc::clone(&seen);
        let cb: crate::dest::ProgressHandle =
            Arc::new(move |done: u64| seen2.store(done, Ordering::Relaxed));
        decrypt_file_progress("pw-dec-progress", &enc, &dec, Some(cb)).unwrap();
        assert_eq!(seen.load(Ordering::Relaxed), payload.len() as u64);
        assert_eq!(std::fs::read(&dec).unwrap(), payload);
    }

    #[test]
    fn decrypt_file_sha256_matches_plaintext_and_reports_progress() {
        use sha2::Digest as _;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};
        let dir = tempfile_dir();
        let src = dir.join("hash-plain.bin");
        let enc = dir.join("hash-enc.age");
        let payload: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&src, &payload).unwrap();
        encrypt_file("pw-hash", &src, &enc).unwrap();
        let mut hasher = Sha256::new();
        hasher.update(&payload);
        let expected = hex::encode(hasher.finalize());
        let seen = Arc::new(AtomicU64::new(0));
        let seen2 = Arc::clone(&seen);
        let cb: crate::dest::ProgressHandle =
            Arc::new(move |done: u64| seen2.store(done, Ordering::Relaxed));
        let digest = decrypt_file_sha256("pw-hash", &enc, Some(cb)).unwrap();
        assert_eq!(digest, expected);
        assert_eq!(seen.load(Ordering::Relaxed), payload.len() as u64);
    }

    #[test]
    fn decrypt_file_sha256_wrong_passphrase_errors() {
        let dir = tempfile_dir();
        let src = dir.join("hash2-plain.txt");
        let enc = dir.join("hash2-enc.age");
        std::fs::write(&src, b"hello ripcord").unwrap();
        encrypt_file("right-passphrase", &src, &enc).unwrap();
        assert!(decrypt_file_sha256("wrong-passphrase", &enc, None).is_err());
    }

    #[test]
    fn encrypt_streaming_roundtrip_and_progress() {
        use std::cell::Cell;
        use std::io::Write as _;
        let dir = tempfile_dir();
        let src = dir.join("stream-plain.bin");
        let enc = dir.join("stream-enc.age");
        let dec = dir.join("stream-dec.bin");
        let payload: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&src, &payload).unwrap();
        let seen = Cell::new(0u64);
        let mut out = std::fs::File::create(&enc).unwrap();
        let total = encrypt_streaming(
            "pw-stream",
            &src,
            &mut out,
            Some(&mut |done| seen.set(done)),
        )
        .unwrap();
        out.flush().unwrap();
        assert_eq!(total, payload.len() as u64);
        assert_eq!(seen.get(), payload.len() as u64);
        decrypt_file("pw-stream", &enc, &dec).unwrap();
        assert_eq!(std::fs::read(&dec).unwrap(), payload);
    }

    fn tempfile_dir() -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("ripcord-test-{}", std::process::id()));
        std::fs::create_dir_all(&p).unwrap();
        p
    }
}
