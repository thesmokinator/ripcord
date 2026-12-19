//! Backup engine: executes plans against destinations.
//!
//! Layouts (approach C: readable tree + per-run manifest):
//!
//! - Plain, incremental/mirrored: `<dest>/Photos/...`, `<dest>/Files/...`,
//!   deletions (mirrored only) under `<dest>/Deleted/...`.
//! - Plain, snapshot: `<dest>/<run-id>/Photos/...` with hard links to the
//!   previous snapshot where the host filesystem supports them.
//! - Encrypted: contents are age ciphertexts under `data/<hmac>` (flat,
//!   names reveal nothing), the manifest is age-encrypted, and a
//!   standalone `restore.sh`/`RESTORE.md` kit is shipped alongside.
//! - S3 snapshots upload only new/changed objects; unchanged entries are
//!   `reused` manifest records pointing at the earlier object (`ref_key`).

use anyhow::{Context, Result};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use crate::config::{glob_match, Config, Destination, Mode, Plan};
use crate::dest::{FolderStore, PlanLock, S3Store, Store};
use crate::manifest::{
    records_from_bytes, records_to_bytes, state_from_str, PlanState, Record, State, Status,
};
use crate::source::{FolderProvider, ICloudDriveProvider, SourceFile, SourceItem, SourceProvider};

/// Summary of one plan execution.
#[derive(Debug, Clone, Serialize)]
pub struct RunReport {
    /// Plan name.
    pub plan: String,
    /// Run identifier.
    pub run_id: String,
    /// Backup mode.
    pub mode: String,
    /// Destination id.
    pub destination: String,
    /// Whether the plan is encrypted.
    pub encrypt: bool,
    /// Whether this was a dry run.
    pub dry_run: bool,
    /// Items copied during this run.
    pub copied: usize,
    /// Items already up to date.
    pub skipped: usize,
    /// Snapshot entries reused from earlier objects (S3).
    pub reused: usize,
    /// Mirrored deletions moved to `Deleted/`.
    pub deleted: usize,
    /// Items that failed.
    pub errors: usize,
    /// Plaintext bytes copied during this run.
    pub bytes_copied: u64,
    /// Error details (`rel: message`).
    pub error_details: Vec<String>,
    /// Whether a previous interrupted run was resumed.
    pub resumed: bool,
}

/// Builds a sortable, unique run id (timestamp + pid + counter).
pub fn new_run_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let now = chrono::Utc::now();
    format!(
        "{}-{}-{}-{}",
        now.format("%Y%m%dT%H%M%S"),
        now.timestamp_subsec_millis(),
        std::process::id(),
        n
    )
}

/// Destination-relative key of the state file.
pub const STATE_KEY: &str = ".ripcord/state.json";

/// Destination-relative manifest key for a run (legacy single-file
/// layout; new runs write chunked manifests, see `manifest_chunk_key`).
pub fn manifest_key(run_id: &str, mode: Mode, encrypt: bool) -> String {
    let ext = if encrypt { "jsonl.age" } else { "jsonl" };
    if mode.is_snapshot() {
        format!("{run_id}/manifest.{ext}")
    } else {
        format!(".ripcord/runs/{run_id}.manifest.{ext}")
    }
}

/// Manifest stem shared by legacy and chunked keys:
/// `{stem}.jsonl[.age]` (legacy) or `{stem}.part-NNNN.jsonl[.age]`.
fn manifest_stem(run_id: &str, mode: Mode) -> String {
    if mode.is_snapshot() {
        format!("{run_id}/manifest")
    } else {
        format!(".ripcord/runs/{run_id}.manifest")
    }
}

/// Destination-relative key of manifest chunk `seq` for a run.
fn manifest_chunk_key(run_id: &str, mode: Mode, encrypt: bool, seq: usize) -> String {
    let ext = if encrypt { "jsonl.age" } else { "jsonl" };
    format!("{}.part-{seq:04}.{ext}", manifest_stem(run_id, mode))
}

/// Lists existing chunk keys for a run, sorted (part-0000 first).
fn manifest_chunk_keys(
    store: &dyn Store,
    run_id: &str,
    mode: Mode,
) -> Result<Vec<String>> {
    let stem = manifest_stem(run_id, mode);
    let parent = stem.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
    let mut keys: Vec<String> = store
        .list(parent)?
        .into_iter()
        .filter(|k| k.starts_with(&stem) && k.contains(".part-"))
        .collect();
    // Numeric sequence order: lexicographic sorting would place
    // part-10000 before part-9999.
    fn chunk_seq(key: &str) -> u64 {
        key.rsplit(".part-")
            .next()
            .and_then(|s| s.split('.').next())
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(u64::MAX)
    }
    keys.sort_by_key(|k| chunk_seq(k));
    Ok(keys)
}

/// Writes one manifest chunk (encrypted alone when the plan is).
fn write_manifest_chunk(
    store: &dyn Store,
    run_id: &str,
    mode: Mode,
    encrypt: bool,
    passphrase: Option<&str>,
    seq: usize,
    records: &[Record],
) -> Result<()> {
    let key = manifest_chunk_key(run_id, mode, encrypt, seq);
    let bytes = records_to_bytes(records)?;
    if encrypt {
        let pass = passphrase.context("encrypted manifest requires the plan passphrase")?;
        let enc = crate::encrypt::encrypt_bytes(pass, &bytes)?;
        store.put_bytes(&key, &enc)
    } else {
        store.put_bytes(&key, &bytes)
    }
}

/// Destination-relative object key for a manifest record in a given run.
pub fn object_key(run_root: &str, name: &str, encrypt: bool) -> String {
    let mut parts: Vec<&str> = Vec::new();
    if !run_root.is_empty() {
        parts.push(run_root);
    }
    if encrypt {
        parts.push("data");
    }
    parts.push(name);
    parts.join("/")
}

/// Root prefix of a run (empty for incremental/mirrored modes).
fn run_root(mode: Mode, run_id: &str) -> String {
    if mode.is_snapshot() {
        run_id.to_string()
    } else {
        String::new()
    }
}

/// Origin run of a stored object key, for diagnostics: snapshot
/// objects live under their run id (`<run-id>/data/...`, or `Deleted/`
/// for mirrored deletions), so a reused object points back to the
/// older run that owns it; incremental trees have no run prefix.
fn object_origin_run(mode: Mode, key: &str, current_root: &str) -> String {
    if !mode.is_snapshot() {
        return "incremental".to_string();
    }
    match key.split('/').next() {
        Some(first) if !first.is_empty() && first != current_root => first.to_string(),
        _ => current_root.to_string(),
    }
}

/// Opens the store for a destination.
pub fn open_store(dest: &Destination) -> Result<Box<dyn Store>> {
    match dest {
        Destination::Folder { path, .. } => Ok(Box::new(FolderStore::new(path.clone())?)),
        Destination::S3 {
            bucket,
            region,
            prefix,
            endpoint,
            access_key_env,
            secret_key_env,
            session_token_env,
            server_side_encryption,
            ..
        } => {
            let access_key = std::env::var(access_key_env).with_context(|| {
                format!("S3 destination '{bucket}': ${access_key_env} is not set")
            })?;
            let secret_key = std::env::var(secret_key_env).with_context(|| {
                format!("S3 destination '{bucket}': ${secret_key_env} is not set")
            })?;
            let session_token = match session_token_env {
                Some(var) => Some(std::env::var(var)?),
                None => None,
            };
            let endpoint = endpoint.clone().unwrap_or_else(|| {
                if region == "us-east-1" {
                    "https://s3.amazonaws.com".to_string()
                } else {
                    format!("https://s3.{region}.amazonaws.com")
                }
            });
            Ok(Box::new(S3Store {
                client: crate::s3::S3Client {
                    endpoint,
                    bucket: bucket.clone(),
                    region: region.clone(),
                    prefix: prefix.clone(),
                    access_key,
                    secret_key,
                    session_token,
                    server_side_encryption: server_side_encryption.clone(),
                    agent: ureq::AgentBuilder::new().build(),
                },
            }))
        }
    }
}

/// Lock file path for a plan/destination pair.
fn lock_path(dest: &Destination, plan_name: &str) -> PathBuf {
    match dest {
        Destination::Folder { path, .. } => path.join(".ripcord/locks").join(format!("{plan_name}.lock")),
        Destination::S3 { .. } => crate::photos::cache_dir()
            .join("locks")
            .join(format!("{}-{plan_name}.lock", dest.id())),
    }
}

/// Lock file path shared by every plan on a destination. The
/// destination state file (`.ripcord/state.json`) is per
/// destination, not per plan: two plans on one destination running
/// as separate processes must not load-modify-save it concurrently
/// or they lose each other's `last_run`/snapshot bookkeeping.
///
/// Note these are local advisory locks on this machine only (for S3
/// destinations the lock files live in ripcord's local cache), so
/// concurrent ripcord processes on *different* machines against the
/// same S3 bucket are not coordinated; don't schedule that.
fn destination_lock_path(dest: &Destination) -> PathBuf {
    match dest {
        Destination::Folder { path, .. } => {
            path.join(".ripcord/locks").join("destination.lock")
        }
        Destination::S3 { .. } => crate::photos::cache_dir()
            .join("locks")
            .join(format!("{}.lock", dest.id())),
    }
}

/// Held write locks for an operation that mutates destination
/// state: destination-scoped first, then plan-scoped (always this
/// order, to avoid lock-order inversion between processes).
struct WriteLocks {
    _destination: PlanLock,
    _plan: PlanLock,
}

fn acquire_write_locks(dest: &Destination, plan_name: &str) -> Result<WriteLocks> {
    Ok(WriteLocks {
        _destination: PlanLock::try_acquire(&destination_lock_path(dest))?,
        _plan: PlanLock::try_acquire(&lock_path(dest, plan_name))?,
    })
}

/// Loads destination state (empty when absent).
pub fn load_state(store: &dyn Store) -> Result<State> {
    match store.get_bytes(STATE_KEY)? {
        Some(bytes) => state_from_str(&String::from_utf8_lossy(&bytes)),
        None => Ok(State::new()),
    }
}

/// Persists destination state.
pub fn save_state(store: &dyn Store, state: &State) -> Result<()> {
    let json = serde_json::to_string_pretty(state)?;
    store.put_bytes(STATE_KEY, json.as_bytes())
}

/// Opens the destination store for a plan and loads the destination
/// state together with the plan's own state, or `None` when the plan
/// has never run at this destination. Callers keep their own
/// missing-plan semantics on top of the returned `Option`.
pub fn open_plan_state(
    cfg: &Config,
    plan: &Plan,
) -> Result<(Box<dyn Store>, State, Option<PlanState>)> {
    let dest = cfg
        .destination(&plan.destination)
        .context("unknown destination")?;
    let store = open_store(dest)?;
    let state = load_state(store.as_ref())?;
    let plan_state = state.plans.get(&plan.name).cloned();
    Ok((store, state, plan_state))
}

/// Loads and (if encrypted) decrypts a run manifest.
pub fn load_manifest(
    store: &dyn Store,
    run_id: &str,
    mode: Mode,
    encrypt: bool,
    passphrase: Option<&str>,
) -> Result<Option<Vec<Record>>> {
    // Legacy single-file layout (backups written before chunking)
    // followed by any appended chunks: a run interrupted under the
    // legacy layout and resumed by this code has records in both,
    // and neither part may be silently dropped.
    let mut out = Vec::new();
    let mut found = false;
    let key = manifest_key(run_id, mode, encrypt);
    if let Some(bytes) = store.get_bytes(&key)? {
        found = true;
        if let Some(records) = decode_manifest(&bytes, encrypt, passphrase, &key)? {
            out.extend(records);
        }
    }
    // Chunked layout: concatenate part-0000.. in numeric order. A
    // listed chunk that cannot be fetched is a hard error, never a
    // silently shortened manifest.
    for chunk in manifest_chunk_keys(store, run_id, mode)? {
        found = true;
        let bytes = store
            .get_bytes(&chunk)?
            .with_context(|| format!("manifest chunk {chunk} disappeared while loading run {run_id}"))?;
        if let Some(records) = decode_manifest(&bytes, encrypt, passphrase, &chunk)? {
            out.extend(records);
        }
    }
    Ok(if found { Some(out) } else { None })
}

/// Decodes one manifest object/chunk (decrypting when needed).
fn decode_manifest(
    bytes: &[u8],
    encrypt: bool,
    passphrase: Option<&str>,
    key: &str,
) -> Result<Option<Vec<Record>>> {
    let records = if encrypt {
        let pass = passphrase.context("encrypted manifest requires the plan passphrase")?;
        let plain = crate::encrypt::decrypt_bytes(pass, bytes)
            .with_context(|| format!("cannot decrypt manifest {key}"))?;
        records_from_bytes(&plain)?
    } else {
        records_from_bytes(bytes)?
    };
    // Full validation (including the encrypted flat-name rule) at
    // the manifest boundary, before any record path is joined onto
    // a local directory.
    crate::manifest::validate_record_paths(&records, encrypt)
        .with_context(|| format!("manifest {key} failed path validation"))?;
    Ok(Some(records))
}

/// Builds the providers for a plan's sources.
pub fn build_providers<'a>(
    cfg: &'a Config,
    plan: &'a Plan,
    quiet: bool,
) -> Vec<Box<dyn SourceProvider + 'a>> {
    let home = crate::config::home_dir();
    let timeout = cfg.download_timeout(plan);
    let include_hidden = cfg.plan_include_hidden(plan);
    let mut providers: Vec<Box<dyn SourceProvider>> = Vec::new();
    for name in &plan.sources {
        match name.as_str() {
            "photos" => providers.push(Box::new(crate::photos::PhotosProvider::new(quiet))),
            "icloud-drive" => providers.push(Box::new(ICloudDriveProvider::new(
                &home,
                timeout,
                include_hidden,
                quiet,
            ))),
            other => {
                if let Some(folder) = cfg.folder_source(other) {
                    providers.push(Box::new(FolderProvider::new(
                        folder.id.clone(),
                        folder.path.clone(),
                        include_hidden,
                    )));
                }
            }
        }
    }
    providers
}

fn is_excluded(patterns: &[String], rel: &str) -> bool {
    patterns.iter().any(|p| glob_match(p, rel))
}

/// Whether any component below the source label starts with `.`
/// (dotfiles such as `.DS_Store`, dot-directories and their contents).
fn is_hidden_path(rel: &str) -> bool {
    rel.split('/').skip(1).any(|c| c.len() > 1 && c.starts_with('.'))
}

/// Whether a stored object's size is consistent with the plaintext
/// size recorded for it: exact for plain objects, and within the
/// age overhead allowance (header plus per-chunk authentication
/// tags, generously bounded) for encrypted ones. This is a
/// truncation sanity check — integrity itself is proven by the
/// SHA-256 recorded at backup time (see `verify --deep`).
fn stored_size_ok(plan: &Plan, plaintext_size: u64, stored_size: u64) -> bool {
    if !plan.encrypt {
        return stored_size == plaintext_size;
    }
    let chunks = plaintext_size / 65536 + 1;
    let max_overhead = 8192u64.saturating_add(64u64.saturating_mul(chunks));
    stored_size >= plaintext_size
        && stored_size <= plaintext_size.saturating_add(max_overhead)
}

/// Returns a manifest record when the file is unchanged according to
/// its (possibly placeholder) metadata alone — same size and mtime as
/// the previous run, with the previous object still present at a
/// plausible size — so the engine can skip it without materializing
/// (downloading) it first. Snapshot semantics (hard-link /
/// by-reference reuse) are delegated to `finish_unchanged`.
#[allow(clippy::too_many_arguments)]
fn metadata_skip_record(
    plan: &Plan,
    store: &dyn Store,
    root: &str,
    prev_run_root: &str,
    prev: Option<&Record>,
    existing_prev: &HashMap<String, u64>,
    passphrase: Option<&str>,
    file: &SourceFile,
    dry_run: bool,
) -> Option<Record> {
    let prev = prev.filter(|p| p.status != Status::Error && p.status != Status::Deleted)?;
    if prev.size != file.size {
        return None;
    }
    let mtime = unix_millis(file.mtime)?;
    if prev.mtime != Some(mtime) {
        return None;
    }
    let prev_key = prev
        .ref_key
        .clone()
        .unwrap_or_else(|| object_key(prev_run_root, &prev.name, plan.encrypt));
    match existing_prev.get(&prev_key) {
        Some(&stored) if stored_size_ok(plan, prev.size, stored) => {}
        _ => return None,
    }
    let name = record_name(plan, passphrase, &file.rel);
    let base = Record {
        source: file.source_label.clone(),
        rel: file.rel.clone(),
        name: name.clone(),
        size: file.size,
        sha256: prev.sha256.clone(),
        mtime: Some(mtime),
        status: Status::Skipped,
        error: None,
        ref_key: None,
        downloaded: false,
    };
    finish_unchanged(plan, store, root, prev, &prev_key, base, dry_run).ok()
}

fn unix_millis(t: Option<SystemTime>) -> Option<i64> {
    t.and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
}

/// Number of parallel HEAD workers for the existence pre-check
/// (`RIPCORD_S3_HEAD_WORKERS`, default 4, clamped 1..=64). Kept modest:
/// B2 rate-limits aggressive connection counts, and 429s are retried
/// with backoff.
fn head_workers() -> usize {
    std::env::var("RIPCORD_S3_HEAD_WORKERS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(4)
        .clamp(1, 64)
}

/// Removes staging leftovers (`ripcord-stage-*` dirs, `ripcord-enc-*`
/// files) from other, dead ripcord processes older than one hour.
/// Best-effort: concurrent runs of this process keep their own paths
/// (pid-scoped names), and fresh entries are never touched.
fn cleanup_stale_staging() {
    let tmp = std::env::temp_dir();
    let Ok(rd) = std::fs::read_dir(&tmp) else {
        return;
    };
    let my_pid = std::process::id();
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let Some(rest) = name
            .strip_prefix("ripcord-stage-")
            .or_else(|| name.strip_prefix("ripcord-enc-"))
            .or_else(|| name.strip_prefix("ripcord-photos-"))
        else {
            continue;
        };
        let Some(pid_s) = rest.split('-').next() else {
            continue;
        };
        if pid_s.parse::<u32>().ok() == Some(my_pid) {
            continue;
        }
        let Ok(md) = entry.metadata() else {
            continue;
        };
        let fresh = md
            .modified()
            .map(|t| t.elapsed().map(|d| d < Duration::from_secs(3600)).unwrap_or(false))
            .unwrap_or(false);
        if fresh {
            continue;
        }
        let p = entry.path();
        if p.is_dir() {
            let _ = std::fs::remove_dir_all(&p);
        } else {
            let _ = std::fs::remove_file(&p);
        }
    }
}

/// Staging directory for objects being encrypted before upload.
/// Created with `create_dir` (fails if the name is taken, never
/// follows a pre-planted symlink) under an unpredictable name,
/// owner-only on Unix.
fn staging_dir() -> Result<PathBuf> {
    let base = std::env::temp_dir();
    for _ in 0..100 {
        let dir = base.join(format!(
            "ripcord-stage-{}-{:016x}",
            std::process::id(),
            crate::dest::random_u64()
        ));
        let mut builder = std::fs::DirBuilder::new();
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        match builder.create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("cannot create staging dir {}", dir.display()))
            }
        }
    }
    anyhow::bail!("cannot create a unique staging directory in {}", base.display())
}

/// Shared state of one plan run, threaded through its phases.
struct RunCtx<'a> {
    cfg: &'a Config,
    plan: &'a Plan,
    dry_run: bool,
    passphrase: Option<String>,
    store: Box<dyn Store>,
    _lock: Option<WriteLocks>,
    state: crate::manifest::State,
    plan_state_snapshot: PlanState,
    resumed: bool,
    run_id: String,
    root: String,
    prev_run_root: String,
    prev_records: HashMap<String, Record>,
    existing_prev: HashMap<String, u64>,
    records: Vec<Record>,
    done_rels: HashSet<String>,
    flushed_count: usize,
    chunk_seq: usize,
    last_flush: Instant,
    run_started: Instant,
    progress: crate::progress::Progress,
    quiet: bool,
    report: RunReport,
    seen_rels: HashSet<String>,
    download_timeout: Duration,
}

impl<'a> RunCtx<'a> {
    /// Resolves the destination, credentials, locks and run identity.
    fn new(
        cfg: &'a Config,
        plan: &'a Plan,
        dry_run: bool,
        resume: bool,
        quiet: bool,
    ) -> Result<Self> {
        let run_started = Instant::now();
        let dest = cfg
            .destination(&plan.destination)
            .with_context(|| format!("unknown destination '{}'", plan.destination))?;
        let passphrase = plan.passphrase()?;
        let store = open_store(dest)?;
        let _lock = if dry_run {
            None
        } else {
            Some(acquire_write_locks(dest, &plan.name)?)
        };
        if !dry_run {
            cleanup_stale_staging();
        }

        let mut state = load_state(store.as_ref())?;
        let plan_state_snapshot = state.plan_mut(&plan.name).clone();

        // Determine run id: resume an interrupted run of this plan when
        // asked and available, otherwise start a new one.
        let resumed = resume && plan_state_snapshot.in_progress_run.is_some() && !dry_run;
        let run_id = if resumed {
            plan_state_snapshot.in_progress_run.clone().unwrap()
        } else {
            new_run_id()
        };
        let root = run_root(plan.mode, &run_id);
        crate::log::info(
            "run_start",
            serde_json::json!({"plan": plan.name, "run_id": run_id, "mode": plan.mode.as_str(), "destination": plan.destination, "encrypt": plan.encrypt, "dry_run": dry_run, "resumed": resumed}),
        );
        let report = RunReport {
            plan: plan.name.clone(),
            run_id: run_id.clone(),
            mode: plan.mode.as_str().to_string(),
            destination: dest.id().to_string(),
            encrypt: plan.encrypt,
            dry_run,
            copied: 0,
            skipped: 0,
            reused: 0,
            deleted: 0,
            errors: 0,
            bytes_copied: 0,
            error_details: Vec::new(),
            resumed,
        };
        Ok(RunCtx {
            cfg,
            plan,
            dry_run,
            passphrase,
            store,
            _lock,
            state,
            plan_state_snapshot,
            resumed,
            run_id,
            root,
            prev_run_root: String::new(),
            prev_records: HashMap::new(),
            existing_prev: HashMap::new(),
            records: Vec::new(),
            done_rels: HashSet::new(),
            flushed_count: 0,
            chunk_seq: 0,
            last_flush: Instant::now(),
            run_started,
            progress: crate::progress::Progress::new(&plan.name, quiet),
            quiet,
            report,
            seen_rels: HashSet::new(),
            download_timeout: Duration::from_secs(cfg.download_timeout(plan)),
        })
    }

    /// Seeds from a previous manifest: the previous completed run
    /// (skip/reuse baseline) and its object existence pre-check.
    fn seed_previous(&mut self) -> Result<()> {
        let last_run = self.plan_state_snapshot.last_run.clone();
        self.prev_records = match &last_run {
            Some(prev_id) if prev_id != &self.run_id => {
                let recs = load_manifest(
                    self.store.as_ref(),
                    prev_id,
                    self.plan.mode,
                    self.plan.encrypt,
                    self.passphrase.as_deref(),
                )?
                .unwrap_or_default();
                recs.into_iter().map(|r| (r.rel.clone(), r)).collect()
            }
            _ => HashMap::new(),
        };
        self.prev_run_root = match &last_run {
            Some(prev_id) => run_root(self.plan.mode, prev_id),
            None => String::new(),
        };
        // Parallel existence pre-check: one pass over the previous run's
        // objects (workers hide round-trip latency), then the per-item loop
        // consults these stored sizes instead of a serial HEAD per file.
        // Sizes matter: existence alone would silently accept a truncated
        // destination object as the unchanged previous version.
        let keys: Vec<String> = self
            .prev_records
            .values()
            .filter(|p| p.status != Status::Error && p.status != Status::Deleted)
            .map(|p| {
                p.ref_key
                    .clone()
                    .unwrap_or_else(|| object_key(&self.prev_run_root, &p.name, self.plan.encrypt))
            })
            .collect();
        self.existing_prev = if keys.is_empty() {
            HashMap::new()
        } else {
            let workers = head_workers();
            self.progress.verifying_start(keys.len(), workers);
            let counter = self.progress.verify_counter();
            self.store
                .head_many_detailed(&keys, workers, Some(&counter))
                .into_iter()
                .filter_map(|(k, r)| match r {
                    Ok(Some(size)) => Some((k, size)),
                    _ => None,
                })
                .collect()
        };
        Ok(())
    }

    /// Loads the interrupted run's manifest records when resuming, so
    /// already recorded items are not processed again.
    fn load_resumed_records(&mut self) -> Result<()> {
        if self.resumed {
            if let Some(recs) = load_manifest(
                self.store.as_ref(),
                &self.run_id,
                self.plan.mode,
                self.plan.encrypt,
                self.passphrase.as_deref(),
            )? {
                for r in recs {
                    if r.status != Status::Error {
                        self.done_rels.insert(r.rel.clone());
                    }
                    self.records.push(r);
                }
            }
        }
        // Chunked manifest flushing starts from what the interrupted run
        // already wrote.
        self.flushed_count = self.records.len();
        self.chunk_seq = if self.resumed {
            manifest_chunk_keys(self.store.as_ref(), &self.run_id, self.plan.mode)?.len()
        } else {
            0
        };
        self.last_flush = Instant::now();
        self.seen_rels = self.done_rels.clone();
        Ok(())
    }

    /// Persists the in-progress run so an interrupted run can be resumed.
    fn mark_in_progress(&mut self) -> Result<()> {
        if !self.dry_run {
            let ps = self.state.plan_mut(&self.plan.name);
            ps.in_progress_run = Some(self.run_id.clone());
            save_state(self.store.as_ref(), &self.state)?;
        }
        Ok(())
    }

    /// Persists the unwritten manifest tail as one append-only chunk when
    /// due: `force`, 500 pending records, or 5 minutes since the last
    /// flush. Records accumulate in memory instead of rewriting and
    /// re-encrypting the whole manifest. Intermediate failures are
    /// non-fatal warnings (the tail stays buffered and is retried at the
    /// next flush); only the final, forced flush is fatal.
    fn flush_chunk(&mut self, force: bool) -> Result<()> {
        if self.dry_run {
            return Ok(());
        }
        let pending = self.records.len().saturating_sub(self.flushed_count);
        let due = force
            || pending >= 500
            || (self.flushed_count > 0 && self.last_flush.elapsed() >= Duration::from_secs(300));
        if !due || (pending == 0 && self.flushed_count > 0) {
            return Ok(());
        }
        write_manifest_chunk(
            self.store.as_ref(),
            &self.run_id,
            self.plan.mode,
            self.plan.encrypt,
            self.passphrase.as_deref(),
            self.chunk_seq,
            &self.records[self.flushed_count..],
        )?;
        self.chunk_seq += 1;
        self.flushed_count = self.records.len();
        self.last_flush = Instant::now();
        Ok(())
    }

    /// Runs every source provider's items for the plan.
    fn process_sources(&mut self) {
        let providers = build_providers(self.cfg, self.plan, self.quiet);
        for provider in &providers {
            self.progress.enumerating(provider.label(), provider.count_hint());
            provider.kickoff_downloads();
            for item in provider.items() {
                match item {
                    SourceItem::Error { rel, message, label } => {
                        self.handle_item_error(rel, message, label)
                    }
                    SourceItem::File(file) => self.handle_file(file),
                }
            }
        }
    }

    /// Records an enumeration error for one item.
    fn handle_item_error(&mut self, rel: String, message: String, label: String) {
        let name = record_name(self.plan, self.passphrase.as_deref(), &rel);
        crate::log::warn(
            "item_failed",
            serde_json::json!({"plan": self.plan.name, "stage": "enumerate", "rel": log_rel(self.plan, &rel, &name), "encrypted": self.plan.encrypt, "error": message}),
        );
        self.progress.error(&rel, false, &message);
        self.records.push(Record::error(&label, &rel, &name, &message));
        self.report.errors += 1;
        self.report.error_details.push(format!("{rel}: {message}"));
        self.seen_rels.insert(rel);
    }

    /// Processes one enumerated file: filters, materialization, storing
    /// and manifest flushing.
    fn handle_file(&mut self, mut file: SourceFile) {
        if is_excluded(&self.plan.exclude, &file.rel) {
            self.progress.item(&file.rel, false, 0, false);
            return;
        }
        if !self.cfg.plan_include_hidden(self.plan) && is_hidden_path(&file.rel) {
            self.progress.item(&file.rel, false, 0, false);
            return;
        }
        self.seen_rels.insert(file.rel.clone());
        if self.done_rels.contains(&file.rel) {
            self.progress.item(&file.rel, file.downloaded, 0, false);
            return; // already recorded by the interrupted run
        }
        // Unchanged by placeholder metadata alone? Skip without
        // materializing (downloading) the file. Otherwise engine-driven
        // materialization: the progress reporter tracks the in-flight
        // download and stalls fail fast inside `materialize`.
        let outcome = 'process: {
            if file.materialize {
                if let Some(rec) = metadata_skip_record(
                    self.plan,
                    self.store.as_ref(),
                    &self.root,
                    &self.prev_run_root,
                    self.prev_records.get(&file.rel),
                    &self.existing_prev,
                    self.passphrase.as_deref(),
                    &file,
                    self.dry_run,
                ) {
                    break 'process Ok(rec);
                }
                let rel_for_progress = file.rel.clone();
                let mat = {
                    let mut on_wait = |_p: &Path, bytes: u64, expected: Option<u64>| {
                        let hinted = expected.or_else(|| {
                            self.prev_records
                                .get(&rel_for_progress)
                                .map(|r| r.size)
                                .filter(|s| *s > 0)
                        });
                        self.progress.waiting(&rel_for_progress, bytes, hinted);
                    };
                    crate::source::materialize(
                        &file.local_path,
                        self.download_timeout,
                        Some(&mut on_wait),
                    )
                };
                match mat {
                    Ok((real_path, downloaded)) => {
                        file.local_path = real_path;
                        file.downloaded = downloaded;
                        if let Ok(m) = std::fs::metadata(&file.local_path) {
                            file.size = m.len();
                            file.mtime = m.modified().ok();
                        }
                    }
                    Err(e) => {
                        self.record_materialize_error(&file, e);
                        return;
                    }
                }
            }
            self.progress.file_started(&file.rel, file.size);
            process_file(
                self.plan,
                self.store.as_ref(),
                &self.root,
                &self.prev_run_root,
                self.prev_records.get(&file.rel),
                &self.existing_prev,
                self.passphrase.as_deref(),
                self.dry_run,
                &file,
                &mut self.progress,
            )
        };
        self.record_outcome(&file, outcome);
        self.flush_with_warning();
    }

    /// Records a materialization failure for `file` and flushes the
    /// manifest tail (best effort).
    fn record_materialize_error(&mut self, file: &SourceFile, e: anyhow::Error) {
        let name = record_name(self.plan, self.passphrase.as_deref(), &file.rel);
        crate::log::warn(
            "item_failed",
            serde_json::json!({"plan": self.plan.name, "stage": "materialize", "rel": log_rel(self.plan, &file.rel, &name), "encrypted": self.plan.encrypt, "error": format!("{e:#}")}),
        );
        self.progress.error(&file.rel, false, &format!("{e:#}"));
        self.records.push(Record::error(
            &file.source_label,
            &file.rel,
            &name,
            format!("{e:#}"),
        ));
        self.report.errors += 1;
        self.report.error_details.push(format!("{}: {e:#}", file.rel));
        self.flush_with_warning();
    }

    /// Folds one processed file's outcome into the report, progress and
    /// manifest records (evicting the local iCloud copy when configured).
    fn record_outcome(&mut self, file: &SourceFile, outcome: Result<Record>) {
        match outcome {
            Ok(rec) => {
                match rec.status {
                    Status::Copied => {
                        self.report.copied += 1;
                        self.report.bytes_copied += rec.size;
                    }
                    Status::Skipped => self.report.skipped += 1,
                    Status::Reused => self.report.reused += 1,
                    Status::Error => {
                        self.report.errors += 1;
                        if let Some(e) = &rec.error {
                            self.report.error_details.push(format!("{}: {e}", rec.rel));
                        }
                    }
                    Status::Deleted => self.report.deleted += 1,
                }
                self.progress.item(
                    &rec.rel,
                    rec.downloaded,
                    if rec.status == Status::Copied { rec.size } else { 0 },
                    rec.status == Status::Error,
                );
                // Reclaim local space: the object is safely stored
                // (copied/skipped/reused all verify presence), so evict
                // the iCloud copy.
                if self.cfg.plan_evict_after_copy(self.plan)
                    && file.materialize
                    && rec.downloaded
                    && matches!(
                        rec.status,
                        Status::Copied | Status::Skipped | Status::Reused
                    )
                {
                    if let Err(e) = crate::macos::evict(&file.local_path) {
                        self.progress.info_line(&format!(
                            "[{}] warning: could not evict {}: {e:#}",
                            self.plan.name, file.rel
                        ));
                    }
                }
                self.records.push(rec);
            }
            Err(e) => {
                let name = record_name(self.plan, self.passphrase.as_deref(), &file.rel);
                crate::log::warn(
                    "item_failed",
                    serde_json::json!({"plan": self.plan.name, "stage": "store", "rel": log_rel(self.plan, &file.rel, &name), "encrypted": self.plan.encrypt, "error": format!("{e:#}")}),
                );
                self.progress.error(&file.rel, file.downloaded, &format!("{e:#}"));
                self.records.push(Record::error(
                    &file.source_label,
                    &file.rel,
                    &name,
                    format!("{e:#}"),
                ));
                self.report.errors += 1;
                self.report.error_details.push(format!("{}: {e:#}", file.rel));
            }
        }
    }

    /// Best-effort intermediate manifest flush: failures warn and keep
    /// the tail buffered for the next attempt.
    fn flush_with_warning(&mut self) {
        if let Err(e) = self.flush_chunk(false) {
            self.progress.info_line(&format!(
                "[{}] warning: manifest flush failed (will retry): {e:#}",
                self.plan.name
            ));
            crate::log::warn(
                "manifest_flush_failed",
                serde_json::json!({"plan": self.plan.name, "run_id": self.run_id, "error": format!("{e:#}")}),
            );
        }
    }

    /// Mirrors deletions: items present in the previous run but gone now
    /// are moved to `Deleted/` (or just counted in a dry run).
    fn mirror_deletions(&mut self) -> Result<()> {
        if self.plan.mode.is_mirrored() && !self.dry_run {
            for (rel, prev) in &self.prev_records {
                if self.seen_rels.contains(rel) || prev.status == Status::Error {
                    continue;
                }
                let prev_key = object_key(&self.prev_run_root, &prev.name, self.plan.encrypt);
                let deleted_key = object_key("Deleted", &prev.name, self.plan.encrypt);
                // Copy first, verify the Deleted object really landed,
                // and only then delete the live copy: a failed or lying
                // copy must never destroy the only remaining version.
                let move_result = (|| -> Result<()> {
                    self.store.copy(&prev_key, &deleted_key)?;
                    match self.store.head_size(&deleted_key)? {
                        Some(_) => {}
                        None => anyhow::bail!(
                            "copied object missing at {deleted_key} after copy from {prev_key}"
                        ),
                    }
                    self.store.delete(&prev_key)
                })();
                match move_result {
                    Ok(()) => {
                        let mut rec = prev.clone();
                        rec.status = Status::Deleted;
                        rec.ref_key = Some(deleted_key);
                        rec.error = None;
                        self.records.push(rec);
                        self.report.deleted += 1;
                    }
                    Err(e) => {
                        let mut rec = prev.clone();
                        rec.status = Status::Error;
                        rec.error = Some(format!("mirror delete failed: {e:#}"));
                        self.records.push(rec);
                        self.report.errors += 1;
                        self.report.error_details.push(format!("{rel}: mirror delete failed: {e:#}"));
                    }
                }
            }
        } else if self.plan.mode.is_mirrored() && self.dry_run {
            for rel in self.prev_records.keys() {
                if !self.seen_rels.contains(rel) {
                    self.report.deleted += 1;
                }
            }
        }
        Ok(())
    }

    /// Finishes the run: final flush, root manifest, restore kit, state
    /// bookkeeping and end-of-run reporting.
    fn finalize(mut self) -> Result<RunReport> {
        if !self.dry_run {
            self.flush_chunk(true)?;
            // Encrypted incremental trees get a consolidated root-level
            // manifest copy so the shipped restore.sh finds it without
            // knowing run ids (written once at the end, not per flush).
            if self.plan.encrypt && !self.plan.mode.is_snapshot() {
                let bytes = records_to_bytes(&self.records)?;
                let enc = crate::encrypt::encrypt_bytes(
                    self.passphrase.as_deref().unwrap(),
                    &bytes,
                )?;
                self.store.put_bytes("manifest.jsonl.age", &enc)?;
            }
            if self.plan.encrypt {
                let kit_dir = staging_dir()?.join(format!("restorekit-{}", self.plan.name));
                crate::encrypt::write_restore_kit(&kit_dir)?;
                let kit_root = if self.plan.mode.is_snapshot() {
                    run_root(self.plan.mode, &self.run_id)
                } else {
                    String::new()
                };
                for name in ["RESTORE.md", "restore.sh"] {
                    let bytes = std::fs::read(kit_dir.join(name))?;
                    let key = if kit_root.is_empty() {
                        name.to_string()
                    } else {
                        format!("{kit_root}/{name}")
                    };
                    self.store.put_bytes(&key, &bytes)?;
                }
            }
            let ps = self.state.plan_mut(&self.plan.name);
            ps.last_run = Some(self.run_id.clone());
            ps.in_progress_run = None;
            ps.last_finished_at = Some(chrono::Utc::now().to_rfc3339());
            if self.plan.mode.is_snapshot() && !ps.snapshots.contains(&self.run_id) {
                ps.snapshots.push(self.run_id.clone());
            }
            save_state(self.store.as_ref(), &self.state)?;
        }
        crate::log::info(
            "run_end",
            serde_json::json!({"plan": self.report.plan, "run_id": self.report.run_id, "copied": self.report.copied, "skipped": self.report.skipped, "reused": self.report.reused, "deleted": self.report.deleted, "errors": self.report.errors, "bytes_copied": self.report.bytes_copied, "duration_ms": self.run_started.elapsed().as_millis() as u64}),
        );
        self.progress.finish();
        Ok(self.report)
    }
}

/// Executes one plan. Returns a report; per-item errors are recorded in
/// the manifest and the report, and do not abort the run.
pub fn run_plan(
    cfg: &Config,
    plan: &Plan,
    dry_run: bool,
    resume: bool,
    quiet: bool,
) -> Result<RunReport> {
    let mut ctx = RunCtx::new(cfg, plan, dry_run, resume, quiet)?;

    ctx.seed_previous()?;
    ctx.load_resumed_records()?;

    ctx.mark_in_progress()?;

    ctx.process_sources();
    ctx.mirror_deletions()?;
    ctx.finalize()
}

/// Path value for structured operational logs: for encrypted plans
/// the plaintext relative path is personal data, so logs carry the
/// HMAC object name instead (progress on the user's own terminal
/// still shows the real path).
fn log_rel<'a>(plan: &Plan, rel: &'a str, name: &'a str) -> &'a str {
    if plan.encrypt {
        name
    } else {
        rel
    }
}

/// Object name for a record: HMAC hex when encrypted, else the rel path.
fn record_name(plan: &Plan, passphrase: Option<&str>, rel: &str) -> String {
    if plan.encrypt {
        crate::encrypt::encrypted_name(passphrase.unwrap_or_default(), Path::new(rel))
    } else {
        rel.to_string()
    }
}

/// Processes one source file: decides skip/reuse/copy and writes the
/// manifest record. Per-item failures are returned as `Error` records by
/// the caller wrapping `Err`.
#[allow(clippy::too_many_arguments)]
fn process_file(
    plan: &Plan,
    store: &dyn Store,
    root: &str,
    prev_run_root: &str,
    prev: Option<&Record>,
    existing_prev: &HashMap<String, u64>,
    passphrase: Option<&str>,
    dry_run: bool,
    file: &SourceFile,
    progress: &mut crate::progress::Progress,
) -> Result<Record> {
    let name = record_name(plan, passphrase, &file.rel);
    let dest_key = object_key(root, &name, plan.encrypt);
    let mut base = Record {
        source: file.source_label.clone(),
        rel: file.rel.clone(),
        name: name.clone(),
        size: file.size,
        sha256: None,
        mtime: unix_millis(file.mtime),
        status: Status::Copied,
        error: None,
        ref_key: None,
        downloaded: file.downloaded,
    };

    // Unchanged? Same size and (mtime equal or content hash equal) and
    // the previous object still exists at the destination.
    let prev_usable = prev.filter(|p| p.status != Status::Error && p.status != Status::Deleted);
    if let Some(prev) = prev_usable {
        if prev.size == file.size {
            let mtime_equal = prev.mtime.is_some()
                && prev.mtime == base.mtime;
            let prev_key = prev
                .ref_key
                .clone()
                .unwrap_or_else(|| object_key(prev_run_root, &prev.name, plan.encrypt));
            let prev_ok = existing_prev
                .get(&prev_key)
                .map(|&stored| stored_size_ok(plan, prev.size, stored))
                .unwrap_or(false);
            if prev_ok {
                if mtime_equal {
                    base.sha256 = prev.sha256.clone();
                    return finish_unchanged(plan, store, root, prev, &prev_key, base, dry_run);
                }
                if let Some(prev_hash) = &prev.sha256 {
                    let hash = crate::s3::sha256_file(&file.local_path)?;
                    if &hash == prev_hash {
                        base.sha256 = Some(hash);
                        return finish_unchanged(plan, store, root, prev, &prev_key, base, dry_run);
                    }
                }
            }
        }
    }

    // New or changed: hash, then store (encrypting as a stream when
    // the destination supports it — no full-size staging copy).
    let hash = crate::s3::sha256_file(&file.local_path)?;
    base.sha256 = Some(hash);
    if dry_run {
        return Ok(base);
    }
    if plan.encrypt {
        let pass = passphrase.unwrap_or_default();
        store
            .put_encrypted_stream(
                &dest_key,
                &file.local_path,
                pass,
                file.mtime,
                Some(progress.file_progress_handle()),
            )
            .with_context(|| format!("encrypting/uploading {}", file.rel))?;
    } else {
        store.put_file_progress(
            &dest_key,
            &file.local_path,
            file.mtime,
            Some(progress.file_progress_handle()),
        )?;
    }
    // Verify what actually landed at the destination before calling
    // this a copy (and before the caller may evict the iCloud local
    // copy): a truncated stored object must surface as an error
    // record here, never as a silent successful backup.
    match store.head_size(&dest_key)? {
        Some(stored) if stored_size_ok(plan, file.size, stored) => {}
        Some(stored) => {
            anyhow::bail!(
                "stored object size mismatch for {} ({dest_key}): plaintext {} bytes, stored {stored} bytes",
                file.rel,
                file.size
            );
        }
        None => {
            anyhow::bail!(
                "stored object missing after upload for {} ({dest_key})",
                file.rel
            );
        }
    }
    Ok(base)
}

/// Handles an unchanged file: skip in place, hard-link into a new
/// snapshot (folder stores), or reference the earlier object (S3).
#[allow(clippy::too_many_arguments)]
fn finish_unchanged(
    plan: &Plan,
    store: &dyn Store,
    root: &str,
    prev: &Record,
    prev_key: &str,
    mut base: Record,
    dry_run: bool,
) -> Result<Record> {
    if plan.mode.is_snapshot() && prev_key != object_key(root, &prev.name, plan.encrypt) {
        let dest_key = object_key(root, &prev.name, plan.encrypt);
        // Folder stores hard-link (cheap, complete tree); object stores
        // would copy server-side — instead record a reference so no
        // duplicate bytes are stored. Distinguish by attempting the
        // copy only when the store reports it is a folder: we detect
        // this via the destination layout — snapshot reuse via copy is
        // attempted, and S3 callers pass `plan` destinations where copy
        // is available too. To avoid S3 duplication we treat snapshot
        // reuse as a reference unless the store is a folder store.
        if store.is_folder() {
            // A dry run reports the would-be hard link but creates
            // nothing: no new snapshot directory, no links.
            if !dry_run {
                store.copy(prev_key, &dest_key)?;
            }
            base.status = Status::Copied;
        } else {
            base.status = Status::Reused;
            base.ref_key = Some(prev_key.to_string());
        }
        Ok(base)
    } else {
        base.status = Status::Skipped;
        Ok(base)
    }
}

/// Moves a fully-downloaded staged file into place at `dst`,
/// atomically where possible (rename within the same filesystem,
/// which is the common case), falling back to a sibling-temp copy
/// plus rename across filesystems. A failure before the move never
/// touches a pre-existing file at `dst`.
fn move_into_place(src: &Path, dst: &Path) -> Result<()> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if std::fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    let parent = dst
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    let (tmp, mut out) = crate::dest::create_temp_sibling(&parent, ".ripcord-tmp-")?;
    let result = (|| -> Result<()> {
        let mut input = std::fs::File::open(src)
            .with_context(|| format!("cannot read staged file {}", src.display()))?;
        std::io::copy(&mut input, &mut out)
            .with_context(|| format!("cannot write {} (staged from {})", dst.display(), src.display()))?;
        out.sync_all()?;
        drop(out);
        std::fs::rename(&tmp, dst)
            .with_context(|| format!("cannot finalize {}", dst.display()))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Restores one run (default: the plan's last run) into `out_dir`,
/// reporting progress on stderr unless `quiet` (spinner with
/// `restoring done/total`, the current file and its live
/// downloaded/decrypted bytes on a terminal; periodic lines when
/// redirected). Progress always stays off stdout. With `check`, each
/// restored file is hashed after writing and compared with the
/// manifest SHA-256; any mismatch (or unhashable file) is reported
/// per file and fails the restore after the loop.
pub fn restore_plan(
    cfg: &Config,
    plan: &Plan,
    out_dir: &Path,
    run_id: Option<&str>,
    passphrase: Option<&str>,
    quiet: bool,
    check: bool,
) -> Result<usize> {
    let mut progress = crate::progress::Progress::new(&plan.name, quiet);
    let result = restore_plan_inner(cfg, plan, out_dir, run_id, passphrase, check, &mut progress);
    progress.finish();
    result
}

#[allow(clippy::too_many_arguments)]
fn restore_plan_inner(
    cfg: &Config,
    plan: &Plan,
    out_dir: &Path,
    run_id: Option<&str>,
    passphrase: Option<&str>,
    check: bool,
    progress: &mut crate::progress::Progress,
) -> Result<usize> {
    let dest = cfg
        .destination(&plan.destination)
        .context("unknown destination")?;
    progress.info_line(&format!(
        "[{}] loading manifest for run {} from {} ...",
        plan.name,
        run_id.unwrap_or("latest"),
        dest.id()
    ));
    let (store, _state, ps) = open_plan_state(cfg, plan)?;
    let ps = ps.context("plan has never run at this destination")?;
    let run_id = run_id.map(|s| s.to_string()).or_else(|| ps.last_run.clone())
        .context("no run to restore")?;
    let pass = if plan.encrypt {
        Some(passphrase.map(|s| s.to_string()).or_else(|| plan.passphrase().ok().flatten())
            .context("encrypted restore requires the passphrase (plan env or --passphrase-env)")?)
    } else {
        None
    };
    let records = load_manifest(store.as_ref(), &run_id, plan.mode, plan.encrypt, pass.as_deref())?
        .with_context(|| format!("manifest of run {run_id} not found"))?;
    let root = run_root(plan.mode, &run_id);
    let files = records.iter().filter(|r| r.status != Status::Error).count();
    let total_bytes: u64 = records
        .iter()
        .filter(|r| r.status != Status::Error)
        .map(|r| r.size)
        .sum();
    progress.info_line(&format!(
        "[{}] restoring run {} into {}: {} file(s), {} from {} ...",
        plan.name,
        run_id,
        out_dir.display(),
        files,
        crate::progress::human_bytes(total_bytes),
        dest.id()
    ));
    progress.restoring_start(records.len());
    let stage = staging_dir()?;
    let mut count = 0usize;
    let mut restored_bytes: u64 = 0;
    let mut problems: Vec<String> = Vec::new();
    for (idx, rec) in records.iter().enumerate() {
        if rec.status == Status::Error {
            progress.error(
                &rec.rel,
                false,
                "skipping error entry recorded in the manifest",
            );
            continue;
        }
        let src_key = match &rec.ref_key {
            Some(k) if rec.status != Status::Deleted => k.clone(),
            _ if rec.status == Status::Deleted => rec.ref_key.clone().unwrap_or_else(|| {
                object_key("Deleted", &rec.name, plan.encrypt)
            }),
            _ => object_key(&root, &rec.name, plan.encrypt),
        };
        let rel_out = if rec.status == Status::Deleted {
            format!("Deleted/{}", rec.rel)
        } else {
            rec.rel.clone()
        };
        let out_path = crate::dest::safe_join(out_dir, &rel_out)?;
        let outcome = (|| -> Result<()> {
            if let Some(parent) = out_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            if plan.encrypt {
                let tmp = stage.join(&rec.name);
                progress.download_started(&rel_out, rec.size);
                let handle = progress.file_progress_handle();
                store.download_to_progress(&src_key, &tmp, Some(handle.clone()))?;
                // Restart the per-file segment for the decrypt stage:
                // downloaded ciphertext is replaced by plaintext bytes.
                progress.download_started(&rel_out, rec.size);
                crate::encrypt::decrypt_file_progress(
                    pass.as_deref().unwrap(),
                    &tmp,
                    &out_path,
                    Some(handle),
                )
                .with_context(|| format!("decrypting {}", rec.rel))?;
                let _ = std::fs::remove_file(&tmp);
            } else {
                // Download to staging first and move into place
                // only on complete success: a failed/truncated
                // download never creates or clobbers the output.
                let tmp = stage.join(format!("restore-{idx}"));
                progress.download_started(&rel_out, rec.size);
                store.download_to_progress(
                    &src_key,
                    &tmp,
                    Some(progress.file_progress_handle()),
                )?;
                move_into_place(&tmp, &out_path)?;
            }
            Ok(())
        })();
        match outcome {
            Ok(()) => {
                count += 1;
                restored_bytes += rec.size;
                if !check {
                    progress.item(&rel_out, false, rec.size, false);
                } else {
                    // Hash the restored plaintext and compare with the
                    // manifest: proves the write path end-to-end.
                    let origin_run = object_origin_run(plan.mode, &src_key, &root);
                    let diag = format!("key={src_key}, origin_run={origin_run}");
                    match &rec.sha256 {
                        Some(expected) => {
                            match crate::s3::sha256_file(&out_path) {
                                Ok(actual) if &actual == expected => {
                                    progress.item(&rel_out, false, rec.size, false);
                                }
                                Ok(actual) => {
                                    let msg = format!(
                                        "hash mismatch: manifest {expected} actual {actual}"
                                    );
                                    progress.error(&rel_out, false, &format!("{msg} ({diag})"));
                                    crate::log::warn(
                                        "restore_check_problem",
                                        serde_json::json!({"plan": plan.name, "run_id": run_id, "rel": log_rel(plan, &rec.rel, &rec.name), "encrypted": plan.encrypt, "key": src_key, "origin_run": origin_run, "kind": "hash_mismatch", "expected_sha256": expected, "actual_sha256": actual}),
                                    );
                                    problems.push(format!(
                                        "hash mismatch for {} ({diag}): {msg}",
                                        rec.rel
                                    ));
                                }
                                Err(e) => {
                                    let msg = format!("{e:#}");
                                    progress.error(&rel_out, false, &format!("{msg} ({diag})"));
                                    crate::log::warn(
                                        "restore_check_problem",
                                        serde_json::json!({"plan": plan.name, "run_id": run_id, "rel": log_rel(plan, &rec.rel, &rec.name), "encrypted": plan.encrypt, "key": src_key, "origin_run": origin_run, "kind": "cannot_hash_restored", "error": msg.clone()}),
                                    );
                                    problems.push(format!(
                                        "cannot hash restored {} ({diag}): {msg}",
                                        rec.rel
                                    ));
                                }
                            }
                        }
                        None => {
                            let msg = format!("no sha256 recorded in the manifest ({diag})");
                            progress.error(&rel_out, false, &msg);
                            crate::log::warn(
                                "restore_check_problem",
                                serde_json::json!({"plan": plan.name, "run_id": run_id, "rel": log_rel(plan, &rec.rel, &rec.name), "encrypted": plan.encrypt, "key": src_key, "origin_run": origin_run, "kind": "missing_sha256"}),
                            );
                            problems.push(format!(
                                "missing sha256 in manifest for {} ({diag})",
                                rec.rel
                            ));
                        }
                    }
                }
            }
            Err(e) => {
                // A single bad object must not hide the state of the
                // rest: report it (with key/origin diagnostics), drop
                // any partial output, and continue with the next
                // file. The run still fails at the end (non-zero exit)
                // if any problem was collected.
                let origin_run = object_origin_run(plan.mode, &src_key, &root);
                let diag = format!("key={src_key}, origin_run={origin_run}");
                let msg = format!("{e:#}");
                progress.error(&rel_out, false, &format!("{msg} ({diag})"));
                let kind = if msg.contains("truncated download") {
                    "truncated_download"
                } else if msg.contains("excessive scrypt work factor") {
                    "excessive_work_factor"
                } else {
                    "restore_failed"
                };
                crate::log::warn(
                    "restore_failed",
                    serde_json::json!({"plan": plan.name, "run_id": run_id, "rel": log_rel(plan, &rec.rel, &rec.name), "encrypted": plan.encrypt, "key": src_key, "origin_run": origin_run, "kind": kind, "error": msg.clone()}),
                );
                // Both branches are atomic (plain via staging +
                // move_into_place, encrypted via temp+rename in
                // decrypt_file_progress): nothing was written to
                // out_path on this path, so a pre-existing file
                // there is preserved untouched.
                problems.push(format!(
                    "failed to restore {} ({diag}): {msg}",
                    rec.rel
                ));
            }
        }
    }
    let _ = std::fs::remove_dir_all(&stage);
    progress.info_line(&format!(
        "[{}] restored {}/{} file(s) ({}) into {}",
        plan.name,
        count,
        files,
        crate::progress::human_bytes(restored_bytes),
        out_dir.display()
    ));
    if check {
        if problems.is_empty() {
            progress.info_line(&format!(
                "[{}] restore --check: all SHA-256 hashes match the manifest",
                plan.name
            ));
        } else {
            progress.info_line(&format!(
                "[{}] restore --check: {} problem(s)",
                plan.name,
                problems.len()
            ));
        }
    }
    crate::log::info(
        "restore_done",
        serde_json::json!({"plan": plan.name, "run_id": run_id, "files": count, "bytes": restored_bytes, "check": check, "problems": problems.len()}),
    );
    if !problems.is_empty() {
        anyhow::bail!(
            "{}: {} problem(s) (see errors above)",
            if check {
                "restore --check failed"
            } else {
                "restore failed"
            },
            problems.len()
        );
    }
    Ok(count)
}

/// Verifies one run's manifest against the destination and returns a
/// list of problems. Shallow mode checks existence of every
/// referenced object in parallel (`head_many_detailed`, the same pool
/// the backup pre-check uses). Deep mode (`deep = true`) additionally
/// downloads every object, decrypts it when the plan is encrypted,
/// hashes the plaintext and compares it with the SHA-256 recorded in
/// the manifest at backup time — proving the backup is restorable
/// byte-for-byte. Progress is reported on stderr unless `quiet`.
pub fn verify_plan(
    cfg: &Config,
    plan: &Plan,
    run_id: Option<&str>,
    quiet: bool,
    deep: bool,
) -> Result<Vec<String>> {
    let mut progress = crate::progress::Progress::new(&plan.name, quiet);
    let result = verify_plan_inner(cfg, plan, run_id, deep, &mut progress);
    progress.finish();
    result
}

fn verify_plan_inner(
    cfg: &Config,
    plan: &Plan,
    run_id: Option<&str>,
    deep: bool,
    progress: &mut crate::progress::Progress,
) -> Result<Vec<String>> {
    let dest = cfg.destination(&plan.destination).context("unknown destination")?;
    progress.info_line(&format!(
        "[{}] loading manifest for run {} from {} ...",
        plan.name,
        run_id.unwrap_or("latest"),
        dest.id()
    ));
    let (store, _state, ps) = open_plan_state(cfg, plan)?;
    let ps = ps.context("plan has never run at this destination")?;
    let run_id_owned = run_id.map(|s| s.to_string()).or_else(|| ps.last_run.clone())
        .context("no run to verify")?;
    let passphrase = plan.passphrase()?;
    let records = load_manifest(store.as_ref(), &run_id_owned, plan.mode, plan.encrypt, passphrase.as_deref())?
        .with_context(|| format!("manifest of run {run_id_owned} not found"))?;
    let root = run_root(plan.mode, &run_id_owned);
    // (rel, object key) per manifest entry, plus the distinct keys to
    // probe in parallel (snapshot reuse can reference one object from
    // several entries; probing it once is enough).
    let mut entries: Vec<(String, String)> = Vec::new();
    let mut unique_keys: Vec<String> = Vec::new();
    let mut seen_keys: HashSet<String> = HashSet::new();
    let mut total_bytes: u64 = 0;
    for rec in &records {
        if rec.status == Status::Error {
            continue;
        }
        let key = match &rec.ref_key {
            Some(_) => rec.ref_key.clone().unwrap(),
            None => object_key(&root, &rec.name, plan.encrypt),
        };
        if seen_keys.insert(key.clone()) {
            unique_keys.push(key.clone());
        }
        total_bytes += rec.size;
        entries.push((rec.rel.clone(), key));
    }
    progress.info_line(&format!(
        "[{}] verifying run {}: {} object(s) ({} unique keys, {} in manifest) at {} ...",
        plan.name,
        run_id_owned,
        entries.len(),
        unique_keys.len(),
        crate::progress::human_bytes(total_bytes),
        dest.id()
    ));
    if deep {
        let (problems, checked, processed_bytes) = deep_verify_records(
            store.as_ref(),
            plan,
            &run_id_owned,
            &root,
            &records,
            passphrase.as_deref(),
            progress,
        )?;
        progress.info_line(&format!(
            "[{}] deep verified {}/{} object(s) ({}) for run {}: {} problem(s)",
            plan.name,
            checked,
            entries.len(),
            crate::progress::human_bytes(processed_bytes),
            run_id_owned,
            problems.len()
        ));
        crate::log::info(
            "verify_done",
            serde_json::json!({"plan": plan.name, "run_id": run_id_owned, "deep": true, "checked": checked, "problems": problems.len()}),
        );
        return Ok(problems);
    }
    let workers = head_workers();
    progress.verifying_start(unique_keys.len(), workers);
    let counter = progress.verify_counter();
    let results = store.head_many_detailed(&unique_keys, workers, Some(&counter));
    let checked = counter.load(std::sync::atomic::Ordering::Relaxed);
    let problems: Vec<String> = entries
        .iter()
        .filter_map(|(rel, key)| match results.get(key) {
            Some(Ok(Some(_))) => None,
            Some(Err(e)) => Some(format!("cannot stat {rel} ({key}): {e:#}")),
            _ => Some(format!("missing object for {rel} ({key})")),
        })
        .collect();
    progress.info_line(&format!(
        "[{}] verified {}/{} object(s) for run {}: {} problem(s)",
        plan.name,
        checked,
        unique_keys.len(),
        run_id_owned,
        problems.len()
    ));
    crate::log::info(
        "verify_done",
        serde_json::json!({"plan": plan.name, "run_id": run_id_owned, "checked": checked, "problems": problems.len()}),
    );
    Ok(problems)
}

/// Downloads (and decrypts, when encrypted) one object and returns
/// the SHA-256 of its plaintext. Staging files are removed on every
/// path through the caller's cleanup of the stage directory.
#[allow(clippy::too_many_arguments)]
fn deep_hash_one(
    store: &dyn Store,
    plan: &Plan,
    stage: &Path,
    idx: usize,
    rec: &Record,
    key: &str,
    passphrase: Option<&str>,
    progress: &mut crate::progress::Progress,
) -> Result<String> {
    if plan.encrypt {
        let tmp = stage.join(&rec.name);
        progress.download_started(&rec.rel, rec.size);
        let handle = progress.file_progress_handle();
        store.download_to_progress(key, &tmp, Some(handle.clone()))?;
        progress.download_started(&rec.rel, rec.size);
        let digest =
            crate::encrypt::decrypt_file_sha256(passphrase.unwrap(), &tmp, Some(handle))?;
        let _ = std::fs::remove_file(&tmp);
        Ok(digest)
    } else {
        let tmp = stage.join(format!("verify-{idx}"));
        progress.download_started(&rec.rel, rec.size);
        store.download_to_progress(key, &tmp, Some(progress.file_progress_handle()))?;
        let digest = crate::s3::sha256_file(&tmp)?;
        let _ = std::fs::remove_file(&tmp);
        Ok(digest)
    }
}

/// Deep-verifies content: downloads every non-error record's object
/// to a staging file, decrypts it when encrypted (hashing the
/// plaintext stream in that case, without writing it to disk) and
/// compares the SHA-256 with the manifest. Download/decrypt errors
/// are retried once (a truncated download must not look like
/// corruption); hash mismatches are deterministic and not retried.
/// Per-object failures are collected as problems — each with the
/// destination key, the origin run of a reused object and the
/// expected/actual values, also written to the operational log —
/// and do not abort the check. Returns
/// `(problems, objects_checked, plaintext_bytes_hashed)`.
#[allow(clippy::too_many_arguments)]
fn deep_verify_records(
    store: &dyn Store,
    plan: &Plan,
    run_id: &str,
    root: &str,
    records: &[Record],
    passphrase: Option<&str>,
    progress: &mut crate::progress::Progress,
) -> Result<(Vec<String>, usize, u64)> {
    if plan.encrypt && passphrase.is_none() {
        anyhow::bail!("deep verification of an encrypted plan requires the passphrase");
    }
    let targets: Vec<&Record> = records
        .iter()
        .filter(|r| r.status != Status::Error)
        .collect();
    progress.deep_verifying_start(targets.len());
    let stage = staging_dir()?;
    let mut problems: Vec<String> = Vec::new();
    let mut checked: usize = 0;
    let mut processed_bytes: u64 = 0;
    for (idx, rec) in targets.iter().enumerate() {
        checked += 1;
        let key = match &rec.ref_key {
            Some(_) => rec.ref_key.clone().unwrap(),
            None => object_key(root, &rec.name, plan.encrypt),
        };
        let origin_run = object_origin_run(plan.mode, &key, root);
        let diag = format!("key={key}, origin_run={origin_run}");
        let Some(expected) = &rec.sha256 else {
            let msg = format!("no sha256 recorded in the manifest ({diag})");
            progress.error(&rec.rel, false, &msg);
            crate::log::warn(
                "deep_verify_problem",
                serde_json::json!({"plan": plan.name, "run_id": run_id, "rel": log_rel(plan, &rec.rel, &rec.name), "encrypted": plan.encrypt, "key": key, "origin_run": origin_run, "kind": "missing_sha256"}),
            );
            problems.push(format!("missing sha256 in manifest for {} ({diag})", rec.rel));
            continue;
        };
        // One retry for download/decrypt errors: transient truncation
        // must be distinguishable from a genuinely corrupt object.
        let outcome = match deep_hash_one(store, plan, &stage, idx, rec, &key, passphrase, progress) {
            Ok(digest) => Ok(digest),
            Err(first) => {
                let first_msg = format!("{first:#}");
                progress.info_line(&format!(
                    "[{}] retrying {} ({}) after error: {}",
                    plan.name, rec.rel, diag, first_msg
                ));
                match deep_hash_one(store, plan, &stage, idx, rec, &key, passphrase, progress) {
                    Ok(digest) => Ok(digest),
                    Err(second) => Err((first_msg, format!("{second:#}"))),
                }
            }
        };
        match outcome {
            Ok(actual) if &actual == expected => {
                processed_bytes += rec.size;
                progress.item(&rec.rel, false, rec.size, false);
            }
            Ok(actual) => {
                processed_bytes += rec.size;
                let msg = format!("hash mismatch: manifest {expected} actual {actual}");
                progress.error(&rec.rel, false, &format!("{msg} ({diag})"));
                crate::log::warn(
                    "deep_verify_problem",
                    serde_json::json!({"plan": plan.name, "run_id": run_id, "rel": log_rel(plan, &rec.rel, &rec.name), "encrypted": plan.encrypt, "key": key, "origin_run": origin_run, "kind": "hash_mismatch", "expected_sha256": expected, "actual_sha256": actual}),
                );
                problems.push(format!(
                    "hash mismatch for {} ({diag}): {msg}",
                    rec.rel
                ));
            }
            Err((first_msg, second_msg)) => {
                let msg = format!("attempt 1: {first_msg}; attempt 2: {second_msg}");
                progress.error(&rec.rel, false, &format!("{msg} ({diag})"));
                crate::log::warn(
                    "deep_verify_problem",
                    serde_json::json!({"plan": plan.name, "run_id": run_id, "rel": log_rel(plan, &rec.rel, &rec.name), "encrypted": plan.encrypt, "key": key, "origin_run": origin_run, "kind": if second_msg.contains("truncated download") { "truncated_download" } else { "download_or_decrypt_failed" }, "attempts": 2, "first_error": first_msg, "error": second_msg}),
                );
                problems.push(format!(
                    "cannot verify content of {} ({diag}): {msg}",
                    rec.rel
                ));
            }
        }
    }
    let _ = std::fs::remove_dir_all(&stage);
    Ok((problems, checked, processed_bytes))
}

/// Information about one stored run of a plan.
#[derive(Debug, Clone, Serialize)]
pub struct RunInfo {
    /// Run/snapshot identifier.
    pub run_id: String,
    /// Whether this is the plan's most recent run.
    pub is_latest: bool,
    /// Manifest entry count, when the manifest could be read.
    pub entries: Option<usize>,
    /// Sum of plaintext sizes in the manifest, when readable.
    pub bytes: Option<u64>,
}

/// Lists the runs (snapshots, for snapshot plans) recorded for a plan at
/// its destination, oldest first. Manifest-derived counts are included
/// when readable (encrypted manifests need the plan passphrase env var).
pub fn list_runs(cfg: &Config, plan: &Plan) -> Result<Vec<RunInfo>> {
    let (store, _state, ps) = open_plan_state(cfg, plan)?;
    let Some(ps) = ps else {
        return Ok(Vec::new());
    };
    let mut ids = ps.snapshots.clone();
    if let Some(last) = &ps.last_run {
        if !ids.contains(last) {
            ids.push(last.clone());
        }
    }
    let passphrase = plan.passphrase().ok().flatten();
    let latest = ps.last_run.clone();
    let mut out = Vec::new();
    for id in ids {
        let (entries, bytes) = match load_manifest(store.as_ref(), &id, plan.mode, plan.encrypt, passphrase.as_deref()) {
            Ok(Some(records)) => {
                let bytes = records.iter().filter(|r| r.status != Status::Error).map(|r| r.size).sum();
                (Some(records.len()), Some(bytes))
            }
            _ => (None, None),
        };
        out.push(RunInfo {
            is_latest: latest.as_deref() == Some(id.as_str()),
            run_id: id,
            entries,
            bytes,
        });
    }
    Ok(out)
}

/// Outcome of a prune operation.
#[derive(Debug, Clone, Serialize)]
pub struct PruneReport {
    /// Plan name.
    pub plan: String,
    /// Whether nothing was deleted (preview mode).
    pub dry_run: bool,
    /// Snapshot run ids retained.
    pub kept: Vec<String>,
    /// Snapshot run ids removed (or proposed for removal).
    pub removed: Vec<String>,
    /// Objects deleted (or proposed for deletion).
    pub objects_deleted: usize,
    /// Candidate objects spared because a kept snapshot references them.
    pub protected_references: usize,
}

/// Chooses which snapshots to keep.
///
/// Keeps the newest `keep_last` snapshots plus, for each of the newest
/// `keep_daily` distinct days, that day's newest snapshot. The newest
/// snapshot overall is always kept. Dates come from the `YYYYMMDD`
/// prefix of run ids; snapshots without a parseable date are only kept
/// via `keep_last`.
pub fn select_snapshots_to_keep(
    snapshots: &[String],
    keep_last: usize,
    keep_daily: usize,
) -> std::collections::HashSet<String> {
    let mut keep: HashSet<String> = HashSet::new();
    if snapshots.is_empty() {
        return keep;
    }
    let tail = snapshots.len().saturating_sub(keep_last);
    for id in &snapshots[tail.min(snapshots.len())..] {
        keep.insert(id.clone());
    }
    if let Some(last) = snapshots.last() {
        keep.insert(last.clone());
    }
    if keep_daily > 0 {
        let mut days_seen: HashSet<String> = HashSet::new();
        let mut days_kept = 0usize;
        for id in snapshots.iter().rev() {
            // Only an all-digit 8-byte prefix is a date; anything
            // else (including multibyte run ids from tampered state)
            // is its own day key and must never be sliced mid-char.
            let day: &str = if id.len() >= 8
                && id.as_bytes()[..8].iter().all(|b| b.is_ascii_digit())
            {
                &id[..8]
            } else {
                id.as_str()
            };
            if days_seen.insert(day.to_string()) {
                days_kept += 1;
                if days_kept <= keep_daily {
                    keep.insert(id.clone());
                }
            }
        }
    }
    keep
}

/// Prunes snapshot objects no longer retained by the plan's retention
/// policy. Snapshot mode only. Without `yes` this is a dry run: it
/// reports what would be deleted and changes nothing.
///
/// Safety rules: refuses to run while a run is in progress, always keeps
/// the newest snapshot, and never deletes an object that any kept
/// snapshot's manifest references (snapshot reuse on object stores
/// points back into older snapshot prefixes).
pub fn prune_plan(
    cfg: &Config,
    plan: &Plan,
    keep_last: Option<usize>,
    keep_daily: Option<usize>,
    yes: bool,
) -> Result<PruneReport> {
    if !plan.mode.is_snapshot() {
        anyhow::bail!(
            "prune applies to snapshot plans only (plan '{}' is {})",
            plan.name,
            plan.mode.as_str()
        );
    }
    if keep_last.is_none() && keep_daily.is_none() {
        anyhow::bail!("specify a retention policy: --keep-last N and/or --keep-daily D");
    }
    let dest = cfg.destination(&plan.destination).context("unknown destination")?;
    let dry_run = !yes;
    let _lock = if dry_run {
        None
    } else {
        Some(acquire_write_locks(dest, &plan.name)?)
    };
    let (store, mut state, ps) = open_plan_state(cfg, plan)?;
    let ps = ps.unwrap_or_default();
    if ps.in_progress_run.is_some() {
        anyhow::bail!(
            "plan '{}' has an interrupted run ({}); resume or finish it before pruning",
            plan.name,
            ps.in_progress_run.clone().unwrap()
        );
    }
    let mut snapshots = ps.snapshots.clone();
    if snapshots.is_empty() {
        if let Some(last) = &ps.last_run {
            snapshots.push(last.clone());
        }
    }
    if snapshots.is_empty() {
        return Ok(PruneReport {
            plan: plan.name.clone(),
            dry_run,
            kept: vec![],
            removed: vec![],
            objects_deleted: 0,
            protected_references: 0,
        });
    }
    let keep_set = select_snapshots_to_keep(&snapshots, keep_last.unwrap_or(0), keep_daily.unwrap_or(0));
    let kept: Vec<String> = snapshots.iter().filter(|s| keep_set.contains(*s)).cloned().collect();
    let removed: Vec<String> = snapshots.iter().filter(|s| !keep_set.contains(*s)).cloned().collect();

    // Objects referenced by kept snapshots must survive, even when they
    // physically live under a removed snapshot's prefix (S3 reuse).
    let passphrase = plan.passphrase()?;
    let mut referenced: HashSet<String> = HashSet::new();
    for id in &kept {
        let records = load_manifest(store.as_ref(), id, plan.mode, plan.encrypt, passphrase.as_deref())?
            .with_context(|| format!("kept snapshot {id} has no readable manifest; refusing to prune"))?;
        for rec in &records {
            if rec.status == Status::Error {
                continue;
            }
            if let Some(k) = &rec.ref_key {
                referenced.insert(k.clone());
            } else if rec.status == Status::Deleted {
                referenced.insert(object_key("Deleted", &rec.name, plan.encrypt));
            } else {
                referenced.insert(object_key(id, &rec.name, plan.encrypt));
            }
        }
        referenced.insert(manifest_key(id, plan.mode, plan.encrypt));
        for k in manifest_chunk_keys(store.as_ref(), id, plan.mode)? {
            referenced.insert(k);
        }
    }

    let mut candidates: Vec<String> = Vec::new();
    for id in &removed {
        candidates.extend(store.list(id)?);
    }
    candidates.sort();
    candidates.dedup();
    let to_delete: Vec<String> = candidates
        .iter()
        .filter(|k| !referenced.contains(*k))
        .cloned()
        .collect();
    let protected = candidates.len() - to_delete.len();

    if !dry_run && !removed.is_empty() {
        for key in &to_delete {
            store.delete(key)?;
        }
        if let Destination::Folder { path, .. } = dest {
            for id in &removed {
                cleanup_empty_dirs(&path.join(id));
            }
        }
        let ps_mut = state.plan_mut(&plan.name);
        ps_mut.snapshots = kept.clone();
        if let Some(last) = &ps.last_run {
            if !kept.contains(last) {
                ps_mut.last_run = kept.last().cloned();
            }
        }
        save_state(store.as_ref(), &state)?;
    }

    crate::log::info(
        "prune_done",
        serde_json::json!({"plan": plan.name, "dry_run": dry_run, "kept": kept.len(), "removed": removed.len(), "objects_deleted": to_delete.len(), "protected_references": protected}),
    );
    Ok(PruneReport {
        plan: plan.name.clone(),
        dry_run,
        kept,
        removed,
        objects_deleted: to_delete.len(),
        protected_references: protected,
    })
}

/// Removes now-empty directories bottom-up (folder destinations).
fn cleanup_empty_dirs(root: &Path) {
    if !root.exists() {
        return;
    }
    for entry in walkdir::WalkDir::new(root).contents_first(true).into_iter().filter_map(|e| e.ok()) {
        if entry.file_type().is_dir() {
            let _ = std::fs::remove_dir(entry.path());
        }
    }
    let _ = std::fs::remove_dir(root);
}

#[cfg(test)]
mod origin_tests {
    use super::*;

    #[test]
    fn origin_run_identifies_reused_snapshot_objects() {
        // Object owned by the current snapshot run.
        assert_eq!(
            object_origin_run(Mode::Snapshot, "run2/data/abc", "run2"),
            "run2"
        );
        // Reused object pointing into an older snapshot.
        assert_eq!(
            object_origin_run(Mode::Snapshot, "run1/data/abc", "run2"),
            "run1"
        );
        // Mirrored deletions live under Deleted/.
        assert_eq!(
            object_origin_run(Mode::Snapshot, "Deleted/data/abc", "run2"),
            "Deleted"
        );
        // Incremental/mirrored trees are unversioned.
        assert_eq!(
            object_origin_run(Mode::Incremental, "data/abc", ""),
            "incremental"
        );
        assert_eq!(
            object_origin_run(Mode::Mirrored, "Deleted/docs/a.txt", ""),
            "incremental"
        );
    }
}

#[cfg(test)]
mod prune_tests {
    use super::select_snapshots_to_keep;

    #[test]
    fn keeps_last_n_and_daily() {
        let snaps: Vec<String> = [
            "20260101T100000-1-0",
            "20260101T200000-1-0",
            "20260102T100000-1-0",
            "20260103T100000-1-0",
            "20260103T180000-1-0",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        // keep-last 2 -> last two; keep-daily 2 -> newest per day for the
        // 2 most recent days (01-03 and 01-02).
        let keep = select_snapshots_to_keep(&snaps, 2, 2);
        assert!(keep.contains("20260103T180000-1-0"));
        assert!(keep.contains("20260103T100000-1-0"));
        assert!(keep.contains("20260102T100000-1-0"));
        assert!(!keep.contains("20260101T100000-1-0"));
        assert!(!keep.contains("20260101T200000-1-0"));
    }

    #[test]
    fn multibyte_run_ids_do_not_panic() {
        // Byte index 8 falls inside a multibyte character: date
        // slicing must not panic on tampered/foreign run ids.
        let snaps = vec![
            "20260101T100000-1-0".to_string(),
            // Byte 8 falls inside the second emoji (bytes 5..9).
            "a\u{1f600}\u{1f600}-run".to_string(),
        ];
        let keep = select_snapshots_to_keep(&snaps, 0, 1);
        assert!(keep.contains("a\u{1f600}\u{1f600}-run"));
    }

    #[test]
    fn always_keeps_newest() {
        let snaps = vec!["20260101T100000-1-0".to_string(), "20260102T100000-1-0".to_string()];
        let keep = select_snapshots_to_keep(&snaps, 0, 0);
        assert_eq!(keep.len(), 1);
        assert!(keep.contains("20260102T100000-1-0"));
    }
}

#[cfg(test)]
mod metadata_skip_tests {
    use super::*;
    use std::time::Duration;

    fn test_plan() -> Plan {
        Plan {
            name: "p".to_string(),
            destination: "d".to_string(),
            mode: Mode::Incremental,
            sources: vec!["docs".to_string()],
            encrypt: false,
            passphrase_env: None,
            exclude: Vec::new(),
            include_hidden: None,
            evict_after_copy: None,
            download_timeout_secs: None,
        }
    }

    fn prev_record(mtime_ms: i64) -> Record {
        Record {
            source: "docs".to_string(),
            rel: "docs/a.txt".to_string(),
            name: "docs/a.txt".to_string(),
            size: 5,
            sha256: Some("abc".to_string()),
            mtime: Some(mtime_ms),
            status: Status::Copied,
            error: None,
            ref_key: None,
            downloaded: false,
        }
    }

    fn source_file(size: u64, mtime_ms: u64) -> SourceFile {
        SourceFile {
            source_label: "docs".to_string(),
            rel: "docs/a.txt".to_string(),
            local_path: PathBuf::from("/nonexistent/a.txt"),
            size,
            mtime: Some(std::time::UNIX_EPOCH + Duration::from_millis(mtime_ms)),
            downloaded: false,
            materialize: true,
            temp_path: None,
        }
    }

    #[test]
    fn metadata_match_skips_without_touching_source() {
        let dir = std::env::temp_dir()
            .join(format!("ripcord-skip-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = FolderStore::new(dir).unwrap();
        store.put_bytes("docs/a.txt", b"hello").unwrap();
        let existing: HashMap<String, u64> = [("docs/a.txt".to_string(), 5)].into_iter().collect();
        let prev = prev_record(1_700_000_000_000);
        let file = source_file(5, 1_700_000_000_000);
        let rec = metadata_skip_record(
            &test_plan(), &store, "", "", Some(&prev), &existing, None, &file, false,
        )
        .expect("metadata match should skip");
        assert_eq!(rec.status, Status::Skipped);
        assert_eq!(rec.sha256.as_deref(), Some("abc"));
    }

    #[test]
    fn metadata_mismatch_or_missing_object_does_not_skip() {
        let dir = std::env::temp_dir()
            .join(format!("ripcord-skip-test2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = FolderStore::new(dir).unwrap();
        let existing: HashMap<String, u64> = [("docs/a.txt".to_string(), 5)].into_iter().collect();
        let prev = prev_record(1_700_000_000_000);
        // mtime differs -> no skip (falls through to download + hash)
        let file = source_file(5, 1_700_000_001_000);
        assert!(metadata_skip_record(
            &test_plan(), &store, "", "", Some(&prev), &existing, None, &file, false
        )
        .is_none());
        // size differs -> no skip
        let file = source_file(6, 1_700_000_000_000);
        assert!(metadata_skip_record(
            &test_plan(), &store, "", "", Some(&prev), &existing, None, &file, false
        )
        .is_none());
        // object missing at destination -> no skip
        let file = source_file(5, 1_700_000_000_000);
        assert!(metadata_skip_record(
            &test_plan(), &store, "", "", Some(&prev), &HashMap::new(), None, &file, false
        )
        .is_none());
        // stored object truncated (size mismatch) -> no skip
        let truncated: HashMap<String, u64> =
            [("docs/a.txt".to_string(), 2)].into_iter().collect();
        assert!(metadata_skip_record(
            &test_plan(), &store, "", "", Some(&prev), &truncated, None, &file, false
        )
        .is_none());
        // no previous record -> no skip
        assert!(metadata_skip_record(
            &test_plan(), &store, "", "", None, &existing, None, &file, false
        )
        .is_none());
    }

    #[test]
    fn stored_size_ok_plain_exact_and_encrypted_range() {
        let mut plan = test_plan();
        assert!(stored_size_ok(&plan, 100, 100));
        assert!(!stored_size_ok(&plan, 100, 99));
        assert!(!stored_size_ok(&plan, 100, 101));
        plan.encrypt = true;
        // Ciphertext is larger than plaintext by header/tag overhead.
        assert!(stored_size_ok(&plan, 1000, 1000 + 300));
        assert!(stored_size_ok(&plan, 0, 300));
        // Truncated ciphertext is below the plaintext size: reject.
        assert!(!stored_size_ok(&plan, 1000, 500));
        // Absurdly larger than any age overhead: reject.
        assert!(!stored_size_ok(&plan, 1000, 1000 + 100_000));
    }

    #[test]
    fn log_rel_redacts_plaintext_names_for_encrypted_plans() {
        let mut plan = test_plan();
        assert_eq!(log_rel(&plan, "docs/a.txt", "deadbeef"), "docs/a.txt");
        plan.encrypt = true;
        assert_eq!(log_rel(&plan, "docs/a.txt", "deadbeef"), "deadbeef");
    }

    #[test]
    fn destination_lock_is_shared_across_plans() {
        let dir = std::env::temp_dir()
            .join(format!("ripcord-lock-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let dest = Destination::Folder {
            id: "d".to_string(),
            path: dir.clone(),
        };
        // Same lock path regardless of plan; per-plan paths differ.
        assert_eq!(destination_lock_path(&dest), destination_lock_path(&dest));
        assert_ne!(lock_path(&dest, "plan-a"), lock_path(&dest, "plan-b"));
        // Holding the write locks blocks a second acquisition for a
        // different plan on the same destination (state.json races).
        let locks = acquire_write_locks(&dest, "plan-a").unwrap();
        assert!(acquire_write_locks(&dest, "plan-b").is_err());
        drop(locks);
        assert!(acquire_write_locks(&dest, "plan-b").is_ok());
    }

    #[test]
    fn load_manifest_rejects_path_traversal_records() {
        let dir = std::env::temp_dir()
            .join(format!("ripcord-traversal-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = FolderStore::new(dir).unwrap();
        let cases: Vec<Record> = vec![
            Record { rel: "../evil.txt".into(), name: "../evil.txt".into(), ..rec("Files/a") },
            Record { rel: "/abs/evil.txt".into(), name: "/abs/evil.txt".into(), ..rec("Files/a") },
            Record { rel: "Files/../evil.txt".into(), name: "x".into(), ..rec("Files/a") },
            Record { rel: "".into(), name: "x".into(), ..rec("Files/a") },
            Record { rel: "Files/a".into(), name: "".into(), ..rec("Files/a") },
            Record {
                ref_key: Some("../../etc/passwd".into()),
                ..rec("Files/a")
            },
            Record {
                ref_key: Some("/etc/passwd".into()),
                ..rec("Files/a")
            },
        ];
        for (i, bad) in cases.iter().enumerate() {
            let run_id = format!("badrun{i}");
            let bytes = records_to_bytes(std::slice::from_ref(bad)).unwrap();
            store
                .put_bytes(&manifest_key(&run_id, Mode::Snapshot, false), &bytes)
                .unwrap();
            let loaded = load_manifest(&store, &run_id, Mode::Snapshot, false, None);
            assert!(loaded.is_err(), "case {i} must be rejected: {bad:?}");
            let msg = format!("{:#}", loaded.unwrap_err());
            assert!(msg.contains("invalid manifest path"), "case {i}: {msg}");
        }
        // A well-formed record still loads.
        let bytes = records_to_bytes(&[rec("Files/ok.txt")]).unwrap();
        store
            .put_bytes(&manifest_key("goodrun", Mode::Snapshot, false), &bytes)
            .unwrap();
        assert!(load_manifest(&store, "goodrun", Mode::Snapshot, false, None)
            .unwrap()
            .is_some());
    }

    fn rec(rel: &str) -> Record {
        Record {
            source: "Files".to_string(),
            rel: rel.to_string(),
            name: rel.to_string(),
            size: 1,
            sha256: None,
            mtime: None,
            status: Status::Copied,
            error: None,
            ref_key: None,
            downloaded: false,
        }
    }

    #[test]
    fn load_manifest_merges_legacy_and_chunks_in_numeric_order() {
        let dir = std::env::temp_dir()
            .join(format!("ripcord-chunk-merge-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = FolderStore::new(dir.clone()).unwrap();
        // Legacy single-file manifest plus appended chunks (a run
        // interrupted before chunking, resumed by the new code).
        let legacy = records_to_bytes(&[rec("Files/legacy")]).unwrap();
        store
            .put_bytes(&manifest_key("mixed", Mode::Snapshot, false), &legacy)
            .unwrap();
        write_manifest_chunk(&store, "mixed", Mode::Snapshot, false, None, 2, &[rec("Files/c2")])
            .unwrap();
        write_manifest_chunk(&store, "mixed", Mode::Snapshot, false, None, 9999, &[rec("Files/c9999")])
            .unwrap();
        write_manifest_chunk(&store, "mixed", Mode::Snapshot, false, None, 10000, &[rec("Files/c10000")])
            .unwrap();
        let loaded = load_manifest(&store, "mixed", Mode::Snapshot, false, None)
            .unwrap()
            .expect("merged manifest");
        let rels: Vec<&str> = loaded.iter().map(|r| r.rel.as_str()).collect();
        assert_eq!(rels, ["Files/legacy", "Files/c2", "Files/c9999", "Files/c10000"]);
    }

    #[test]
    fn load_manifest_reads_chunks_in_order_and_legacy() {
        let dir = std::env::temp_dir()
            .join(format!("ripcord-chunk-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = FolderStore::new(dir.clone()).unwrap();
        write_manifest_chunk(&store, "run1", Mode::Snapshot, false, None, 0, &[rec("Files/a")])
            .unwrap();
        write_manifest_chunk(&store, "run1", Mode::Snapshot, false, None, 1, &[rec("Files/b")])
            .unwrap();
        let loaded = load_manifest(&store, "run1", Mode::Snapshot, false, None)
            .unwrap()
            .expect("chunked manifest");
        let rels: Vec<&str> = loaded.iter().map(|r| r.rel.as_str()).collect();
        assert_eq!(rels, ["Files/a", "Files/b"]);

        // Legacy single-file layout still loads.
        let legacy = records_to_bytes(&[rec("Files/c")]).unwrap();
        store
            .put_bytes(&manifest_key("run2", Mode::Snapshot, false), &legacy)
            .unwrap();
        let loaded = load_manifest(&store, "run2", Mode::Snapshot, false, None)
            .unwrap()
            .expect("legacy manifest");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].rel, "Files/c");
    }
}
