//! End-to-end CLI tests driving the real `ripcord` binary.
//!
//! These cover `main.rs` dispatch (init/list/run/status/snapshots/
//! verify/restore/prune) that library tests cannot reach.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ripcord"))
        .args(args)
        .output()
        .expect("failed to run ripcord binary")
}

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir()
        .join(format!("ripcord-cli-test-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).to_string()
}

#[test]
fn cli_version_shows_build_stamp() {
    let out = run(&["--version"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    let expected = format!("ripcord {} (", env!("CARGO_PKG_VERSION"));
    assert!(text.contains(&expected), "{text}");
}

#[test]
fn cli_full_folder_workflow() {
    let root = tempdir("workflow");
    let cfg = root.join("config.toml");
    let src = root.join("src");
    let dest = root.join("dest");
    write(&src.join("hello.txt"), "hello cli");
    write(&src.join("sub/nested.txt"), "nested");
    write(
        &cfg,
        &format!(
            "[[destinations]]\nid = \"d\"\nkind = \"folder\"\npath = \"{}\"\n\
             [[sources]]\nid = \"docs\"\nkind = \"folder\"\npath = \"{}\"\n\
             [[plans]]\nname = \"snap\"\ndestination = \"d\"\nmode = \"snapshot\"\nencrypt = false\nsources = [\"docs\"]\n\
             [[plans]]\nname = \"incr\"\ndestination = \"d\"\nmode = \"incremental\"\nencrypt = false\nsources = [\"docs\"]\n",
            dest.display(),
            src.display()
        ),
    );

    // list (human + JSON)
    let out = run(&["--config", cfg.to_str().unwrap(), "list"]);
    assert!(out.status.success(), "list failed: {}", stderr(&out));
    assert!(stdout(&out).contains("snap"), "{}", stdout(&out));
    let out = run(&["--config", cfg.to_str().unwrap(), "--json", "list"]);
    assert!(out.status.success(), "list --json failed: {}", stderr(&out));
    assert!(stdout(&out).contains("\"snap\""), "{}", stdout(&out));

    // run the snapshot plan twice: second run reuses everything
    let out = run(&["--config", cfg.to_str().unwrap(), "run", "--plan", "snap"]);
    assert!(out.status.success(), "run failed: {}", stderr(&out));
    assert!(stdout(&out).contains("copied=2"), "{}", stdout(&out));
    // Note: on folder destinations unchanged snapshot files are
    // hard-linked and reported as copied (reused is for object stores).
    let out = run(&["--config", cfg.to_str().unwrap(), "--json", "run", "--plan", "snap"]);
    assert!(out.status.success(), "run2 failed: {}", stderr(&out));
    assert!(stdout(&out).contains("\"copied\": 2"), "{}", stdout(&out));
    assert!(stdout(&out).contains("\"errors\": 0"), "{}", stdout(&out));

    // status + snapshots
    let out = run(&["--config", cfg.to_str().unwrap(), "status"]);
    assert!(out.status.success(), "status failed: {}", stderr(&out));
    assert!(stdout(&out).contains("snap"), "{}", stdout(&out));
    let out = run(&["--config", cfg.to_str().unwrap(), "snapshots", "--plan", "snap"]);
    assert!(out.status.success(), "snapshots failed: {}", stderr(&out));
    assert!(stdout(&out).contains("entries=2"), "{}", stdout(&out));

    // verify
    let out = run(&["--config", cfg.to_str().unwrap(), "verify", "--plan", "snap"]);
    assert!(out.status.success(), "verify failed: {}", stderr(&out));
    assert!(stdout(&out).contains("OK"), "{}", stdout(&out));

    // restore reproduces the tree
    let restored = root.join("restored");
    let out = run(&[
        "--config",
        cfg.to_str().unwrap(),
        "restore",
        "--plan",
        "snap",
        "--out",
        restored.to_str().unwrap(),
    ]);
    assert!(out.status.success(), "restore failed: {}", stderr(&out));
    assert_eq!(
        std::fs::read_to_string(restored.join("docs/hello.txt")).unwrap(),
        "hello cli"
    );
    assert_eq!(
        std::fs::read_to_string(restored.join("docs/sub/nested.txt")).unwrap(),
        "nested"
    );

    // prune is snapshot-only: incremental plan must be rejected
    let out = run(&[
        "--config",
        cfg.to_str().unwrap(),
        "prune",
        "--plan",
        "incr",
        "--keep-last",
        "1",
    ]);
    assert!(!out.status.success(), "prune on incremental must fail");
    assert!(stderr(&out).contains("snapshot plans only"), "{}", stderr(&out));
}

#[test]
fn cli_verify_and_restore_report_progress_on_stderr() {
    let root = tempdir("progress");
    let cfg = root.join("config.toml");
    let src = root.join("src");
    let dest = root.join("dest");
    write(&src.join("a.txt"), "alpha");
    write(&src.join("b.txt"), "beta!");
    write(
        &cfg,
        &format!(
            "[[destinations]]\nid = \"d\"\nkind = \"folder\"\npath = \"{}\"\n\
             [[sources]]\nid = \"docs\"\nkind = \"folder\"\npath = \"{}\"\n\
             [[plans]]\nname = \"snap\"\ndestination = \"d\"\nmode = \"snapshot\"\nencrypt = false\nsources = [\"docs\"]\n",
            dest.display(),
            src.display()
        ),
    );

    let out = run(&["--config", cfg.to_str().unwrap(), "run", "--plan", "snap"]);
    assert!(out.status.success(), "run failed: {}", stderr(&out));

    // verify must tell the user what it is doing on stderr (progress
    // stays off stdout), including the total and the completed count.
    let out = run(&["--config", cfg.to_str().unwrap(), "verify", "--plan", "snap"]);
    assert!(out.status.success(), "verify failed: {}", stderr(&out));
    assert!(stdout(&out).contains("OK"), "{}", stdout(&out));
    let err = stderr(&out);
    assert!(err.contains("verifying"), "verify stderr lacks progress: {err}");
    assert!(err.contains("[snap]"), "verify stderr lacks plan label: {err}");
    assert!(err.contains("2/2"), "verify stderr lacks completed count: {err}");

    // --quiet suppresses verify progress but keeps the result on stdout.
    let out = run(&[
        "--config",
        cfg.to_str().unwrap(),
        "--quiet",
        "verify",
        "--plan",
        "snap",
    ]);
    assert!(out.status.success(), "quiet verify failed: {}", stderr(&out));
    assert!(stdout(&out).contains("OK"), "{}", stdout(&out));
    assert!(
        !stderr(&out).contains("verifying"),
        "quiet verify still reported progress: {}",
        stderr(&out)
    );

    // restore must likewise report progress on stderr.
    let restored = root.join("restored");
    let out = run(&[
        "--config",
        cfg.to_str().unwrap(),
        "restore",
        "--plan",
        "snap",
        "--out",
        restored.to_str().unwrap(),
    ]);
    assert!(out.status.success(), "restore failed: {}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("restoring"), "restore stderr lacks progress: {err}");
    assert!(err.contains("[snap]"), "restore stderr lacks plan label: {err}");
    assert!(err.contains("2/2"), "restore stderr lacks completed count: {err}");
    assert_eq!(std::fs::read_to_string(restored.join("docs/a.txt")).unwrap(), "alpha");
    assert_eq!(std::fs::read_to_string(restored.join("docs/b.txt")).unwrap(), "beta!");

    // --quiet suppresses restore progress too.
    let restored_quiet = root.join("restored-quiet");
    let out = run(&[
        "--config",
        cfg.to_str().unwrap(),
        "--quiet",
        "restore",
        "--plan",
        "snap",
        "--out",
        restored_quiet.to_str().unwrap(),
    ]);
    assert!(out.status.success(), "quiet restore failed: {}", stderr(&out));
    assert!(
        stdout(&out).contains("restored 2 file(s)"),
        "{}",
        stdout(&out)
    );
    assert!(
        !stderr(&out).contains("restoring"),
        "quiet restore still reported progress: {}",
        stderr(&out)
    );

    // A missing object is still reported as a problem (exit 2), and
    // the progress line is still emitted while checking.
    let run_dir = std::fs::read_dir(&dest)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.is_dir() && p.file_name().map(|n| n != ".ripcord").unwrap_or(false))
        .expect("snapshot run dir");
    std::fs::remove_file(run_dir.join("docs/a.txt")).unwrap();
    let out = run(&["--config", cfg.to_str().unwrap(), "verify", "--plan", "snap"]);
    assert!(!out.status.success(), "verify must fail on a missing object");
    assert!(stdout(&out).contains("PROBLEM"), "{}", stdout(&out));
    assert!(stdout(&out).contains("missing object"), "{}", stdout(&out));
    assert!(
        stderr(&out).contains("verifying"),
        "verify of damaged backup lacks progress: {}",
        stderr(&out)
    );
}

#[test]
fn cli_verify_deep_detects_corruption() {
    let root = tempdir("deep");
    let cfg = root.join("config.toml");
    let src = root.join("src");
    let dest = root.join("dest");
    write(&src.join("a.txt"), "alpha");
    write(&src.join("b.txt"), "beta!");
    write(
        &cfg,
        &format!(
            "[[destinations]]\nid = \"d\"\nkind = \"folder\"\npath = \"{}\"\n\
             [[sources]]\nid = \"docs\"\nkind = \"folder\"\npath = \"{}\"\n\
             [[plans]]\nname = \"snap\"\ndestination = \"d\"\nmode = \"snapshot\"\nencrypt = false\nsources = [\"docs\"]\n",
            dest.display(),
            src.display()
        ),
    );
    let out = run(&["--config", cfg.to_str().unwrap(), "run", "--plan", "snap"]);
    assert!(out.status.success(), "run failed: {}", stderr(&out));

    // Deep verify on the intact backup passes and reports progress.
    let out = run(&[
        "--config",
        cfg.to_str().unwrap(),
        "verify",
        "--plan",
        "snap",
        "--deep",
    ]);
    assert!(out.status.success(), "deep verify failed: {}", stderr(&out));
    assert!(stdout(&out).contains("OK"), "{}", stdout(&out));
    let err = stderr(&out);
    assert!(err.contains("deep"), "deep verify stderr lacks progress: {err}");
    assert!(err.contains("2/2"), "deep verify stderr lacks completed count: {err}");

    // Corrupt one stored object in place (same size).
    let run_dir = std::fs::read_dir(&dest)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.is_dir() && p.file_name().map(|n| n != ".ripcord").unwrap_or(false))
        .expect("snapshot run dir");
    write(&run_dir.join("docs/a.txt"), "zlpha");

    // Shallow verify only checks existence, so it still passes.
    let out = run(&["--config", cfg.to_str().unwrap(), "verify", "--plan", "snap"]);
    assert!(out.status.success(), "shallow verify failed: {}", stderr(&out));
    assert!(stdout(&out).contains("OK"), "{}", stdout(&out));

    // Deep verify downloads and hashes the content: mismatch is fatal.
    let out = run(&[
        "--config",
        cfg.to_str().unwrap(),
        "verify",
        "--plan",
        "snap",
        "--deep",
    ]);
    assert!(!out.status.success(), "deep verify must fail on corruption");
    assert!(stdout(&out).contains("PROBLEM"), "{}", stdout(&out));
    assert!(stdout(&out).contains("hash mismatch"), "{}", stdout(&out));
    assert!(stdout(&out).contains("docs/a.txt"), "{}", stdout(&out));
    assert!(
        stderr(&out).contains("deep"),
        "deep verify of damaged backup lacks progress: {}",
        stderr(&out)
    );
}

#[test]
fn cli_verify_deep_reports_key_and_origin() {
    std::env::set_var("RIPCORD_CLI_DEEP_PASS", "cli-deep-passphrase");
    std::env::set_var("RIPCORD_ENCRYPT_LOG_N", "10");
    let root = tempdir("deepdiag");
    let cfg = root.join("config.toml");
    let src = root.join("src");
    let dest = root.join("dest");
    write(&src.join("secret.bin"), "top secret content for deep verify");
    write(
        &cfg,
        &format!(
            "[[destinations]]\nid = \"d\"\nkind = \"folder\"\npath = \"{}\"\n\
             [[sources]]\nid = \"docs\"\nkind = \"folder\"\npath = \"{}\"\n\
             [[plans]]\nname = \"enc\"\ndestination = \"d\"\nmode = \"incremental\"\nencrypt = true\npassphrase_env = \"RIPCORD_CLI_DEEP_PASS\"\nsources = [\"docs\"]\n",
            dest.display(),
            src.display()
        ),
    );
    let out = run(&["--config", cfg.to_str().unwrap(), "run", "--plan", "enc"]);
    assert!(out.status.success(), "run failed: {}", stderr(&out));

    // Corrupt the ciphertext object.
    let object = std::fs::read_dir(dest.join("data"))
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .next()
        .expect("one ciphertext object");
    let mut bytes = std::fs::read(&object).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 0xff;
    std::fs::write(&object, &bytes).unwrap();

    let out = run(&[
        "--config",
        cfg.to_str().unwrap(),
        "verify",
        "--plan",
        "enc",
        "--deep",
    ]);
    assert!(!out.status.success(), "deep verify must fail on corrupt ciphertext");
    let text = stdout(&out);
    assert!(text.contains("PROBLEM"), "{text}");
    assert!(text.contains("docs/secret.bin"), "{text}");
    // Diagnostics: the destination key and the origin run of the
    // (possibly reused) object must be part of the problem report.
    assert!(text.contains("key=data/"), "problem lacks key: {text}");
    assert!(text.contains("origin_run="), "problem lacks origin run: {text}");
    // A decrypt/download error is retried once before being declared.
    assert!(text.contains("attempt 1:"), "problem lacks first attempt: {text}");
    assert!(text.contains("attempt 2:"), "problem lacks second attempt: {text}");
    let err = stderr(&out);
    assert!(err.contains("key=data/"), "stderr lacks key diagnostics: {err}");
    assert!(err.contains("retrying"), "stderr lacks retry notice: {err}");
}

#[test]
fn cli_restore_check_detects_corruption() {
    let root = tempdir("restorecheck");
    let cfg = root.join("config.toml");
    let src = root.join("src");
    let dest = root.join("dest");
    write(&src.join("a.txt"), "alpha");
    write(&src.join("b.txt"), "beta!");
    write(
        &cfg,
        &format!(
            "[[destinations]]\nid = \"d\"\nkind = \"folder\"\npath = \"{}\"\n\
             [[sources]]\nid = \"docs\"\nkind = \"folder\"\npath = \"{}\"\n\
             [[plans]]\nname = \"snap\"\ndestination = \"d\"\nmode = \"snapshot\"\nencrypt = false\nsources = [\"docs\"]\n",
            dest.display(),
            src.display()
        ),
    );
    let out = run(&["--config", cfg.to_str().unwrap(), "run", "--plan", "snap"]);
    assert!(out.status.success(), "run failed: {}", stderr(&out));

    // Restore with --check on the intact backup passes.
    let restored = root.join("restored");
    let out = run(&[
        "--config",
        cfg.to_str().unwrap(),
        "restore",
        "--plan",
        "snap",
        "--out",
        restored.to_str().unwrap(),
        "--check",
    ]);
    assert!(out.status.success(), "restore --check failed: {}", stderr(&out));
    assert_eq!(std::fs::read_to_string(restored.join("docs/a.txt")).unwrap(), "alpha");
    assert!(
        stderr(&out).contains("restoring"),
        "restore --check lacks progress: {}",
        stderr(&out)
    );

    // Corrupt one stored object, then restore --check must fail and
    // report the hash mismatch on stderr.
    let run_dir = std::fs::read_dir(&dest)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.is_dir() && p.file_name().map(|n| n != ".ripcord").unwrap_or(false))
        .expect("snapshot run dir");
    write(&run_dir.join("docs/b.txt"), "zeta!");
    let restored2 = root.join("restored2");
    let out = run(&[
        "--config",
        cfg.to_str().unwrap(),
        "restore",
        "--plan",
        "snap",
        "--out",
        restored2.to_str().unwrap(),
        "--check",
    ]);
    assert!(!out.status.success(), "restore --check must fail on corruption");
    let err = stderr(&out);
    assert!(err.contains("hash mismatch"), "restore --check lacks mismatch report: {err}");
    assert!(err.contains("docs/b.txt"), "restore --check lacks file name: {err}");
}

#[test]
fn cli_restore_continues_after_failure_and_reports_summary() {
    std::env::set_var("RIPCORD_CLI_RESTORE_PASS", "cli-restore-passphrase");
    std::env::set_var("RIPCORD_ENCRYPT_LOG_N", "10");
    let root = tempdir("restorecontinue");
    let cfg = root.join("config.toml");
    let src = root.join("src");
    let dest = root.join("dest");
    write(&src.join("a.txt"), "alpha");
    write(&src.join("b.txt"), "beta!");
    write(&src.join("c.txt"), "gamma");
    write(
        &cfg,
        &format!(
            "[[destinations]]\nid = \"d\"\nkind = \"folder\"\npath = \"{}\"\n\
             [[sources]]\nid = \"docs\"\nkind = \"folder\"\npath = \"{}\"\n\
             [[plans]]\nname = \"enc\"\ndestination = \"d\"\nmode = \"incremental\"\nencrypt = true\npassphrase_env = \"RIPCORD_CLI_RESTORE_PASS\"\nsources = [\"docs\"]\n",
            dest.display(),
            src.display()
        ),
    );
    let out = run(&["--config", cfg.to_str().unwrap(), "run", "--plan", "enc"]);
    assert!(out.status.success(), "run failed: {}", stderr(&out));

    // Corrupt one ciphertext object (which plaintext it maps to is
    // hidden by design; exactly one restored file must be missing).
    let object = std::fs::read_dir(dest.join("data"))
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .next()
        .expect("a ciphertext object");
    let mut bytes = std::fs::read(&object).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 0xff;
    std::fs::write(&object, &bytes).unwrap();

    let restored = root.join("restored");
    let out = run(&[
        "--config",
        cfg.to_str().unwrap(),
        "restore",
        "--plan",
        "enc",
        "--out",
        restored.to_str().unwrap(),
    ]);
    assert!(!out.status.success(), "restore must exit non-zero when a file fails");
    let err = stderr(&out);
    // It must not abort at the bad file: the other two are restored
    // and a final summary is printed before the fatal error.
    assert!(err.contains("restored 2/3"), "missing final summary: {err}");
    assert!(err.contains("restore failed: 1 problem"), "missing failure summary: {err}");
    assert!(err.contains("key=data/"), "missing key diagnostics: {err}");
    assert!(err.contains("origin_run="), "missing origin diagnostics: {err}");

    let restored_files: Vec<_> = std::fs::read_dir(restored.join("docs"))
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    assert_eq!(restored_files.len(), 2, "exactly the two intact files must be restored");
    // The failed file must not leave a partial output behind.
    for entry in &restored_files {
        let content = std::fs::read(entry.path()).unwrap();
        assert!(!content.is_empty(), "partial output left behind: {:?}", entry.path());
    }
}

#[test]
fn cli_restore_explicit_passphrase_env_must_be_set() {
    std::env::set_var("RIPCORD_CLI_EXPLICIT_PASS", "cli-explicit-passphrase");
    std::env::set_var("RIPCORD_ENCRYPT_LOG_N", "10");
    let root = tempdir("passenv");
    let cfg = root.join("config.toml");
    let src = root.join("src");
    let dest = root.join("dest");
    write(&src.join("a.txt"), "alpha");
    write(
        &cfg,
        &format!(
            "[[destinations]]\nid = \"d\"\nkind = \"folder\"\npath = \"{}\"\n\
             [[sources]]\nid = \"docs\"\nkind = \"folder\"\npath = \"{}\"\n\
             [[plans]]\nname = \"enc\"\ndestination = \"d\"\nmode = \"incremental\"\nencrypt = true\npassphrase_env = \"RIPCORD_CLI_EXPLICIT_PASS\"\nsources = [\"docs\"]\n",
            dest.display(),
            src.display()
        ),
    );
    let out = run(&["--config", cfg.to_str().unwrap(), "run", "--plan", "enc"]);
    assert!(out.status.success(), "run failed: {}", stderr(&out));

    // An explicitly named --passphrase-env that is unset must fail
    // naming the variable, not silently fall back to the plan's
    // own passphrase environment variable.
    let restored = root.join("restored");
    let out = run(&[
        "--config",
        cfg.to_str().unwrap(),
        "restore",
        "--plan",
        "enc",
        "--out",
        restored.to_str().unwrap(),
        "--passphrase-env",
        "RIPCORD_DEFINITELY_UNSET_VAR_XYZ",
    ]);
    assert!(!out.status.success(), "unset --passphrase-env must fail");
    assert!(
        stderr(&out).contains("RIPCORD_DEFINITELY_UNSET_VAR_XYZ"),
        "error must name the requested variable: {}",
        stderr(&out)
    );
}

#[test]
fn cli_run_all_continues_past_a_failing_plan() {
    let root = tempdir("runall");
    let cfg = root.join("config.toml");
    let src = root.join("src");
    let dest = root.join("dest");
    write(&src.join("a.txt"), "alpha");
    write(
        &cfg,
        &format!(
            "[[destinations]]\nid = \"d\"\nkind = \"folder\"\npath = \"{}\"\n\
             [[sources]]\nid = \"docs\"\nkind = \"folder\"\npath = \"{}\"\n\
             [[plans]]\nname = \"good1\"\ndestination = \"d\"\nmode = \"incremental\"\nencrypt = false\nsources = [\"docs\"]\n\
             [[plans]]\nname = \"bad\"\ndestination = \"d\"\nmode = \"incremental\"\nencrypt = true\npassphrase_env = \"RIPCORD_RUNALL_UNSET_PASS\"\nsources = [\"docs\"]\n\
             [[plans]]\nname = \"good2\"\ndestination = \"d\"\nmode = \"incremental\"\nencrypt = false\nsources = [\"docs\"]\n",
            dest.display(),
            src.display()
        ),
    );
    std::env::remove_var("RIPCORD_RUNALL_UNSET_PASS");
    let out = run(&["--config", cfg.to_str().unwrap(), "run", "--all"]);
    assert!(!out.status.success(), "a failing plan must make --all fail overall");
    let text = stdout(&out);
    assert!(text.contains("good1:"), "first good plan report missing: {text}");
    assert!(text.contains("good2:"), "second good plan must still run: {text}");
    assert!(stderr(&out).contains("bad"), "failing plan must be named: {}", stderr(&out));
}

#[test]
fn cli_restore_all_continues_past_a_failing_plan() {
    let root = tempdir("restoreall");
    let cfg = root.join("config.toml");
    let src = root.join("src");
    let dest = root.join("dest");
    write(&src.join("a.txt"), "alpha");
    write(
        &cfg,
        &format!(
            "[[destinations]]\nid = \"d\"\nkind = \"folder\"\npath = \"{}\"\n\
             [[sources]]\nid = \"docs\"\nkind = \"folder\"\npath = \"{}\"\n\
             [[plans]]\nname = \"good1\"\ndestination = \"d\"\nmode = \"incremental\"\nencrypt = false\nsources = [\"docs\"]\n\
             [[plans]]\nname = \"bad\"\ndestination = \"d\"\nmode = \"incremental\"\nencrypt = true\npassphrase_env = \"RIPCORD_RESTOREALL_UNSET_PASS\"\nsources = [\"docs\"]\n\
             [[plans]]\nname = \"good2\"\ndestination = \"d\"\nmode = \"incremental\"\nencrypt = false\nsources = [\"docs\"]\n",
            dest.display(),
            src.display()
        ),
    );
    std::env::remove_var("RIPCORD_RESTOREALL_UNSET_PASS");
    for plan in ["good1", "good2"] {
        let out = run(&["--config", cfg.to_str().unwrap(), "run", "--plan", plan]);
        assert!(out.status.success(), "run {plan} failed: {}", stderr(&out));
    }
    // "bad" has never run, so its restore fails hard; --all must
    // still restore the other two plans and exit non-zero.
    let restored = root.join("restored");
    let out = run(&[
        "--config",
        cfg.to_str().unwrap(),
        "restore",
        "--all",
        "--out",
        restored.to_str().unwrap(),
    ]);
    assert!(!out.status.success(), "a failing plan must make restore --all fail overall");
    let text = stdout(&out);
    assert!(text.contains("good1: restored"), "good1 restore missing: {text}");
    assert!(text.contains("good2: restored"), "good2 must still restore: {text}");
    assert_eq!(
        std::fs::read_to_string(restored.join("docs/a.txt")).unwrap(),
        "alpha"
    );
}

#[test]
fn cli_settings_reject_removed_photos_helper_path() {
    // The helper-app bundle was removed: Photos consent is granted
    // to the terminal. A stale photos_helper_path setting must fail
    // loudly (unknown field) instead of being silently ignored.
    let root = tempdir("nohelperpath");
    let cfg = root.join("config.toml");
    write(
        &cfg,
        "[[destinations]]\nid = \"d\"\nkind = \"folder\"\npath = \"/tmp/x\"\n\
         [[plans]]\nname = \"p\"\ndestination = \"d\"\nmode = \"snapshot\"\nencrypt = false\nsources = [\"photos\"]\n\
         [settings]\nphotos_helper_path = \"/Applications/RipcordHelper.app/Contents/MacOS/RipcordHelper\"\n",
    );
    let out = run(&["--config", cfg.to_str().unwrap(), "list"]);
    assert!(!out.status.success(), "removed setting must fail loading");
    assert!(
        stderr(&out).contains("photos_helper_path"),
        "error must name the removed field: {}",
        stderr(&out)
    );
}

#[test]
fn cli_helper_app_subcommand_is_gone() {
    let out = run(&["helper-app", "--help"]);
    assert!(!out.status.success(), "helper-app subcommand must not exist");
    let err = stderr(&out);
    assert!(
        err.contains("helper-app"),
        "error must name the removed subcommand: {err}"
    );
}

#[test]
fn cli_init_writes_sample_config() {
    let root = tempdir("init");
    let cfg = root.join("nested/config.toml");
    let out = run(&["init", "--path", cfg.to_str().unwrap()]);
    assert!(out.status.success(), "init failed: {}", stderr(&out));
    let text = std::fs::read_to_string(&cfg).unwrap();
    assert!(text.contains("[[plans]]"), "{text}");
    // The generated sample must load and validate.
    let out = run(&["--config", cfg.to_str().unwrap(), "list"]);
    assert!(out.status.success(), "list on sample failed: {}", stderr(&out));
    // Second init without --force must refuse.
    let out = run(&["init", "--path", cfg.to_str().unwrap()]);
    assert!(!out.status.success());
}
