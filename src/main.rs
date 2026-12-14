//! ripcord — backup CLI for iCloud Photos and iCloud Drive.
//!
//! Backs up to local folders (attached drives, NAS, SMB/NFS mounts) and
//! S3/S3-compatible buckets, with multiple independent plans, snapshot /
//! incremental / mirrored modes, per-run manifests, resume after
//! interruption, and optional age encryption of names and contents.

use ripcord::{config, run};
#[cfg(target_os = "macos")]
use ripcord::photos;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use std::path::PathBuf;

/// ripcord command line.
#[derive(Debug, Parser)]
#[command(name = "ripcord", version = concat!(env!("CARGO_PKG_VERSION"), " (", env!("RIPCORD_GIT_SHA"), ")"), about = "Backup iCloud Photos and iCloud Drive to folders/S3, optionally age-encrypted")]
struct Cli {
    /// Path to the TOML configuration file.
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    /// Emit machine-readable JSON on stdout (progress stays on stderr).
    #[arg(long, global = true)]
    json: bool,

    /// Suppress progress output.
    #[arg(long, global = true)]
    quiet: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Write a sample configuration file and exit.
    Init {
        /// Target path (default: the default config location).
        #[arg(long)]
        path: Option<PathBuf>,
        /// Overwrite an existing file.
        #[arg(long)]
        force: bool,
    },
    /// Run one plan, or all plans with --all.
    Run {
        /// Plan name to run.
        #[arg(long)]
        plan: Option<String>,
        /// Run every plan in sequence.
        #[arg(long)]
        all: bool,
        /// Show what would happen without writing anything.
        #[arg(long)]
        dry_run: bool,
        /// Resume an interrupted run when one is recorded.
        #[arg(long)]
        resume: bool,
    },
    /// Show last-run status for every plan at its destination.
    Status,
    /// Verify a run's manifest against its destination.
    Verify {
        /// Plan name.
        #[arg(long)]
        plan: String,
        /// Run id (default: the plan's last run).
        #[arg(long)]
        run: Option<String>,
        /// Also download and hash every object (decrypting when the
        /// plan is encrypted) and compare each SHA-256 with the
        /// manifest — proves the backup restores byte-for-byte.
        #[arg(long)]
        deep: bool,
    },
    /// Restore a run into a local directory.
    Restore {
        /// Plan name (omit with --all).
        #[arg(long)]
        plan: Option<String>,
        /// Restore every plan into the same output directory, in sequence.
        #[arg(long, conflicts_with = "plan")]
        all: bool,
        /// Output directory.
        #[arg(long)]
        out: PathBuf,
        /// Run id (default: the plan's last run).
        #[arg(long)]
        run: Option<String>,
        /// Environment variable holding the passphrase (encrypted plans).
        #[arg(long)]
        passphrase_env: Option<String>,
        /// After restoring each file, hash it and compare with the
        /// manifest SHA-256; mismatches fail the restore.
        #[arg(long)]
        check: bool,
    },
    /// List recorded runs/snapshots of a plan.
    Snapshots {
        /// Plan name.
        #[arg(long)]
        plan: String,
    },
    /// Delete snapshot objects outside the retention policy.
    /// Without --yes this is a dry run.
    Prune {
        /// Plan name (snapshot mode only).
        #[arg(long)]
        plan: String,
        /// Always keep the newest N snapshots.
        #[arg(long)]
        keep_last: Option<usize>,
        /// Additionally keep the newest snapshot of each of the last D days.
        #[arg(long)]
        keep_daily: Option<usize>,
        /// Actually delete (default: preview only).
        #[arg(long)]
        yes: bool,
    },
    /// List configured destinations and plans.
    List,
    /// Build the macOS Photos helper app bundle (owns Photos TCC consent).
    #[cfg(target_os = "macos")]
    HelperApp {
        /// Output directory for RipcordHelper.app.
        #[arg(long, default_value = ".")]
        out: PathBuf,
    },
}

fn load_cfg(cli: &Cli) -> Result<(config::Config, PathBuf)> {
    let path = cli.config.clone().unwrap_or_else(config::Config::default_path);
    let cfg = config::Config::load(&path)?;
    ripcord::log::init(cfg.log_dir());
    Ok((cfg, path))
}

fn main() -> std::process::ExitCode {
    match real_main() {
        Ok(code) => code,
        Err(e) => {
            ripcord::log::error(
                "fatal",
                serde_json::json!({"error": format!("{e:#}")}),
            );
            eprintln!("ripcord: error: {e:#}");
            std::process::ExitCode::from(1)
        }
    }
}

fn real_main() -> Result<std::process::ExitCode> {
    let cli = Cli::parse();
    ripcord::log::init(None);

    match &cli.command {
        Command::Init { path, force } => {
            let target = path.clone().unwrap_or_else(config::Config::default_path);
            if target.exists() && !force {
                bail!("{} already exists (use --force to overwrite)", target.display());
            }
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&target, config::SAMPLE_CONFIG)?;
            println!("wrote sample configuration to {}", target.display());
            Ok(std::process::ExitCode::SUCCESS)
        }
        Command::List => {
            let (cfg, path) = load_cfg(&cli)?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "config": path.display().to_string(),
                        "destinations": cfg.destinations.iter().map(|d| serde_json::json!({
                            "id": d.id(), "kind": d.kind_str()
                        })).collect::<Vec<_>>(),
                        "plans": cfg.plans.iter().map(|p| serde_json::json!({
                            "name": p.name, "destination": p.destination,
                            "mode": p.mode.as_str(), "encrypt": p.encrypt,
                            "sources": p.sources
                        })).collect::<Vec<_>>(),
                    }))?
                );
            } else {
                println!("config: {}", path.display());
                println!("\ndestinations:");
                for d in &cfg.destinations {
                    println!("  {} ({})", d.id(), d.kind_str());
                }
                println!("\nplans:");
                for p in &cfg.plans {
                    println!(
                        "  {} -> {} mode={} encrypt={} sources={}",
                        p.name,
                        p.destination,
                        p.mode.as_str(),
                        p.encrypt,
                        p.sources.join(",")
                    );
                }
            }
            Ok(std::process::ExitCode::SUCCESS)
        }
        Command::Run { plan, all, dry_run, resume } => {
            let (cfg, _) = load_cfg(&cli)?;
            let plans: Vec<&config::Plan> = if *all {
                cfg.plans.iter().collect()
            } else {
                let name = plan.as_deref().context("specify --plan <name> or --all")?;
                vec![cfg.plan(name).with_context(|| format!("unknown plan '{name}'"))?]
            };
            let multiple = plans.len() > 1;
            let mut reports = Vec::new();
            let mut any_errors = false;
            let mut first_error: Option<anyhow::Error> = None;
            for p in plans {
                match run::run_plan(&cfg, p, *dry_run, *resume, cli.quiet) {
                    Ok(report) => {
                        any_errors |= report.errors > 0;
                        reports.push(report);
                    }
                    Err(e) => {
                        // Continue with the remaining plans: a hard
                        // failure in one plan must not skip the rest
                        // of an --all maintenance run.
                        if multiple {
                            eprintln!("{}: {e:#}", p.name);
                        }
                        if first_error.is_none() {
                            first_error = Some(e);
                        }
                    }
                }
            }
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&reports)?);
            } else {
                for r in &reports {
                    println!(
                        "{}: run {} mode={} dest={} copied={} skipped={} reused={} deleted={} errors={} bytes={}{}",
                        r.plan,
                        r.run_id,
                        r.mode,
                        r.destination,
                        r.copied,
                        r.skipped,
                        r.reused,
                        r.deleted,
                        r.errors,
                        r.bytes_copied,
                        if r.resumed { " (resumed)" } else { "" }
                    );
                    for e in &r.error_details {
                        eprintln!("  error: {e}");
                    }
                }
            }
            if let Some(e) = first_error {
                return Err(e);
            }
            Ok(if any_errors {
                std::process::ExitCode::from(2)
            } else {
                std::process::ExitCode::SUCCESS
            })
        }
        Command::Status => {
            let (cfg, _) = load_cfg(&cli)?;
            let mut rows = Vec::new();
            for p in &cfg.plans {
                let dest = cfg.destination(&p.destination).context("unknown destination")?;
                let store = run::open_store(dest)?;
                let state = run::load_state(store.as_ref())?;
                let ps = state.plans.get(&p.name);
                let row = serde_json::json!({
                    "plan": p.name,
                    "destination": p.destination,
                    "mode": p.mode.as_str(),
                    "encrypt": p.encrypt,
                    "last_run": ps.and_then(|x| x.last_run.clone()),
                    "last_finished_at": ps.and_then(|x| x.last_finished_at.clone()),
                    "snapshots": ps.map(|x| x.snapshots.len()).unwrap_or(0),
                    "in_progress_run": ps.and_then(|x| x.in_progress_run.clone()),
                });
                rows.push(row);
            }
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else {
                for row in &rows {
                    println!(
                        "{} -> {} mode={} encrypt={} last_run={} finished={} snapshots={}{}",
                        row["plan"].as_str().unwrap_or("?"),
                        row["destination"].as_str().unwrap_or("?"),
                        row["mode"].as_str().unwrap_or("?"),
                        row["encrypt"].as_bool().unwrap_or(false),
                        row["last_run"].as_str().unwrap_or("-"),
                        row["last_finished_at"].as_str().unwrap_or("-"),
                        row["snapshots"].as_u64().unwrap_or(0),
                        if row["in_progress_run"].is_null() {
                            String::new()
                        } else {
                            format!(" IN_PROGRESS={}", row["in_progress_run"].as_str().unwrap_or(""))
                        }
                    );
                }
            }
            Ok(std::process::ExitCode::SUCCESS)
        }
        Command::Verify { plan, run, deep } => {
            let (cfg, _) = load_cfg(&cli)?;
            let p = cfg.plan(plan).with_context(|| format!("unknown plan '{plan}'"))?;
            let problems = run::verify_plan(&cfg, p, run.as_deref(), cli.quiet, *deep)?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "plan": plan, "deep": deep, "ok": problems.is_empty(), "problems": problems
                    }))?
                );
            } else if problems.is_empty() {
                println!("{plan}: OK");
            } else {
                for prob in &problems {
                    println!("  PROBLEM: {prob}");
                }
                println!("{plan}: {} problem(s)", problems.len());
            }
            Ok(if problems.is_empty() {
                std::process::ExitCode::SUCCESS
            } else {
                std::process::ExitCode::from(2)
            })
        }
        Command::Restore { plan, all, out, run, passphrase_env, check } => {
            let (cfg, _) = load_cfg(&cli)?;
            let plans: Vec<&config::Plan> = if *all {
                cfg.plans.iter().collect()
            } else {
                let name = plan.as_deref().context("specify --plan <name> or --all")?;
                vec![cfg.plan(name).with_context(|| format!("unknown plan '{name}'"))?]
            };
            // An explicitly named passphrase variable must exist:
            // silently falling back to the plan's own variable would
            // use a different passphrase than the operator asked for.
            let passphrase = match passphrase_env {
                Some(var) => Some(std::env::var(var).with_context(|| {
                    format!("environment variable {var} named by --passphrase-env is not set")
                })?),
                None => None,
            };
            let multiple = plans.len() > 1;
            let mut results = Vec::new();
            let mut first_error: Option<anyhow::Error> = None;
            for p in &plans {
                match run::restore_plan(
                    &cfg,
                    p,
                    out,
                    run.as_deref(),
                    passphrase.as_deref(),
                    cli.quiet,
                    *check,
                ) {
                    Ok(count) => {
                        results.push(serde_json::json!({
                            "plan": p.name, "out": out.display().to_string(), "files": count
                        }));
                        if !cli.json {
                            println!("{}: restored {count} file(s) into {}", p.name, out.display());
                        }
                    }
                    Err(e) => {
                        if multiple {
                            eprintln!("{}: {e:#}", p.name);
                        }
                        results.push(serde_json::json!({
                            "plan": p.name, "out": out.display().to_string(),
                            "files": 0, "error": format!("{e:#}")
                        }));
                        if first_error.is_none() {
                            first_error = Some(e);
                        }
                    }
                }
            }
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&results)?);
            }
            if let Some(e) = first_error {
                return Err(e);
            }
            Ok(std::process::ExitCode::SUCCESS)
        }
        Command::Snapshots { plan } => {
            let (cfg, _) = load_cfg(&cli)?;
            let p = cfg.plan(plan).with_context(|| format!("unknown plan '{plan}'"))?;
            let runs = run::list_runs(&cfg, p)?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "plan": plan, "mode": p.mode.as_str(), "runs": runs
                    }))?
                );
            } else {
                if runs.is_empty() {
                    println!("{plan}: no runs recorded at its destination");
                }
                for r in &runs {
                    println!(
                        "{}{} entries={} bytes={}",
                        r.run_id,
                        if r.is_latest { " (latest)" } else { "" },
                        r.entries.map(|n| n.to_string()).unwrap_or_else(|| "-".into()),
                        r.bytes.map(|n| n.to_string()).unwrap_or_else(|| "-".into())
                    );
                }
            }
            Ok(std::process::ExitCode::SUCCESS)
        }
        Command::Prune { plan, keep_last, keep_daily, yes } => {
            let (cfg, _) = load_cfg(&cli)?;
            let p = cfg.plan(plan).with_context(|| format!("unknown plan '{plan}'"))?;
            let report = run::prune_plan(&cfg, p, *keep_last, *keep_daily, *yes)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "{}: {} keep={:?} remove={:?} objects={} protected_refs={}",
                    report.plan,
                    if report.dry_run { "DRY-RUN" } else { "PRUNED" },
                    report.kept,
                    report.removed,
                    report.objects_deleted,
                    report.protected_references
                );
                if report.dry_run {
                    println!("dry run: nothing deleted (pass --yes to apply)");
                }
            }
            Ok(std::process::ExitCode::SUCCESS)
        }
        #[cfg(target_os = "macos")]
        Command::HelperApp { out } => {
            let configured = if cli.config.is_some() {
                let (cfg, _) = load_cfg(&cli)?;
                cfg.settings.photos_helper_path.clone()
            } else {
                None
            };
            let app = photos::create_helper_app(out, configured.as_deref())?;
            println!("created {}", app.display());
            println!(
                "next: run {} once, grant Photos access in System Settings > Privacy & Security > Photos, \
                 then set settings.photos_helper_path to Contents/MacOS/RipcordHelper inside the bundle",
                app.join("Contents/MacOS/RipcordHelper").display()
            );
            Ok(std::process::ExitCode::SUCCESS)
        }
    }
}
