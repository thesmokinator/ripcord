#!/usr/bin/env bash
# Creates a synthetic source tree and a minimal folder-to-folder config
# for the README demo. No Photos library, iCloud accounts, network or
# credentials are involved.
set -euo pipefail

DEMO="${1:-/tmp/ripcord-demo}"
rm -rf "$DEMO"
mkdir -p "$DEMO/source/photos" "$DEMO/backup"

printf 'packing list\n' > "$DEMO/source/notes.txt"
printf 'synthetic photo one\n' > "$DEMO/source/photos/img-001.jpg"
printf 'synthetic photo two\n' > "$DEMO/source/photos/img-002.jpg"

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
