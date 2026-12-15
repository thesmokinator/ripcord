# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.1.1] - 2026-12-15

### Added

- Gated S3 integration test (`tests/s3_integration.rs`, `RIPCORD_MOTO_TEST=1`) against local moto covering single-part PUT/HEAD/GET, parallel multipart uploads and encrypted streaming upload with restore hash check; runs in a dedicated CI job.

### Changed

- Folder destination writes share one atomic temp-file/rename helper.
- S3 SigV4 request signing is shared between object and bucket-listing requests.
- Destination store and state opening is centralized for restore, verify, snapshots, prune and status.

## [0.1.0] - 2026-12-14

First public release.

### Added

- Backup plans for **iCloud Photos**, **iCloud Drive** and local folders to folder/NAS/SMB/NFS mounts and S3-compatible destinations (Backblaze B2, Wasabi, R2, MinIO, …), with `snapshot`, `incremental` and `mirrored` modes.
- Optional **age encryption** of file contents and names (HMAC object names, encrypted manifest), with a standalone restore kit (`restore.sh` + `RESTORE.md`).
- Commands: `run` (single plan, `--all`, `--resume`, `--dry-run`), `list`, `status`, `snapshots`, `verify`, `restore`, `prune`, `init`.
- Retention for snapshot plans: `prune --keep-last/--keep-daily`, dry-run by default, with safety rules that protect objects referenced by kept snapshots.
- Deep verification and restore check: `verify --deep` downloads and decrypts every object and compares its SHA-256 with the manifest; `restore --check` hashes restored files.
- Progress reporting on stderr: width-aware spinner, live pre-check counts, per-file download/encryption/upload progress with rate and ETA, and immediate error lines; `--quiet` and `--json` supported.
- S3 multipart uploads with parallel part workers and bounded queue, retry/backoff with jitter and `Retry-After`, keep-alive connections, and parallel existence pre-check (`RIPCORD_S3_HEAD_WORKERS`).
- Tool-driven iCloud Drive materialization with live progress and fail-fast timeout; unchanged files are skipped from placeholder metadata without downloading; `evict_after_copy` reclaims local disk.
- Photos export with streaming consumption and live exporter progress; exporter cached under `~/.cache/ripcord/`.
- Operational JSONL log (`~/Library/Logs/ripcord/ripcord.log`) with rotation and optional per-attempt S3 debug (`RIPCORD_S3_DEBUG=1`).
- Hidden files skipped by default with `include_hidden` opt-in; `exclude` globs; chunked manifest writes keeping `--resume` crash-safe.
- `--version` stamped with the git commit SHA.

### Fixed

- Restore continues past per-file failures, reports every problem, leaves no partial files and exits non-zero if anything failed.
- Stream age decryption from file instead of loading ciphertext into memory.
- Deterministic scrypt work factor so objects are always decryptable under the age acceptance cap.
- Truncated downloads are detected and reported distinctly from decryption errors.
- Path traversal and containment checks hardened for restore and snapshot handling.
- Multipart worker errors are propagated instead of being swallowed; plain multipart uploads resume from local progress.

[0.1.1]: https://github.com/thesmokinator/ripcord/releases/tag/v0.1.1
[0.1.0]: https://github.com/thesmokinator/ripcord/releases/tag/v0.1.0
