# ripcord

[![CI](https://github.com/thesmokinator/ripcord/actions/workflows/ci.yml/badge.svg)](https://github.com/thesmokinator/ripcord/actions/workflows/ci.yml) [![Version](https://img.shields.io/github/v/release/thesmokinator/ripcord?label=version)](https://github.com/thesmokinator/ripcord/releases) [![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

Backup CLI for **iCloud Photos** and **iCloud Drive** to storage you control: local folders, attached drives, NAS / SMB / NFS mounts, and S3 or S3-compatible buckets (Backblaze B2, Wasabi, R2, MinIO, …) — with dated snapshots, optional age encryption, and restores that are verified byte for byte.

![Terminal demo: snapshot backup, edit and delete a source file, a second snapshot, verify --deep, restore --check and diff against the source](docs/demo.gif)

## Scope and status

ripcord is early-stage software (v0.1.x). Know the boundaries before relying on it:

- **macOS only** (macOS 13 Ventura or later): iCloud Photos and iCloud Drive exist only on Apple platforms.
- **What it backs up:** originals from the Photos library and files in your iCloud Drive folder (including Desktop/Documents when redirected there). It does **not** back up Messages, Notes, Mail, app data, iCloud account/device settings, or whole-device iPhone/iPad backups.
- **No built-in daemon or scheduler:** run `ripcord run --all` from `launchd` or cron (see *Scheduling*).
- **Encryption has no recovery:** encrypted plans use age with your passphrase. If you lose the passphrase, the backup cannot be restored; keep a copy somewhere safe and test a restore. Each encrypted backup also ships a standalone `restore.sh` kit that needs only `age` and `python3`.
- **v0.1 limitations** are listed under *Limitations*; ripcord is written from scratch in Rust and is not a replacement for Time Machine or a complete device backup strategy.

## Install

With Homebrew (recommended; no Rust toolchain, no Xcode Command Line Tools):

```sh
brew install thesmokinator/ripcord/ripcord
```

Or grab the universal macOS tarball (Apple Silicon + Intel, macOS 13+) and its `SHA256SUMS` from [Releases](https://github.com/thesmokinator/ripcord/releases), verify the checksum, extract it and put `ripcord` on your `PATH`. Prefer `curl` or Homebrew over a browser download: browser-downloaded copies get the macOS quarantine flag, and Gatekeeper will ask you to allow the binary in System Settings > Privacy & Security > "Open Anyway".

From source (for contributors and development builds):

```sh
git clone https://github.com/thesmokinator/ripcord.git
cd ripcord
cargo install --path .
```

Requires Rust 1.85+. Source builds do not embed the prebuilt Photos helper: the first Photos run compiles the exporter with `/usr/bin/swiftc`, so they need Xcode Command Line Tools. Homebrew and release binaries embed the prebuilt helper and need neither Rust nor the Command Line Tools.

## Try it in 5 minutes

A local folder-to-folder snapshot backup and verified restore — no Photos library, no S3 credentials, no network:

```sh
DEMO="$HOME/ripcord-demo"
rm -rf "$DEMO"
mkdir -p "$DEMO/source" "$DEMO/backup"
printf 'hello from ripcord\n' > "$DEMO/source/hello.txt"

cat > "$DEMO/config.toml" <<EOF
[[destinations]]
id = "backup"
kind = "folder"
path = "$DEMO/backup"

[[sources]]
id = "files"
kind = "folder"
path = "$DEMO/source"

[[plans]]
name = "demo"
destination = "backup"
mode = "snapshot"
encrypt = false
sources = ["files"]
EOF

ripcord --config "$DEMO/config.toml" run --plan demo
ripcord --config "$DEMO/config.toml" verify --plan demo --deep
ripcord --config "$DEMO/config.toml" restore --plan demo --out "$DEMO/restored" --check
diff -r "$DEMO/source" "$DEMO/restored/files" && echo "restore matches the source"
```

`verify --deep` downloads and hashes every object against the manifest; `restore --check` hashes every restored file against the same manifest. Restores keep each source under its id (`files/…` here), so multiple sources can share one restore tree.

## Restore

Backing up is only half the job. To restore a plan (latest snapshot by default, or a specific run with `--run <id>`):

```sh
ripcord verify --plan <name> --deep                    # prove the backup is intact
ripcord restore --plan <name> --out <dir> --check      # restore and verify SHA-256 per file
ripcord restore --plan <name> --run <id> --out <dir>   # restore an earlier snapshot
```

Unencrypted backups are plain file trees: copying them back with Finder or `cp` works too. Encrypted backups can be restored by `ripcord` itself, or offline with the standalone `restore.sh` kit written next to each encrypted backup. The full command list is under *Commands* below.

## Configuration

Default path: `~/.config/ripcord/config.toml` (override with `--config`). `examples/b2.toml` shows the reference setup: encrypted Photos + Drive snapshot plans sharing one Backblaze B2 bucket under `photos/` and `drive/` prefixes.

```toml
[[destinations]]
id = "nas"
kind = "folder"
path = "/Volumes/Backup/ripcord"

[[destinations]]
id = "s3"
kind = "s3"
bucket = "my-backups"
region = "eu-central-1"
prefix = "ripcord"
# endpoint = "https://s3.example.com"   # S3-compatible endpoint
# server_side_encryption = "AES256"

[[sources]]
id = "docs"
kind = "folder"
path = "/Users/you/Documents"

[[plans]]
name = "photos-nas"
destination = "nas"
mode = "snapshot"
encrypt = true
passphrase_env = "RIPCORD_PHOTOS_PASSPHRASE"
sources = ["photos"]

[[plans]]
name = "drive-s3"
destination = "s3"
mode = "mirrored"
encrypt = false
sources = ["icloud-drive"]
exclude = ["__MACOSX/**"]
```

Notes:

- SMB/NFS/NAS destinations are ordinary mounted paths; ripcord does not speak SMB or NFS itself.
- Secrets are referenced by **environment variable name only** (`passphrase_env`, `access_key_env`, `secret_key_env`; the S3 credential variables default to `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY`). Never paste credentials into the config file.
- Sources: `photos`, `icloud-drive` (the personal iCloud Drive folder, including Desktop/Documents when redirected there), or a `[[sources]]` folder id.
- Hidden files (any path component starting with `.`, e.g. `.DS_Store`, `._*`, `.git/`) are skipped by default in every source. Set `include_hidden = true` on a plan (or once in `[settings]`) to keep them; use `exclude` globs (`*` within a segment, `**` across segments) as a denylist for visible paths.

## Commands

```sh
ripcord list                                        # plans and destinations
ripcord run --plan <name>                           # one plan
ripcord run --all                                   # every plan, in sequence
ripcord run --plan <name> --resume                  # continue an interrupted run
ripcord run --plan <name> --dry-run                 # preview (still downloads/exports locally)
ripcord status                                      # last run per plan
ripcord snapshots --plan <name>                     # runs/snapshots of a plan
ripcord verify --plan <name>                        # manifest vs destination (existence)
ripcord verify --plan <name> --deep                 # also download+decrypt+hash every object vs manifest SHA-256
ripcord restore --plan <name> --out <dir>           # restore one plan
ripcord restore --all --out <dir>                   # restore every plan into one tree
ripcord restore --plan <name> --run <id> --out <dir>
ripcord restore --plan <name> --out <dir> --check    # hash each restored file vs manifest SHA-256
ripcord prune --plan <name> --keep-last 7 --keep-daily 14          # dry run
ripcord prune --plan <name> --keep-last 7 --keep-daily 14 --yes    # apply
```

Global flags: `--config <path>`, `--json` (machine-readable stdout; progress stays on stderr), `--quiet`.

Exit codes: `0` success, `1` fatal error, `2` run completed with per-item errors (details in the manifest and the final report).

## How a run works

Files are processed **one at a time**, never all staged first (Photos is the exception, see below):

1. Previous-run objects are existence-checked with a parallel HEAD pre-check (keep-alive connections; `RIPCORD_S3_HEAD_WORKERS`, default 4) — live `verifying X/Y` progress.
2. The source is enumerated; iCloud items are materialized (downloaded) just before use, with the current file and downloaded bytes shown in the progress line.
3. The file is hashed (SHA-256) and compared with the previous manifest: unchanged files are skipped or referenced, never re-uploaded.
4. Changed/new files are stored — age-encrypted and/or uploaded — with live per-file progress. Large encrypted files are encrypted as a stream directly into multipart parts (no full-size staging copy on disk); smaller encrypted files use a temporary staging file that is always deleted afterwards.
5. Outcomes are appended to the run manifest in chunks (every 500 items or 5 minutes; intermediate flush failures are warnings and retried, only the final flush is fatal), keeping `--resume` crash-safe without rewriting the whole manifest; state is saved at the end.

Progress goes to stderr: a width-aware spinner with counters on a terminal (including live pre-check counts and per-file download/encryption/upload progress with rate and ETA when the file size is known), periodic status lines otherwise. Item errors are reported immediately (persistent line above the spinner) *and* in the final report. `verify` and `restore` report progress the same way (`verifying X/Y` with a parallel HEAD check; `restoring X/Y` with the current file and its downloaded/decrypted bytes) so a long check or restore is never silent; `--quiet` suppresses all of it. `verify --deep` goes further: it downloads every object (decrypting encrypted objects as a stream, never materializing plaintext) and compares each SHA-256 with the manifest, proving the backup restores byte-for-byte without writing anywhere. Downloads are length-checked (a short body is reported as a truncated download, not a decryption error), download/decrypt failures are retried once, and every problem is logged with its destination key, origin run and expected/actual hashes.

## Modes

| | `incremental` | `mirrored` | `snapshot` |
|---|---|---|---|
| At the destination | One live tree, updated in place | Live tree plus `Deleted/` | One dated folder/prefix per run |
| File deleted at the source | Left untouched (orphan) | Moved to `Deleted/…` | Absent from newer snapshots, present in older ones |
| File modified at the source | Overwritten | Overwritten | New version in the new snapshot; old one intact |
| Accidental mass deletion | Destination unaffected | Everything lands in `Deleted/`, recoverable | Next run is empty; earlier snapshots intact |
| Restore | Copy the tree | Copy the tree; deleted files are in `Deleted/` | Pick a run with `--run` |
| Storage cost | Minimal | One copy plus `Deleted/` orphans | Grows by changed files only (unchanged objects are referenced, not duplicated) |

All three modes remain available because different people need different things; `snapshot` is the recommended default for irreplaceable data such as Photos.

## Layout & encryption

Plain incremental/mirrored destinations hold `Photos/…`, `Files/…`, and (mirrored) `Deleted/…`, plus `.ripcord/state.json` and per-run manifests under `.ripcord/runs/`. Plain snapshots put the same tree under `<run-id>/…`, hard-linking unchanged files on folder destinations; on S3 only new/changed objects are uploaded and unchanged entries reference the earlier object (`ref_key`).

Encrypted plans (`encrypt = true`, passphrase from `passphrase_env`, default `RIPCORD_PASSPHRASE`) store age ciphertexts flat under `data/<hmac-of-original-path>`, an age-encrypted `manifest.jsonl.age`, and a plaintext restore kit (`RESTORE.md` + `restore.sh`, no secrets). Neither names nor contents are visible at rest — that is the point, so encrypted backups are *not* readable as plain files. The scrypt work factor is fixed (`log_n=18`; override `RIPCORD_ENCRYPT_LOG_N`) rather than machine-measured, so objects are always decryptable under age's acceptance cap; decryption accepts up to `log_n=24` by default (override `RIPCORD_MAX_WORK_FACTOR` for legacy objects measured higher under load). Restore continues past per-file failures, reports every problem, leaves no partial files, and exits non-zero if anything failed.

Restoring encrypted backups: `ripcord restore` reads S3 destinations directly. The standalone kit needs only the `age` CLI and `python3` plus the passphrase, but for S3 you must first sync the backup prefix to a local folder.

## Retention (`prune`)

`prune` applies to `snapshot` plans only: it keeps the newest N snapshots (`--keep-last`) plus the newest snapshot of each of the last D days (`--keep-daily`), always keeps the newest overall, and is a dry run unless `--yes` is given.

Safety rules:

- Prune refuses to run while a plan run is in progress.
- Objects referenced by any kept snapshot's manifest are never deleted, even when they live under an older snapshot's prefix (object-store reuse is by reference).
- Never delete snapshot prefixes by hand — newer snapshots may reference objects stored under older ones, and deleting them breaks restores. Always go through `prune`.

## iCloud Drive materialization

Files that exist only as placeholders (`name.ext.icloud`) or as evicted items are downloaded by ripcord itself:

- At plan start, ripcord requests a recursive download of the iCloud Drive root, so the file-provider daemon fetches in parallel while the backup proceeds.
- Unchanged files are detected from placeholder metadata (logical size + modification date, read from Foundation resource values or the legacy `.icloud` placeholder plist) and skipped **without downloading**; only new or changed files are materialized.
- Per file, it asks `NSFileManager` to materialize the item (checking every error), with a checked `brctl download` retry on the parent folder when nothing progresses. The progress line shows the file currently downloading, bytes materialized so far, and the expected total when known.
- If nothing changes for 60 seconds (placeholder present, size and status unchanged) after both attempts, the file fails fast with a clear error — no blind wait for the per-file timeout (`download_timeout_secs`, default 300 s; settable per plan or in `[settings]`).
- With `evict_after_copy = true` on a plan, the local iCloud copy is evicted (`brctl evict`) after a successful upload to reclaim disk; later runs still skip unchanged evicted files via placeholder metadata.

Any failure becomes an `error` manifest record, is shown immediately, and is summarized in the final report; the run continues with the remaining files.

## Photos and TCC (macOS)

PhotoKit export is done by a small Swift helper (source: `helpers/photos-exporter.swift`). Homebrew and release binaries embed a prebuilt universal copy built in CI, which is written to `~/.cache/ripcord/photo-exporter` on first use and needs no developer tools. Development builds without the embedded helper compile the source with `/usr/bin/swiftc` on first use and therefore need Xcode Command Line Tools. On the first Photos run, macOS asks for Photos permission for the terminal (or other process) running ripcord: grant it in System Settings > Privacy & Security > Photos. The permission is attributed to that terminal, so Photos runs should be launched from a terminal that has it (and re-granted if you switch terminals); this consent prompt is required on every install path. The exporter only reads asset resources; it never writes to the Photos library.

**Staging note:** the exporter streams originals to a temporary directory under `$TMPDIR` alongside its manifest, and ripcord consumes each asset (upload, then delete the staged file) as soon as it appears; while several assets are queued unconsumed the exporter is paused, so temporary disk use stays bounded by the queued assets rather than the whole library. Export progress (`[n/total]` lines) is forwarded to stderr live. If a run is interrupted, staged files that were not yet uploaded remain in `$TMPDIR` until the next run’s stale-staging cleanup or a manual cleanup.

## Logging

Operational events are written as JSONL to `~/Library/Logs/ripcord/ripcord.log` on macOS (override with `[settings] log_dir` or `RIPCORD_LOG_DIR`), rotating at 10 MiB keeping two backups. It records run start/end, per-item failures, manifest flush warnings, and fatal errors — never credentials. Set `RIPCORD_S3_DEBUG=1` for per-attempt S3 detail (method, key, attempt, duration, outcome), the first place to look when an upload fails intermittently.

## Scheduling

ripcord has no built-in daemon: invoke it from `launchd` or cron with the credential/passphrase environment variables set in the job's environment, e.g. `ripcord run --all`. A plan lock prevents overlapping runs of the same plan.

## S3 notes

- Above 64 MiB (override: `RIPCORD_S3_MULTIPART_THRESHOLD_MB`) uploads use multipart upload: 16 MiB minimum parts, growing so a file never exceeds ~9 000 parts (50 GiB ≈ 3 200 × 16 MiB; 300 GB ≈ 34 MiB parts). Parts are uploaded by a small worker pool in parallel (`RIPCORD_S3_UPLOAD_WORKERS`, default 4; bounded queue keeps memory limited even for huge files), each retried independently; failed uploads are aborted best-effort. Plain multipart uploads persist their progress locally (`~/.cache/ripcord/multipart/`) and resume instead of restarting when the same unchanged file is retried; encrypted streaming uploads always start a fresh age stream (see Limitations). Encrypted large files stream straight into multipart parts, so neither a full-size staging copy nor a second read pass is needed.
- Transient failures (network errors, HTTP 408/429/5xx including B2's 503 SlowDown) are retried with exponential backoff and jitter (8 attempts, up to 60 s between tries, honouring `Retry-After`) for every operation.
- If a run is killed mid-multipart, the incomplete upload is left in the bucket until you abort it with the provider tools or a lifecycle rule.

## Limitations (v0.1)

- Hash-skip decisions trust size+mtime first, content hash second.
- macOS 13+ is the only supported platform (iCloud Drive and Photos are macOS/iOS-only); CI runs on macOS.
- No parallel file uploads: one file at a time (multipart parts of a single file upload in parallel).
- Only Photos originals and the iCloud Drive folder are covered; Messages, Notes, Mail, app data and iCloud device settings are out of scope.
- No built-in daemon/scheduler: use `launchd` or cron.
- Losing the passphrase of an encrypted plan makes that backup unrecoverable; keep the passphrase safe.

## Development

```sh
cargo test                          # unit + folder engine + CLI end-to-end (moto test skipped)
cargo clippy --all-targets -- -D warnings

# S3 integration test (gated; skipped by plain `cargo test`):
docker run --rm -p 5050:5000 motoserver/moto
RIPCORD_MOTO_TEST=1 cargo test --test s3_integration
```

Test coverage at v0.1.0 (LLVM region coverage, union across test binaries; the S3 network paths are covered by the gated moto integration test in CI, and the macOS Photos/iCloud integrations by manual live smokes):

| Area | Regions |
| --- | --- |
| `main.rs` (CLI dispatch, via CLI tests) | ~75% |
| `manifest.rs`, `run.rs` | ~70–75% |
| `encrypt.rs`, `macos.rs` | ~66–71% |
| `progress.rs`, `config.rs` | ~60–62% |
| `dest.rs`, `source.rs` | ~44–50% |
| `s3.rs` (signing/retry/planning; live flows via gated moto test) | ~26% |
| `photos.rs` (PhotoKit/Swift exporter; manual smoke only) | 0% automated |

License: MIT. See [CONTRIBUTING.md](CONTRIBUTING.md), [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md), and [SECURITY.md](SECURITY.md).
