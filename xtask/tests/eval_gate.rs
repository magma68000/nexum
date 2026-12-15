//! Evals gate in CI (NX-073): an eval failure blocks the merge.
//!
//! Two layers of verification:
//! 1. the gate logic (`nexum_eval::gate`) is tested directly
//!    (simulated failure);
//! 2. the simulated pipeline: `xtask eval` in a subprocess, whose exit
//!    code is the CI signal.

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

/// An eval failure (even 1 run out of 10) fails the gate.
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

/// Simulated pipeline: `xtask eval` is the CI signal — exit 0 on a
/// green corpus, and the JSON report is produced.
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
