# ripcord

[![CI](https://github.com/thesmokinator/ripcord/actions/workflows/ci.yml/badge.svg)](https://github.com/thesmokinator/ripcord/actions/workflows/ci.yml) [![Version](https://img.shields.io/github/v/release/thesmokinator/ripcord?label=version)](https://github.com/thesmokinator/ripcord/releases) [![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

Backup CLI for **iCloud Photos** and **iCloud Drive** to storage you control: local folders, attached drives, NAS / SMB / NFS mounts, and S3 or S3-compatible buckets (Backblaze B2, Wasabi, R2, MinIO, …) — with dated snapshots, optional age encryption, and restores that are verified byte for byte.

![Terminal demo: snapshot backup, edit and delete a source file, a second snapshot, verify --deep, restore --check and diff against the source](docs/demo.gif)

## Scope and status

ripcord is early-stage software: know the boundaries before relying on it:

- **macOS only** (macOS 13 Ventura or later): iCloud Photos and iCloud Drive exist only on Apple platforms.
- **What it backs up:** originals from the Photos library and files in your iCloud Drive folder (including Desktop/Documents when redirected there). It does **not** back up Messages, Notes, Mail, app data, iCloud account/device settings, or whole-device iPhone/iPad backups.
- **No built-in daemon or scheduler:** run `ripcord run --all` from `launchd` or cron (see [docs/operations.md](docs/operations.md#scheduling)).
- **Encryption has no recovery:** encrypted plans use age with your passphrase. If you lose the passphrase, the backup cannot be restored; keep a copy somewhere safe and test a restore. Each encrypted backup also ships a standalone `restore.sh` kit that needs only `age` and `python3`.
- **Known limitations:** hash-skip decisions trust size+mtime before content hash; uploads process one file at a time (multipart parts of a single file upload in parallel); an interrupted encrypted multipart upload resumes when its ciphertext can be staged locally, and restarts from zero otherwise. ripcord is written from scratch in Rust and is not a replacement for Time Machine or a complete device backup strategy.
- **First Photos run:** macOS asks for Photos access for the terminal you launch ripcord from; this consent prompt is required on every install path (see [docs/how-it-works.md](docs/how-it-works.md#photos-and-tcc-macos)).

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

Unencrypted backups are plain file trees: copying them back with Finder or `cp` works too. Encrypted backups can be restored by `ripcord` itself, or offline with the standalone `restore.sh` kit written next to each encrypted backup. Full command reference: [docs/commands.md](docs/commands.md).

## Configuration

ripcord reads `~/.config/ripcord/config.toml` (override with `--config <path>`). A minimal folder-to-folder plan is in *Try it in 5 minutes* above; `examples/b2.toml` shows an encrypted Photos + iCloud Drive setup sharing one Backblaze B2 bucket. Destinations, sources, environment-only secrets, hidden files and `exclude` globs are covered in [docs/configuration.md](docs/configuration.md).

## Commands

```sh
ripcord list                                  # plans and destinations
ripcord run --plan <name>                     # one plan (--all, --resume, --dry-run)
ripcord status                                # last run per plan
ripcord snapshots --plan <name>               # runs/snapshots of a plan
ripcord verify --plan <name> [--deep]         # existence check, or download+decrypt+hash everything
ripcord restore --plan <name> --out <dir> [--check] [--run <id>]
ripcord prune --plan <name> --keep-last 7 --keep-daily 14 [--yes]
```

Global flags (`--config`, `--json`, `--quiet`), exit codes and the full command list are in [docs/commands.md](docs/commands.md).

## Modes

| | `incremental` | `mirrored` | `snapshot` |
|---|---|---|---|
| At the destination | One live tree, updated in place | Live tree plus `Deleted/` | One dated folder/prefix per run |
| File deleted at the source | Left untouched (orphan) | Moved to `Deleted/…` | Absent from newer snapshots, present in older ones |
| File modified at the source | Overwritten | Overwritten | New version in the new snapshot; old one intact |
| Accidental mass deletion | Destination unaffected | Everything lands in `Deleted/`, recoverable | Next run is empty; earlier snapshots intact |
| Restore | Copy the tree | Copy the tree; deleted files are in `Deleted/` | Pick a run with `--run` |
| Storage cost | Minimal | One copy plus `Deleted/` orphans | Grows by changed files only (unchanged objects are referenced, not duplicated) |

`snapshot` is the recommended default for irreplaceable data such as Photos.

## Documentation

- [Configuration](docs/configuration.md) — destinations, sources, plans, secrets, filters.
- [Commands](docs/commands.md) — full CLI reference, global flags and exit codes.
- [How it works](docs/how-it-works.md) — run lifecycle, layout and encryption, iCloud Drive materialization, Photos/TCC.
- [Operations](docs/operations.md) — scheduling, logging, retention (`prune`), S3 notes.
- [Development](docs/development.md) — tests, local S3 integration and coverage.

License: MIT. See [CONTRIBUTING.md](CONTRIBUTING.md), [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md), and [SECURITY.md](SECURITY.md).
