# Configuration

Default config path: `~/.config/ripcord/config.toml` (override with `--config <path>`). `examples/b2.toml` shows the reference setup: encrypted Photos + iCloud Drive snapshot plans sharing one Backblaze B2 bucket under `photos/` and `drive/` prefixes.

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
- Modes (`incremental`, `mirrored`, `snapshot`) are compared in the [README](../README.md#modes).
