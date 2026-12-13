//! Per-run manifests and destination state.
//!
//! Every run writes a JSONL manifest: one record per source item. For
//! encrypted plans the manifest itself is age-encrypted (the plaintext
//! would leak the original file names). The destination keeps a small
//! plaintext state file with plan bookkeeping (last run, snapshots,
//! in-progress run for resume).

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Outcome of a single item in a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// File was copied (or encrypted and uploaded) during this run.
    Copied,
    /// File was already at the destination and needed no transfer.
    Skipped,
    /// Snapshot run: unchanged file referenced from an earlier snapshot
    /// on the same destination (folder destinations hard-link instead
    /// and report `copied` with `bytes = 0`).
    Reused,
    /// File could not be processed; see `error`.
    Error,
    /// Mirrored deletion: the file was moved to `Deleted/` at the
    /// destination (`ref_key` holds the Deleted object key).
    Deleted,
}

/// One manifest line.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record {
    /// Source label (`Photos`, `Files`, or a folder source id).
    pub source: String,
    /// Path relative to the destination tree, using `/` separators,
    /// e.g. `Photos/2024/IMG_0001.HEIC`.
    pub rel: String,
    /// Destination object name relative to the run root. For encrypted
    /// plans this is the HMAC hex name; otherwise it equals `rel`.
    pub name: String,
    /// Plaintext size in bytes (0 for errors).
    pub size: u64,
    /// SHA-256 of the plaintext content (hex), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
/// Source modification time (unix milliseconds), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime: Option<i64>,
    /// Outcome of this item.
    pub status: Status,
    /// Human-readable error detail for `status = "error"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// For snapshot reuse on object stores: destination-relative key of
    /// the earlier object that holds this file's content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ref_key: Option<String>,
    /// Whether the item was materialized from iCloud during this run.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub downloaded: bool,
}

impl Record {
    /// Builds an error record for a source item.
    pub fn error(source: &str, rel: &str, name: &str, error: impl Into<String>) -> Self {
        Record {
            source: source.to_string(),
            rel: rel.to_string(),
            name: name.to_string(),
            size: 0,
            sha256: None,
            mtime: None,
            status: Status::Error,
            error: Some(error.into()),
            ref_key: None,
            downloaded: false,
        }
    }
}

/// Serializes records to JSONL bytes.
pub fn records_to_bytes(records: &[Record]) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    for r in records {
        buf.extend_from_slice(serde_json::to_string(r)?.as_bytes());
        buf.push(b'\n');
    }
    Ok(buf)
}

/// Parses JSONL bytes into records.
pub fn records_from_bytes(bytes: &[u8]) -> Result<Vec<Record>> {
    let text = String::from_utf8_lossy(bytes);
    let mut out = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        out.push(serde_json::from_str::<Record>(line).context("corrupt manifest line")?);
    }
    Ok(out)
}

/// Per-plan bookkeeping stored at the destination.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PlanState {
    /// Run id of the last completed run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run: Option<String>,
    /// Snapshot run ids, oldest first.
    #[serde(default)]
    pub snapshots: Vec<String>,
    /// Run id of an interrupted run (resume target), if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_progress_run: Option<String>,
    /// ISO-8601 finish time of the last completed run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_finished_at: Option<String>,
}

/// Destination state file (`.ripcord/state.json`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct State {
    /// Schema version of the state file.
    pub version: u32,
    /// Plans known at this destination.
    #[serde(default)]
    pub plans: HashMap<String, PlanState>,
}

impl State {
    /// Current state schema version.
    pub const VERSION: u32 = 1;

    /// Creates an empty state.
    pub fn new() -> Self {
        State { version: Self::VERSION, plans: HashMap::new() }
    }

    /// Returns (creating if needed) the state of a plan.
    pub fn plan_mut(&mut self, name: &str) -> &mut PlanState {
        self.plans.entry(name.to_string()).or_default()
    }
}

/// Reads state from a JSON string.
pub fn state_from_str(s: &str) -> Result<State> {
    let state: State = serde_json::from_str(s).context("corrupt .ripcord/state.json")?;
    Ok(state)
}
