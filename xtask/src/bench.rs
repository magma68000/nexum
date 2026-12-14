//! Bench gate (NX-077): baseline `bench/baseline.json` at the root.
//!
//! At M0 no benchmark is registered: the baseline is empty. The first
//! benchmarks arrive with NX-030 (search), NX-041 (repo map) and NX-077
//! (±5 % non-regression gate).

use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// Workspace root (parent of this crate's directory).
fn workspace_root() -> Option<PathBuf> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
}

/// Registered benchmarks (empty at M0).
const BENCHMARKS: &[&str] = &[];

/// Runs the bench baseline: creates it if missing, validates it otherwise.
pub fn run() -> ExitCode {
    let Some(root) = workspace_root() else {
        eprintln!("erreur : racine du workspace introuvable");
        return ExitCode::FAILURE;
    };
    let baseline = root.join("bench").join("baseline.json");

    match std::fs::read_to_string(&baseline) {
        Err(_) => {
            if let Some(parent) = baseline.parent()
                && let Err(e) = std::fs::create_dir_all(parent)
            {
                eprintln!("erreur : impossible de créer {:?} : {e}", parent);
                return ExitCode::FAILURE;
            }
            let json = serde_json::json!({ "version": 1, "benchmarks": {} });
            match serde_json::to_string_pretty(&json) {
                Ok(text) => {
                    if let Err(e) = std::fs::write(&baseline, text) {
                        eprintln!("erreur : impossible d'écrire {:?} : {e}", baseline);
                        return ExitCode::FAILURE;
                    }
                }
                Err(e) => {
                    eprintln!("erreur : sérialisation de la baseline : {e}");
                    return ExitCode::FAILURE;
                }
            }
            println!("bench : baseline vide enregistrée (0 benchmark)");
            println!("       à câbler : NX-030, NX-041, NX-077");
            ExitCode::SUCCESS
        }
        Ok(text) => match serde_json::from_str::<serde_json::Value>(&text) {
            Ok(value) if value.get("version").and_then(serde_json::Value::as_u64) == Some(1) => {
                let count = value
                    .get("benchmarks")
                    .and_then(serde_json::Value::as_object)
                    .map_or(0, serde_json::Map::len);
                println!(
                    "bench : baseline valide — {count} benchmark(s) enregistré(s), {} en cours (M0)",
                    BENCHMARKS.len()
                );
                ExitCode::SUCCESS
            }
            _ => {
                eprintln!("erreur : baseline invalide : {baseline:?}");
                ExitCode::FAILURE
            }
        },
    }
}
