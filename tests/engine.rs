//! End-to-end engine tests with temp folders (no network, no Photos).

use ripcord::config::{Config, Destination, FolderSource, Mode, Plan, Settings};
use ripcord::run::{restore_plan, run_plan, verify_plan};
use std::path::{Path, PathBuf};

fn temp_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ripcord-it-{tag}-{}", std::process::id()));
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

fn cfg_with_plan(dest_path: PathBuf, src: PathBuf, mode: Mode, encrypt: bool, pass_env: Option<String>) -> Config {
    Config {
        destinations: vec![Destination::Folder {
            id: "dest".to_string(),
            path: dest_path,
        }],
        plans: vec![Plan {
            name: "p".to_string(),
            destination: "dest".to_string(),
            mode,
            sources: vec!["docs".to_string()],
            encrypt,
            passphrase_env: pass_env,
            exclude: vec![],
            include_hidden: None,
            evict_after_copy: None,
            download_timeout_secs: None,
        }],
        sources: vec![FolderSource { id: "docs".to_string(), path: src }],
        settings: Settings::default(),
    }
}

#[test]
fn incremental_run_skip_and_update() {
    let root = temp_root("incr");
    let src = root.join("src");
    let dest = root.join("dest");
    write(&src.join("a.txt"), "hello");
    write(&src.join("sub/b.txt"), "world!!");

    let cfg = cfg_with_plan(dest.clone(), src.clone(), Mode::Incremental, false, None);
    let plan = cfg.plans[0].clone();

    let r1 = run_plan(&cfg, &plan, false, false, false).unwrap();
    assert_eq!(r1.errors, 0);
    assert_eq!(r1.copied, 2);
    assert_eq!(std::fs::read_to_string(dest.join("docs/a.txt")).unwrap(), "hello");
    assert!(dest.join(".ripcord/state.json").exists());

    let r2 = run_plan(&cfg, &plan, false, false, false).unwrap();
    assert_eq!(r2.copied, 0);
    assert_eq!(r2.skipped, 2);

    // Change content (different length) -> recopied; other file skipped.
    write(&src.join("a.txt"), "hello changed, longer");
    let r3 = run_plan(&cfg, &plan, false, false, false).unwrap();
    assert_eq!(r3.copied, 1);
    assert_eq!(r3.skipped, 1);
    assert_eq!(std::fs::read_to_string(dest.join("docs/a.txt")).unwrap(), "hello changed, longer");

    assert!(verify_plan(&cfg, &plan, None, true, false).unwrap().is_empty());

    // Restore reproduces the tree.
    let out = root.join("out");
    let n = restore_plan(&cfg, &plan, &out, None, None, true, false).unwrap();
    assert_eq!(n, 2);
    assert_eq!(std::fs::read_to_string(out.join("docs/sub/b.txt")).unwrap(), "world!!");
}

#[test]
fn mirrored_moves_deletions_to_deleted() {
    let root = temp_root("mirror");
    let src = root.join("src");
    let dest = root.join("dest");
    write(&src.join("keep.txt"), "keep");
    write(&src.join("gone.txt"), "gone-content");

    let cfg = cfg_with_plan(dest.clone(), src.clone(), Mode::Mirrored, false, None);
    let plan = cfg.plans[0].clone();
    run_plan(&cfg, &plan, false, false, false).unwrap();

    std::fs::remove_file(src.join("gone.txt")).unwrap();
    let r = run_plan(&cfg, &plan, false, false, false).unwrap();
    assert_eq!(r.deleted, 1);
    assert!(!dest.join("docs/gone.txt").exists());
    assert_eq!(
        std::fs::read_to_string(dest.join("Deleted/docs/gone.txt")).unwrap(),
        "gone-content"
    );
}

#[test]
fn mirrored_delete_recreate_delete_keeps_newest_in_deleted() {
    let root = temp_root("mirrorcycle");
    let src = root.join("src");
    let dest = root.join("dest");
    write(&src.join("gone.txt"), "version-one");

    let cfg = cfg_with_plan(dest.clone(), src.clone(), Mode::Mirrored, false, None);
    let plan = cfg.plans[0].clone();
    run_plan(&cfg, &plan, false, false, true).unwrap();

    // Delete: v1 moves to Deleted/.
    std::fs::remove_file(src.join("gone.txt")).unwrap();
    run_plan(&cfg, &plan, false, false, true).unwrap();
    assert_eq!(
        std::fs::read_to_string(dest.join("Deleted/docs/gone.txt")).unwrap(),
        "version-one"
    );

    // Recreate with new content and back up, then delete again: the
    // second deletion must overwrite Deleted/ with v2, not keep v1
    // while deleting the only v2 copy from the live tree.
    write(&src.join("gone.txt"), "version-two-longer");
    run_plan(&cfg, &plan, false, false, true).unwrap();
    std::fs::remove_file(src.join("gone.txt")).unwrap();
    let r = run_plan(&cfg, &plan, false, false, true).unwrap();
    assert_eq!(r.deleted, 1);
    assert!(!dest.join("docs/gone.txt").exists());
    assert_eq!(
        std::fs::read_to_string(dest.join("Deleted/docs/gone.txt")).unwrap(),
        "version-two-longer"
    );
}

#[test]
fn snapshot_hardlinks_unchanged_files() {
    let root = temp_root("snap");
    let src = root.join("src");
    let dest = root.join("dest");
    write(&src.join("stable.bin"), "stable-content");
    write(&src.join("changing.bin"), "v1");

    let cfg = cfg_with_plan(dest.clone(), src.clone(), Mode::Snapshot, false, None);
    let plan = cfg.plans[0].clone();
    let r1 = run_plan(&cfg, &plan, false, false, false).unwrap();
    let snap1 = dest.join(&r1.run_id);

    write(&src.join("changing.bin"), "v2-longer");
    let r2 = run_plan(&cfg, &plan, false, false, false).unwrap();
    let snap2 = dest.join(&r2.run_id);
    assert_ne!(r1.run_id, r2.run_id);

    // Both snapshots contain the full tree.
    assert_eq!(std::fs::read_to_string(snap2.join("docs/stable.bin")).unwrap(), "stable-content");
    assert_eq!(std::fs::read_to_string(snap2.join("docs/changing.bin")).unwrap(), "v2-longer");
    assert_eq!(std::fs::read_to_string(snap1.join("docs/changing.bin")).unwrap(), "v1");

    // Unchanged file shares an inode (hard link) across snapshots.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let i1 = std::fs::metadata(snap1.join("docs/stable.bin")).unwrap().ino();
        let i2 = std::fs::metadata(snap2.join("docs/stable.bin")).unwrap().ino();
        assert_eq!(i1, i2, "unchanged snapshot files must be hard-linked");
        let c1 = std::fs::metadata(snap1.join("docs/changing.bin")).unwrap().ino();
        let c2 = std::fs::metadata(snap2.join("docs/changing.bin")).unwrap().ino();
        assert_ne!(c1, c2);
    }
}

#[test]
fn encrypted_run_hides_names_and_restores() {
    std::env::set_var("RIPCORD_IT_PASSPHRASE", "test-passphrase-123");
    std::env::set_var("RIPCORD_ENCRYPT_LOG_N", "10");
    let root = temp_root("enc");
    let src = root.join("src");
    let dest = root.join("dest");
    write(&src.join("secret-plan.pdf"), "top secret content");

    let cfg = cfg_with_plan(
        dest.clone(),
        src.clone(),
        Mode::Incremental,
        true,
        Some("RIPCORD_IT_PASSPHRASE".to_string()),
    );
    let plan = cfg.plans[0].clone();
    let r = run_plan(&cfg, &plan, false, false, false).unwrap();
    assert_eq!(r.errors, 0);
    assert_eq!(r.copied, 1);

    // Destination reveals no plaintext name anywhere.
    assert!(dest.join("manifest.jsonl.age").exists());
    assert!(dest.join("RESTORE.md").exists());
    assert!(dest.join("restore.sh").exists());
    assert!(!dest.join("docs/secret-plan.pdf").exists());
    let data_entries: Vec<_> = std::fs::read_dir(dest.join("data"))
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    assert_eq!(data_entries.len(), 1);
    let name = data_entries[0].file_name().to_string_lossy().to_string();
    assert!(!name.contains("secret"));
    let cipher = std::fs::read(dest.join("data").join(&name)).unwrap();
    assert!(!String::from_utf8_lossy(&cipher).contains("top secret"));

    // Restore with the passphrase reproduces name and content.
    let out = root.join("out");
    let n = restore_plan(&cfg, &plan, &out, None, Some("test-passphrase-123"), true, false).unwrap();
    assert_eq!(n, 1);
    assert_eq!(
        std::fs::read_to_string(out.join("docs/secret-plan.pdf")).unwrap(),
        "top secret content"
    );
}

#[test]
fn prune_removes_old_snapshots_and_keeps_latest_restorable() {
    use ripcord::run::prune_plan;
    let root = temp_root("prune");
    let src = root.join("src");
    let dest = root.join("dest");
    write(&src.join("stable.bin"), "stable-content");
    write(&src.join("changing.bin"), "v0");

    let cfg = cfg_with_plan(dest.clone(), src.clone(), Mode::Snapshot, false, None);
    let plan = cfg.plans[0].clone();
    let mut run_ids = Vec::new();
    let mut last_content = String::new();
    for v in 1..=4 {
        last_content = format!("version-{v}-{}", "x".repeat(v * 4));
        write(&src.join("changing.bin"), &last_content);
        let r = run_plan(&cfg, &plan, false, false, false).unwrap();
        run_ids.push(r.run_id);
    }
    assert_eq!(run_ids.len(), 4);

    // Dry run reports but deletes nothing.
    let dry = prune_plan(&cfg, &plan, Some(2), None, false).unwrap();
    assert!(dry.dry_run);
    assert_eq!(dry.kept.len(), 2);
    assert_eq!(dry.removed.len(), 2);
    for id in &dry.removed {
        assert!(dest.join(id).exists(), "dry run must not delete");
    }

    // Apply: oldest two snapshots go, newest two stay fully restorable.
    let applied = prune_plan(&cfg, &plan, Some(2), None, true).unwrap();
    assert!(!applied.dry_run);
    assert_eq!(applied.removed, dry.removed);
    for id in &applied.removed {
        assert!(!dest.join(id).exists(), "pruned snapshot dir should be gone: {id}");
    }
    for id in &applied.kept {
        assert!(dest.join(id).exists());
    }

    let out = root.join("out");
    let n = restore_plan(&cfg, &plan, &out, None, None, true, false).unwrap();
    assert_eq!(n, 2);
    assert_eq!(std::fs::read_to_string(out.join("docs/stable.bin")).unwrap(), "stable-content");
    assert_eq!(
        std::fs::read_to_string(out.join("docs/changing.bin")).unwrap(),
        last_content
    );

    // State no longer lists removed snapshots.
    let runs = ripcord::run::list_runs(&cfg, &plan).unwrap();
    assert_eq!(runs.len(), 2);
}

#[test]
fn hidden_files_skipped_by_default_unless_opted_in() {
    let root = temp_root("hidden");
    let src = root.join("src");
    write(&src.join("visible.txt"), "v");
    write(&src.join(".DS_Store"), "junk");
    write(&src.join(".hidden/secret.txt"), "s");
    write(&src.join("sub/.hiddenfile"), "h");
    write(&src.join("sub/visible2.txt"), "v2");
    write(&src.join("__MACOSX/resource.bin"), "r");

    // Default: hidden entries (dotfiles and dot-directories) skipped.
    // __MACOSX is not hidden, so it is kept unless excluded by pattern.
    let dest = root.join("dest");
    let cfg = cfg_with_plan(dest.clone(), src.clone(), Mode::Incremental, false, None);
    let plan = cfg.plans[0].clone();
    let r = run_plan(&cfg, &plan, false, false, false).unwrap();
    assert_eq!(r.errors, 0);
    assert_eq!(r.copied, 3, "visible.txt, sub/visible2.txt, __MACOSX/resource.bin");
    assert!(dest.join("docs/visible.txt").exists());
    assert!(!dest.join("docs/.DS_Store").exists());
    assert!(!dest.join("docs/.hidden/secret.txt").exists());
    assert!(!dest.join("docs/sub/.hiddenfile").exists());

    // Opt-in per plan: everything is kept.
    let dest2 = root.join("dest2");
    let mut cfg2 = cfg_with_plan(dest2.clone(), src.clone(), Mode::Incremental, false, None);
    cfg2.plans[0].include_hidden = Some(true);
    let plan2 = cfg2.plans[0].clone();
    let r2 = run_plan(&cfg2, &plan2, false, false, false).unwrap();
    assert_eq!(r2.copied, 6);
    assert!(dest2.join("docs/.DS_Store").exists());
    assert!(dest2.join("docs/.hidden/secret.txt").exists());
    assert!(dest2.join("docs/sub/.hiddenfile").exists());
}

#[test]
fn deep_verify_passes_intact_and_detects_plain_corruption() {
    let root = temp_root("deepplain");
    let src = root.join("src");
    let dest = root.join("dest");
    write(&src.join("a.txt"), "hello");
    write(&src.join("b.txt"), "world!!");

    let cfg = cfg_with_plan(dest.clone(), src.clone(), Mode::Incremental, false, None);
    let plan = cfg.plans[0].clone();
    run_plan(&cfg, &plan, false, false, true).unwrap();

    // Intact backup: deep verification passes (download + hash).
    assert!(verify_plan(&cfg, &plan, None, true, true).unwrap().is_empty());

    // Corrupt a stored object in place (same size): shallow (existence)
    // still passes, deep must report exactly one hash mismatch.
    write(&dest.join("docs/a.txt"), "hallo");
    assert!(verify_plan(&cfg, &plan, None, true, false).unwrap().is_empty());
    let problems = verify_plan(&cfg, &plan, None, true, true).unwrap();
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].contains("hash mismatch"), "{}", problems[0]);
    assert!(problems[0].contains("docs/a.txt"), "{}", problems[0]);
}

#[test]
fn deep_verify_encrypted_intact_and_corrupt_ciphertext() {
    std::env::set_var("RIPCORD_DEEP_PASSPHRASE", "deep-test-passphrase");
    std::env::set_var("RIPCORD_ENCRYPT_LOG_N", "10");
    let root = temp_root("deepenc");
    let src = root.join("src");
    let dest = root.join("dest");
    write(&src.join("secret.bin"), "top secret content for deep verify");

    let cfg = cfg_with_plan(
        dest.clone(),
        src.clone(),
        Mode::Incremental,
        true,
        Some("RIPCORD_DEEP_PASSPHRASE".to_string()),
    );
    let plan = cfg.plans[0].clone();
    run_plan(&cfg, &plan, false, false, true).unwrap();

    // Intact encrypted backup: download + decrypt + hash matches.
    assert!(verify_plan(&cfg, &plan, None, true, true).unwrap().is_empty());

    // Flip a byte in the ciphertext: deep verification must report
    // the object (decrypt failure or hash mismatch), not pass.
    let data_dir = dest.join("data");
    let object = std::fs::read_dir(&data_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .next()
        .expect("one ciphertext object");
    let mut bytes = std::fs::read(&object).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 0xff;
    std::fs::write(&object, &bytes).unwrap();
    let problems = verify_plan(&cfg, &plan, None, true, true).unwrap();
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].contains("docs/secret.bin"), "{}", problems[0]);
}

#[test]
fn restore_check_passes_intact_and_detects_corruption() {
    let root = temp_root("restorecheck");
    let src = root.join("src");
    let dest = root.join("dest");
    write(&src.join("a.txt"), "alpha");
    write(&src.join("b.txt"), "beta!");

    let cfg = cfg_with_plan(dest.clone(), src.clone(), Mode::Incremental, false, None);
    let plan = cfg.plans[0].clone();
    run_plan(&cfg, &plan, false, false, true).unwrap();

    let out = root.join("out");
    let n = restore_plan(&cfg, &plan, &out, None, None, true, true).unwrap();
    assert_eq!(n, 2);
    assert_eq!(std::fs::read_to_string(out.join("docs/a.txt")).unwrap(), "alpha");

    // Corrupt the stored object: restore --check must fail afterwards
    // (the file is written, then its hash mismatches the manifest).
    write(&dest.join("docs/a.txt"), "zlpha");
    let out2 = root.join("out2");
    let err = restore_plan(&cfg, &plan, &out2, None, None, true, true).unwrap_err();
    let msg = format!("{err:#}");
    assert!(msg.contains("restore --check failed"), "{msg}");
    assert!(msg.contains("1 problem"), "{msg}");
}

#[test]
fn restore_rejects_tampered_manifest_traversal() {
    let root = temp_root("traversal");
    let src = root.join("src");
    let dest = root.join("dest");
    write(&src.join("a.txt"), "hello");

    let cfg = cfg_with_plan(dest.clone(), src.clone(), Mode::Incremental, false, None);
    let plan = cfg.plans[0].clone();
    run_plan(&cfg, &plan, false, false, true).unwrap();

    // Tamper with the stored manifest: point a.txt outside the
    // restore output directory.
    let manifest = std::fs::read_dir(dest.join(".ripcord/runs"))
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.extension().map(|x| x == "jsonl").unwrap_or(false))
        .expect("manifest chunk");
    let text = std::fs::read_to_string(&manifest).unwrap();
    let tampered = text
        .replace("\"rel\":\"docs/a.txt\"", "\"rel\":\"../evil.txt\"")
        .replace("\"name\":\"docs/a.txt\"", "\"name\":\"../evil.txt\"");
    assert_ne!(tampered, text);
    std::fs::write(&manifest, tampered).unwrap();

    let out = root.join("out");
    let err = restore_plan(&cfg, &plan, &out, None, None, true, false).unwrap_err();
    assert!(format!("{err:#}").contains("invalid manifest path"), "{err:#}");
    assert!(!root.join("evil.txt").exists(), "restore escaped its output directory");
}

#[test]
fn dry_run_snapshot_writes_nothing() {
    let root = temp_root("drysnap");
    let src = root.join("src");
    let dest = root.join("dest");
    write(&src.join("stable.txt"), "stable-content");
    write(&src.join("changing.txt"), "v1");

    let cfg = cfg_with_plan(dest.clone(), src.clone(), Mode::Snapshot, false, None);
    let plan = cfg.plans[0].clone();
    let r1 = run_plan(&cfg, &plan, false, false, true).unwrap();

    // Second run as dry-run: one file changed, one unchanged. The
    // unchanged file must NOT be hard-linked into a new snapshot
    // directory: a dry run writes nothing at all.
    write(&src.join("changing.txt"), "v2-longer");
    let dry = run_plan(&cfg, &plan, true, false, true).unwrap();
    assert!(dry.dry_run);
    assert_ne!(dry.run_id, r1.run_id);
    assert!(
        !dest.join(&dry.run_id).exists(),
        "dry-run snapshot must not create its run directory"
    );
    let run_dirs: Vec<_> = std::fs::read_dir(&dest)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_dir() && e.file_name() != ".ripcord")
        .collect();
    assert_eq!(run_dirs.len(), 1, "only the real snapshot may exist after a dry run");
}

#[test]
fn truncated_destination_object_is_recopied_not_skipped() {
    let root = temp_root("truncdest");
    let src = root.join("src");
    let dest = root.join("dest");
    write(&src.join("a.txt"), "hello world, full content");

    let cfg = cfg_with_plan(dest.clone(), src.clone(), Mode::Incremental, false, None);
    let plan = cfg.plans[0].clone();
    let r1 = run_plan(&cfg, &plan, false, false, true).unwrap();
    assert_eq!(r1.copied, 1);

    // Truncate the stored object (simulating a partial upload that
    // was accepted by the destination).
    write(&dest.join("docs/a.txt"), "hello");

    // The next run must notice the size mismatch against the
    // previous object and re-copy, not skip based on existence.
    let r2 = run_plan(&cfg, &plan, false, false, true).unwrap();
    assert_eq!(r2.copied, 1, "truncated destination object must be re-copied: {r2:?}");
    assert_eq!(
        std::fs::read_to_string(dest.join("docs/a.txt")).unwrap(),
        "hello world, full content"
    );
}

#[test]
fn dry_run_writes_nothing() {
    let root = temp_root("dry");
    let src = root.join("src");
    let dest = root.join("dest");
    write(&src.join("a.txt"), "data");
    let cfg = cfg_with_plan(dest.clone(), src.clone(), Mode::Incremental, false, None);
    let plan = cfg.plans[0].clone();
    let r = run_plan(&cfg, &plan, true, false, false).unwrap();
    assert!(r.dry_run);
    assert_eq!(r.copied, 1);
    assert!(!dest.join("docs/a.txt").exists());
}
