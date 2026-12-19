# How it works

## How a run works

Files are processed **one at a time**, never all staged first (Photos is the exception, see below):

1. Previous-run objects are existence-checked with a parallel HEAD pre-check (keep-alive connections; `RIPCORD_S3_HEAD_WORKERS`, default 4) — live `verifying X/Y` progress.
2. The source is enumerated; iCloud items are materialized (downloaded) just before use, with the current file and downloaded bytes shown in the progress line.
3. The file is hashed (SHA-256) and compared with the previous manifest: unchanged files are skipped or referenced, never re-uploaded.
4. Changed/new files are stored — age-encrypted and/or uploaded — with live per-file progress. Large encrypted files are staged once in the local cache when space allows (resumable upload) and streamed directly into multipart parts otherwise; smaller encrypted files use a temporary staging file that is always deleted afterwards.
5. Outcomes are appended to the run manifest in chunks (every 500 items or 5 minutes; intermediate flush failures are warnings and retried, only the final flush is fatal), keeping `--resume` crash-safe without rewriting the whole manifest; state is saved at the end.

Progress goes to stderr: a width-aware spinner with counters on a terminal (including live pre-check counts and per-file download/encryption/upload progress with rate and ETA when the file size is known), periodic status lines otherwise. Item errors are reported immediately (persistent line above the spinner) *and* in the final report. `verify` and `restore` report progress the same way (`verifying X/Y` with a parallel HEAD check; `restoring X/Y` with the current file and its downloaded/decrypted bytes) so a long check or restore is never silent; `--quiet` suppresses all of it. `verify --deep` goes further: it downloads every object (decrypting encrypted objects as a stream, never materializing plaintext) and compares each SHA-256 with the manifest, proving the backup restores byte-for-byte without writing anywhere. Downloads are length-checked (a short body is reported as a truncated download, not a decryption error), download/decrypt failures are retried once, and every problem is logged with its destination key, origin run and expected/actual hashes.

## Layout & encryption

Plain incremental/mirrored destinations hold `Photos/…`, `Files/…`, and (mirrored) `Deleted/…`, plus `.ripcord/state.json` and per-run manifests under `.ripcord/runs/`. Plain snapshots put the same tree under `<run-id>/…`, hard-linking unchanged files on folder destinations; on S3 only new/changed objects are uploaded and unchanged entries reference the earlier object (`ref_key`).

Encrypted plans (`encrypt = true`, passphrase from `passphrase_env`, default `RIPCORD_PASSPHRASE`) store age ciphertexts flat under `data/<hmac-of-original-path>`, an age-encrypted `manifest.jsonl.age`, and a plaintext restore kit (`RESTORE.md` + `restore.sh`, no secrets). Neither names nor contents are visible at rest — that is the point, so encrypted backups are *not* readable as plain files. The scrypt work factor is fixed (`log_n=18`; override `RIPCORD_ENCRYPT_LOG_N`) rather than machine-measured, so objects are always decryptable under age's acceptance cap; decryption accepts up to `log_n=24` by default (override `RIPCORD_MAX_WORK_FACTOR` for legacy objects measured higher under load). Restore continues past per-file failures, reports every problem, leaves no partial files, and exits non-zero if anything failed.

Restoring encrypted backups: `ripcord restore` reads S3 destinations directly. The standalone kit needs only the `age` CLI and `python3` plus the passphrase, but for S3 you must first sync the backup prefix to a local folder.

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
