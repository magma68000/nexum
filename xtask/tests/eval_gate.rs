//! Gate d'evals en CI (NX-073) : un échec d'eval bloque la merge.
//!
//! Deux couches de vérification :
//! 1. la logique de gate (`nexum_eval::gate`) est testée directement
//!    (échec simulé) ;
//! 2. la pipeline simulée : `xtask eval` en processus, dont le code de
//!    sortie est le signal CI.

#![allow(unused_crate_dependencies)]

use nexum_eval::EvalOutcome;

fn outcome(name: &'static str, ok: bool) -> EvalOutcome {
    EvalOutcome {
        name,
        runs: 10,
        ok,
        failures: if ok {
            Vec::new()
        } else {
            vec!["run 1 : stop_reason : end_turn attendu, « budget » obtenu".to_owned()]
        },
    }
}

/// Un échec d'eval (même 1 run sur 10) fait échouer la gate.
#[test]
fn gate_blocks_on_any_failure() {
    assert!(nexum_eval::gate(&[outcome("ok", true)]));
    assert!(nexum_eval::gate(&[outcome("a", true), outcome("b", true)]));
    assert!(!nexum_eval::gate(&[
        outcome("a", true),
        outcome("b", false)
    ]));
    assert!(!nexum_eval::gate(&[outcome("a", false)]));
}

/// Pipeline simulée : `xtask eval` est le signal de CI — exit 0 sur corpus
/// vert, et le rapport JSON est produit.
#[test]
fn xtask_eval_is_the_ci_signal() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_xtask"))
        .arg("eval")
        .output()
        .expect("lance xtask eval");
    assert!(
        out.status.success(),
        "xtask eval devrait être vert (CI) ; stderr : {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let workspace = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("racine du workspace");
    let report = workspace.join("target/eval/report.json");
    assert!(report.exists(), "rapport d'eval absent : {report:?}");
    let v: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&report).expect("rapport lisible"))
            .expect("JSON valide");
    assert_eq!(v["gate"], true, "rapport : {v}");
    assert_eq!(v["scenarios"].as_array().map(|a| a.len()).unwrap_or(0), 10);
}
