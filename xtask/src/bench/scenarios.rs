//! Scénarios de bench (mission Performance V1) — déterministes, sans réseau.
//!
//! Chaque scénario est mesuré via [`measure::measure`] : la préparation
//! (store neuf, fixtures, pré-remplissage, spawn de chauffe) est **hors
//! chrono** ; seule l'opération cible est mesurée. Les scénarios in-process
//! lient les crates du workspace directement (xtask release ≈ `nexum`
//! release, `lto = "thin"` au niveau workspace) ; les scénarios `process`
//! spawnent le binaire réel `nexum`.
//!
//! Le provider mock est sans latence : ces mesures sont des coûts
//! **harness-only** (le modèle réel et le réseau ne sont pas mesurés ici —
//! limitation documentée dans docs/performance/PERFORMANCE_BASELINE.md).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use nexum_core::{
    Budgets, EngineEvent, FsTool, MockProvider, ModelInfo, PermissionAsk, PermissionDecision,
    PermissionGate, Registry, ScriptStep, ShellTool, StopReason, Store, TurnConfig, TurnEngine,
    context_block,
};
use nexum_store::redact;
use nexum_swarm::Swarm;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::bench::gate::BenchClass;
use crate::bench::measure::{self, Measurement};

/// Contexte partagé par les scénarios.
pub struct BenchCtx {
    /// Base temporaire (fichiers de store, cwd, scripts mock).
    pub tmp: PathBuf,
    /// Binaire `nexum` préconstruit (scénarios `process`) ; `None` si absent.
    pub nexum_bin: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy)]
pub struct ScenarioDef {
    pub name: &'static str,
    pub class: BenchClass,
    /// Inclus dans le mode `--smoke` (scénarios déterministes, sans spawn).
    pub smoke: bool,
    pub description: &'static str,
}

/// Registre des scénarios. L'ordre est l'ordre d'exécution.
pub const SCENARIOS: &[ScenarioDef] = &[
    ScenarioDef {
        name: "store_ops",
        class: BenchClass::InProcess,
        smoke: true,
        description: "14 round-trips store par session ×2 (session, seq, message, budget, charge)",
    },
    ScenarioDef {
        name: "next_seq",
        class: BenchClass::InProcess,
        smoke: true,
        description: "200 allocations de seq (3× MAX + upsert) — ms par lot de 200",
    },
    ScenarioDef {
        name: "session_init",
        class: BenchClass::InProcess,
        smoke: true,
        description: "création de session + début/fin de tour (3 round-trips store)",
    },
    ScenarioDef {
        name: "turn_simple",
        class: BenchClass::InProcess,
        smoke: true,
        description: "tour complet, provider mock, sans outil",
    },
    ScenarioDef {
        name: "turn_tools1",
        class: BenchClass::InProcess,
        smoke: true,
        description: "tour avec 1 lecture fs (référence de parallélisme)",
    },
    ScenarioDef {
        name: "turn_tools4",
        class: BenchClass::InProcess,
        smoke: true,
        description: "tour avec 4 lectures fs parallélisées (READ_PARALLELISM)",
    },
    ScenarioDef {
        name: "turn_shell",
        class: BenchClass::Pty,
        smoke: false,
        description: "tour avec 1 appel shell (coût PTY/ConPTY dominant)",
    },
    ScenarioDef {
        name: "history_1k",
        class: BenchClass::InProcess,
        smoke: true,
        description: "tour avec 1 000 messages d'historique pré-remplis (fenêtre 1M)",
    },
    ScenarioDef {
        name: "history_10k",
        class: BenchClass::InProcess,
        smoke: false,
        description: "tour avec 10 000 messages d'historique pré-remplis (fenêtre 1M)",
    },
    ScenarioDef {
        name: "compaction",
        class: BenchClass::InProcess,
        smoke: true,
        description: "tour déclenchant la compaction auto (fenêtre 10k, 400 messages → seuil auto)",
    },
    ScenarioDef {
        name: "long_turn",
        class: BenchClass::InProcess,
        smoke: true,
        description: "tour long : 12 itérations d'appels d'outils puis réponse finale",
    },
    ScenarioDef {
        name: "repo_map",
        class: BenchClass::InProcess,
        smoke: true,
        description: "context_block sur repo synthétique (200 fichiers .rs, 16 k symboles)",
    },
    ScenarioDef {
        name: "redact_100kb",
        class: BenchClass::InProcess,
        smoke: true,
        description: "redaction (8 regex) de 100 Ko de texte sain",
    },
    ScenarioDef {
        name: "redact_1mb",
        class: BenchClass::InProcess,
        smoke: false,
        description: "redaction (8 regex) de 1 Mo de texte sain",
    },
    ScenarioDef {
        name: "acp_turn",
        class: BenchClass::InProcess,
        smoke: true,
        description: "échange ACP complet en mémoire (initialize → session/new → session/prompt)",
    },
    ScenarioDef {
        name: "concurrency_1",
        class: BenchClass::InProcess,
        smoke: false,
        description: "1 tour mock (référence pour la dégradation multi-sessions)",
    },
    ScenarioDef {
        name: "concurrency_4",
        class: BenchClass::InProcess,
        smoke: false,
        description: "4 tours parallèles sur un même store (dégradation vs concurrency_1)",
    },
    ScenarioDef {
        name: "swarm_board",
        class: BenchClass::InProcess,
        smoke: false,
        description: "board swarm : 8 membres × posts_for sur 100 posts (couche données)",
    },
    ScenarioDef {
        name: "recovery",
        class: BenchClass::InProcess,
        smoke: false,
        description: "reprise après interruption : recover_orphans sur 1 tour + 1 outil ouverts",
    },
    ScenarioDef {
        name: "cli_cold",
        class: BenchClass::Process,
        smoke: false,
        description: "démarrage à froid : spawn `nexum run` + création store + reprise orphelins",
    },
    ScenarioDef {
        name: "cli_warm",
        class: BenchClass::Process,
        smoke: false,
        description: "démarrage à chaud : spawn `nexum run` sur store déjà initialisé",
    },
];

/// Mesure le scénario `name` : `warmup` itérations jetées + `iters` mesurées.
pub async fn measure_scenario(
    ctx: &BenchCtx,
    name: &str,
    warmup: u32,
    iters: u32,
) -> Result<Measurement, String> {
    match name {
        "store_ops" => {
            measure::measure(
                warmup,
                iters,
                |i| prepare_fresh_store(ctx, "store_ops", i),
                |_i, store| run_store_ops(store),
            )
            .await
        }
        "next_seq" => {
            measure::measure(
                warmup,
                iters,
                |i| prepare_store_session(ctx, "next_seq", i),
                |_i, (store, sid)| run_next_seq(store, sid),
            )
            .await
        }
        "session_init" => {
            measure::measure(
                warmup,
                iters,
                |i| prepare_fresh_store(ctx, "session_init", i),
                |_i, store| run_session_init(store),
            )
            .await
        }
        "turn_simple" => {
            let spec = TurnSpec {
                name: "turn_simple",
                window: 128_000,
                prefill: 0,
                files: &[],
                script: simple_script(),
                require_compaction: false,
            };
            measure_turn(ctx, &spec, warmup, iters).await
        }
        "turn_tools1" => {
            let spec = TurnSpec {
                name: "turn_tools1",
                window: 128_000,
                prefill: 0,
                files: &["a.txt"],
                script: tools_script(1),
                require_compaction: false,
            };
            measure_turn(ctx, &spec, warmup, iters).await
        }
        "turn_tools4" => {
            let spec = TurnSpec {
                name: "turn_tools4",
                window: 128_000,
                prefill: 0,
                files: &["a.txt", "b.txt", "c.txt", "d.txt"],
                script: tools_script(4),
                require_compaction: false,
            };
            measure_turn(ctx, &spec, warmup, iters).await
        }
        "turn_shell" => {
            let spec = TurnSpec {
                name: "turn_shell",
                window: 128_000,
                prefill: 0,
                files: &[],
                script: shell_script(),
                require_compaction: false,
            };
            measure_turn(ctx, &spec, warmup, iters).await
        }
        "history_1k" => {
            let spec = TurnSpec {
                name: "history_1k",
                window: 1_000_000,
                prefill: 1_000,
                files: &[],
                script: simple_script(),
                require_compaction: false,
            };
            measure_turn(ctx, &spec, warmup, iters).await
        }
        "history_10k" => {
            let spec = TurnSpec {
                name: "history_10k",
                window: 1_000_000,
                prefill: 10_000,
                files: &[],
                script: simple_script(),
                require_compaction: false,
            };
            measure_turn(ctx, &spec, warmup, iters).await
        }
        "compaction" => {
            // Fenêtre 10 000 → auto = 8 500 tokens (nexum-compact, source
            // unique). Le texte projeté d'un message assistant pré-rempli
            // fait 88 chars ≈ 22 tokens : 400 × 22 = 8 800 tokens estimés —
            // au-dessus du seuil auto, sous le seuil hard (10 000).
            let spec = TurnSpec {
                name: "compaction",
                window: 10_000,
                prefill: 400,
                files: &[],
                script: compaction_script(),
                require_compaction: true,
            };
            measure_turn(ctx, &spec, warmup, iters).await
        }
        "long_turn" => {
            let spec = TurnSpec {
                name: "long_turn",
                window: 128_000,
                prefill: 0,
                files: &["a.txt"],
                script: long_script(),
                require_compaction: false,
            };
            measure_turn(ctx, &spec, warmup, iters).await
        }
        "repo_map" => {
            let dir = fresh_dir(ctx, "repo_map_fixture", 0);
            write_repo_fixture(&dir)?;
            measure::measure(
                warmup,
                iters,
                |i| prepare_fresh_store(ctx, "repo_map", i),
                |_i, store| {
                    let dir = dir.clone();
                    async move {
                        match context_block(&store, &dir).await {
                            Some(block) if !block.is_empty() => Ok(()),
                            _ => Err("repo_map : context_block vide".to_owned()),
                        }
                    }
                },
            )
            .await
        }
        "redact_100kb" | "redact_1mb" => {
            let size = if name == "redact_100kb" {
                100_000
            } else {
                1_000_000
            };
            let text = plain_text(size);
            measure::measure(
                warmup,
                iters,
                |_i| async { Ok::<(), String>(()) },
                |_i, ()| {
                    let text = &text;
                    async move {
                        let out = redact(text);
                        if out.len() != text.len() {
                            return Err(format!("{name} : redaction a modifié un texte sain"));
                        }
                        Ok(())
                    }
                },
            )
            .await
        }
        "acp_turn" => {
            measure::measure(warmup, iters, |i| prepare_acp(ctx, i), |_i, fx| run_acp(fx)).await
        }
        "concurrency_1" | "concurrency_4" => {
            let n = if name == "concurrency_1" { 1 } else { 4 };
            let scenario = if n == 1 {
                "concurrency_1"
            } else {
                "concurrency_4"
            };
            measure::measure(
                warmup,
                iters,
                |i| prepare_concurrent(ctx, scenario, n, i),
                |_i, runs| run_concurrent(runs),
            )
            .await
        }
        "swarm_board" => {
            measure::measure(
                warmup,
                iters,
                |i| prepare_swarm(ctx, i),
                |_i, (swarm, sid)| run_swarm(swarm, sid),
            )
            .await
        }
        "recovery" => {
            measure::measure(
                warmup,
                iters,
                |i| prepare_recovery(ctx, i),
                |_i, store| run_recovery(store),
            )
            .await
        }
        "cli_cold" => {
            measure::measure(
                warmup,
                iters,
                |i| prepare_cli(ctx, "cli_cold", false, i),
                |_i, fx| run_cli(fx),
            )
            .await
        }
        "cli_warm" => {
            measure::measure(
                warmup,
                iters,
                |i| prepare_cli(ctx, "cli_warm", true, i),
                |_i, fx| run_cli(fx),
            )
            .await
        }
        other => Err(format!("scénario inconnu : {other}")),
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

struct AllowAllAsk;

impl PermissionAsk for AllowAllAsk {
    fn ask<'s>(
        &'s self,
        _call: &'s nexum_core::ToolCall,
        _scope: &'s str,
        _target: &'s str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = PermissionDecision> + Send + 's>> {
        Box::pin(async move { PermissionDecision::AllowOnce })
    }
}

fn tmp_path(ctx: &BenchCtx, scenario: &str, iter: usize, ext: &str) -> PathBuf {
    ctx.tmp
        .join(format!("{scenario}-{iter}-{}{ext}", std::process::id()))
}

fn fresh_dir(ctx: &BenchCtx, scenario: &str, iter: usize) -> PathBuf {
    let dir = tmp_path(ctx, scenario, iter, ".dir");
    std::fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("create_dir_all {dir:?} : {e}"));
    dir
}

async fn fresh_store(ctx: &BenchCtx, scenario: &str, iter: usize) -> Result<Store, String> {
    let path = tmp_path(ctx, scenario, iter, ".db");
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    Store::open(&path).await.map_err(|e| e.to_string())
}

async fn prepare_fresh_store(ctx: &BenchCtx, scenario: &str, iter: usize) -> Result<Store, String> {
    fresh_store(ctx, scenario, iter).await
}

/// Texte déterministe de longueur `n` (motifs ASCII, aucun secret).
fn plain_text(n: usize) -> String {
    let unit = "lorem ipsum dolor sit amet consectetur 0123456789 ";
    let mut s = String::with_capacity(n);
    while s.len() < n {
        s.push_str(unit);
    }
    s.truncate(n);
    s
}

fn simple_script() -> Vec<ScriptStep> {
    vec![ScriptStep::Text("pong".to_owned())]
}

fn tools_script(n: usize) -> Vec<ScriptStep> {
    let names = ["a.txt", "b.txt", "c.txt", "d.txt"];
    let calls = (0..n)
        .map(|i| {
            (
                "fs".to_owned(),
                json!({ "op": "read", "path": names[i % names.len()] }),
            )
        })
        .collect();
    vec![
        ScriptStep::ToolCalls(calls),
        ScriptStep::Text("fin".to_owned()),
    ]
}

fn shell_script() -> Vec<ScriptStep> {
    vec![
        ScriptStep::ToolCalls(vec![(
            "shell".to_owned(),
            json!({ "command": "echo bench" }),
        )]),
        ScriptStep::Text("fin".to_owned()),
    ]
}

/// Compaction : étape 1 = résumé (consommée par le call de compaction),
/// étape 2 = réponse finale du tour.
fn compaction_script() -> Vec<ScriptStep> {
    vec![
        ScriptStep::Text("résumé de la session".to_owned()),
        ScriptStep::Text("fin".to_owned()),
    ]
}

/// Tour long : 12 itérations d'appel d'outil (1 lecture fs) + réponse finale.
fn long_script() -> Vec<ScriptStep> {
    let mut steps: Vec<ScriptStep> = (0..12)
        .map(|_| {
            ScriptStep::ToolCalls(vec![(
                "fs".to_owned(),
                json!({ "op": "read", "path": "a.txt" }),
            )])
        })
        .collect();
    steps.push(ScriptStep::Text("fin".to_owned()));
    steps
}

fn mock_info(window: u32) -> ModelInfo {
    ModelInfo {
        name: "mock".to_owned(),
        context_window: window,
        max_output_tokens: 8_192,
    }
}

fn engine(store: &Store, script: Vec<ScriptStep>, window: u32, seed: u64) -> TurnEngine {
    let provider = MockProvider::with_call_id_seed(script, seed).with_info(mock_info(window));
    let registry = Arc::new(
        Registry::new()
            .register(FsTool::tool())
            .register(ShellTool::tool()),
    );
    TurnEngine::new(
        Arc::new(provider),
        registry,
        Arc::new(PermissionGate::new(store.clone())),
        store.clone(),
        Arc::new(AllowAllAsk),
    )
}

fn turn_cfg(session_id: &str, turn_id: &str, cwd: &Path) -> TurnConfig {
    TurnConfig {
        session_id: session_id.to_owned(),
        turn_id: turn_id.to_owned(),
        system_prompt: "bench".to_owned(),
        model: "mock".to_owned(),
        cwd: cwd.to_path_buf(),
        budgets: Budgets::default(),
        user_message: Some("tour bench".to_owned()),
        compact_pct: 0.85,
        completion: None,
        lease_owner: None,
    }
}

/// Exécute un tour et draine les événements émis (collectés en mémoire, sans
/// coût notable) pour vérifier les invariants du scénario.
async fn run_engine_turn(
    engine: &TurnEngine,
    cfg: &TurnConfig,
) -> Result<(StopReason, Vec<EngineEvent>), String> {
    let cancel = CancellationToken::new();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let reason = engine
        .run_turn(cfg, &cancel, tx)
        .await
        .map_err(|e| format!("run_turn {} : {e}", cfg.session_id))?;
    let mut events = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        events.push(ev);
    }
    Ok((reason, events))
}

// ---------------------------------------------------------------------------
// Scénarios store
// ---------------------------------------------------------------------------

/// Round-trips store de base : la brique de sérialisation n°1 (1 connexion,
/// 1 mutex, `spawn_blocking` par opération).
async fn run_store_ops(store: Store) -> Result<(), String> {
    for i in 0..2u64 {
        let sid = format!("bench-store-{i}");
        store
            .create_session(&sid, "cwd", "mock")
            .await
            .map_err(|e| e.to_string())?;
        let tid = format!("{sid}-t1");
        store
            .begin_turn(&tid, &sid)
            .await
            .map_err(|e| e.to_string())?;
        let seq = store.next_seq(&sid).await.map_err(|e| e.to_string())?;
        store
            .append_message(
                &format!("{sid}-m-{seq}"),
                &sid,
                &tid,
                seq,
                "user",
                &plain_text(1_200),
                None,
            )
            .await
            .map_err(|e| e.to_string())?;
        store
            .bump_budget(&sid, 1, 12)
            .await
            .map_err(|e| e.to_string())?;
        let _ = store.load_messages(&sid).await.map_err(|e| e.to_string())?;
        store
            .end_turn(&tid, "end_turn")
            .await
            .map_err(|e| e.to_string())?;
        let _ = store.next_seq(&sid).await.map_err(|e| e.to_string())?;
        let _ = store.next_seq(&sid).await.map_err(|e| e.to_string())?;
    }
    Ok(())
}

async fn prepare_store_session(
    ctx: &BenchCtx,
    scenario: &str,
    iter: usize,
) -> Result<(Store, String), String> {
    let store = fresh_store(ctx, scenario, iter).await?;
    let sid = format!("bench-seq-{iter}");
    store
        .create_session(&sid, "cwd", "mock")
        .await
        .map_err(|e| e.to_string())?;
    Ok((store, sid))
}

/// Coût unitaire de `next_seq` (3× `MAX(seq)` + upsert) — lot de 200 ops.
async fn run_next_seq(store: Store, sid: String) -> Result<(), String> {
    let mut acc = 0i64;
    for _ in 0..200 {
        acc += store.next_seq(&sid).await.map_err(|e| e.to_string())?;
    }
    // `acc` évite l'élimination de la boucle. `next_seq` démarre à 1
    // (COALESCE(0) + 1) et croît de 1 : 200 allocations = somme 1..=200.
    if acc != 20_100 {
        return Err(format!("next_seq incohérent : {acc}"));
    }
    Ok(())
}

/// Création de session + bornes de tour (3 round-trips), store déjà ouvert.
async fn run_session_init(store: Store) -> Result<(), String> {
    store
        .create_session("bench-init", "cwd", "mock")
        .await
        .map_err(|e| e.to_string())?;
    store
        .begin_turn("bench-init-t1", "bench-init")
        .await
        .map_err(|e| e.to_string())?;
    store
        .end_turn("bench-init-t1", "end_turn")
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Scénarios « tour »
// ---------------------------------------------------------------------------

struct TurnSpec {
    name: &'static str,
    window: u32,
    /// Nombre de messages assistant pré-remplis (hors chrono).
    prefill: usize,
    files: &'static [&'static str],
    script: Vec<ScriptStep>,
    require_compaction: bool,
}

struct TurnFixture {
    engine: TurnEngine,
    cfg: TurnConfig,
    require_compaction: bool,
}

async fn measure_turn(
    ctx: &BenchCtx,
    spec: &TurnSpec,
    warmup: u32,
    iters: u32,
) -> Result<Measurement, String> {
    measure::measure(
        warmup,
        iters,
        |i| prepare_turn(ctx, spec, i),
        |_i, fixture| run_turn_fixture(fixture),
    )
    .await
}

async fn prepare_turn(ctx: &BenchCtx, spec: &TurnSpec, iter: usize) -> Result<TurnFixture, String> {
    let cwd = fresh_dir(ctx, spec.name, iter);
    for f in spec.files {
        std::fs::write(cwd.join(f), "contenu").map_err(|e| e.to_string())?;
    }
    let store = fresh_store(ctx, spec.name, iter).await?;
    let sid = format!("bench-{}-{iter}", spec.name);
    store
        .create_session(&sid, cwd.to_str().unwrap_or("."), "mock")
        .await
        .map_err(|e| e.to_string())?;

    // Pré-remplissage hors chrono : un tour « t0 » et `prefill` messages
    // assistant encodés en JSON auto-descriptif (format du moteur).
    if spec.prefill > 0 {
        let t0 = format!("{sid}-t0");
        store
            .begin_turn(&t0, &sid)
            .await
            .map_err(|e| e.to_string())?;
        let body = plain_text(88);
        for _ in 0..spec.prefill {
            let seq = store.next_seq(&sid).await.map_err(|e| e.to_string())?;
            let content = json!({ "text": body, "calls": [] }).to_string();
            store
                .append_message(
                    &format!("{sid}-m-{seq}"),
                    &sid,
                    &t0,
                    seq,
                    "assistant",
                    &content,
                    Some("mock"),
                )
                .await
                .map_err(|e| e.to_string())?;
        }
        store
            .end_turn(&t0, "end_turn")
            .await
            .map_err(|e| e.to_string())?;
    }

    let engine = engine(&store, spec.script.clone(), spec.window, 0xB0 + iter as u64);
    let cfg = turn_cfg(&sid, &format!("{sid}-t1"), &cwd);
    Ok(TurnFixture {
        engine,
        cfg,
        require_compaction: spec.require_compaction,
    })
}

async fn run_turn_fixture(fixture: TurnFixture) -> Result<(), String> {
    let session = fixture.cfg.session_id.clone();
    let (reason, events) = run_engine_turn(&fixture.engine, &fixture.cfg).await?;
    if reason != StopReason::EndTurn {
        return Err(format!("{session} : fin de tour inattendue : {reason:?}"));
    }
    if fixture.require_compaction
        && !events
            .iter()
            .any(|e| matches!(e, EngineEvent::Compacted { .. }))
    {
        return Err(format!(
            "{session} : aucune compaction appliquée (seuil non franchi ?)"
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Autres scénarios in-process
// ---------------------------------------------------------------------------

/// `context_block` sur un dépôt synthétique (200 fichiers × 80 symboles).
/// Le dépôt est écrit une fois hors chrono par [`write_repo_fixture`].
fn write_repo_fixture(dir: &Path) -> Result<(), String> {
    for f in 0..200u32 {
        let mut s = String::with_capacity(16_000);
        for l in 0..80u32 {
            s.push_str(&format!("pub fn f_{f}_{l}(x: u32) -> u32 {{ x + {l} }}\n"));
        }
        std::fs::write(dir.join(format!("mod_{f:03}.rs")), s).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn acp_assert_result(resp: &Value, method: &str) -> Result<(), String> {
    if resp.get("result").is_none() {
        return Err(format!("{method} : réponse sans result"));
    }
    Ok(())
}

async fn prepare_acp(ctx: &BenchCtx, iter: usize) -> Result<AcpFixture, String> {
    use agent_client_protocol::Lines;
    use futures::SinkExt;
    use futures::channel::mpsc as fmpsc;

    let cwd = fresh_dir(ctx, "acp_turn", iter);
    let store = fresh_store(ctx, "acp_turn", iter).await?;
    let agent =
        nexum_acp::NexumAgent::new(store, Arc::new(MockProvider::new(simple_script())), "mock");
    let (in_tx, in_rx) = fmpsc::unbounded::<std::io::Result<String>>();
    let (out_tx, out_rx) = fmpsc::unbounded::<String>();
    let lines = Lines::new(out_tx.sink_map_err(std::io::Error::other), in_rx);
    let task = tokio::spawn(async move {
        let _ = agent.serve(lines).await;
    });
    Ok(AcpFixture {
        in_tx,
        out_rx,
        task,
        cwd,
    })
}

struct AcpFixture {
    in_tx: futures::channel::mpsc::UnboundedSender<std::io::Result<String>>,
    out_rx: futures::channel::mpsc::UnboundedReceiver<String>,
    task: tokio::task::JoinHandle<()>,
    cwd: PathBuf,
}

fn acp_send(
    tx: &futures::channel::mpsc::UnboundedSender<std::io::Result<String>>,
    msg: &Value,
) -> Result<(), String> {
    tx.unbounded_send(Ok(msg.to_string()))
        .map_err(|e| format!("agent ACP fermé : {e}"))
}

async fn acp_recv(
    rx: &mut futures::channel::mpsc::UnboundedReceiver<String>,
    id: i64,
) -> Result<Value, String> {
    use futures::StreamExt;
    loop {
        let line = tokio::time::timeout(std::time::Duration::from_secs(30), rx.next())
            .await
            .map_err(|_| "timeout ACP".to_owned())?
            .ok_or_else(|| "fil ACP fermé".to_owned())?;
        let v: Value = serde_json::from_str(&line).map_err(|e| e.to_string())?;
        if v.get("id").and_then(Value::as_i64) == Some(id) {
            return Ok(v);
        }
    }
}

/// Tour ACP complet en mémoire (même transport `Lines` que le TCK) :
/// initialize → session/new → session/prompt → réponse finale.
async fn run_acp(mut fx: AcpFixture) -> Result<(), String> {
    acp_send(
        &fx.in_tx,
        &json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": { "protocolVersion": 1, "clientCapabilities": {} }
        }),
    )?;
    let init = acp_recv(&mut fx.out_rx, 1).await?;
    acp_assert_result(&init, "initialize")?;

    acp_send(
        &fx.in_tx,
        &json!({
            "jsonrpc": "2.0", "id": 2, "method": "session/new",
            "params": { "cwd": fx.cwd.display().to_string(), "mcpServers": [] }
        }),
    )?;
    let new_resp = acp_recv(&mut fx.out_rx, 2).await?;
    acp_assert_result(&new_resp, "session/new")?;
    let sid = new_resp["result"]["sessionId"]
        .as_str()
        .ok_or("session/new : sessionId absent")?
        .to_owned();

    acp_send(
        &fx.in_tx,
        &json!({
            "jsonrpc": "2.0", "id": 3, "method": "session/prompt",
            "params": { "sessionId": sid, "prompt": [{ "type": "text", "text": "bonjour" }] }
        }),
    )?;
    let final_resp = acp_recv(&mut fx.out_rx, 3).await?;
    acp_assert_result(&final_resp, "session/prompt")?;

    fx.task.abort();
    let _ = fx.task.await;
    Ok(())
}

async fn prepare_concurrent(
    ctx: &BenchCtx,
    scenario: &str,
    n: usize,
    iter: usize,
) -> Result<Vec<(TurnEngine, TurnConfig)>, String> {
    let cwd = fresh_dir(ctx, scenario, iter);
    let store = fresh_store(ctx, scenario, iter).await?;
    let mut runs = Vec::with_capacity(n);
    for i in 0..n {
        let sid = format!("bench-{scenario}-{iter}-{i}");
        store
            .create_session(&sid, cwd.to_str().unwrap_or("."), "mock")
            .await
            .map_err(|e| e.to_string())?;
        let engine = engine(&store, simple_script(), 128_000, 0xC0 + i as u64);
        let cfg = turn_cfg(&sid, &format!("{sid}-t1"), &cwd);
        runs.push((engine, cfg));
    }
    Ok(runs)
}

async fn run_concurrent(runs: Vec<(TurnEngine, TurnConfig)>) -> Result<(), String> {
    let mut handles = Vec::with_capacity(runs.len());
    for (engine, cfg) in runs {
        handles.push(tokio::spawn(async move {
            let (reason, _events) = run_engine_turn(&engine, &cfg).await?;
            if reason != StopReason::EndTurn {
                return Err(format!("concurrency : fin inattendue {reason:?}"));
            }
            Ok::<(), String>(())
        }));
    }
    for h in handles {
        h.await.map_err(|e| e.to_string())??;
    }
    Ok(())
}

/// Fixture « orchestration » : le board swarm (couche données de
/// l'orchestration multi-agents — aucun exécuteur n'est branché en prod).
async fn prepare_swarm(ctx: &BenchCtx, iter: usize) -> Result<(Swarm, String), String> {
    let store = Arc::new(fresh_store(ctx, "swarm_board", iter).await?);
    let sid = format!("bench-swarm-{iter}");
    store
        .create_session(&sid, "cwd", "mock")
        .await
        .map_err(|e| e.to_string())?;
    let swarm = Swarm::new(store);
    for m in 0..8 {
        swarm
            .create_member(
                &sid,
                &format!("m{m}"),
                &format!("member-{m}"),
                "worker",
                None,
            )
            .await
            .map_err(|e| e.to_string())?;
    }
    for p in 0..100 {
        swarm
            .post(
                &sid,
                &format!("m{}", p % 8),
                "@all",
                "note",
                "bench board post",
            )
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok((swarm, sid))
}

async fn run_swarm(swarm: Swarm, sid: String) -> Result<(), String> {
    let mut total = 0usize;
    for m in 0..8 {
        let rows = swarm
            .posts_for(&sid, &format!("@m{m}"), 0)
            .await
            .map_err(|e| e.to_string())?;
        total += rows.len();
    }
    // 8 membres × 100 posts « @all » = 800 lignes lues.
    if total != 800 {
        return Err(format!("swarm_board : board inattendu ({total} lignes)"));
    }
    Ok(())
}

/// Fixture « interruption » : un tour ouvert + un tool-call `in_progress`,
/// sans lease (processus mort) — état typique d'un crash.
async fn prepare_recovery(ctx: &BenchCtx, iter: usize) -> Result<Store, String> {
    let store = fresh_store(ctx, "recovery", iter).await?;
    store
        .create_session("bench-recover", "cwd", "mock")
        .await
        .map_err(|e| e.to_string())?;
    store
        .begin_turn("bench-recover-t1", "bench-recover")
        .await
        .map_err(|e| e.to_string())?;
    let seq = store
        .next_seq("bench-recover")
        .await
        .map_err(|e| e.to_string())?;
    store
        .record_tool_call(
            "bench-recover-tc1",
            "bench-recover",
            "bench-recover-t1",
            seq,
            "execute",
            "in_progress",
            "{}",
            "shell",
        )
        .await
        .map_err(|e| e.to_string())?;
    Ok(store)
}

async fn run_recovery(store: Store) -> Result<(), String> {
    let report = store
        .recover_orphans("bench-recovery-owner", nexum_store::now_ms())
        .await
        .map_err(|e| e.to_string())?;
    if report.sessions != 1 || report.turns_closed != 1 || report.tool_calls_failed != 1 {
        return Err(format!(
            "recovery inattendu : sessions={} turns={} tools={}",
            report.sessions, report.turns_closed, report.tool_calls_failed
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Scénarios process (binaire `nexum` réel)
// ---------------------------------------------------------------------------

struct CliFixture {
    bin: PathBuf,
    cwd: PathBuf,
    script: PathBuf,
    store_path: PathBuf,
}

async fn spawn_cli(
    bin: &Path,
    cwd: &Path,
    script: &Path,
    store: &Path,
) -> Result<std::process::Output, String> {
    let (bin, cwd, script, store) = (
        bin.to_path_buf(),
        cwd.to_path_buf(),
        script.to_path_buf(),
        store.to_path_buf(),
    );
    tokio::task::spawn_blocking(move || {
        std::process::Command::new(&bin)
            .arg("run")
            .arg("ping")
            .arg("--mock")
            .arg(&script)
            .arg("--allow")
            .arg("--store")
            .arg(&store)
            .arg("--cwd")
            .arg(&cwd)
            .output()
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Prépare un démarrage « froid » (store vierge) ou « chaud » (store déjà
/// initialisé par un spawn hors chrono).
async fn prepare_cli(
    ctx: &BenchCtx,
    scenario: &'static str,
    warm: bool,
    iter: usize,
) -> Result<CliFixture, String> {
    let bin = ctx.nexum_bin.clone().ok_or_else(|| {
        "binaire `nexum` introuvable (cargo build --release -p nexum-cli)".to_owned()
    })?;
    let cwd = fresh_dir(ctx, "cli", iter);
    let store_path = tmp_path(ctx, "cli", iter, ".db");
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", store_path.display()));
    }
    let script = tmp_path(ctx, "cli", iter, ".json");
    std::fs::write(&script, r#"[{"text": "pong"}]"#).map_err(|e| e.to_string())?;

    if warm {
        let out = spawn_cli(&bin, &cwd, &script, &store_path).await?;
        if !out.status.success() {
            return Err(format!(
                "{scenario} : spawn de chauffe échoué : {}",
                String::from_utf8_lossy(&out.stderr)
            ));
        }
    }
    Ok(CliFixture {
        bin,
        cwd,
        script,
        store_path,
    })
}

async fn run_cli(fx: CliFixture) -> Result<(), String> {
    let out = spawn_cli(&fx.bin, &fx.cwd, &fx.script, &fx.store_path).await?;
    if !out.status.success() {
        return Err(format!(
            "cli_run : échec (code {}) : {}",
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    if serde_json::from_str::<Value>(&stdout).is_err() {
        return Err(format!("cli_run : sortie non JSON : {stdout}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn registry_names_unique_and_smoke_in_process() {
        let mut names = BTreeSet::new();
        for def in SCENARIOS {
            assert!(
                names.insert(def.name),
                "nom de scénario dupliqué : {}",
                def.name
            );
            if def.smoke {
                assert_eq!(
                    def.class,
                    BenchClass::InProcess,
                    "le mode --smoke doit rester déterministe et sans spawn : {}",
                    def.name
                );
            }
        }
    }

    #[test]
    fn mission_scenarios_are_registered() {
        // Couverture minimale des scénarios exigés par la mission
        // Performance V1 (démarrage, session, tours, historique, compaction,
        // ACP, store, concurrence, long, reprise, orchestration).
        for name in [
            "cli_cold",
            "cli_warm",
            "session_init",
            "turn_simple",
            "turn_tools4",
            "swarm_board",
            "turn_tools1",
            "history_1k",
            "history_10k",
            "compaction",
            "acp_turn",
            "store_ops",
            "concurrency_1",
            "concurrency_4",
            "long_turn",
            "recovery",
        ] {
            assert!(
                SCENARIOS.iter().any(|d| d.name == name),
                "scénario attendu absent du registre : {name}"
            );
        }
    }
}
