//! Gate de bench (NX-077) : baseline `bench/baseline.json` à la racine.
//!
//! Au M0 aucun benchmark n'est enregistré : la baseline est vide. Les
//! premiers benchmarks arrivent avec NX-030 (search), NX-041 (repo map)
//! et NX-077 (gate de non-régression ±5 %).

use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// Racine du workspace (parent du répertoire de ce crate).
pub fn workspace_root() -> Option<PathBuf> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
}

/// Benchmarks enregistrés (vide au M0).
const BENCHMARKS: &[&str] = &[];

/// Exécute la baseline de bench : la crée si absente, la valide sinon.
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
