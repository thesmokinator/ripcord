# ripcord

Backup CLI for **iCloud Photos** and **iCloud Drive** to storage you control: local folders, attached drives, NAS, SMB/NFS mounts, and S3 buckets (including S3-compatible providers such as Backblaze B2, Wasabi, R2 or MinIO).

ripcord is written from scratch in Rust. It is not compatible with, and does not read, backups made by other tools: each destination holds a ripcord layout described below.

## Highlights

- **Multiple independent plans**, each with its own sources, destination, mode and encryption setting — e.g. encrypted Photos on a NAS, plain iCloud Drive files on S3.
- **Modes**: `snapshot` (dated folder/prefix per run), `incremental` (single live tree), `mirrored` (deletions move to `Deleted/`).
- **Hybrid on-disk model**: plain plans produce a normal, human-readable tree you can restore with Finder/`cp` alone; every run also writes a JSON manifest with hashes and per-item outcomes.
- **Optional age encryption**: contents *and* names encrypted, with a standalone `restore.sh` shipped inside the backup (needs only the standard `age` CLI and `python3` to read a backup without ripcord). Encrypted plans are therefore **not** readable as plain files — that is the point.
- **Resume**: interrupted runs keep an in-progress manifest and can be continued with `--resume`.
- **iCloud Drive files are always downloaded** before copying; failures are recorded per item and summarized in the final report (exit code 2).

## Build

Requires Rust 1.85+.

```sh
cargo build --release
# binary: target/release/ripcord
```

The Photos source additionally needs Xcode Command Line Tools (`swiftc`) at runtime to build its small PhotoKit exporter helper (cached under `~/.cache/ripcord/`). macOS only for Photos and iCloud materialization; folder sources and S3 destinations work on any platform.

## Configuration

Default path: `~/.config/ripcord/config.toml` (`--config` overrides). Generate a commented sample with:

```sh
ripcord init
```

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
mode = "incremental"
encrypt = false
sources = ["icloud-drive"]
exclude = ["__MACOSX/**"]
```

Notes:

- SMB/NFS/NAS destinations are ordinary mounted paths — ripcord does not speak SMB or NFS itself.
- Hidden files (any path component starting with `.`, e.g. `.DS_Store`, `._*` AppleDouble files, `.git/`) are skipped by default in every source. Set `include_hidden = true` on a plan (or once in `[settings]` for all plans) to keep them. Use `exclude` globs for a denylist of visible paths (e.g. `__MACOSX/**`).
- Secrets are referenced by **environment variable name only** (`passphrase_env`, `access_key_env`, `secret_key_env`). Never paste credentials into the config file.
- Sources: `photos` (Photos library originals), `icloud-drive` (the personal iCloud Drive folder, including Desktop/Documents when redirected there), or a `[[sources]]` folder id.

## Usage

```sh
ripcord list                                    # show plans/destinations
ripcord run --plan photos-nas                   # run one plan
ripcord run --all                               # run every plan in sequence
ripcord run --plan drive-s3 --resume            # resume an interrupted run
ripcord run --plan drive-s3 --dry-run           # preview only
ripcord status                                  # last run per plan
ripcord snapshots --plan photos-nas             # list runs/snapshots of a plan
ripcord verify --plan photos-nas                # check manifest vs destination
ripcord restore --plan photos-nas --out ~/restore
ripcord restore --all --out ~/restore           # every plan, same output dir
ripcord restore --plan photos-nas --run <run-id> --out ~/restore-old

# retention: preview first, then apply
ripcord prune --plan photos-nas --keep-last 7 --keep-daily 14
ripcord prune --plan photos-nas --keep-last 7 --keep-daily 14 --yes

# machine-readable output (progress stays on stderr)
ripcord --json run --all
ripcord --json status
```

Exit codes: `0` success, `1` fatal error, `2` run completed with per-item errors (details in the manifest and the printed report).

Progress is reported on stderr (a width-aware spinner with per-source counters on a terminal, periodic status lines otherwise; `--quiet` disables it). Item errors are also reported immediately — as persistent lines above the spinner on a terminal, as their own lines otherwise — in addition to the final report and the manifest. Stdout is never used for progress, so `--json` output stays machine-readable.

Scheduling: use `launchd` (or cron) to invoke `ripcord run --all` with the credential environment variables set. ripcord has no built-in daemon.

## Modes

| | `incremental` | `mirrored` | `snapshot` |
|---|---|---|---|
| At the destination | One live tree, updated in place | Live tree plus `Deleted/` | One dated folder/prefix per run |
| File deleted at the source | Left untouched at the destination (orphan) | Moved to `Deleted/…` | Absent from newer snapshots, present in older ones |
| File modified at the source | Overwritten | Overwritten | New version in the new snapshot; old one intact |
| Accidental mass deletion | Destination unaffected | Everything lands in `Deleted/`, recoverable | Next run is empty; earlier snapshots intact |
| Restore | Copy the tree (no tool needed when unencrypted) | Copy the tree; deleted files are in `Deleted/` | Pick a run with `--run` and restore that point in time |
| Storage cost | Minimal | One copy plus `Deleted/` orphans | Grows by changed files only (object stores reuse unchanged objects by reference) |

All three modes remain available because different people need different things; `snapshot` is the recommended default for irreplaceable data such as Photos.

## Retention (`prune`)

`prune` applies to `snapshot` plans only. It keeps the newest N snapshots (`--keep-last`) plus the newest snapshot of each of the last D days (`--keep-daily`), and deletes everything else. The newest snapshot is always kept. Without `--yes`, prune is a dry run and deletes nothing.

Safety rules:

- Prune refuses to run while a plan run is in progress.
- Objects referenced by any kept snapshot's manifest are never deleted, even when they physically live under an older snapshot's prefix (object-store snapshot reuse works by reference).
- Never delete snapshot prefixes by hand: a newer snapshot may reference objects stored under an older one, and deleting them breaks restores. Always go through `prune`.

## On-disk layout

Plain incremental/mirrored:

```
<destination>/
  Photos/2024/IMG_0001.HEIC
  Files/Documents/contract.pdf
  Deleted/...            (mirrored deletions)
  .ripcord/state.json
  .ripcord/runs/<run-id>.manifest.jsonl
```

Plain snapshot: same tree under `<destination>/<run-id>/...`, with hard links to the previous snapshot for unchanged files on filesystems that support them. S3 snapshots upload only new/changed objects; unchanged entries reference the earlier object from the manifest (`ref_key`).

Encrypted (`encrypt = true`):

```
<destination>/                       (incremental: at root; snapshot: per run)
  data/<hmac-of-original-path>       # age ciphertext
  manifest.jsonl.age                 # age-encrypted JSONL manifest
  RESTORE.md  restore.sh             # standalone restore kit (no secrets)
```

Object names are HMACs of the original relative paths: neither names nor contents are visible at rest. The restore kit needs the `age` CLI and `python3`, plus the plan passphrase.

## iCloud Drive materialization

Files that exist only as iCloud placeholders (`name.ext.icloud`) or as evicted items are downloaded by ripcord itself before copying:

- At plan start, ripcord requests a recursive download of the iCloud Drive root, so the file-provider daemon fetches in parallel while the backup proceeds.
- Per file, it asks `NSFileManager` to materialize the item (checking every error), with a checked `brctl download` retry on the parent folder. The progress line shows the file currently downloading and the bytes materialized so far.
- If nothing changes for 60 seconds (placeholder still present, size and status unchanged) after both trigger attempts, the file fails fast with a clear error instead of waiting out the per-file timeout (`download_timeout_secs`, default 300 s).

Any failure becomes an `error` manifest record and is listed in the final report; the run continues with the remaining files.

## Photos and TCC (macOS)

PhotoKit export is done by a small embedded Swift helper compiled on first use. macOS may attribute the Photos permission to your terminal; to own the consent explicitly, build the helper bundle and grant access once:

```sh
ripcord helper-app --out ~/Applications
~/Applications/RipcordHelper.app/Contents/MacOS/RipcordHelper --out /tmp/x   # expect a Photos prompt
# then, in config.toml:
# [settings]
# photos_helper_path = "/Users/you/Applications/RipcordHelper.app/Contents/MacOS/RipcordHelper"
```

**Staging note:** the exporter writes every original to a temporary directory under `$TMPDIR` first, together with its manifest; ripcord then uploads one asset at a time and deletes each staged file right after it is stored. Temporary disk use therefore starts at roughly the size of the whole export and shrinks during the upload. If a run is interrupted, staged files that were not yet uploaded remain in `$TMPDIR` until the next run or a manual cleanup.

## Limitations (v0.1)

- S3 uploads above 64 MiB use multipart upload (16 MiB minimum parts, growing so a file never exceeds ~9 000 parts; override the threshold with `RIPCORD_S3_MULTIPART_THRESHOLD_MB`). Transient failures (network errors, HTTP 408/429/5xx) are retried with backoff. Before copying, the previous run's objects are existence-checked with a parallel HEAD pre-check over keep-alive connections (`RIPCORD_S3_HEAD_WORKERS`, default 4). If a run is killed mid-multipart, the incomplete upload is left in the bucket: abort it with the provider tools or a lifecycle rule.
- Photos originals are staged through a temporary directory (deleted as they are copied); peak temp-disk use can approach the library size if the run is interrupted mid-export.
- Hash-skip decisions trust size+mtime first, content hash second.
- macOS only for `photos` and `icloud-drive` materialization.
- No automatic scheduling daemon; invoke `ripcord run` from launchd/cron.

## Development

```sh
cargo test       # unit + end-to-end engine tests (folder destinations)
cargo clippy     # lint
```

License: MIT.
