//! Compaction de contexte (M3, spec §7.3) : le moteur compacte avant que le
//! contexte ne déborde la fenêtre, conserve le suffixe (dernier utilisateur +
//! assistant), réinitialise le breaker, et le breaker s'ouvre après 3 échecs.

use std::sync::Arc;

use nexum_core::{
    Budgets, EngineEvent, FsTool, MockProvider, ModelInfo, PermissionAsk, PermissionDecision,
    PermissionGate, Registry, ScriptStep, ShellTool, StopReason, Store, ToolCall, TurnConfig,
    TurnEngine,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const WINDOW: u32 = 10_000; // auto = 8 500, hard = 10 000 (pct 0.85)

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

fn big_text(n: usize) -> String {
    let unit = "lorem ipsum dolor sit amet ";
    let mut s = String::with_capacity(n);
    while s.len() < n {
        s.push_str(unit);
    }
    s.truncate(n);
    s
}

fn mock_info(name: &str) -> ModelInfo {
    ModelInfo {
        name: name.to_owned(),
        context_window: WINDOW,
        max_output_tokens: 8_192,
    }
}

fn cfg(session: &str, turn: &str, dir: &std::path::Path, user: &str) -> TurnConfig {
    TurnConfig {
        session_id: session.to_owned(),
        turn_id: turn.to_owned(),
        system_prompt: "tu es un agent".to_owned(),
        model: "mock".to_owned(),
        cwd: dir.to_path_buf(),
        budgets: Budgets::default(),
        user_message: Some(user.to_owned()),
        compact_pct: 0.85,
        completion: None,
        lease_owner: None,
    }
}

async fn run_turn(engine: &TurnEngine, cfg: &TurnConfig) -> (StopReason, Vec<EngineEvent>) {
    let cancel = CancellationToken::new();
    let (tx, mut rx) = mpsc::unbounded_channel::<EngineEvent>();
    let reason = engine.run_turn(cfg, &cancel, tx).await.unwrap();
    let mut events = Vec::new();
    while let Some(e) = rx.recv().await {
        events.push(e);
    }
    (reason, events)
}

/// Une session multi-tours dont le contexte croît au-delà de `auto` : le
/// moteur compacte avant le débordement, conserve le suffixe, et le breaker
/// est réinitialisé.
#[tokio::test]
async fn compaction_keeps_session_in_bounds() {
    let dir = std::env::temp_dir().join(format!("nexum-compact-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let store_path = dir.join("compaction.db");
    let _ = std::fs::remove_file(&store_path);
    let store = Store::open(&store_path).await.unwrap();
    let sid = "s-compact";
    store
        .create_session(sid, dir.to_str().unwrap(), "mock")
        .await
        .unwrap();

    // 4 tours de réponse de 12 K chars (~3 K tokens estimés) : le contexte
    // croît au-delà d'auto (8 500) avant le 4e tour (≈ 9 K au 3e).
    let main = Arc::new(
        MockProvider::new(vec![
            ScriptStep::Text(big_text(12_000)),
            ScriptStep::Text(big_text(12_000)),
            ScriptStep::Text(big_text(12_000)),
            ScriptStep::Text(big_text(12_000)),
        ])
        .with_info(mock_info("mock")),
    );
    let summary = Arc::new(
        MockProvider::new(vec![ScriptStep::Text(
            "## Fichiers touchés\n- aucun\n## Décisions\n- résumer\n## Tâches ouvertes\n- n/a\n## État du swarm\n- n/a"
                .to_owned(),
        )])
        .with_info(mock_info("mock-sum")),
    );
    let registry = Arc::new(
        Registry::new()
            .register(FsTool::tool())
            .register(ShellTool::tool()),
    );
    let gate = Arc::new(PermissionGate::new(store.clone()));
    let engine = TurnEngine::new(main, registry, gate, store.clone(), Arc::new(AllowAllAsk))
        .with_summary_provider(summary);

    for i in 1..=4usize {
        let (reason, _) = run_turn(
            &engine,
            &cfg(sid, &format!("t{i}"), &dir, &format!("tour {i}")),
        )
        .await;
        assert_eq!(reason, StopReason::EndTurn, "tour {i}");
    }

    // Une compaction auto a été appliquée.
    let comps = store.load_compactions(sid).await.unwrap();
    assert_eq!(comps.len(), 1, "une compaction attendue : {comps:?}");
    assert_eq!(comps[0].trigger, "auto");
    assert!(comps[0].input_tokens > 0);

    // Le préfixe est résumé : le résumé est présent, le dernier utilisateur et
    // sa réponse sont conservés, le préfixe est retiré.
    let msgs = store.load_messages(sid).await.unwrap();
    let roles: Vec<&str> = msgs.iter().map(|m| m.role.as_str()).collect();
    assert!(roles.contains(&"compaction"), "résumé absent : {roles:?}");
    assert!(
        msgs.iter().any(|m| m.content == "tour 4"),
        "le dernier utilisateur doit être conservé : {roles:?}"
    );
    assert!(msgs.len() <= 3, "préfixe non retiré : {msgs:?}");

    // La compaction réussie a réinitialisé le breaker.
    assert_eq!(store.compaction_failures(sid).await.unwrap(), 0);

    let _ = std::fs::remove_dir_all(&dir);
}

/// Le provider de résumé en échec → chaque compaction auto échoue et compte
/// pour le breaker (≥ 3 échecs consécutifs).
#[tokio::test]
async fn breaker_opens_after_repeated_summary_failures() {
    let dir = std::env::temp_dir().join(format!("nexum-breaker-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let store_path = dir.join("breaker.db");
    let _ = std::fs::remove_file(&store_path);
    let store = Store::open(&store_path).await.unwrap();
    let sid = "s-breaker";
    store
        .create_session(sid, dir.to_str().unwrap(), "mock")
        .await
        .unwrap();

    // Résumé : script vide → ScriptExhausted à chaque call (échec).
    let summary = Arc::new(MockProvider::new(Vec::new()).with_info(mock_info("mock-sum")));
    let main = Arc::new(
        MockProvider::new(vec![
            ScriptStep::Text(big_text(25_000)),
            ScriptStep::Text(big_text(25_000)),
            ScriptStep::Text(big_text(25_000)),
            ScriptStep::Text(big_text(25_000)),
            ScriptStep::Text(big_text(25_000)),
        ])
        .with_info(mock_info("mock")),
    );
    let registry = Arc::new(
        Registry::new()
            .register(FsTool::tool())
            .register(ShellTool::tool()),
    );
    let gate = Arc::new(PermissionGate::new(store.clone()));
    let engine = TurnEngine::new(main, registry, gate, store.clone(), Arc::new(AllowAllAsk))
        .with_summary_provider(summary);

    for i in 1..=5usize {
        let (_, _) = run_turn(
            &engine,
            &cfg(sid, &format!("t{i}"), &dir, &format!("tour {i}")),
        )
        .await;
    }

    let failures = store.compaction_failures(sid).await.unwrap();
    assert!(
        failures >= 3,
        "le breaker doit compter ≥ 3 échecs, obtenu {failures}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Jalon M3 : une session sur fenêtre 200 K ne déborde jamais la fenêtre.
///
/// Le contexte croît au-delà d'`auto` (167 K) ; la compaction est appliquée
/// **avant** l'appel modèle, si bien que le contexte envoyé au modèle reste
/// sous la fenêtre (200 K). Le suffixe (dernier utilisateur + réponse) est
/// conservé.
#[tokio::test]
async fn session_200k_ne_débordé_pas_la_fenêtre() {
    const WINDOW_200K: u32 = 200_000; // auto = 167 000, hard = 177 000 (pct 0.85)
    let dir = std::env::temp_dir().join(format!("nexum-200k-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let store_path = dir.join("s200k.db");
    let _ = std::fs::remove_file(&store_path);
    let store = Store::open(&store_path).await.unwrap();
    let sid = "s-200k";
    store
        .create_session(sid, dir.to_str().unwrap(), "mock")
        .await
        .unwrap();

    // 3 tours de réponse de 350 K chars (~87,5 K tokens estimés) : au 3e tour
    // le contexte atteint ~175 K ≥ auto (167 K) → compaction avant l'appel.
    let info_200k = |name: &str| ModelInfo {
        name: name.to_owned(),
        context_window: WINDOW_200K,
        max_output_tokens: 16_384,
    };
    let main = Arc::new(
        MockProvider::new(vec![
            ScriptStep::Text(big_text(350_000)),
            ScriptStep::Text(big_text(350_000)),
            ScriptStep::Text(big_text(350_000)),
        ])
        .with_info(info_200k("mock")),
    );
    let summary = Arc::new(
        MockProvider::new(vec![ScriptStep::Text(
            "## Fichiers touchés\n- n/a\n## Décisions\n- résumer\n## Tâches ouvertes\n- n/a\n## État du swarm\n- n/a"
                .to_owned(),
        )])
        .with_info(info_200k("mock-sum")),
    );
    let registry = Arc::new(
        Registry::new()
            .register(FsTool::tool())
            .register(ShellTool::tool()),
    );
    let gate = Arc::new(PermissionGate::new(store.clone()));
    let engine = TurnEngine::new(main, registry, gate, store.clone(), Arc::new(AllowAllAsk))
        .with_summary_provider(summary);

    for i in 1..=3usize {
        // Budget de tokens relevé : le mock compte `output_tokens` en chars,
        // une réponse de 350 K chars = 350 K tokens > le défaut 160 K.
        let mut c = cfg(sid, &format!("t{i}"), &dir, &format!("tour {i}"));
        c.budgets.max_tokens = 500_000;
        let (reason, _) = run_turn(&engine, &c).await;
        assert_eq!(reason, StopReason::EndTurn, "tour {i}");
    }

    // La compaction a été appliquée (auto, car 175 K ∈ [auto, hard)).
    let comps = store.load_compactions(sid).await.unwrap();
    assert!(
        !comps.is_empty(),
        "la compaction doit être appliquée sous 200 K"
    );
    assert!(
        comps
            .iter()
            .any(|c| c.trigger == "auto" || c.trigger == "hard"),
        "déclencheur attendu auto/hard : {:?}",
        comps.iter().map(|c| c.trigger.as_str()).collect::<Vec<_>>()
    );

    // Le suffixe (dernier utilisateur + réponse) est conservé ; le préfixe
    // est résumé (le store ne contient plus les 3 grosses réponses brutes).
    let msgs = store.load_messages(sid).await.unwrap();
    let big: Vec<&str> = msgs
        .iter()
        .filter(|m| m.content.len() >= 350_000)
        .map(|m| m.role.as_str())
        .collect();
    assert!(
        big.len() <= 1,
        "au plus la dernière réponse brute est conservée, obtenu {big:?}"
    );
    assert!(
        msgs.iter().any(|m| m.content == "tour 3"),
        "le dernier utilisateur doit être conservé"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
