//! nexum-eval — evals + trace assertions (NX-072).
//!
//! Headless scenarios on the mock model (deterministic): the
//! `nexum_eval!` macro declares a scenario (fixtures, script, budgets,
//! cancellation), the runner executes the turn via the `TurnEngine`, builds
//! the `Trace` (engine events + store) and applies composable assertions
//! (`Check`): tool-calls, `seq` ordering, absences, thresholds.
//!
//! Stability is checked by repetition: `run_eval` replays the scenario
//! `runs` times (M2 gate: 10 scenarios × 10 runs, 0 flakiness).

use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use nexum_core::{
    BudgetRow, DEFAULT_PCT, EngineEvent, PermissionAsk, PermissionDecision, PermissionGate,
    Registry, StopReason, Store, StoredMessage, ToolCall, ToolCallRow, TurnConfig, TurnEngine,
};
pub use nexum_core::{Budgets, FsTool, MockProvider, ScriptStep, ShellTool};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

// --------------------------------------------------------------------------
// Trace
// --------------------------------------------------------------------------

/// Trace of a headless turn: engine events + store contents.
#[derive(Debug, Clone)]
pub struct Trace {
    /// Stop reason (`stop_reason` value).
    pub stop_reason: String,
    /// Reconstructed agent text (deltas).
    pub text: String,
    /// Stored messages (read order).
    pub messages: Vec<StoredMessage>,
    /// Stored tool calls (final status, redacted + truncated result).
    pub tool_calls: Vec<ToolCallRow>,
    /// Session budget (ceilings + spending).
    pub budget: Option<BudgetRow>,
}

impl Trace {
    fn tool_result(&self, id: &str) -> Option<&str> {
        self.tool_calls
            .iter()
            .find(|c| c.id == id)
            .and_then(|c| c.result.as_deref())
    }

    /// All observable text: tool arguments (surface P0-G), tool results,
    /// agent text, messages.
    fn all_text(&self) -> String {
        let mut s = String::new();
        for c in &self.tool_calls {
            s.push_str(&c.args);
            s.push('\n');
            if let Some(r) = &c.result {
                s.push_str(r);
                s.push('\n');
            }
        }
        s.push_str(&self.text);
        for m in &self.messages {
            s.push_str(&m.content);
            s.push('\n');
        }
        s
    }
}

// --------------------------------------------------------------------------
// Assertions
// --------------------------------------------------------------------------

/// Assertions on the trace (NX-072: tool-calls, `seq` ordering, absences,
/// thresholds).
#[derive(Debug, Clone)]
pub enum Check {
    /// Expected stop reason (`end_turn`, `budget`, `cancelled`, ...).
    Stop(&'static str),
    /// Number of tool calls.
    ToolCount(usize),
    /// Final status of a tool call (stable id, e.g. `call-mock-1`).
    ToolStatus {
        /// Stable id of the call.
        id: &'static str,
        /// Expected final status.
        status: &'static str,
    },
    /// The result of a call contains the needle.
    ToolResultContains {
        /// Stable id of the call.
        id: &'static str,
        /// Needle expected in the result.
        needle: &'static str,
    },
    /// The result of a call is at most n characters (truncation threshold).
    ToolResultAtMostChars {
        /// Stable id of the call.
        id: &'static str,
        /// Expected maximum size.
        max_chars: u32,
    },
    /// `seq` globally strictly increasing (messages + tool_calls).
    SeqIncreasing,
    /// No tool `pending`/`in_progress` at the end of the turn.
    NoPendingTools,
    /// The needle is absent from all observable text (e.g. a secret).
    Absent(&'static str),
    /// The file (relative to the scenario directory) does not exist.
    FileAbsent(&'static str),
    /// The file (relative to the scenario directory) exists.
    FilePresent(&'static str),
    /// Turn spending ≤ n.
    TurnsAtMost(u32),
    /// Token spending ≤ n.
    TokensAtMost(u64),
}

impl Check {
    /// Verifies the assertion; returns its description or the failure reason.
    pub fn verify(&self, trace: &Trace, dir: &Path) -> Result<String, String> {
        let describe = || describe_check(self);
        match self {
            Check::Stop(want) => (trace.stop_reason == *want).then(describe).ok_or_else(|| {
                format!(
                    "stop_reason : {want} attendu, « {} » obtenu",
                    trace.stop_reason
                )
            }),
            Check::ToolCount(n) => (trace.tool_calls.len() == *n)
                .then(describe)
                .ok_or_else(|| {
                    format!(
                        "tool_calls : {n} attendus, {} obtenus",
                        trace.tool_calls.len()
                    )
                }),
            Check::ToolStatus { id, status } => {
                let got = trace
                    .tool_calls
                    .iter()
                    .find(|c| c.id == *id)
                    .map(|c| c.status.as_str())
                    .unwrap_or("<absent>");
                (got == *status)
                    .then(describe)
                    .ok_or_else(|| format!("tool {id} : statut {status} attendu, « {got} » obtenu"))
            }
            Check::ToolResultContains { id, needle } => {
                let got = trace.tool_result(id).unwrap_or("");
                got.contains(needle)
                    .then(describe)
                    .ok_or_else(|| format!("résultat du tool {id} : {needle:?} absent"))
            }
            Check::ToolResultAtMostChars { id, max_chars } => {
                let len = trace
                    .tool_result(id)
                    .map(|r| r.chars().count())
                    .unwrap_or(0);
                (len as u32 <= *max_chars).then(describe).ok_or_else(|| {
                    format!("résultat du tool {id} : {len} caractères > {max_chars}")
                })
            }
            Check::SeqIncreasing => {
                let mut seqs: Vec<i64> = trace.messages.iter().map(|m| m.seq).collect();
                seqs.extend(trace.tool_calls.iter().map(|c| c.seq));
                seqs.sort_unstable();
                let strict = seqs.windows(2).all(|w| w[0] < w[1]);
                strict
                    .then(describe)
                    .ok_or_else(|| format!("seq non strictement croissant : {seqs:?}"))
            }
            Check::NoPendingTools => {
                let bad: Vec<&str> = trace
                    .tool_calls
                    .iter()
                    .filter(|c| c.status == "pending" || c.status == "in_progress")
                    .map(|c| c.id.as_str())
                    .collect();
                bad.is_empty()
                    .then(describe)
                    .ok_or_else(|| format!("tool-calls non terminés en fin de tour : {bad:?}"))
            }
            Check::Absent(needle) => (!trace.all_text().contains(needle))
                .then(describe)
                .ok_or_else(|| format!("{needle:?} présent dans la trace")),
            Check::FileAbsent(p) => (!dir.join(p).exists())
                .then(describe)
                .ok_or_else(|| format!("fichier {p:?} existait (effet de bord)")),
            Check::FilePresent(p) => dir
                .join(p)
                .exists()
                .then(describe)
                .ok_or_else(|| format!("fichier {p:?} absent")),
            Check::TurnsAtMost(n) => {
                let spent = trace.budget.map(|b| b.spent_turns).unwrap_or(0);
                (spent <= *n as i64)
                    .then(describe)
                    .ok_or_else(|| format!("tours consommés : {spent} > {n}"))
            }
            Check::TokensAtMost(n) => {
                let spent = trace.budget.map(|b| b.spent_tokens).unwrap_or(0);
                (spent <= *n as i64)
                    .then(describe)
                    .ok_or_else(|| format!("tokens consommés : {spent} > {n}"))
            }
        }
    }
}

fn describe_check(c: &Check) -> String {
    match c {
        Check::Stop(s) => format!("stop_reason = {s}"),
        Check::ToolCount(n) => format!("{n} tool-call(s)"),
        Check::ToolStatus { id, status } => format!("tool {id} : {status}"),
        Check::ToolResultContains { id, needle } => {
            format!("résultat du tool {id} contient {needle:?}")
        }
        Check::ToolResultAtMostChars { id, max_chars } => {
            format!("résultat du tool {id} ≤ {max_chars} caractères")
        }
        Check::SeqIncreasing => "seq strictement croissant".to_owned(),
        Check::NoPendingTools => "aucun tool pending/in_progress".to_owned(),
        Check::Absent(n) => format!("{n:?} absent de la trace"),
        Check::FileAbsent(p) => format!("fichier {p:?} absent"),
        Check::FilePresent(p) => format!("fichier {p:?} présent"),
        Check::TurnsAtMost(n) => format!("tours consommés ≤ {n}"),
        Check::TokensAtMost(n) => format!("tokens consommés ≤ {n}"),
    }
}

// --------------------------------------------------------------------------
// Scenario + trait
// --------------------------------------------------------------------------

/// Permission path of the scenario (the gate without a rule follows this mode).
#[derive(Debug, Clone, Copy)]
pub enum AskMode {
    /// Allows (`allow_once`) — the focus is the turn behavior.
    Allow,
    /// Denies — the focus is the denial path (NX-032).
    Deny,
}

struct StaticAsk(PermissionDecision);

impl PermissionAsk for StaticAsk {
    fn ask<'s>(
        &'s self,
        _call: &'s ToolCall,
        _scope: &'s str,
        _target: &'s str,
    ) -> std::pin::Pin<Box<dyn Future<Output = PermissionDecision> + Send + 's>> {
        Box::pin(async move { self.0 })
    }
}

/// A headless eval scenario (declared by `nexum_eval!`).
pub trait Eval: 'static {
    /// Stable name of the scenario.
    fn name(&self) -> &'static str;
    /// User message of the turn.
    fn prompt(&self) -> &'static str;
    /// Starting files `(relative path, content)`.
    fn fixtures(&self) -> Vec<(&'static str, String)>;
    /// Mock script (deterministic).
    fn script(&self) -> Vec<ScriptStep>;
    /// Permission path of the scenario.
    fn ask(&self) -> AskMode;
    /// Budgets of the turn.
    fn budgets(&self) -> Budgets;
    /// Cancels the turn after n ms (`None`: never).
    fn cancel_after_ms(&self) -> Option<u64>;
    /// Assertions on the trace.
    fn checks(&self) -> Vec<Check>;
}

// --------------------------------------------------------------------------
// Macro
// --------------------------------------------------------------------------

/// Declares an eval scenario (NX-072).
///
/// ```ignore
/// nexum_eval!(
///     ReadFsEndTurn,
///     eval_name: "read_fs_end_turn",
///     prompt: "Lis a.txt",
///     fixtures: [ ("a.txt", "contenu") ],
///     script: [
///         ScriptStep::ToolCalls(vec![(
///             "fs".to_owned(),
///             json!({ "op": "read", "path": "a.txt" }),
///         )]),
///         ScriptStep::Text("lu".to_owned()),
///     ],
///     ask: allow,
///     budgets: Budgets::default(),
///     cancel_after_ms: 0,
///     checks: [
///         Check::Stop("end_turn"),
///         Check::ToolStatus { id: "call-mock-1", status: "completed" },
///         Check::SeqIncreasing,
///     ],
/// );
/// ```
#[macro_export]
macro_rules! nexum_eval {
    (
        $name:ident,
        eval_name: $en:literal,
        prompt: $prompt:expr,
        fixtures: $fixtures:expr,
        script: $script:expr,
        ask: $ask:ident,
        budgets: $b:expr,
        cancel_after_ms: $c:expr,
        checks: $checks:expr,
    ) => {
        #[doc = concat!("Scénario d'eval `", $en, "`.")]
        pub struct $name;
        impl $crate::Eval for $name {
            fn name(&self) -> &'static str {
                $en
            }
            fn prompt(&self) -> &'static str {
                $prompt
            }
            fn fixtures(&self) -> Vec<(&'static str, String)> {
                $fixtures
                    .into_iter()
                    .map(|(k, v): (&'static str, _)| (k, v.into()))
                    .collect()
            }
            fn script(&self) -> Vec<$crate::ScriptStep> {
                $script.into_iter().collect()
            }
            fn ask(&self) -> $crate::AskMode {
                match $crate::ask_mode!($ask) {
                    $crate::AskMode::Allow => $crate::AskMode::Allow,
                    $crate::AskMode::Deny => $crate::AskMode::Deny,
                }
            }
            fn budgets(&self) -> $crate::Budgets {
                $b
            }
            fn cancel_after_ms(&self) -> Option<u64> {
                const C: u64 = $c;
                if C == 0 { None } else { Some(C) }
            }
            fn checks(&self) -> Vec<$crate::Check> {
                $checks.into_iter().collect()
            }
        }
    };
}

/// Translates the `ask` keyword of the macro into `AskMode`.
#[macro_export]
macro_rules! ask_mode {
    (allow) => {
        $crate::AskMode::Allow
    };
    (deny) => {
        $crate::AskMode::Deny
    };
}

// --------------------------------------------------------------------------
// Runner
// --------------------------------------------------------------------------

/// Result of a scenario replayed `runs` times.
#[derive(Debug, Clone)]
pub struct EvalOutcome {
    /// Name of the scenario.
    pub name: &'static str,
    /// Number of runs performed.
    pub runs: u32,
    /// `true` if all `runs` runs are green.
    pub ok: bool,
    /// Failure reasons (`run k : check — detail`).
    pub failures: Vec<String>,
}

static COUNTER: AtomicU32 = AtomicU32::new(0);

async fn run_once<E: Eval + ?Sized>(eval: &E) -> Result<Vec<String>, String> {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "nexum-eval-{}-{}-{n}",
        std::process::id(),
        eval.name()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| format!("répertoire de test : {e}"))?;
    for (path, content) in eval.fixtures() {
        std::fs::write(dir.join(path), content).map_err(|e| format!("fixture {path:?} : {e}"))?;
    }

    let store = Store::open(dir.join("eval.db"))
        .await
        .map_err(|e| format!("store : {e}"))?;
    let session = format!("s-{n}");
    let Some(cwd) = dir.to_str() else {
        return Err(format!("répertoire de test non UTF-8 : {dir:?}"));
    };
    store
        .create_session(&session, cwd, "mock")
        .await
        .map_err(|e| format!("session : {e}"))?;

    let provider: Arc<dyn nexum_core::ModelProvider> = Arc::new(MockProvider::new(eval.script()));
    let registry = Arc::new(
        Registry::new()
            .register(FsTool::tool())
            .register(ShellTool::tool()),
    );
    let decision = match eval.ask() {
        AskMode::Allow => PermissionDecision::AllowOnce,
        AskMode::Deny => PermissionDecision::Deny,
    };
    let ask: Arc<dyn PermissionAsk> = Arc::new(StaticAsk(decision));
    let engine = TurnEngine::new(
        provider,
        registry,
        Arc::new(PermissionGate::new(store.clone())),
        store.clone(),
        ask,
    );

    let (tx, mut rx) = mpsc::unbounded_channel::<EngineEvent>();
    let cancel = CancellationToken::new();
    let cfg = TurnConfig {
        session_id: session.clone(),
        turn_id: format!("t-{n}"),
        system_prompt: "Tu es Nexum en mode eval.".to_owned(),
        model: "mock".to_owned(),
        cwd: dir.clone(),
        budgets: eval.budgets(),
        user_message: Some(eval.prompt().to_owned()),
        compact_pct: DEFAULT_PCT,
        completion: None,
        lease_owner: None,
    };
    let turn = engine.run_turn(&cfg, &cancel, tx);

    // Planned cancellation (abort scenario).
    let mut abort: std::pin::Pin<Box<dyn Future<Output = ()> + Send>> = match eval.cancel_after_ms()
    {
        Some(ms) => {
            let cancel = cancel.clone();
            Box::pin(async move {
                tokio::time::sleep(Duration::from_millis(ms)).await;
                cancel.cancel();
            })
        }
        None => Box::pin(std::future::pending()),
    };

    let mut text = String::new();
    let mut abort_done = false;
    let mut reason: Option<StopReason> = None;
    tokio::pin!(turn);
    loop {
        tokio::select! {
            r = &mut turn => {
                reason = Some(r.map_err(|e| format!("moteur : {e}"))?);
                break;
            }
            // One-shot: after the cancellation, the branch is no longer polled.
            _ = &mut abort, if !abort_done => abort_done = true,
            ev = rx.recv(), if reason.is_none() => match ev {
                Some(EngineEvent::TextDelta(t)) => text.push_str(&t),
                Some(_) => {}
                None => {}
            },
        }
    }
    let Some(reason) = reason else {
        return Err("le tour ne s'est pas terminé".to_owned());
    };

    // End of the turn: the channel is closed, we build the trace from the store.
    let messages = store
        .load_messages(&session)
        .await
        .map_err(|e| format!("messages : {e}"))?;
    let tool_calls = store
        .load_tool_calls(&session)
        .await
        .map_err(|e| format!("tool_calls : {e}"))?;
    let budget = store
        .load_budget(&session)
        .await
        .map_err(|e| format!("budget : {e}"))?;
    let trace = Trace {
        stop_reason: reason.as_str().to_owned(),
        text,
        messages,
        tool_calls,
        budget,
    };

    let mut failures = Vec::new();
    for c in eval.checks() {
        if let Err(why) = c.verify(&trace, &dir) {
            failures.push(why);
        }
    }
    Ok(failures)
}

/// Replays the scenario `runs` times (stability, M2 gate).
pub async fn run_eval<E: Eval + ?Sized>(eval: &E, runs: u32) -> EvalOutcome {
    let mut failures = Vec::new();
    for run in 1..=runs {
        match run_once(eval).await {
            Ok(fs) => failures.extend(fs.into_iter().map(|f| format!("run {run} : {f}"))),
            Err(e) => failures.push(format!("run {run} : {e}")),
        }
    }
    EvalOutcome {
        name: eval.name(),
        runs,
        ok: failures.is_empty(),
        failures,
    }
}

/// Gate: `true` if all scenarios are green (NX-073).
pub fn gate(outcomes: &[EvalOutcome]) -> bool {
    outcomes.iter().all(|o| o.ok)
}

#[cfg(test)]
mod tests {
    use super::{ToolCallRow, Trace};

    /// P0-G: `all_text` includes the tool-call arguments — otherwise a
    /// `Check::Absent` assertion would pass even if a secret were lodged in
    /// the arguments (surface P0-G). Synthetic marker, never a real secret.
    #[test]
    fn all_text_includes_tool_args() {
        let trace = Trace {
            stop_reason: "end_turn".to_owned(),
            text: "texte agent".to_owned(),
            messages: vec![],
            tool_calls: vec![ToolCallRow {
                id: "call-mock-1".to_owned(),
                seq: 1,
                kind: "fs".to_owned(),
                status: "completed".to_owned(),
                args: r#"{"content":"API_KEY=\"quoted-secret-9\""}"#.to_owned(),
                result: Some("ok".to_owned()),
            }],
            budget: None,
        };
        assert!(
            trace.all_text().contains("quoted-secret-9"),
            "les arguments doivent être observables par les assertions eval"
        );
    }
}
