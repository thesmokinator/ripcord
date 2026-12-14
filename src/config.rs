//! Configuration loading and validation.
//!
//! The configuration file is TOML and declares destinations, plans and
//! optional extra folder sources. Only references (environment variable
//! names) to secrets are stored in the file, never secrets themselves.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Backup mode of a plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// One dated folder/prefix per run.
    Snapshot,
    /// A single live tree at the destination root, updated in place.
    /// Files deleted at the source are left untouched.
    Incremental,
    /// Like incremental, but files deleted at the source are moved to
    /// `Deleted/` at the destination.
    Mirrored,
}

impl Mode {
    /// Returns the textual representation of the mode.
    pub fn as_str(&self) -> &'static str {
        match self {
            Mode::Snapshot => "snapshot",
            Mode::Incremental => "incremental",
            Mode::Mirrored => "mirrored",
        }
    }

    /// Whether this mode runs into a fresh dated folder/prefix.
    pub fn is_snapshot(&self) -> bool {
        matches!(self, Mode::Snapshot)
    }

    /// Whether source deletions are mirrored to `Deleted/`.
    pub fn is_mirrored(&self) -> bool {
        matches!(self, Mode::Mirrored)
    }
}

/// A backup destination.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum Destination {
    /// A local folder (attached drive, NAS/SMB/NFS mount, any mounted path).
    Folder {
        /// Unique destination id referenced by plans.
        id: String,
        /// Root folder of the backup.
        path: PathBuf,
    },
    /// An S3 (or S3-compatible) bucket.
    S3 {
        /// Unique destination id referenced by plans.
        id: String,
        /// Bucket name.
        bucket: String,
        /// Region, e.g. `eu-central-1`.
        region: String,
        /// Key prefix inside the bucket (default: empty).
        #[serde(default)]
        prefix: String,
        /// Custom endpoint, e.g. `https://s3.example.com` (default: AWS).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        endpoint: Option<String>,
        /// Environment variable holding the access key id.
        #[serde(default = "default_s3_access_key_env")]
        access_key_env: String,
        /// Environment variable holding the secret access key.
        #[serde(default = "default_s3_secret_key_env")]
        secret_key_env: String,
        /// Environment variable holding an optional session token.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_token_env: Option<String>,
        /// Server-side encryption mode, e.g. `AES256` (default: none).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        server_side_encryption: Option<String>,
    },
}

fn default_s3_access_key_env() -> String {
    "AWS_ACCESS_KEY_ID".to_string()
}
fn default_s3_secret_key_env() -> String {
    "AWS_SECRET_ACCESS_KEY".to_string()
}

impl Destination {
    /// Returns the destination id.
    pub fn id(&self) -> &str {
        match self {
            Destination::Folder { id, .. } => id,
            Destination::S3 { id, .. } => id,
        }
    }

    /// Returns the destination kind (`folder` or `s3`).
    pub fn kind_str(&self) -> &'static str {
        match self {
            Destination::Folder { .. } => "folder",
            Destination::S3 { .. } => "s3",
        }
    }
}

/// An extra folder source, referenced by id from plans.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderSource {
    /// Unique source id referenced by plans.
    pub id: String,
    /// Legacy field from early sample configs (`kind = "folder"` on
    /// sources). Accepted for backward compatibility and validated
    /// to be `"folder"` when present; it carries no meaning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Folder to back up. Its contents are stored under `<id>/` at the
    /// destination (for encrypted plans, under HMAC names).
    pub path: PathBuf,
}

/// A backup plan.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    /// Unique plan name.
    pub name: String,
    /// Destination id this plan writes to.
    pub destination: String,
    /// Backup mode.
    #[serde(default = "default_mode")]
    pub mode: Mode,
    /// Source names: `photos`, `icloud-drive`, or an id from
    /// `[[sources]]`.
    pub sources: Vec<String>,
    /// Encrypt file contents (and names) with age.
    #[serde(default)]
    pub encrypt: bool,
    /// Environment variable holding the encryption passphrase.
    /// Required when `encrypt = true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passphrase_env: Option<String>,
    /// Simple exclusion patterns matched against the destination-relative
    /// path: `*` matches any characters except `/`, `**` any characters.
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Include dotfiles and dot-directories. By default (`false`, or
    /// unset) any path component starting with `.` — `.DS_Store` and
    /// friends — is skipped in every source. `None` falls back to
    /// `[settings] include_hidden`, then to `false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_hidden: Option<bool>,
    /// After a file was materialized from iCloud and stored
    /// successfully, evict the local copy (`brctl evict`) to reclaim
    /// disk. Unchanged evicted files are skipped in later runs via
    /// placeholder metadata, without re-downloading. `None` falls back
    /// to `[settings] evict_after_copy`, then to `false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evict_after_copy: Option<bool>,
    /// Per-plan override of the iCloud download timeout (seconds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download_timeout_secs: Option<u64>,
}

fn default_mode() -> Mode {
    Mode::Incremental
}

impl Plan {
    /// Returns the passphrase from the configured environment variable.
    pub fn passphrase(&self) -> Result<Option<String>> {
        if !self.encrypt {
            return Ok(None);
        }
        let var = self.passphrase_env.as_deref().unwrap_or("RIPCORD_PASSPHRASE");
        let value = std::env::var(var)
            .with_context(|| format!("plan '{}' is encrypted but ${var} is not set", self.name))?;
        if value.is_empty() {
            bail!("plan '{}': ${var} is empty", self.name);
        }
        Ok(Some(value))
    }
}

/// Optional global settings.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// Path of the compiled Photos exporter helper binary. When unset,
    /// ripcord compiles (and caches) its embedded Swift helper.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub photos_helper_path: Option<PathBuf>,
    /// Default iCloud download timeout per file (seconds, default 300).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download_timeout_secs: Option<u64>,
    /// Global default for including dotfiles/dot-directories in plans
    /// that do not set `include_hidden` themselves (default: skip).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_hidden: Option<bool>,
    /// Global default for evicting local iCloud copies after a
    /// successful upload (default: keep local copies).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evict_after_copy: Option<bool>,
    /// Directory for the operational log file (`ripcord.log`).
    /// Overrides the platform default; `RIPCORD_LOG_DIR` wins over both.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_dir: Option<PathBuf>,
}

/// The full ripcord configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Destinations.
    pub destinations: Vec<Destination>,
    /// Backup plans.
    pub plans: Vec<Plan>,
    /// Optional extra folder sources.
    #[serde(default)]
    pub sources: Vec<FolderSource>,
    /// Optional global settings.
    #[serde(default)]
    pub settings: Settings,
}

impl Config {
    /// Returns the default configuration path:
    /// `$XDG_CONFIG_HOME/ripcord/config.toml` or
    /// `~/.config/ripcord/config.toml`.
    pub fn default_path() -> PathBuf {
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
            if !xdg.is_empty() {
                let mut p = PathBuf::from(xdg);
                p.push("ripcord/config.toml");
                return p;
            }
        }
        let mut p = home_dir();
        p.push(".config/ripcord/config.toml");
        p
    }

    /// Loads and validates a configuration file.
    pub fn load(path: &Path) -> Result<Config> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read config {}", path.display()))?;
        let cfg: Config = toml::from_str(&text)
            .with_context(|| format!("invalid config {}", path.display()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Validates cross-references between destinations, plans and sources.
    pub fn validate(&self) -> Result<()> {
        if self.destinations.is_empty() {
            bail!("config declares no destinations");
        }
        if self.plans.is_empty() {
            bail!("config declares no plans");
        }
        let mut dest_ids = std::collections::HashSet::new();
        for d in &self.destinations {
            if !dest_ids.insert(d.id().to_string()) {
                bail!("duplicate destination id '{}'", d.id());
            }
            if let Destination::S3 { bucket, region, .. } = d {
                if bucket.is_empty() || region.is_empty() {
                    bail!("destination '{}': bucket and region are required", d.id());
                }
            }
        }
        let mut source_ids: std::collections::HashSet<String> =
            ["photos".to_string(), "icloud-drive".to_string()].into_iter().collect();
        for s in &self.sources {
            if !source_ids.insert(s.id.clone()) {
                bail!("duplicate or reserved source id '{}'", s.id);
            }
            if let Some(kind) = &s.kind {
                if kind != "folder" {
                    bail!("source '{}': unsupported kind '{kind}' (only \"folder\" exists)", s.id);
                }
            }
        }
        let mut plan_names = std::collections::HashSet::new();
        for p in &self.plans {
            if !plan_names.insert(p.name.clone()) {
                bail!("duplicate plan name '{}'", p.name);
            }
            if !dest_ids.contains(&p.destination) {
                bail!("plan '{}' references unknown destination '{}'", p.name, p.destination);
            }
            if p.sources.is_empty() {
                bail!("plan '{}' declares no sources", p.name);
            }
            for s in &p.sources {
                if !source_ids.contains(s) {
                    bail!(
                        "plan '{}' references unknown source '{s}' \
                         (expected photos, icloud-drive, or a [[sources]] id)",
                        p.name
                    );
                }
            }
            if p.encrypt && p.passphrase_env.is_none() {
                // Allowed: falls back to $RIPCORD_PASSPHRASE. Nothing to do.
            }
        }
        Ok(())
    }

    /// Finds a destination by id.
    pub fn destination(&self, id: &str) -> Option<&Destination> {
        self.destinations.iter().find(|d| d.id() == id)
    }

    /// Finds a plan by name.
    pub fn plan(&self, name: &str) -> Option<&Plan> {
        self.plans.iter().find(|p| p.name == name)
    }

    /// Finds a folder source by id.
    pub fn folder_source(&self, id: &str) -> Option<&FolderSource> {
        self.sources.iter().find(|s| s.id == id)
    }

    /// Returns the iCloud download timeout for a plan, in seconds.
    pub fn download_timeout(&self, plan: &Plan) -> u64 {
        plan.download_timeout_secs
            .or(self.settings.download_timeout_secs)
            .unwrap_or(300)
    }

    /// Resolves whether a plan includes hidden files: plan override,
    /// then the global settings default, then `false` (skip hidden).
    pub fn plan_include_hidden(&self, plan: &Plan) -> bool {
        plan.include_hidden.or(self.settings.include_hidden).unwrap_or(false)
    }

    /// Resolves whether a plan evicts local iCloud copies after a
    /// successful upload: plan override, then the global settings
    /// default, then `false` (keep local copies).
    pub fn plan_evict_after_copy(&self, plan: &Plan) -> bool {
        plan.evict_after_copy.or(self.settings.evict_after_copy).unwrap_or(false)
    }

    /// Resolves the log directory override, if any:
    /// `RIPCORD_LOG_DIR` environment variable, then `[settings] log_dir`.
    pub fn log_dir(&self) -> Option<PathBuf> {
        if let Ok(v) = std::env::var("RIPCORD_LOG_DIR") {
            if !v.trim().is_empty() {
                return Some(PathBuf::from(v));
            }
        }
        self.settings.log_dir.clone()
    }
}

/// Returns the user's home directory.
pub fn home_dir() -> PathBuf {
    if let Ok(h) = std::env::var("HOME") {
        if !h.is_empty() {
            return PathBuf::from(h);
        }
    }
    PathBuf::from("/")
}

/// Matches a path against a simple glob pattern.
///
/// `*` matches any run of characters except `/`, `**` matches any
/// characters including `/`, `?` matches one character except `/`.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    fn inner(p: &[u8], t: &[u8]) -> bool {
        if p.is_empty() {
            return t.is_empty();
        }
        if p.len() >= 2 && p[0] == b'*' && p[1] == b'*' {
            // `**` crosses directories.
            let rest = &p[2..];
            let rest = if !rest.is_empty() && rest[0] == b'/' { &rest[1..] } else { rest };
            for i in 0..=t.len() {
                if inner(rest, &t[i..]) {
                    return true;
                }
            }
            return false;
        }
        if p[0] == b'*' {
            for i in 0..=t.len() {
                if i > 0 && t[i - 1] == b'/' {
                    break;
                }
                if inner(&p[1..], &t[i..]) {
                    return true;
                }
            }
            return false;
        }
        if t.is_empty() {
            return false;
        }
        if p[0] == b'?' {
            return t[0] != b'/' && inner(&p[1..], &t[1..]);
        }
        p[0] == t[0] && inner(&p[1..], &t[1..])
    }
    inner(pattern.as_bytes(), text.as_bytes())
}

/// A sample configuration written by `ripcord init`.
pub const SAMPLE_CONFIG: &str = r##"# ripcord configuration
# Docs: see README.md. Secrets are referenced by environment variable name
# only; never paste credentials or passphrases in this file.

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
# endpoint = "https://s3.example.com"          # custom S3-compatible endpoint
# server_side_encryption = "AES256"

[[sources]]
id = "docs"
path = "/Users/you/Documents"

# Encrypted Photos backup on the NAS (names and contents encrypted).
[[plans]]
name = "photos-nas"
destination = "nas"
mode = "snapshot"
encrypt = true
passphrase_env = "RIPCORD_PHOTOS_PASSPHRASE"
sources = ["photos"]

# Plain iCloud Drive backup on S3.
[[plans]]
name = "drive-s3"
destination = "s3"
mode = "incremental"
encrypt = false
sources = ["icloud-drive"]
# Hidden files (.DS_Store etc.) are skipped by default in every source;
# set include_hidden = true on a plan to keep them.
exclude = ["__MACOSX/**"]
"##;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_patterns() {
        assert!(glob_match("*.tmp", "a.tmp"));
        assert!(!glob_match("*.tmp", "sub/a.tmp"));
        assert!(glob_match("**/*.tmp", "sub/a.tmp"));
        assert!(glob_match(".DS_Store", ".DS_Store"));
        assert!(glob_match("Files/**", "Files/a/b.txt"));
        assert!(!glob_match("Files/**", "Photos/a.jpg"));
    }

    #[test]
    fn include_hidden_resolution() {
        let mut cfg: Config = toml::from_str(SAMPLE_CONFIG).unwrap();
        // Sample plans do not set include_hidden: default false.
        assert!(!cfg.plan_include_hidden(&cfg.plans[0].clone()));
        // Global settings default applies...
        cfg.settings.include_hidden = Some(true);
        assert!(cfg.plan_include_hidden(&cfg.plans[0].clone()));
        // ...and a plan-level Some(false) overrides it.
        cfg.plans[0].include_hidden = Some(false);
        assert!(!cfg.plan_include_hidden(&cfg.plans[0].clone()));
        cfg.plans[0].include_hidden = Some(true);
        assert!(cfg.plan_include_hidden(&cfg.plans[0].clone()));
    }

    #[test]
    fn unknown_config_keys_fail_closed() {
        // A misspelled `encryptt` must not silently produce a
        // plaintext backup: unknown keys are load errors.
        let typo_plan = r#"
[[destinations]]
id = "d"
kind = "folder"
path = "/tmp/x"
[[plans]]
name = "p"
destination = "d"
mode = "snapshot"
encryptt = true
sources = ["photos"]
"#;
        assert!(toml::from_str::<Config>(typo_plan).is_err());
        // Unknown keys on destinations are rejected too.
        let typo_dest = r#"
[[destinations]]
id = "d"
kind = "folder"
path = "/tmp/x"
bogus_field = 1
[[plans]]
name = "p"
destination = "d"
sources = ["photos"]
"#;
        assert!(toml::from_str::<Config>(typo_dest).is_err());
        // Unknown top-level keys are rejected.
        let typo_top = r#"
bogus_top = true
[[destinations]]
id = "d"
kind = "folder"
path = "/tmp/x"
[[plans]]
name = "p"
destination = "d"
sources = ["photos"]
"#;
        assert!(toml::from_str::<Config>(typo_top).is_err());
    }

    #[test]
    fn sample_config_is_valid() {
        let cfg: Config = toml::from_str(SAMPLE_CONFIG).unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.plans.len(), 2);
    }
}
