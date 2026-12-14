//! P0-A : deux « processus » (deux moteurs, deux mocks seedés) sur un même
//! store — les identifiants d'appels d'outils sont préfixés par un seed
//! propre à l'instance et restent disjoints, et compactions + appels
//! d'outils coexistent sans collision entre sessions.
//!
//! Utilise la nouvelle API `MockProvider::with_call_id_seed`.

use std::sync::Arc;

use nexum_core::{
    Budgets, EngineEvent, FsTool, MockProvider, ModelInfo, PermissionAsk, PermissionDecision,
    PermissionGate, Registry, ScriptStep, ShellTool, StopReason, Store, ToolCall, TurnConfig,
    TurnEngine,
};
use serde_json::json;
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

/// Deux moteurs (deux « processus »), chacun avec son mock seedé, sur un même
/// store : les identifiants d'appels d'outils sont préfixés par le seed de
/// l'instance et restent disjoints ; les messages sont préfixés par session.
#[tokio::test]
async fn two_mock_processes_same_store_tool_call_ids_disjoint() {
    let dir = std::env::temp_dir().join(format!("nexum-multi-seeded-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.txt"), "contenu A").unwrap();
    let store_path = dir.join("seeded.db");
    let _ = std::fs::remove_file(&store_path);
    let store = Store::open(&store_path).await.unwrap();
    let (s1, s2) = (
        "s-1111111111111111111111111111a1b2",
        "s-2222222222222222222222222222b2c3",
    );
    for sid in [s1, s2] {
        store
            .create_session(sid, dir.to_str().unwrap(), "mock")
            .await
            .unwrap();
    }
    let registry = Arc::new(
        Registry::new()
            .register(FsTool::tool())
            .register(ShellTool::tool()),
    );

    // Deux « processus » : deux moteurs, chacun avec son provider seedé
    // (1 appel d'outil + texte « fin »), seeds distincts.
    let script = vec![
        ScriptStep::ToolCalls(vec![(
            "fs".to_owned(),
            json!({ "op": "read", "path": "a.txt" }),
        )]),
        ScriptStep::Text("fin".to_owned()),
    ];
    let engine1 = TurnEngine::new(
        Arc::new(MockProvider::with_call_id_seed(script.clone(), 0xA1)),
        registry.clone(),
        Arc::new(PermissionGate::new(store.clone())),
        store.clone(),
        Arc::new(AllowAllAsk),
    );
    let engine2 = TurnEngine::new(
        Arc::new(MockProvider::with_call_id_seed(script, 0xB2)),
        registry,
        Arc::new(PermissionGate::new(store.clone())),
        store.clone(),
        Arc::new(AllowAllAsk),
    );

    let (r1, _) = run_turn(&engine1, &cfg(s1, "t1", &dir, "tour s1")).await;
    assert_eq!(r1, StopReason::EndTurn);
    let (r2, _) = run_turn(&engine2, &cfg(s2, "t2", &dir, "tour s2")).await;
    assert_eq!(r2, StopReason::EndTurn);

    let tc1 = store.load_tool_calls(s1).await.unwrap();
    assert_eq!(tc1.len(), 1, "appels de s1 : {tc1:?}");
    assert_eq!(tc1[0].id, "call-mock-a1-1");
    assert_eq!(tc1[0].status, "completed");
    let tc2 = store.load_tool_calls(s2).await.unwrap();
    assert_eq!(tc2.len(), 1, "appels de s2 : {tc2:?}");
    assert_eq!(tc2[0].id, "call-mock-b2-1");
    assert_eq!(tc2[0].status, "completed");
    assert_ne!(tc1[0].id, tc2[0].id, "IDs seedés attendus disjoints");

    // Les messages sont préfixés par leur session.
    let m1 = store.load_messages(s1).await.unwrap();
    assert_eq!(m1.len(), 4, "historique de s1 : {m1:?}");
    for m in &m1 {
        assert!(
            m.id.starts_with(&format!("{s1}-")),
            "ID de message non préfixé par {s1} : {}",
            m.id
        );
    }
    let m2 = store.load_messages(s2).await.unwrap();
    assert_eq!(m2.len(), 4, "historique de s2 : {m2:?}");
    for m in &m2 {
        assert!(
            m.id.starts_with(&format!("{s2}-")),
            "ID de message non préfixé par {s2} : {}",
            m.id
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// Deux sessions, même store, fenêtre 10 000 : une réponse volumineuse crée
/// un préfixe, puis le tour d'appel d'outil déclenche une compaction `auto`
/// avant la lecture d'un fichier de ~35 000 caractères. Les lignes de
/// compaction (`{sid}-c-…`), de message et d'appel seedé coexistent sans
/// collision.
///
/// Écart au cahier des charges (« un tour par session ») : `plan_retention`
/// conserve le dernier message utilisateur **en tête** d'historique (aucun
/// préfixe à résumer → coupe nulle), un seul tour ne produit donc jamais de
/// compaction. Chaque session fait ici 2 tours : tour 1 = grosse réponse qui
/// crée le préfixe ; tour 2 = appel d'outil + « fin » (compaction entre les
/// deux appels). Le provider de résumé (une étape) est consommé exactement
/// une fois par session.
#[tokio::test]
async fn two_sessions_compaction_and_tool_no_collision() {
    let dir = std::env::temp_dir().join(format!("nexum-multi-compact-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // ~35 000 caractères ≈ 8 750 tokens estimés > auto (8 500).
    let big = big_text(35_000);
    std::fs::write(dir.join("big.txt"), &big).unwrap();
    let store_path = dir.join("compact.db");
    let _ = std::fs::remove_file(&store_path);
    let store = Store::open(&store_path).await.unwrap();
    let (s1, s2) = (
        "s-1111111111111111111111111111a1b2",
        "s-2222222222222222222222222222b2c3",
    );
    for sid in [s1, s2] {
        store
            .create_session(sid, dir.to_str().unwrap(), "mock")
            .await
            .unwrap();
    }
    let registry = Arc::new(
        Registry::new()
            .register(FsTool::tool())
            .register(ShellTool::tool()),
    );

    // Par « processus » : provider seedé (grosse réponse, appel d'outil,
    // « fin ») + provider de résumé dédié (une étape de résumé).
    let mk_script = |big: &str| {
        vec![
            ScriptStep::Text(big.to_owned()),
            ScriptStep::ToolCalls(vec![(
                "fs".to_owned(),
                json!({ "op": "read", "path": "big.txt" }),
            )]),
            ScriptStep::Text("fin".to_owned()),
        ]
    };
    let summary1 = Arc::new(
        MockProvider::new(vec![ScriptStep::Text("résumé structuré".to_owned())])
            .with_info(mock_info("mock-sum")),
    );
    let summary2 = Arc::new(
        MockProvider::new(vec![ScriptStep::Text("résumé structuré".to_owned())])
            .with_info(mock_info("mock-sum")),
    );
    let engine1 = TurnEngine::new(
        Arc::new(
            MockProvider::with_call_id_seed(mk_script(&big), 0xA1).with_info(mock_info("mock")),
        ),
        registry.clone(),
        Arc::new(PermissionGate::new(store.clone())),
        store.clone(),
        Arc::new(AllowAllAsk),
    )
    .with_summary_provider(summary1.clone());
    let engine2 = TurnEngine::new(
        Arc::new(
            MockProvider::with_call_id_seed(mk_script(&big), 0xB2).with_info(mock_info("mock")),
        ),
        registry,
        Arc::new(PermissionGate::new(store.clone())),
        store.clone(),
        Arc::new(AllowAllAsk),
    )
    .with_summary_provider(summary2.clone());

    for (engine, sid) in [(&engine1, s1), (&engine2, s2)] {
        // Les `turn_id` sont globalement uniques (PK `turns.id`) : on les
        // préfixe par la session.
        let (r1, _) = run_turn(engine, &cfg(sid, &format!("{sid}-t1"), &dir, "tour 1")).await;
        assert_eq!(r1, StopReason::EndTurn, "tour 1 de {sid}");
        let (r2, _) = run_turn(engine, &cfg(sid, &format!("{sid}-t2"), &dir, "tour 2")).await;
        assert_eq!(r2, StopReason::EndTurn, "tour 2 de {sid}");
    }

    let tc1 = store.load_tool_calls(s1).await.unwrap();
    let tc2 = store.load_tool_calls(s2).await.unwrap();
    for (sid, tcs) in [(s1, &tc1), (s2, &tc2)] {
        assert_eq!(tcs.len(), 1, "appels de {sid} : {tcs:?}");
        assert_eq!(tcs[0].status, "completed");
        // Ligne de compaction : déclencheur `auto`, ID préfixé, tokens > 0.
        let comps = store.load_compactions(sid).await.unwrap();
        assert_eq!(comps.len(), 1, "compactions de {sid} : {comps:?}");
        assert_eq!(comps[0].trigger, "auto");
        assert!(
            comps[0].id.starts_with(&format!("{sid}-c-")),
            "ID de compaction non préfixé par {sid} : {}",
            comps[0].id
        );
        assert!(comps[0].input_tokens > 0);
        // Le résumé est présent et le dernier utilisateur est conservé.
        let msgs = store.load_messages(sid).await.unwrap();
        let roles: Vec<&str> = msgs.iter().map(|m| m.role.as_str()).collect();
        assert!(
            roles.contains(&"compaction"),
            "résumé absent pour {sid} : {roles:?}"
        );
        assert!(
            msgs.iter().any(|m| m.content == "tour 2"),
            "le dernier utilisateur doit être conservé pour {sid} : {roles:?}"
        );
    }
    assert_ne!(
        tc1[0].id, tc2[0].id,
        "IDs seedés attendus disjoints : {} / {}",
        tc1[0].id, tc2[0].id
    );
    assert_eq!(tc1[0].id, "call-mock-a1-1");
    assert_eq!(tc2[0].id, "call-mock-b2-1");

    // Le provider de résumé de chaque session est épuisé (une compaction
    // réussie par session).
    assert_eq!(summary1.remaining_steps(), 0);
    assert_eq!(summary2.remaining_steps(), 0);

    let _ = std::fs::remove_dir_all(&dir);
}
