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
    assert!(text.contains("ripcord 0.1.0 ("), "{text}");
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
