//! nexum-cli — binaire `nexum` : TUI, REPL, headless, `--acp` (NX-117, NX-079,
//! NX-080, NX-081).
//!
//! Usage :
//! - `nexum [options]` : TUI plein écran (défaut, sans sous-commande).
//! - `nexum repl [options]` : REPL interactif (`/context`, `/exit`).
//! - `nexum --acp [options]` : serveur ACP v1 sur stdio.
//! - `nexum run <prompt> [options]` : un tour headless, sortie JSON.
//!
//! Options :
//! - `--model <nom>` : nom du modèle (env `NEXUM_MODEL`, défaut `gpt-4o-mini`).
//! - `--mock <fichier>` : provider mock scripté en JSON (evals/tests).
//! - `--allow` : autorise automatiquement les permissions (evals/tests).
//! - `--cwd <chemin>` : répertoire de travail (défaut : répertoire courant).
//! - `--store <chemin>` : base SQLite (défaut : `.nexum/nexum.db`).
//! - `--theme <nom>` : thème de la TUI (`dark`, `solarized-dark`,
//!   `solarized-light`, `terminal` ; défaut `dark`).
//!
//! Codes de sortie (`run`) : `0` = `end_turn`/`verified`, `1` = erreur,
//! `20` = `budget`, `130` = `cancelled`.

// `portable-pty` ne sert qu'aux tests d'intégration de la TUI.
#![cfg_attr(test, allow(unused_crate_dependencies))]

mod repl;

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::ExitCode;
use std::sync::Arc;

use nexum_acp::NexumAgent;
use nexum_core::{
    Budgets, EngineEvent, FsTool, LEASE_HEARTBEAT_MS, LeaseAcquisition, MockProvider,
    ModelProvider, OpenAiProvider, OrphanRecovery, PermissionAsk, PermissionDecision,
    PermissionGate, Registry, ScriptStep, ShellTool, SqlTool, StopReason, Store, ToolCall,
    TurnConfig, TurnEngine, instance_seed, lease_heartbeat, lease_ttl_ms, now_ms, process_owner,
};
use nexum_tui::{Theme, Tui};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const SYSTEM_PROMPT: &str = "Tu es Nexum, un agent de code. Sois concis.";
const DEFAULT_MODEL: &str = "gpt-4o-mini";

fn usage() -> ExitCode {
    eprintln!(
        "usage : nexum [options]              (TUI, par défaut)\n\
         nexum repl [options]\n\
         nexum --acp [options]\n\
          nexum run <prompt> [options]\n\
          nexum doctor --session <id> [options]\n\
          nexum audit [options] [--fast]\n\n\
         options : --model <nom> --mock <fichier> --allow --cwd <chemin> --store <chemin> \
         --session <id> --theme <nom>"
    );
    ExitCode::FAILURE
}

/// Options communes aux modes.
struct Opts {
    model: String,
    mock: Option<PathBuf>,
    allow: bool,
    cwd: PathBuf,
    store: Option<PathBuf>,
    session: Option<String>,
    theme: Option<String>,
}

fn parse_opts(args: &[String]) -> Result<Opts, String> {
    let mut o = Opts {
        model: std::env::var("NEXUM_MODEL").unwrap_or_else(|_| DEFAULT_MODEL.to_owned()),
        mock: None,
        allow: false,
        cwd: std::env::current_dir().map_err(|e| format!("répertoire courant : {e}"))?,
        store: None,
        session: None,
        theme: None,
    };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--model" => {
                i += 1;
                o.model = args
                    .get(i)
                    .cloned()
                    .ok_or_else(|| "--model : valeur manquante".to_owned())?;
            }
            "--mock" => {
                i += 1;
                o.mock = Some(PathBuf::from(
                    args.get(i)
                        .ok_or_else(|| "--mock : valeur manquante".to_owned())?
                        .clone(),
                ));
            }
            "--allow" => o.allow = true,
            "--cwd" => {
                i += 1;
                o.cwd = PathBuf::from(
                    args.get(i)
                        .ok_or_else(|| "--cwd : valeur manquante".to_owned())?
                        .clone(),
                );
            }
            "--store" => {
                i += 1;
                o.store = Some(PathBuf::from(
                    args.get(i)
                        .ok_or_else(|| "--store : valeur manquante".to_owned())?
                        .clone(),
                ));
            }
            "--session" => {
                i += 1;
                o.session = Some(
                    args.get(i)
                        .ok_or_else(|| "--session : valeur manquante".to_owned())?
                        .clone(),
                );
            }
            "--theme" => {
                i += 1;
                o.theme = Some(
                    args.get(i)
                        .ok_or_else(|| "--theme : valeur manquante".to_owned())?
                        .clone(),
                );
            }
            other => return Err(format!("option inconnue : {other}")),
        }
        i += 1;
    }
    Ok(o)
}

/// Étapes de script mock : `{"text": …}`, `{"calls": [{name, args}]}` ou les
/// deux (mixte).
fn parse_steps(v: &Value) -> Result<Vec<ScriptStep>, String> {
    let Some(arr) = v.as_array() else {
        return Err("mock : un tableau JSON d'étapes est attendu".to_owned());
    };
    arr.iter()
        .enumerate()
        .map(|(n, s)| {
            let text = match s.get("text") {
                None => None,
                Some(t) => Some(
                    t.as_str()
                        .ok_or_else(|| format!("étape {n} : 'text' doit être une chaîne"))?
                        .to_owned(),
                ),
            };
            let calls = match s.get("calls") {
                None => None,
                Some(c) => Some(
                    c.as_array()
                        .ok_or_else(|| format!("étape {n} : 'calls' doit être un tableau"))?
                        .iter()
                        .map(|c| {
                            let name = c
                                .get("name")
                                .and_then(Value::as_str)
                                .ok_or_else(|| format!("étape {n} : 'name' manquant"))?
                                .to_owned();
                            Ok((name, c.get("args").cloned().unwrap_or(Value::Null)))
                        })
                        .collect::<Result<Vec<_>, String>>()?,
                ),
            };
            match (text, calls) {
                (Some(t), None) => Ok(ScriptStep::Text(t)),
                (None, Some(cs)) => Ok(ScriptStep::ToolCalls(cs)),
                (Some(t), Some(cs)) => Ok(ScriptStep::Mixed { text: t, calls: cs }),
                (None, None) => Err(format!("étape {n} : 'text' et/ou 'calls' requis")),
            }
        })
        .collect()
}

fn provider(opts: &Opts) -> Result<(Arc<dyn ModelProvider>, String), String> {
    match &opts.mock {
        Some(path) => {
            let raw = std::fs::read_to_string(path)
                .map_err(|e| format!("mock : lecture de {} : {e}", path.display()))?;
            let v: Value =
                serde_json::from_str(&raw).map_err(|e| format!("mock : JSON invalide : {e}"))?;
            // P0-A : les identifiants d'appels sont seedés par instance, sinon
            // deux processus partageant le même store collisionnent sur la clé
            // primaire `call-mock-{n}` (le second tour échoue en erreur).
            Ok((
                Arc::new(MockProvider::with_call_id_seed(
                    parse_steps(&v)?,
                    instance_seed(),
                )),
                "mock".to_owned(),
            ))
        }
        None => {
            let p = OpenAiProvider::from_env(&opts.model).map_err(|e| e.to_string())?;
            Ok((Arc::new(p), opts.model.clone()))
        }
    }
}

/// Réponse automatique aux permissions headless (`--allow` ou refus).
struct StaticAsk(PermissionDecision);

impl PermissionAsk for StaticAsk {
    fn ask<'s>(
        &'s self,
        _call: &'s ToolCall,
        _scope: &'s str,
        _target: &'s str,
    ) -> Pin<Box<dyn Future<Output = PermissionDecision> + Send + 's>> {
        Box::pin(async move { self.0 })
    }
}

fn store_path(opts: &Opts) -> PathBuf {
    opts.store
        .clone()
        .unwrap_or_else(|| opts.cwd.join(".nexum").join("nexum.db"))
}

/// Mode TUI (NX-117) : interface plein écran, par défaut sans sous-commande.
async fn tui_main(args: &[String]) -> ExitCode {
    let opts = match parse_opts(args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(1);
        }
    };
    let theme = match opts.theme.as_deref() {
        None => Theme::Dark,
        Some(name) => match Theme::parse(name) {
            Some(theme) => theme,
            None => {
                eprintln!("thème inconnu : {name}");
                return ExitCode::from(1);
            }
        },
    };
    let path = store_path(&opts);
    let Ok(store) = Store::open(&path).await else {
        eprintln!("ouverture de la base store impossible");
        return ExitCode::from(1);
    };
    // NX-FU-01 : reprise au démarrage (avant la TUI, terminal pas encore en
    // raw) ; le processus détient les sessions sous lease.
    let owner = process_owner();
    let report = match store.recover_orphans(&owner, now_ms()).await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("reprise : {e}");
            OrphanRecovery::default()
        }
    };
    if report != OrphanRecovery::default() {
        eprintln!(
            "reprise : {} tour(s) fermé(s), {} tool call(s) marqué(s)",
            report.turns_closed, report.tool_calls_failed
        );
    }
    let (provider, model) = match provider(&opts) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("provider : {e}");
            return ExitCode::from(1);
        }
    };
    let registry = Arc::new(
        Registry::new()
            .register(FsTool::tool())
            .register(ShellTool::tool())
            .register(SqlTool::tool(Arc::new(store.clone()))),
    );
    let tui = Tui::new(store, provider, registry, model, opts.cwd)
        .with_theme(theme)
        .with_allow(opts.allow)
        .with_owner(owner);
    match tui.run().await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("tui : {e}");
            ExitCode::from(1)
        }
    }
}

/// Mode `--acp` (NX-081) : serveur ACP v1 sur stdio.
///
/// Les erreurs vont sur stderr : stdout est réservé au protocole ACP.
async fn acp_main(args: &[String]) -> ExitCode {
    let opts = match parse_opts(args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(1);
        }
    };
    let path = store_path(&opts);
    let Ok(store) = Store::open(&path).await else {
        eprintln!("ouverture de la base store impossible");
        return ExitCode::from(1);
    };
    let (provider, model) = match provider(&opts) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("provider : {e}");
            return ExitCode::from(1);
        }
    };
    let agent = NexumAgent::new(store, provider, &model);
    if let Err(e) = agent.run_stdio().await {
        eprintln!("serveur ACP arrêté : {e}");
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}

/// Mode headless (NX-080) : un tour, sortie JSON, code de sortie = raison.
async fn run_main(args: &[String]) -> ExitCode {
    let Some(prompt) = args.first() else {
        eprintln!("usage : nexum run <prompt> [options]");
        return ExitCode::FAILURE;
    };
    let opts = match parse_opts(&args[1..]) {
        Ok(o) => o,
        Err(e) => return fail(e),
    };
    let path = store_path(&opts);
    let Ok(store) = Store::open(&path).await else {
        return fail("ouverture de la base store impossible".to_owned());
    };
    // NX-FU-01 : reprise au démarrage (stdout est réservé au JSON headless —
    // la reprise va sur stderr).
    let owner = process_owner();
    let report = match store.recover_orphans(&owner, now_ms()).await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("reprise : {e}");
            OrphanRecovery::default()
        }
    };
    if report != OrphanRecovery::default() {
        eprintln!(
            "reprise : {} tour(s) fermé(s), {} tool call(s) marqué(s)",
            report.turns_closed, report.tool_calls_failed
        );
    }
    let (provider, model) = match provider(&opts) {
        Ok(p) => p,
        Err(e) => return fail(e),
    };
    let sid = format!("s-{}", uuid::Uuid::new_v4().simple());
    let tid = format!("t-{}", uuid::Uuid::new_v4().simple());
    if let Err(e) = store
        .create_session(&sid, opts.cwd.to_str().unwrap_or("."), &model)
        .await
    {
        return fail(format!("création de session : {e}"));
    }
    // NX-FU-01 : la session est détenue sous lease ; le heartbeat est spawné
    // avant le tour, le lease est libéré sur TOUS les retours post-acquisition
    // (chemin normal ci-dessous et `fail` sur erreur moteur).
    let ttl = lease_ttl_ms();
    let hb = match store.acquire_lease(&sid, &owner, ttl, now_ms()).await {
        Ok(LeaseAcquisition::Acquired) => {
            let hb_sid = sid.clone();
            let collect = Arc::new(move || vec![hb_sid.clone()]);
            let interval = std::cmp::min(LEASE_HEARTBEAT_MS, ttl / 3);
            Some(
                lease_heartbeat(
                    store.clone(),
                    owner.clone(),
                    collect,
                    interval,
                    ttl,
                    Arc::new(now_ms as fn() -> i64),
                )
                .await,
            )
        }
        Ok(LeaseAcquisition::HeldByOther) => {
            return fail("session : conflit de lease inattendu".to_owned());
        }
        Err(e) => return fail(format!("acquisition du lease : {e}")),
    };
    let store_release = store.clone();

    let registry = Arc::new(
        Registry::new()
            .register(FsTool::tool())
            .register(ShellTool::tool())
            .register(SqlTool::tool(Arc::new(store.clone()))),
    );
    let ask = if opts.allow {
        Arc::new(StaticAsk(PermissionDecision::AllowOnce))
    } else {
        Arc::new(StaticAsk(PermissionDecision::Deny))
    };
    let engine = TurnEngine::new(
        provider,
        registry,
        Arc::new(PermissionGate::new(store.clone())),
        store,
        ask,
    );
    let (tx, mut rx) = mpsc::unbounded_channel::<EngineEvent>();
    let cancel = CancellationToken::new();
    let cfg = TurnConfig {
        session_id: sid.clone(),
        turn_id: tid.clone(),
        system_prompt: SYSTEM_PROMPT.to_owned(),
        model: model.clone(),
        cwd: opts.cwd.clone(),
        budgets: Budgets::default(),
        user_message: Some(prompt.clone()),
        compact_pct: 0.85,
        completion: None,
        lease_owner: Some(owner.clone()),
    };
    let result = engine.run_turn(&cfg, &cancel, tx).await;
    // NX-FU-01 : stop du heartbeat + libération du lease (avant le drain et
    // l'impression du JSON), sur tous les retours post-acquisition.
    if let Some(hb) = hb {
        hb.abort();
    }
    let _ = store_release.release_lease(&sid, &owner).await;
    let reason = match result {
        Ok(r) => r,
        Err(e) => return fail(format!("moteur : {e}")),
    };
    // Drain des événements : le texte agent et le dernier usage.
    let mut text = String::new();
    let mut usage = (0u64, 0u64);
    while let Some(ev) = rx.recv().await {
        match ev {
            EngineEvent::TextDelta(d) => text.push_str(&d),
            EngineEvent::Usage {
                input_tokens,
                output_tokens,
            } => usage = (input_tokens, output_tokens),
            _ => {}
        }
    }
    println!(
        "{}",
        json!({
            "sessionId": sid,
            "turnId": tid,
            "stopReason": reason.as_str(),
            "text": text,
            "usage": { "input": usage.0, "output": usage.1 },
        })
    );
    match reason {
        StopReason::EndTurn | StopReason::Verified => ExitCode::SUCCESS,
        StopReason::Budget => ExitCode::from(20),
        StopReason::Cancelled => ExitCode::from(130),
        StopReason::Error => ExitCode::from(1),
    }
}

/// Mode `nexum doctor` (NX-061) : détecte et rapporte — ne supprime rien —
/// worktrees orphelines, locks périmés, incohérences de `seq`.
/// Sortie JSON ; code `0` si propre, `1` si anomalies.
async fn doctor_main(args: &[String]) -> ExitCode {
    let opts = match parse_opts(args) {
        Ok(o) => o,
        Err(e) => return fail(e),
    };
    let Some(session) = &opts.session else {
        eprintln!("usage : nexum doctor --session <id> [options]");
        return ExitCode::FAILURE;
    };
    let path = store_path(&opts);
    let Ok(store) = Store::open(&path).await else {
        return fail("ouverture de la base store impossible".to_owned());
    };
    let swarm = nexum_swarm::Swarm::new(Arc::new(store));
    let report = match swarm.doctor(session).await {
        Ok(r) => r,
        Err(e) => return fail(format!("doctor : {e}")),
    };
    println!(
        "{}",
        json!({
            "session": session,
            "clean": report.is_clean(),
            "orphanWorktrees": report.orphan_worktrees,
            "expiredLocks": report.expired_locks,
            "seqProblems": report.seq_problems,
        })
    );
    if report.is_clean() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

/// Mode `nexum audit` (M5, `NX-078`) : KPI + TCK + bench + poids mort en un
/// appel. `exit 0` si tout est vert. `--fast` saute les vérifs xtask (TCK/bench).
async fn audit_main(args: &[String]) -> ExitCode {
    let fast = args.iter().any(|a| a == "--fast");
    let filtered: Vec<String> = args.iter().filter(|a| *a != "--fast").cloned().collect();
    let opts = match parse_opts(&filtered) {
        Ok(o) => o,
        Err(e) => return fail(e),
    };
    let path = store_path(&opts);
    let Ok(store) = Store::open(&path).await else {
        return fail("ouverture de la base store impossible".to_owned());
    };
    let counts = match store.kpi_counts().await {
        Ok(c) => c,
        Err(e) => return fail(format!("audit : {e}")),
    };
    let raw = nexum_verify::KpiRaw {
        total_turns: counts.total_turns,
        verified: counts.verified,
        end_turn: counts.end_turn,
        budget: counts.budget,
        cancelled: counts.cancelled,
        error: counts.error,
        in_progress: counts.in_progress,
        total_tokens: counts.total_tokens,
        total_compactions: counts.total_compactions,
    };
    let kpi = nexum_verify::compute_kpi(&raw);

    // TCK (conformité ACP) + bench (non-régression) — `None` si `--fast`.
    let tck = (!fast).then(|| run_xtask("tck")).flatten();
    let bench = (!fast).then(|| run_xtask("bench")).flatten();
    let dead_weight = list_dead_weight();

    let kpi_green = kpi.is_green();
    let green = kpi_green && tck.unwrap_or(true) && bench.unwrap_or(true) && dead_weight.is_empty();

    println!(
        "{}",
        json!({
            "kpi": {
                "totalTurns": kpi.total_turns,
                "successRate": kpi.success_rate,
                "verifierPassRate": kpi.verifier_pass_rate,
                "costPerTurn": kpi.cost_per_turn,
                "compactions": kpi.total_compactions,
                "cancelRate": kpi.cancel_rate,
                "inProgress": kpi.in_progress,
            },
            "kpiGreen": kpi_green,
            "tck": tck,
            "bench": bench,
            "deadWeight": dead_weight,
            "green": green,
        })
    );
    if green {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

/// Exécute `xtask <sub>` et renvoie le succès (best-effort).
///
/// Binaire release préconstruit en priorité : le gate de bench se mesure en
/// release (comparer un bench debug contre la baseline release serait
/// incomparable), et un `cargo run` imbriqué risque le lock cargo. Repli sur
/// `cargo run --release` si le binaire n'existe pas encore.
fn run_xtask(sub: &str) -> Option<bool> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent);
    if let Some(root) = root {
        let bin = root
            .join("target")
            .join("release")
            .join(format!("xtask{}", std::env::consts::EXE_SUFFIX));
        if bin.exists() {
            let out = std::process::Command::new(&bin).arg(sub).output().ok()?;
            return Some(out.status.success());
        }
    }
    let out = std::process::Command::new("cargo")
        .args(["run", "--release", "-p", "xtask", "--", sub])
        .output()
        .ok()?;
    Some(out.status.success())
}

/// Poids mort : structures sans gain mesuré (A/B, `NX-076`). Lit l'archive
/// `.nexum/ab/` ; une structure sans rapport « gain » y figure.
fn list_dead_weight() -> Vec<String> {
    let dir = std::env::current_dir().ok().and_then(|d| {
        let p = d.join(".nexum").join("ab");
        p.is_dir().then_some(p)
    });
    let Some(dir) = dir else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let Ok(content) = std::fs::read_to_string(e.path()) else {
                // Fichier illisible dans l'archive = poids mort.
                return Some(name);
            };
            // Un rapport A/B sans gain mesuré = poids mort (règle 5).
            let has_gain = serde_json::from_str::<nexum_verify::AbReport>(&content)
                .map(|r| r.has_gain())
                .unwrap_or(false);
            (!has_gain).then_some(name)
        })
        .collect()
}

/// Erreur headless machine-readable (sortie JSON sur stdout).
fn fail(msg: String) -> ExitCode {
    println!("{}", json!({ "error": msg }));
    ExitCode::from(1)
}

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        // Sans sous-commande (ou avec une simple option) : la TUI.
        None => tui_main(&args).await,
        Some(first) if first.starts_with("--") && first != "--acp" => tui_main(&args).await,
        Some("repl") => {
            let opts = match parse_opts(&args[1..]) {
                Ok(o) => o,
                Err(e) => {
                    eprintln!("{e}");
                    return ExitCode::from(1);
                }
            };
            repl::run(&opts).await
        }
        Some("--acp") => acp_main(&args[1..]).await,
        Some("run") => run_main(&args[1..]).await,
        Some("doctor") => doctor_main(&args[1..]).await,
        Some("audit") => audit_main(&args[1..]).await,
        _ => usage(),
    }
}
