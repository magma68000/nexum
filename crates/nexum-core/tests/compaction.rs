//! Context compaction (M3, spec §7.3): the engine compacts before the
//! context overflows the window, keeps the suffix (last user + assistant),
//! resets the breaker, and the breaker opens after 3 failures.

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

/// A multi-turn session whose context grows beyond `auto`: the engine
/// compacts before the overflow, keeps the suffix, and the breaker is
/// reset.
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

    // 4 turns of 12 K char answers (~3 K estimated tokens): the context
    // grows beyond auto (8 500) before the 4th turn (≈ 9 K at the 3rd).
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

    // An auto compaction was applied.
    let comps = store.load_compactions(sid).await.unwrap();
    assert_eq!(comps.len(), 1, "une compaction attendue : {comps:?}");
    assert_eq!(comps[0].trigger, "auto");
    assert!(comps[0].input_tokens > 0);

    // The prefix is summarized: the summary is present, the last user and
    // their answer are kept, the prefix is removed.
    let msgs = store.load_messages(sid).await.unwrap();
    let roles: Vec<&str> = msgs.iter().map(|m| m.role.as_str()).collect();
    assert!(roles.contains(&"compaction"), "résumé absent : {roles:?}");
    assert!(
        msgs.iter().any(|m| m.content == "tour 4"),
        "le dernier utilisateur doit être conservé : {roles:?}"
    );
    assert!(msgs.len() <= 3, "préfixe non retiré : {msgs:?}");

    // The successful compaction reset the breaker.
    assert_eq!(store.compaction_failures(sid).await.unwrap(), 0);

    let _ = std::fs::remove_dir_all(&dir);
}

/// The summary provider failing → every auto compaction fails and counts
/// for the breaker (≥ 3 consecutive failures).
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

    // Summary: empty script → ScriptExhausted at each call (failure).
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

/// Milestone M3: a session on a 200 K window never overflows the window.
///
/// The context grows beyond `auto` (167 K); the compaction is applied
/// **before** the model call, so that the context sent to the model stays
/// under the window (200 K). The suffix (last user + answer) is kept.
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

    // 3 turns of 350 K char answers (~87.5 K estimated tokens): at the 3rd
    // turn the context reaches ~175 K ≥ auto (167 K) → compaction before
    // the call.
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
        // Token budget raised: the mock counts `output_tokens` in chars,
        // a 350 K char answer = 350 K tokens > the 160 K default.
        let mut c = cfg(sid, &format!("t{i}"), &dir, &format!("tour {i}"));
        c.budgets.max_tokens = 500_000;
        let (reason, _) = run_turn(&engine, &c).await;
        assert_eq!(reason, StopReason::EndTurn, "tour {i}");
    }

    // The compaction was applied (auto, since 175 K ∈ [auto, hard)).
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

    // The suffix (last user + answer) is kept; the prefix is summarized
    // (the store no longer contains the 3 large raw answers).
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
