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

/// Default scrypt work factor (`log_n`, `N = 2^log_n`) for objects we
/// encrypt. Deliberately fixed instead of age's machine-measured
/// ~1-second target: a measured factor chosen under load can exceed
/// what a later, unloaded process accepts under age's measured
/// decryption cap (target+4), making our own backup undecryptable.
/// 18 costs ~0.4 s and ~256 MiB on a current machine and is accepted
/// by vanilla age decryption virtually everywhere. Override with
/// `RIPCORD_ENCRYPT_LOG_N` (clamped 10..=24).
pub const DEFAULT_ENCRYPT_LOG_N: u8 = 18;

/// Default maximum scrypt work factor accepted when decrypting.
/// Objects encrypted before the deterministic factor above may carry
/// a higher measured factor; 24 (~16 GiB, ~30 s) covers legacy
/// objects from this machine. Override with
/// `RIPCORD_MAX_WORK_FACTOR` (clamped 10..=30) — raising it on a file
/// that needs more RAM than the machine has will simply fail.
pub const DEFAULT_MAX_DECRYPT_LOG_N: u8 = 24;

/// Resolves a work-factor env value: parse, fall back to `default`,
/// clamp into `min..=max`.
fn parse_work_factor(value: Option<&str>, default: u8, min: u8, max: u8) -> u8 {
    // Parse wide then clamp: "999" must clamp to max, not fall back
    // to the default via u8 overflow.
    value
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(default as i64)
        .clamp(min as i64, max as i64) as u8
}

/// Encryption work factor from `RIPCORD_ENCRYPT_LOG_N`.
fn encrypt_log_n() -> u8 {
    parse_work_factor(
        std::env::var("RIPCORD_ENCRYPT_LOG_N").ok().as_deref(),
        DEFAULT_ENCRYPT_LOG_N,
        10,
        24,
    )
}

/// Decryption cap from `RIPCORD_MAX_WORK_FACTOR`.
fn decrypt_max_log_n() -> u8 {
    parse_work_factor(
        std::env::var("RIPCORD_MAX_WORK_FACTOR").ok().as_deref(),
        DEFAULT_MAX_DECRYPT_LOG_N,
        10,
        30,
    )
}

/// Human-readable approximate scrypt RAM for a work factor
/// (`128 * r * N` bytes with r=8, i.e. `2^(log_n-20)` GiB).
fn scrypt_ram_gib(log_n: u8) -> String {
    let gib = (1u64 << log_n.saturating_sub(20)) as f64
        + if log_n < 20 {
            (1u64 << log_n) as f64 / (1u64 << 20) as f64
        } else {
            0.0
        };
    if gib >= 1.0 {
        format!("{gib:.0} GiB")
    } else {
        format!("{gib:.2} GiB")
    }
}

/// Builds an age encryptor for `passphrase` with the deterministic
/// configured work factor (see `DEFAULT_ENCRYPT_LOG_N`).
fn passphrase_encryptor(passphrase: &str) -> Result<age::Encryptor> {
    let secret = age::secrecy::SecretString::from(passphrase.to_owned());
    let mut recipient = age::scrypt::Recipient::new(secret);
    recipient.set_work_factor(encrypt_log_n());
    Ok(age::Encryptor::with_recipients(
        std::iter::once(&recipient as &dyn age::Recipient),
    )?)
}

/// Extracts the scrypt `log_n` from an age header in `bytes`
/// (`-> scrypt <salt> <log_n>` stanza), when present.
fn scrypt_log_n_from_bytes(bytes: &[u8]) -> Option<u8> {
    let text = String::from_utf8_lossy(bytes);
    for line in text.lines() {
        if line.starts_with("-> scrypt ") {
            return line.split_whitespace().nth(3)?.parse().ok();
        }
        if line.starts_with("--- ") {
            break;
        }
    }
    None
}

/// Returns the scrypt work factor recorded in the age file at `src`
/// (its header is plaintext), or `None` if `src` is not an age file
/// with a scrypt stanza in the first chunk of the file.
pub fn age_scrypt_log_n(src: &Path) -> Option<u8> {
    use std::io::Read as _;
    let mut f = std::fs::File::open(src).ok()?;
    let mut buf = [0u8; 8192];
    let n = f.read(&mut buf).ok()?;
    scrypt_log_n_from_bytes(&buf[..n])
}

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
    // Escape backslashes (upper-case names keep their old hashes:
    // paths without a backslash are unchanged) so a single component
    // like `a\b` can never collide with the path `a/b`.
    let rel = rel_path.to_string_lossy().replace('\\', "\\\\");
    let mut mac =
        HmacSha256::new_from_slice(&hmac_key(passphrase)).expect("HMAC accepts any key length");
    mac.update(rel.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

/// Encrypts the contents of `src` to `dst` using age (scrypt passphrase).
pub fn encrypt_file(passphrase: &str, src: &Path, dst: &Path) -> Result<()> {
    let encryptor = passphrase_encryptor(passphrase)?;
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
    let encryptor = passphrase_encryptor(passphrase)?;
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

/// Builds a scrypt identity for `passphrase`, honoring the configured
/// decryption work-factor cap (see `DEFAULT_MAX_DECRYPT_LOG_N`).
fn scrypt_identity(passphrase: &str, max_log_n: u8) -> age::scrypt::Identity {
    let secret = age::secrecy::SecretString::from(passphrase.to_owned());
    let mut identity = age::scrypt::Identity::new(secret);
    identity.set_max_work_factor(max_log_n);
    identity
}

/// Builds the excessive-work diagnostic for a refused scrypt
/// decryption, naming the required/effective work factors and the
/// approximate RAM the required factor needs.
fn excessive_work_message(required: u8, max_log_n: u8) -> String {
    let ram = scrypt_ram_gib(required);
    if required > max_log_n {
        format!(
            "excessive scrypt work factor log_n={required} exceeds maximum {max_log_n} \
             (approximate RAM {ram}); if this is your own backup set \
             RIPCORD_MAX_WORK_FACTOR={required} to allow it"
        )
    } else {
        format!(
            "excessive scrypt work factor log_n={required} (maximum allowed {max_log_n}, \
             approximate RAM {ram}); decryption was refused"
        )
    }
}

/// Decrypts an age file at `src` into `writer`, streaming from disk
/// (the decryptor reads the file directly) so memory use is bounded
/// regardless of object size (the scrypt parameters themselves are
/// the only large allocation, bounded by `max_log_n`). Returns
/// plaintext bytes produced and reports the cumulative count through
/// `on_progress`.
fn decrypt_to_writer<W: Write>(
    passphrase: &str,
    src: &Path,
    writer: &mut W,
    on_progress: Option<crate::dest::ProgressHandle>,
    max_log_n: u8,
) -> Result<u64> {
    use std::io::Read;
    let required = age_scrypt_log_n(src);
    let input = std::fs::File::open(src)
        .with_context(|| format!("cannot open {} for decryption", src.display()))?;
    let decryptor = age::Decryptor::new(input).context("not an age file")?;
    let identity = scrypt_identity(passphrase, max_log_n);
    let mut reader = decryptor
        .decrypt(std::iter::once(&identity as &dyn age::Identity))
        .map_err(|e| match required {
            Some(req)
                if matches!(e, age::DecryptError::ExcessiveWork { .. }) =>
            {
                anyhow::anyhow!("{}", excessive_work_message(req, max_log_n))
            }
            _ => anyhow::Error::new(e)
                .context("age decryption failed (wrong passphrase?)"),
        })?;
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
/// The plaintext is written to a sibling temporary file and renamed
/// over `dst` only on complete success: a failed decryption never
/// leaves a partial (or empty) file at `dst`, and never clobbers a
/// previously restored good copy.
pub fn decrypt_file_progress(
    passphrase: &str,
    src: &Path,
    dst: &Path,
    on_progress: Option<crate::dest::ProgressHandle>,
) -> Result<()> {
    let parent = dst
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    let (tmp, mut output) = crate::dest::create_temp_sibling(&parent, ".ripcord-dec-tmp-")?;
    let result = (|| -> Result<()> {
        decrypt_to_writer(passphrase, src, &mut output, on_progress, decrypt_max_log_n())?;
        Ok(())
    })();
    match result {
        Ok(()) => {
            std::fs::rename(&tmp, dst)
                .with_context(|| format!("cannot finalize {}", dst.display()))?;
            Ok(())
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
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
    decrypt_to_writer(passphrase, src, &mut writer, on_progress, decrypt_max_log_n())?;
    Ok(hex::encode(writer.hasher.finalize()))
}

/// Encrypts an in-memory payload (used for manifests) to bytes.
pub fn encrypt_bytes(passphrase: &str, plaintext: &[u8]) -> Result<Vec<u8>> {
    let encryptor = passphrase_encryptor(passphrase)?;
    let mut out = Vec::new();
    let mut writer = encryptor.wrap_output(&mut out).context("age encryption setup failed")?;
    writer.write_all(plaintext).context("age encryption failed")?;
    writer.finish().context("age encryption finalization failed")?;
    Ok(out)
}

/// Decrypts an in-memory age payload to bytes.
pub fn decrypt_bytes(passphrase: &str, ciphertext: &[u8]) -> Result<Vec<u8>> {
    let required = scrypt_log_n_from_bytes(ciphertext);
    let max_log_n = decrypt_max_log_n();
    let decryptor = age::Decryptor::new(ciphertext).context("not an age file")?;
    let identity = scrypt_identity(passphrase, max_log_n);
    let mut reader = decryptor
        .decrypt(std::iter::once(&identity as &dyn age::Identity))
        .map_err(|e| match required {
            Some(req)
                if matches!(e, age::DecryptError::ExcessiveWork { .. }) =>
            {
                anyhow::anyhow!("{}", excessive_work_message(req, max_log_n))
            }
            _ => anyhow::Error::new(e)
                .context("age decryption failed (wrong passphrase?)"),
        })?;
    let mut out = Vec::new();
    reader.read_to_end(&mut out).context("age decryption failed")?;
    Ok(out)
}

/// Returns whether the age ciphertext at `path` belongs to
/// `passphrase`. Only the header is processed (scrypt runs) and the
/// payload stream is dropped unread, so this is cheap for large
/// objects; `false` for non-age files or a wrong passphrase.
pub fn can_decrypt_with(path: &Path, passphrase: &str) -> bool {
    let Ok(input) = std::fs::File::open(path) else {
        return false;
    };
    let Ok(decryptor) = age::Decryptor::new(input) else {
        return false;
    };
    let identity = scrypt_identity(passphrase, decrypt_max_log_n());
    decryptor
        .decrypt(std::iter::once(&identity as &dyn age::Identity))
        .is_ok()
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

def safe_join(base, rel):
    # Manifest fields are untrusted input (the backup may have been
    # tampered with): never let a path escape its base directory.
    if not rel or os.path.isabs(rel):
        raise ValueError(f"unsafe path: {rel!r}")
    parts = rel.split("/")
    if any(p in ("", "..") for p in parts):
        raise ValueError(f"unsafe path: {rel!r}")
    dest = os.path.normpath(os.path.join(base, *parts))
    base_abs = os.path.abspath(base)
    if os.path.commonpath([base_abs, os.path.abspath(dest)]) != base_abs:
        raise ValueError(f"path escapes base: {rel!r}")
    return dest

# Candidate roots for "ref" keys (destination-relative, e.g.
# "<older-run>/data/<hex>"): the script directory itself (incremental
# layout: script at the backup root) and its parent (snapshot layout:
# script inside <root>/<run>/, refs relative to <root>/).
backup_roots = []
for cand in (root, os.path.dirname(root)):
    if cand and cand not in backup_roots:
        backup_roots.append(cand)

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
                rel = entry.get("rel") or ""
                name = entry.get("name")
                if not name or "/" in name or name in (".", ".."):
                    print(f"ERROR unsafe or missing object name for {rel!r}", file=sys.stderr)
                    errors += 1
                    continue
                try:
                    dest = safe_join(out, rel)
                except ValueError as exc:
                    print(f"ERROR {exc}", file=sys.stderr)
                    errors += 1
                    continue
                # ripcord manifests call this field "ref_key".
                ref = entry.get("ref_key") or entry.get("ref")
                src = None
                if ref:
                    for cand in backup_roots:
                        try:
                            candpath = safe_join(cand, ref)
                        except ValueError:
                            continue
                        if os.path.isfile(candpath):
                            src = candpath
                            break
                if src is None:
                    for cand_dir in [run_dir] + backup_roots:
                        candpath = os.path.join(cand_dir, "data", name)
                        if os.path.isfile(candpath):
                            src = candpath
                            break
                if src is None:
                    print(f"ERROR missing object for {rel} (name={name})", file=sys.stderr)
                    errors += 1
                    continue
                os.makedirs(os.path.dirname(dest) or out, exist_ok=True)
                try:
                    decrypt_age(src, dest)
                except subprocess.CalledProcessError:
                    print(f"ERROR decrypting {rel}", file=sys.stderr)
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
    fn name_distinguishes_backslash_from_separator() {
        // A single Unix component containing a backslash must not
        // collide with the two-component path a/b (the old code
        // replaced '\\' with '/', merging them into one object).
        let backslash = encrypted_name("pw", Path::new("a\\b"));
        let separator = encrypted_name("pw", Path::new("a/b"));
        assert_ne!(backslash, separator);
        assert_eq!(backslash, encrypted_name("pw", Path::new("a\\b")));
    }

    /// Speeds up scrypt in tests (the production default is 18).
    /// Fixtures that must carry a specific factor bypass the env via
    /// `encrypt_with_log_n`, so parallel tests setting this cannot
    /// race them.
    fn fast_work_factor() {
        std::env::set_var("RIPCORD_ENCRYPT_LOG_N", "10");
    }

    /// Encrypts `plaintext` to `dst` with an explicit work factor,
    /// bypassing the env-driven production resolution.
    fn encrypt_with_log_n(passphrase: &str, plaintext: &[u8], log_n: u8, dst: &Path) {
        use std::io::Write as _;
        let secret = age::secrecy::SecretString::from(passphrase.to_owned());
        let mut recipient = age::scrypt::Recipient::new(secret);
        recipient.set_work_factor(log_n);
        let encryptor = age::Encryptor::with_recipients(
            std::iter::once(&recipient as &dyn age::Recipient),
        )
        .unwrap();
        let mut out = std::fs::File::create(dst).unwrap();
        let mut writer = encryptor.wrap_output(&mut out).unwrap();
        writer.write_all(plaintext).unwrap();
        writer.finish().unwrap();
    }

    #[test]
    fn encrypted_header_reports_configured_work_factor() {
        let dir = tempfile_dir();
        let enc = dir.join("wf-enc.age");
        encrypt_with_log_n(
            "correct horse battery staple",
            b"hello ripcord",
            DEFAULT_ENCRYPT_LOG_N,
            &enc,
        );
        // Deterministic: NOT the machine-measured age target (~1s of
        // work here and now), which varies with load and has made
        // objects undecryptable under age's measured acceptance cap.
        assert_eq!(age_scrypt_log_n(&enc), Some(DEFAULT_ENCRYPT_LOG_N));
        assert_eq!(DEFAULT_ENCRYPT_LOG_N, 18);
    }

    #[test]
    fn scrypt_log_n_parses_age_header_and_rejects_plain() {
        let dir = tempfile_dir();
        let fake = dir.join("wf-parse-fake.age");
        std::fs::write(
            &fake,
            "age-encryption.org/v1\n-> scrypt abc123def456 21\n--- abc\n",
        )
        .unwrap();
        assert_eq!(age_scrypt_log_n(&fake), Some(21));
        let plain = dir.join("wf-parse-plain.txt");
        std::fs::write(&plain, "not an age file").unwrap();
        assert_eq!(age_scrypt_log_n(&plain), None);
    }

    #[test]
    fn decrypt_rejects_work_factor_above_cap_with_diagnostic() {
        let dir = tempfile_dir();
        let src = dir.join("cap-plain.txt");
        let enc = dir.join("cap-enc.age");
        std::fs::write(&src, b"hello ripcord").unwrap();
        encrypt_with_log_n("pw-cap", b"hello ripcord", DEFAULT_ENCRYPT_LOG_N, &enc);
        let mut sink: Vec<u8> = Vec::new();
        let err = decrypt_to_writer("pw-cap", &enc, &mut sink, None, 10).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("excessive scrypt work factor"), "{msg}");
        assert!(msg.contains("log_n=18"), "{msg}");
        assert!(msg.contains("RIPCORD_MAX_WORK_FACTOR=18"), "{msg}");
        assert!(msg.contains("GiB"), "{msg}");
    }

    #[test]
    fn decrypt_file_progress_removes_partial_output_on_failure() {
        fast_work_factor();
        let dir = tempfile_dir();
        let src = dir.join("partial-plain.txt");
        let enc = dir.join("partial-enc.age");
        let dec = dir.join("partial-dec.txt");
        std::fs::write(&src, b"hello ripcord, this will be corrupted").unwrap();
        encrypt_file("pw-partial", &src, &enc).unwrap();
        let mut bytes = std::fs::read(&enc).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        std::fs::write(&enc, &bytes).unwrap();
        assert!(decrypt_file_progress("pw-partial", &enc, &dec, None).is_err());
        assert!(!dec.exists(), "partial plaintext output must be removed");
    }

    #[test]
    fn work_factor_env_resolution_clamps_and_defaults() {
        assert_eq!(parse_work_factor(None, 18, 10, 24), 18);
        assert_eq!(parse_work_factor(Some("12"), 18, 10, 24), 12);
        assert_eq!(parse_work_factor(Some("junk"), 18, 10, 24), 18);
        assert_eq!(parse_work_factor(Some("999"), 18, 10, 24), 24);
        assert_eq!(parse_work_factor(Some("1"), 18, 10, 24), 10);
        assert_eq!(parse_work_factor(None, 24, 10, 30), 24);
        assert_eq!(parse_work_factor(Some("26"), 24, 10, 30), 26);
    }

    #[test]
    fn encrypt_decrypt_roundtrip() {
        fast_work_factor();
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
        fast_work_factor();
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
        fast_work_factor();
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
        fast_work_factor();
        let dir = tempfile_dir();
        let src = dir.join("hash2-plain.txt");
        let enc = dir.join("hash2-enc.age");
        std::fs::write(&src, b"hello ripcord").unwrap();
        encrypt_file("right-passphrase", &src, &enc).unwrap();
        assert!(decrypt_file_sha256("wrong-passphrase", &enc, None).is_err());
    }

    #[test]
    fn can_decrypt_with_matches_the_passphrase() {
        fast_work_factor();
        // Unique per test: the directory is removed at the end.
        let dir = std::env::temp_dir().join(format!("ripcord-can-decrypt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let plain = dir.join("p.bin");
        let enc = dir.join("p.age");
        std::fs::write(&plain, b"secret bytes").unwrap();
        encrypt_file("right", &plain, &enc).unwrap();
        assert!(can_decrypt_with(&enc, "right"));
        assert!(!can_decrypt_with(&enc, "wrong"));
        assert!(!can_decrypt_with(&plain, "right"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn encrypt_streaming_roundtrip_and_progress() {
        fast_work_factor();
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
