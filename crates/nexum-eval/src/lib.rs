//! nexum-eval — evals + assertions sur la trace (NX-072).
//!
//! Scénarios headless sur modèle mock (déterministe) : la macro
//! `nexum_eval!` déclare un scénario (fixtures, script, budgets,
//! annulation), le runner exécute le tour via le `TurnEngine`, construit la
//! `Trace` (événements moteur + store) et applique des assertions
//! composables (`Check`) : tool-calls, ordre `seq`, absences, seuils.
//!
//! La stabilité est vérifiée par répétition : `run_eval` rejoue le scénario
//! `runs` fois (gate M2 : 10 scénarios × 10 runs, 0 flakiness).

use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use nexum_core::{
    BudgetRow, EngineEvent, PermissionAsk, PermissionDecision, PermissionGate, Registry,
    StopReason, Store, StoredMessage, ToolCall, ToolCallRow, TurnConfig, TurnEngine,
};
pub use nexum_core::{Budgets, FsTool, MockProvider, ScriptStep, ShellTool};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

// --------------------------------------------------------------------------
// Trace
// --------------------------------------------------------------------------

/// Trace d'un tour headless : événements moteur + contenu du store.
#[derive(Debug, Clone)]
pub struct Trace {
    /// Session du tour.
    pub session_id: String,
    /// Raison d'arrêt (valeur de `stop_reason`).
    pub stop_reason: String,
    /// Texte agent reconstitué (deltas).
    pub text: String,
    /// Tokens d'entrée du dernier appel modèle.
    pub input_tokens: u64,
    /// Tokens de sortie du dernier appel modèle.
    pub output_tokens: u64,
    /// Messages stockés (ordre de lecture).
    pub messages: Vec<StoredMessage>,
    /// Appels d'outils stockés (statut final, résultat redacté + tronqué).
    pub tool_calls: Vec<ToolCallRow>,
    /// Budget de la session (plafonds + dépenses).
    pub budget: Option<BudgetRow>,
}

impl Trace {
    fn tool_result(&self, id: &str) -> Option<&str> {
        self.tool_calls
            .iter()
            .find(|c| c.id == id)
            .and_then(|c| c.result.as_deref())
    }

    /// Tout le texte observable : arguments d'outils (surface P0-G), résultats
    /// d'outils, texte agent, messages.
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

/// Assertions sur la trace (NX-072 : tool-calls, ordre `seq`, absences,
/// seuils).
#[derive(Debug, Clone)]
pub enum Check {
    /// Raison d'arrêt attendue (`end_turn`, `budget`, `cancelled`, ...).
    Stop(&'static str),
    /// Nombre d'appels d'outils.
    ToolCount(usize),
    /// Statut final d'un appel d'outils (id stable, ex. `call-mock-1`).
    ToolStatus {
        /// Id stable de l'appel.
        id: &'static str,
        /// Statut final attendu.
        status: &'static str,
    },
    /// Le résultat d'un appel contient l'aiguille.
    ToolResultContains {
        /// Id stable de l'appel.
        id: &'static str,
        /// Aiguille attendue dans le résultat.
        needle: &'static str,
    },
    /// Le résultat d'un appel fait au plus n caractères (seuil de tronquage).
    ToolResultAtMostChars {
        /// Id stable de l'appel.
        id: &'static str,
        /// Taille maximale attendue.
        max_chars: u32,
    },
    /// `seq` globalement strictement croissant (messages + tool_calls).
    SeqIncreasing,
    /// Aucun tool `pending`/`in_progress` en fin de tour.
    NoPendingTools,
    /// L'aiguille est absente de tout texte observable (ex. secret).
    Absent(&'static str),
    /// Le fichier (relatif au répertoire du scénario) n'existe pas.
    FileAbsent(&'static str),
    /// Le fichier (relatif au répertoire du scénario) existe.
    FilePresent(&'static str),
    /// Dépense de tours ≤ n.
    TurnsAtMost(u32),
    /// Dépense de tokens ≤ n.
    TokensAtMost(u64),
}

impl Check {
    /// Vérifie l'assertion ; renvoie sa description ou la raison de l'échec.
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
// Scénario + trait
// --------------------------------------------------------------------------

/// Voie de permission du scénario (le gate sans règle suit ce mode).
#[derive(Debug, Clone, Copy)]
pub enum AskMode {
    /// Autorise (`allow_once`) — le focus est le comportement du tour.
    Allow,
    /// Refuse — le focus est la voie de refus (NX-032).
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

/// Un scénario d'eval headless (déclaré par `nexum_eval!`).
pub trait Eval: 'static {
    /// Nom stable du scénario.
    fn name(&self) -> &'static str;
    /// Message utilisateur du tour.
    fn prompt(&self) -> &'static str;
    /// Fichiers de départ `(chemin relatif, contenu)`.
    fn fixtures(&self) -> Vec<(&'static str, String)>;
    /// Script mock (déterministe).
    fn script(&self) -> Vec<ScriptStep>;
    /// Voie de permission du scénario.
    fn ask(&self) -> AskMode;
    /// Budgets du tour.
    fn budgets(&self) -> Budgets;
    /// Annule le tour après n ms (`None` : jamais).
    fn cancel_after_ms(&self) -> Option<u64>;
    /// Assertions sur la trace.
    fn checks(&self) -> Vec<Check>;
}

// --------------------------------------------------------------------------
// Macro
// --------------------------------------------------------------------------

/// Déclare un scénario d'eval (NX-072).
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

/// Traduit le mot-clé `ask` de la macro en `AskMode`.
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

/// Résultat d'un scénario rejoué `runs` fois.
#[derive(Debug, Clone)]
pub struct EvalOutcome {
    /// Nom du scénario.
    pub name: &'static str,
    /// Nombre de runs effectués.
    pub runs: u32,
    /// `true` si les `runs` runs sont tous verts.
    pub ok: bool,
    /// Raisons d'échec (`run k : check — détail`).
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
        compact_pct: 0.85,
        completion: None,
        lease_owner: None,
    };
    let turn = engine.run_turn(&cfg, &cancel, tx);

    // Annulation planifiée (scénario d'abort).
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
    let mut input_tokens = 0u64;
    let mut output_tokens = 0u64;
    let mut abort_done = false;
    let mut reason: Option<StopReason> = None;
    tokio::pin!(turn);
    loop {
        tokio::select! {
            r = &mut turn => {
                reason = Some(r.map_err(|e| format!("moteur : {e}"))?);
                break;
            }
            // One-shot : après l'annulation, la branche n'est plus pollee.
            _ = &mut abort, if !abort_done => abort_done = true,
            ev = rx.recv(), if reason.is_none() => match ev {
                Some(EngineEvent::TextDelta(t)) => text.push_str(&t),
                Some(EngineEvent::Usage { input_tokens: i, output_tokens: o }) => {
                    input_tokens = i;
                    output_tokens = o;
                }
                Some(_) => {}
                None => {}
            },
        }
    }
    let Some(reason) = reason else {
        return Err("le tour ne s'est pas terminé".to_owned());
    };

    // Fin du fil : le channel est fermé, on dresse la trace depuis le store.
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
        session_id: session,
        stop_reason: reason.as_str().to_owned(),
        text,
        input_tokens,
        output_tokens,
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

/// Rejoue le scénario `runs` fois (stabilité, gate M2).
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

/// Gate : `true` si tous les scénarios sont verts (NX-073).
pub fn gate(outcomes: &[EvalOutcome]) -> bool {
    outcomes.iter().all(|o| o.ok)
}

#[cfg(test)]
mod tests {
    use super::{ToolCallRow, Trace};

    /// P0-G : `all_text` inclut les arguments des tool-calls — sans quoi une
    /// assertion `Check::Absent` passerait même si un secret se logeait dans
    /// les arguments (surface P0-G). Marqueur synthétique, jamais de vrai
    /// secret.
    #[test]
    fn all_text_includes_tool_args() {
        let trace = Trace {
            session_id: "s".to_owned(),
            stop_reason: "end_turn".to_owned(),
            text: "texte agent".to_owned(),
            input_tokens: 1,
            output_tokens: 1,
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
