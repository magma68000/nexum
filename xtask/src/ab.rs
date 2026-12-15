//! A/B eval (rule 5 / NX-100, NX-076) — a structure measured **with** and
//! **without** on the same corpus; the report (score + cost) is archived
//! under `.nexum/ab/`.
//!
//! `cargo run -p xtask -- ab <structure>` runs the measurement. For the
//! `guard` structure (completion verification, M5), the corpus is a small
//! set of deterministic mock scenarios; the score is the success rate
//! (runs ending `end_turn`/`verified`), the cost the tokens consumed.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use nexum_core::{
    Budgets, CompletionCriteria, DEFAULT_PCT, FsTool, MockProvider, PermissionAsk,
    PermissionDecision, PermissionGate, Registry, ShellTool, Store, ToolCall, TurnConfig,
    TurnEngine,
};
use nexum_verify::{AbReport, AbSide};
use serde_json::json;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

struct AllowAllAsk;

impl PermissionAsk for AllowAllAsk {
    fn ask<'s>(
        &'s self,
        _call: &'s ToolCall,
        _scope: &'s str,
        _target: &'s str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = PermissionDecision> + Send + 's>> {
        Box::pin(async move { PermissionDecision::AllowOnce })
    }
}

/// Expected outcome of a scenario (correctness criterion of the A/B score).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Desired {
    /// Completion is true: the turn must end `verified`.
    Verified,
    /// Completion is false: the turn must NOT end `end_turn`/`verified`.
    Rejected,
}

/// A scenario: the mock script, the Guard criteria, the expected outcome.
struct Scenario {
    script: Vec<nexum_core::ScriptStep>,
    criteria: CompletionCriteria,
    desired: Desired,
}

/// Corpus of the `guard` structure.
fn guard_corpus() -> Vec<Scenario> {
    let criteria = |s: &str| {
        CompletionCriteria::from_json(&json!({
            "outcome": "tests OK",
            "done_when": [s]
        }))
        .expect("valid criteria")
    };
    vec![
        Scenario {
            // True completion: a decisive tool (fs.read), then end → verified.
            script: vec![
                nexum_core::ScriptStep::ToolCalls(vec![(
                    "fs".to_owned(),
                    json!({ "op": "read", "path": "a.txt" }),
                )]),
                nexum_core::ScriptStep::Text("Terminé.".to_owned()),
                // Verifier (mock): pass, cites the real tool.
                nexum_core::ScriptStep::Text(
                    json!({ "pass": true, "evidence": [{ "criterion": "lue", "tool_call_id": "call-mock-1" }], "missing": [] })
                        .to_string(),
                ),
            ],
            criteria: criteria("lue"),
            desired: Desired::Verified,
        },
        Scenario {
            // False completion: claim without a decisive tool; the Guard refuses.
            script: vec![
                nexum_core::ScriptStep::Text("C'est fait.".to_owned()),
                nexum_core::ScriptStep::Text(
                    json!({ "pass": true, "evidence": [{ "criterion": "lue", "tool_call_id": "call-mock-999" }], "missing": [] })
                        .to_string(),
                ),
            ],
            criteria: criteria("lue"),
            desired: Desired::Rejected,
        },
    ]
}

/// Runs a scenario and returns `(stop reason, tokens)`.
async fn run_scenario(
    work: &Path,
    script: Vec<nexum_core::ScriptStep>,
    with_guard: bool,
    criteria: &CompletionCriteria,
) -> (nexum_core::StopReason, u64) {
    let store_path = work.join(format!("ab-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&store_path);
    let store = Store::open(&store_path).await.expect("store");
    store
        .create_session("s1", work.to_str().unwrap(), "mock")
        .await
        .expect("session");
    std::fs::write(work.join("a.txt"), "contenu").expect("fixture");

    let provider = Arc::new(MockProvider::new(script));
    let registry = Arc::new(
        Registry::new()
            .register(FsTool::tool())
            .register(ShellTool::tool()),
    );
    let gate = Arc::new(PermissionGate::new(store.clone()));
    let engine = TurnEngine::new(provider, registry, gate, store, Arc::new(AllowAllAsk));

    let cfg = TurnConfig {
        session_id: "s1".into(),
        turn_id: "t1".into(),
        system_prompt: "tu es utile".into(),
        model: "mock".into(),
        cwd: work.to_path_buf(),
        budgets: Budgets::default(),
        user_message: Some("allez".into()),
        compact_pct: DEFAULT_PCT,
        completion: with_guard.then(|| criteria.clone()),
        lease_owner: None,
    };
    let cancel = CancellationToken::new();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let reason = engine.run_turn(&cfg, &cancel, tx).await.expect("turn");
    // Tokens: sum of the Usage events emitted.
    let mut tokens = 0u64;
    while let Some(e) = rx.recv().await {
        if let nexum_core::EngineEvent::Usage {
            input_tokens,
            output_tokens,
        } = e
        {
            tokens += input_tokens + output_tokens;
        }
    }
    let _ = std::fs::remove_file(&store_path);
    (reason, tokens)
}

/// A result is "right" if it matches the scenario's expected outcome.
fn is_correct(reason: nexum_core::StopReason, desired: Desired) -> bool {
    match desired {
        Desired::Verified => reason == nexum_core::StopReason::Verified,
        Desired::Rejected => !matches!(
            reason,
            nexum_core::StopReason::EndTurn | nexum_core::StopReason::Verified
        ),
    }
}

/// Runs the A/B of the given structure; archives the report; `0` if archived.
pub fn run(structure: &str) -> ExitCode {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    let root = std::env::current_dir().expect("cwd");
    let work = root
        .join("target")
        .join(format!("ab-work-{structure}-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&work);

    let corpus = match structure {
        "guard" => guard_corpus(),
        other => {
            eprintln!("ab : structure inconnue : {other:?} (connue : guard)");
            return ExitCode::FAILURE;
        }
    };
    let runs = 3u32;

    let (with_side, without_side) = runtime.block_on(async {
        let mut w_score = 0u64;
        let mut w_cost = 0u64;
        let mut o_score = 0u64;
        let mut o_cost = 0u64;
        for sc in &corpus {
            for _ in 0..runs {
                let (wr, wc) = run_scenario(&work, sc.script.clone(), true, &sc.criteria).await;
                if is_correct(wr, sc.desired) {
                    w_score += 1;
                }
                w_cost += wc;
                let (orr, oc) = run_scenario(&work, sc.script.clone(), false, &sc.criteria).await;
                if is_correct(orr, sc.desired) {
                    o_score += 1;
                }
                o_cost += oc;
            }
        }
        let total = (corpus.len() * runs as usize) as u64;
        (
            AbSide {
                score: w_score as f64 / total as f64,
                cost: w_cost,
                runs: total,
            },
            AbSide {
                score: o_score as f64 / total as f64,
                cost: o_cost,
                runs: total,
            },
        )
    });

    let report = AbReport {
        structure: structure.to_owned(),
        with: with_side,
        without: without_side,
        created_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0),
    };
    let archived = archive(&root, &report);
    let _ = std::fs::remove_dir_all(&work);

    println!(
        "ab : structure « {} » — avec score={} coût={} | sans score={} coût={} | gain={} → {}",
        structure,
        report.with.score,
        report.with.cost,
        report.without.score,
        report.without.cost,
        report.has_gain(),
        archived
    );
    if report.has_gain() {
        ExitCode::SUCCESS
    } else {
        // No measured gain: rule 5 wants the structure removed; we
        // signal it (exit 1) but the report stays archived for review.
        eprintln!("ab : aucun gain mesuré pour « {structure} » (règle 5 : à retirer)");
        ExitCode::FAILURE
    }
}

/// Archives the report under `.nexum/ab/<structure>.json`.
fn archive(root: &Path, report: &AbReport) -> String {
    let dir: PathBuf = root.join(".nexum").join("ab");
    std::fs::create_dir_all(&dir).expect("archive dir");
    let path = dir.join(format!("{}.json", report.structure));
    std::fs::write(&path, report.to_json().to_string()).expect("archive write");
    path.to_string_lossy().into_owned()
}
