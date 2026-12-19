# Operations

## Scheduling

ripcord has no built-in daemon: invoke it from `launchd` or cron with the credential/passphrase environment variables set in the job's environment, e.g. `ripcord run --all`. A plan lock prevents overlapping runs of the same plan.

## Logging

Operational events are written as JSONL to `~/Library/Logs/ripcord/ripcord.log` on macOS (override with `[settings] log_dir` or `RIPCORD_LOG_DIR`), rotating at 10 MiB keeping two backups. It records run start/end, per-item failures, manifest flush warnings, and fatal errors — never credentials. Set `RIPCORD_S3_DEBUG=1` for per-attempt S3 detail (method, key, attempt, duration, outcome), the first place to look when an upload fails intermittently.

## Retention (`prune`)

`prune` applies to `snapshot` plans only: it keeps the newest N snapshots (`--keep-last`) plus the newest snapshot of each of the last D days (`--keep-daily`), always keeps the newest overall, and is a dry run unless `--yes` is given.

Safety rules:

- Prune refuses to run while a plan run is in progress.
- Objects referenced by any kept snapshot's manifest are never deleted, even when they live under an older snapshot's prefix (object-store reuse is by reference).
- Never delete snapshot prefixes by hand — newer snapshots may reference objects stored under older ones, and deleting them breaks restores. Always go through `prune`.

## S3 notes

- Above 64 MiB (override: `RIPCORD_S3_MULTIPART_THRESHOLD_MB`) uploads use multipart upload: 16 MiB minimum parts, growing so a file never exceeds ~9 000 parts (50 GiB ≈ 3 200 × 16 MiB; 300 GB ≈ 34 MiB parts). Parts are uploaded by a small worker pool in parallel (`RIPCORD_S3_UPLOAD_WORKERS`, default 4; bounded queue keeps memory limited even for huge files), each retried independently; failed uploads are aborted best-effort. Plain multipart uploads persist their progress locally (`~/.cache/ripcord/multipart/`) and resume instead of restarting when the same unchanged file is retried. Encrypted large files take the same resumable path when their ciphertext can be staged in that cache directory (free space is checked first, with a safety margin): the ciphertext is staged once next to the resume state and uploaded from there, so an interrupted encrypted multipart upload also resumes. When it cannot be staged, the file streams straight into multipart parts instead (a fresh age stream per attempt), so an interrupted encrypted multipart upload restarts from zero in that case - but no full-size staging copy is made.
- Transient failures (network errors, HTTP 408/429/5xx including B2's 503 SlowDown) are retried with exponential backoff and jitter (8 attempts, up to 60 s between tries, honouring `Retry-After`) for every operation.
- If a run is killed mid-multipart, the incomplete upload is left in the bucket until you abort it with the provider tools or a lifecycle rule.
