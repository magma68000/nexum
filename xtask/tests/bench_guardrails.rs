//! Garde-fous CLI du bench (mission Performance V1).
//!
//! Ces tests vérifient les refus qui protègent la baseline de référence,
//! sans jamais la réécrire : `--update` en CI et `--update --smoke` doivent
//! échouer avant toute mesure.

#![allow(unused_crate_dependencies)]

use std::path::PathBuf;
use std::process::Command;

fn workspace() -> PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("racine du workspace")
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
        .expect("lance xtask bench --update");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "stderr : {stderr}");
    assert!(stderr.contains("refusé en CI"), "stderr : {stderr}");
    let after = std::fs::read(&baseline).ok();
    assert_eq!(before, after, "la baseline ne doit pas être modifiée");
}

#[test]
fn update_smoke_is_refused() {
    let out = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["bench", "--update", "--smoke"])
        .output()
        .expect("lance xtask bench --update --smoke");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "stderr : {stderr}");
    assert!(
        stderr.contains("incompatible avec --smoke"),
        "stderr : {stderr}"
    );
}
