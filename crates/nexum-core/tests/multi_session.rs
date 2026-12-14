//! P0-A : deux sessions sur un même store, un moteur, un mock partagé
//! (non seedé) — les identifiants de messages et d'appels d'outils ne
//! doivent pas collider entre sessions, et chaque historique reste isolé.
//!
//! Ce fichier n'utilise que l'API pré-correction (`MockProvider::new`) :
//! avant la correction, le tour de la seconde session échouait sur une
//! collision de clé primaire (`m-1` déjà insérée par la première session) ;
//! après correction, les deux tours aboutissent.

use std::sync::Arc;

use nexum_core::{
    Budgets, EngineEvent, FsTool, MockProvider, PermissionAsk, PermissionDecision, PermissionGate,
    Registry, ScriptStep, ShellTool, StopReason, Store, ToolCall, TurnConfig, TurnEngine,
};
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

/// Deux sessions hyphenées partageant un store et un mock partagé : deux
/// tours séquentiels aboutissent, les IDs sont préfixés par la session, les
/// historiques sont isolés, et l'union des IDs (messages + tool calls) est
/// sans doublon.
#[tokio::test]
async fn two_sessions_same_store_two_turns_no_collision() {
    let dir = std::env::temp_dir().join(format!("nexum-multi-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.txt"), "contenu A").unwrap();
    let store_path = dir.join("multi.db");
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

    // Un mock partagé : le compteur d'appels d'outils est commun aux deux
    // sessions (s1 → `call-mock-1`, s2 → `call-mock-2`).
    let read_a = || {
        ScriptStep::ToolCalls(vec![(
            "fs".to_owned(),
            json!({ "op": "read", "path": "a.txt" }),
        )])
    };
    let main = Arc::new(MockProvider::new(vec![
        read_a(),
        ScriptStep::Text("fin 1".to_owned()),
        read_a(),
        ScriptStep::Text("fin 2".to_owned()),
    ]));
    let registry = Arc::new(
        Registry::new()
            .register(FsTool::tool())
            .register(ShellTool::tool()),
    );
    let gate = Arc::new(PermissionGate::new(store.clone()));
    let engine = TurnEngine::new(main, registry, gate, store.clone(), Arc::new(AllowAllAsk));

    let (r1, _) = run_turn(&engine, &cfg(s1, "t1", &dir, "tour s1")).await;
    assert_eq!(r1, StopReason::EndTurn);
    let (r2, _) = run_turn(&engine, &cfg(s2, "t2", &dir, "tour s2")).await;
    assert_eq!(r2, StopReason::EndTurn);

    assert!(store.in_progress_turns(s1).await.unwrap().is_empty());
    assert!(store.in_progress_turns(s2).await.unwrap().is_empty());
    assert_eq!(
        store.turn_stop_reason("t1").await.unwrap().as_deref(),
        Some("end_turn")
    );
    assert_eq!(
        store.turn_stop_reason("t2").await.unwrap().as_deref(),
        Some("end_turn")
    );

    // Chaque session : user, assistant (appel d'outil), tool, assistant.
    // L'appel d'outil occupe un `seq` intermédiaire du compteur partagé →
    // les messages sont aux seq 1, 2, 4, 5.
    let m1 = store.load_messages(s1).await.unwrap();
    assert_eq!(m1.len(), 4, "historique de s1 : {m1:?}");
    assert_eq!(
        m1.iter().map(|m| m.role.as_str()).collect::<Vec<_>>(),
        vec!["user", "assistant", "tool", "assistant"]
    );
    assert_eq!(
        m1.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        vec![
            format!("{s1}-m-1"),
            format!("{s1}-m-2"),
            format!("{s1}-m-4"),
            format!("{s1}-m-5"),
        ]
    );
    let m2 = store.load_messages(s2).await.unwrap();
    assert_eq!(m2.len(), 4, "historique de s2 : {m2:?}");
    assert_eq!(
        m2.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        vec![
            format!("{s2}-m-1"),
            format!("{s2}-m-2"),
            format!("{s2}-m-4"),
            format!("{s2}-m-5"),
        ]
    );

    // Contenus isolés : chaque session ne porte que son propre échange.
    let c1: Vec<&str> = m1.iter().map(|m| m.content.as_str()).collect();
    let c2: Vec<&str> = m2.iter().map(|m| m.content.as_str()).collect();
    assert!(c1.iter().any(|c| *c == "tour s1"));
    assert!(c1.iter().any(|c| c.contains("fin 1")));
    assert!(c1.iter().any(|c| c.contains("contenu A")));
    assert!(
        !c1.iter()
            .any(|c| c.contains("tour s2") || c.contains("fin 2")),
        "contenus de s2 dans s1 : {c1:?}"
    );
    assert!(c2.iter().any(|c| *c == "tour s2"));
    assert!(c2.iter().any(|c| c.contains("fin 2")));
    assert!(c2.iter().any(|c| c.contains("contenu A")));
    assert!(
        !c2.iter()
            .any(|c| c.contains("tour s1") || c.contains("fin 1")),
        "contenus de s1 dans s2 : {c2:?}"
    );

    // Appels d'outils : une ligne par session, `completed`, et des IDs
    // disjoints (compteur commun au mock partagé).
    let tc1 = store.load_tool_calls(s1).await.unwrap();
    assert_eq!(tc1.len(), 1, "appels de s1 : {tc1:?}");
    assert_eq!(tc1[0].id, "call-mock-1");
    assert_eq!(tc1[0].status, "completed");
    let tc2 = store.load_tool_calls(s2).await.unwrap();
    assert_eq!(tc2.len(), 1, "appels de s2 : {tc2:?}");
    assert_eq!(tc2[0].id, "call-mock-2");
    assert_eq!(tc2[0].status, "completed");

    // Union des IDs (messages + tool calls, deux sessions) : sans doublon.
    let mut all_ids: Vec<&str> = m1.iter().chain(&m2).map(|m| m.id.as_str()).collect();
    all_ids.extend(tc1.iter().chain(&tc2).map(|t| t.id.as_str()));
    let unique: std::collections::HashSet<&str> = all_ids.iter().copied().collect();
    assert_eq!(unique.len(), all_ids.len(), "IDs en double : {all_ids:?}");

    let _ = std::fs::remove_dir_all(&dir);
}
