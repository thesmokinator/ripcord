//! Build-time git stamp (`RIPCORD_GIT_SHA` for `--version`) and optional
//! embedding of the prebuilt Photos exporter supplied by release builds.

use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=helpers/photos-exporter.swift");
    println!("cargo:rerun-if-env-changed=RIPCORD_PHOTOS_EXPORTER_PREBUILT");
    println!("cargo:rustc-check-cfg=cfg(has_embedded_exporter)");

    // Release builds pass the path to a prebuilt (and signed) universal
    // Photos exporter. Copy it into OUT_DIR and expose it to rustc so
    // `src/photos.rs` can `include_bytes!` it without any runtime
    // dependency on Xcode Command Line Tools.
    if let Some(path) = std::env::var_os("RIPCORD_PHOTOS_EXPORTER_PREBUILT") {
        let path = PathBuf::from(path);
        let bytes = std::fs::read(&path).unwrap_or_else(|e| {
            panic!(
                "cannot read prebuilt Photos exporter at {}: {e}",
                path.display()
            )
        });
        let out_dir = PathBuf::from(
            std::env::var_os("OUT_DIR").expect("Cargo always sets OUT_DIR for build scripts"),
        );
        let dest = out_dir.join("photos-exporter-embedded");
        std::fs::write(&dest, bytes)
            .unwrap_or_else(|e| panic!("cannot write embedded exporter to {}: {e}", dest.display()));
        println!("cargo:rustc-env=RIPCORD_EMBEDDED_EXPORTER={}", dest.display());
        println!("cargo:rustc-cfg=has_embedded_exporter");
    }

    // Build-time git stamp: exposes `RIPCORD_GIT_SHA` (short HEAD commit,
    // or "unknown" outside a checkout) for `--version` output.
    println!("cargo:rerun-if-changed=.git/HEAD");
    println!("cargo:rerun-if-changed=.git/refs/heads");
    let sha = Command::new("git")
        .args(["rev-parse", "--short=12", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string());
    println!("cargo:rustc-env=RIPCORD_GIT_SHA={sha}");
}
