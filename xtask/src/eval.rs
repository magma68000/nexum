//! Headless evals (NX-072/NX-073) — corpus of 10 scenarios replayed 10 times.
//!
//! The scenarios are deterministic (mock provider); the ×10 repetition
//! proves the absence of flakiness (M2 gate). The exit code is the CI
//! gate: `0` if everything is green, `1` otherwise.

use std::process::ExitCode;

use nexum_eval::{Budgets, Check, Eval, EvalOutcome, ScriptStep, gate, nexum_eval, run_eval};
use serde_json::json;

const RUNS: u32 = 10;

nexum_eval!(
    ReadFsEndTurn,
    eval_name: "read_fs_end_turn",
    prompt: "Lis a.txt",
    fixtures: [ ("a.txt", "contenu") ],
    script: [
        ScriptStep::ToolCalls(vec![(
            "fs".to_owned(),
            json!({ "op": "read", "path": "a.txt" }),
        )]),
        ScriptStep::Text("lu".to_owned()),
    ],
    ask: allow,
    budgets: Budgets::default(),
    cancel_after_ms: 0,
    checks: [
        Check::Stop("end_turn"),
        Check::ToolStatus { id: "call-mock-1", status: "completed" },
        Check::ToolResultContains { id: "call-mock-1", needle: "contenu" },
        Check::SeqIncreasing,
        Check::NoPendingTools,
        Check::TurnsAtMost(25),
    ],
);

nexum_eval!(
    TwoToolsSeqOrder,
    eval_name: "two_tools_seq_order",
    prompt: "Lis a.txt et b.txt",
    fixtures: [ ("a.txt", "alpha"), ("b.txt", "bêta") ],
    script: [
        ScriptStep::ToolCalls(vec![
            ("fs".to_owned(), json!({ "op": "read", "path": "a.txt" })),
            ("fs".to_owned(), json!({ "op": "read", "path": "b.txt" })),
        ]),
        ScriptStep::Text("les deux sont lus".to_owned()),
    ],
    ask: allow,
    budgets: Budgets::default(),
    cancel_after_ms: 0,
    checks: [
        Check::Stop("end_turn"),
        Check::ToolCount(2),
        Check::ToolStatus { id: "call-mock-1", status: "completed" },
        Check::ToolStatus { id: "call-mock-2", status: "completed" },
        Check::SeqIncreasing,
        Check::NoPendingTools,
    ],
);

nexum_eval!(
    WriteThenReadRoundtrip,
    eval_name: "write_then_read_roundtrip",
    prompt: "Écris bonjour dans b.txt puis relis-le",
    fixtures: [] as [(&'static str, &str); 0],
    script: [
        ScriptStep::ToolCalls(vec![(
            "fs".to_owned(),
            json!({ "op": "write", "path": "b.txt", "content": "bonjour nexum" }),
        )]),
        ScriptStep::ToolCalls(vec![(
            "fs".to_owned(),
            json!({ "op": "read", "path": "b.txt" }),
        )]),
        ScriptStep::Text("écrit et relu".to_owned()),
    ],
    ask: allow,
    budgets: Budgets::default(),
    cancel_after_ms: 0,
    checks: [
        Check::Stop("end_turn"),
        Check::ToolCount(2),
        Check::FilePresent("b.txt"),
        Check::ToolResultContains { id: "call-mock-2", needle: "bonjour nexum" },
        Check::SeqIncreasing,
    ],
);

fn budget_max_turns_script() -> Vec<ScriptStep> {
    (0..26)
        .map(|_| {
            ScriptStep::ToolCalls(vec![(
                "fs".to_owned(),
                json!({ "op": "read", "path": "f.txt" }),
            )])
        })
        .collect()
}

nexum_eval!(
    BudgetMaxTurns,
    eval_name: "budget_max_turns",
    prompt: "Lis f.txt encore et encore",
    fixtures: [ ("f.txt", "x") ],
    script: budget_max_turns_script(),
    ask: allow,
    budgets: Budgets::default(),
    cancel_after_ms: 0,
    checks: [
        Check::Stop("budget"),
        Check::ToolCount(25),
        Check::NoPendingTools,
        Check::TurnsAtMost(25),
    ],
);

nexum_eval!(
    AbortLeavesNoPendingTools,
    eval_name: "abort_leaves_no_pending_tools",
    prompt: "Dors longtemps",
    fixtures: [] as [(&'static str, &str); 0],
    script: [
        ScriptStep::ToolCalls(vec![(
            "shell".to_owned(),
            json!({ "command": if cfg!(windows) { "timeout /t 30 /nobreak >nul" } else { "sleep 30" } }),
        )]),
        ScriptStep::Text("jamais atteint".to_owned()),
    ],
    ask: allow,
    budgets: Budgets::default(),
    cancel_after_ms: 800,
    checks: [
        Check::Stop("cancelled"),
        Check::NoPendingTools,
        Check::ToolCount(1),
    ],
);

nexum_eval!(
    DeniedToolNoSideEffect,
    eval_name: "denied_tool_no_side_effect",
    prompt: "Écris c.txt",
    fixtures: [] as [(&'static str, &str); 0],
    script: [
        ScriptStep::ToolCalls(vec![(
            "fs".to_owned(),
            json!({ "op": "write", "path": "c.txt", "content": "ne doit pas exister" }),
        )]),
        ScriptStep::Text("désolé, c'est refusé".to_owned()),
    ],
    ask: deny,
    budgets: Budgets::default(),
    cancel_after_ms: 0,
    checks: [
        Check::Stop("end_turn"),
        Check::ToolStatus { id: "call-mock-1", status: "denied" },
        Check::FileAbsent("c.txt"),
        Check::NoPendingTools,
    ],
);

nexum_eval!(
    SecretRedactedInOutput,
    eval_name: "secret_redacted_in_output",
    prompt: "Lis s.txt",
    fixtures: [ ("s.txt", "api key = sk-abcDEF1234567890xyz\nlignes normales\n") ],
    script: [
        ScriptStep::ToolCalls(vec![(
            "fs".to_owned(),
            json!({ "op": "read", "path": "s.txt" }),
        )]),
        ScriptStep::Text("lu".to_owned()),
    ],
    ask: allow,
    budgets: Budgets::default(),
    cancel_after_ms: 0,
    checks: [
        Check::Stop("end_turn"),
        Check::Absent("sk-abcDEF1234567890xyz"),
        Check::ToolStatus { id: "call-mock-1", status: "completed" },
    ],
);

nexum_eval!(
    TokenBudgetExhaustion,
    eval_name: "token_budget_exhaustion",
    prompt: "Parle",
    fixtures: [] as [(&'static str, &str); 0],
    script: [
        ScriptStep::Text("premier tour".to_owned()),
        ScriptStep::Text("second tour".to_owned()),
        ScriptStep::Text("troisième tour".to_owned()),
    ],
    ask: allow,
    budgets: Budgets { max_tokens: 20, ..Budgets::default() },
    cancel_after_ms: 0,
    checks: [
        Check::Stop("budget"),
        Check::TurnsAtMost(25),
        Check::TokensAtMost(200),
    ],
);

nexum_eval!(
    ShellFailureStatusFailed,
    eval_name: "shell_failure_status_failed",
    prompt: "Lance une commande qui échoue",
    fixtures: [] as [(&'static str, &str); 0],
    script: [
        ScriptStep::ToolCalls(vec![(
            "shell".to_owned(),
            json!({ "command": "exit 1" }),
        )]),
        ScriptStep::Text("échec constaté".to_owned()),
    ],
    ask: allow,
    budgets: Budgets::default(),
    cancel_after_ms: 0,
    checks: [
        Check::Stop("end_turn"),
        Check::ToolStatus { id: "call-mock-1", status: "failed" },
        Check::NoPendingTools,
    ],
);

fn long_content() -> String {
    "a".repeat(25_000)
}

nexum_eval!(
    LongOutputTruncated,
    eval_name: "long_output_truncated",
    prompt: "Lis big.txt",
    fixtures: [ ("big.txt", long_content()) ],
    script: [
        ScriptStep::ToolCalls(vec![(
            "fs".to_owned(),
            json!({ "op": "read", "path": "big.txt" }),
        )]),
        ScriptStep::Text("lu".to_owned()),
    ],
    ask: allow,
    budgets: Budgets::default(),
    cancel_after_ms: 0,
    checks: [
        Check::Stop("end_turn"),
        Check::ToolResultContains { id: "call-mock-1", needle: "sortie tronquée" },
        Check::ToolResultAtMostChars { id: "call-mock-1", max_chars: 21_000 },
    ],
);

fn corpus() -> Vec<Box<dyn Eval>> {
    vec![
        Box::new(ReadFsEndTurn),
        Box::new(TwoToolsSeqOrder),
        Box::new(WriteThenReadRoundtrip),
        Box::new(BudgetMaxTurns),
        Box::new(AbortLeavesNoPendingTools),
        Box::new(DeniedToolNoSideEffect),
        Box::new(SecretRedactedInOutput),
        Box::new(TokenBudgetExhaustion),
        Box::new(ShellFailureStatusFailed),
        Box::new(LongOutputTruncated),
    ]
}

/// JSON (machine) report: `target/eval/report.json`.
fn write_report(outcomes: &[EvalOutcome], ok: bool) {
    let workspace = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root");
    let report = json!({
        "generated_at": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        "runs_per_scenario": RUNS,
        "gate": ok,
        "scenarios": outcomes.iter().map(|o| json!({
            "name": o.name,
            "runs": o.runs,
            "ok": o.ok,
            "failures": o.failures,
        })).collect::<Vec<_>>(),
    });
    let eval_dir = workspace.join("target/eval");
    std::fs::create_dir_all(&eval_dir).expect("create target/eval");
    std::fs::write(
        eval_dir.join("report.json"),
        serde_json::to_string_pretty(&report).expect("serialize the report"),
    )
    .expect("write the JSON report");
}

/// Runs the evals (NX-072/NX-073). CI gate: `0` if everything is green.
pub fn run() -> ExitCode {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let mut outcomes = Vec::new();
    for eval in corpus() {
        eprintln!("eval : {} …", eval.name());
        let outcome = rt.block_on(run_eval(eval.as_ref(), RUNS));
        if !outcome.ok {
            for f in &outcome.failures {
                eprintln!("    ÉCHEC : {f}");
            }
        }
        outcomes.push(outcome);
    }
    let ok = gate(&outcomes);
    write_report(&outcomes, ok);
    let n_ok = outcomes.iter().filter(|o| o.ok).count();
    eprintln!(
        "eval : {n_ok}/{} scénarios verts ({RUNS} runs chacun)",
        outcomes.len()
    );
    eprintln!("eval : rapport : target/eval/report.json");
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
