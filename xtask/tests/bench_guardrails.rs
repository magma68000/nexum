//! Bench CLI guardrails (Performance V1 mission).
//!
//! These tests verify the refusals that protect the reference baseline,
//! without ever rewriting it: `--update` in CI and `--update --smoke` must
//! fail before any measurement.

#![allow(unused_crate_dependencies)]

use std::path::PathBuf;
use std::process::Command;

fn workspace() -> PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

#[test]
fn update_in_ci_is_refused_without_touching_baseline() {
    let baseline = workspace().join("bench").join("baseline.json");
    let before = std::fs::read(&baseline).ok();
    let out = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["bench", "--update"])
        .env("CI", "1")
        .output()
        .expect("run xtask bench --update");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "stderr: {stderr}");
    assert!(stderr.contains("refused in CI"), "stderr: {stderr}");
    let after = std::fs::read(&baseline).ok();
    assert_eq!(before, after, "the baseline must not be modified");
}

#[test]
fn update_smoke_is_refused() {
    let out = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["bench", "--update", "--smoke"])
        .output()
        .expect("run xtask bench --update --smoke");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "stderr: {stderr}");
    assert!(
        stderr.contains("incompatible with --smoke"),
        "stderr: {stderr}"
    );
}
