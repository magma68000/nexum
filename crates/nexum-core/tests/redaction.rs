//! P0-G : redaction aux frontières de persistance — chemin complet.
//!
//! Un tour complet (`TurnEngine`, provider mock) dont le message utilisateur
//! et les arguments d'un tool call `fs` portent des marqueurs synthétiques ;
//! après le tour, le store est relu : les secrets sont absents de
//! `messages.content` et `tool_calls.args` / `result`, les documents JSON
//! (codec, arguments) restent parseables, `[REDACTED]` est présent, et la
//! redaction est idempotente (la sortie d'outil déjà redigée ne change plus).

use std::sync::Arc;

use nexum_core::{
    Budgets, MockProvider, PermissionAsk, PermissionDecision, PermissionGate, Registry, ScriptStep,
    StopReason, Store, ToolCall, TurnConfig, TurnEngine,
};
use serde_json::{Value, json};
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

/// Marqueurs synthétiques (fixtures de test, jamais de vrai secret).
const SK_MARKER: &str = "sk-abcDEF1234567890xyz";
const QUOTED_MARKER: &str = "quoted-secret-9";

/// P0-G : après un tour complet, aucune frontière de persistance du store ne
/// laisse passer les secrets.
#[tokio::test]
async fn secrets_redacted_at_store_boundaries() {
    let tmp = std::env::temp_dir().join(format!("nexum-redaction-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let store_path = tmp.join("redaction.db");
    let store = Store::open(&store_path).await.unwrap();
    store
        .create_session("s1", tmp.to_str().unwrap(), "mock")
        .await
        .unwrap();

    let provider = Arc::new(MockProvider::new(vec![
        ScriptStep::ToolCalls(vec![(
            "fs".to_owned(),
            json!({
                "op": "write",
                "path": "a.txt",
                "content": format!("API_KEY=\"{QUOTED_MARKER}\" et {SK_MARKER}"),
            }),
        )]),
        ScriptStep::Text("fin du tour".to_owned()),
    ]));
    let registry = Arc::new(
        Registry::new()
            .register(nexum_core::FsTool::tool())
            .register(nexum_core::ShellTool::tool()),
    );
    let engine = TurnEngine::new(
        provider,
        registry,
        Arc::new(PermissionGate::new(store.clone())),
        store.clone(),
        Arc::new(AllowAllAsk),
    );

    let cfg = TurnConfig {
        session_id: "s1".into(),
        turn_id: "t1".into(),
        system_prompt: "tu es utile".into(),
        model: "mock".into(),
        cwd: tmp.clone(),
        budgets: Budgets::default(),
        user_message: Some(format!(
            "déploie avec {SK_MARKER} et API_KEY=\"{QUOTED_MARKER}\""
        )),
        compact_pct: 0.85,
        completion: None,
        lease_owner: None,
    };
    let (tx, mut rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let reason = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        engine.run_turn(&cfg, &cancel, tx),
    )
    .await
    .expect("le tour doit se terminer")
    .expect("le tour doit réussir");
    assert_eq!(reason, StopReason::EndTurn);
    // Le channel est drainé pour libérer l'émetteur (fin de tour atteinte).
    while rx.recv().await.is_some() {}

    // 1. Messages : secrets absents partout, `[REDACTED]` présent.
    let msgs = store.load_messages("s1").await.unwrap();
    assert!(msgs.len() >= 3, "messages : {}", msgs.len());
    for m in &msgs {
        assert!(
            !m.content.contains(SK_MARKER),
            "secret visible dans {} : {:?}",
            m.role,
            m.content
        );
        assert!(
            !m.content.contains(QUOTED_MARKER),
            "secret visible dans {} : {:?}",
            m.role,
            m.content
        );
        // Le message assistant est encodé par le codec (string JSON hôte
        // contenant les args échappés) : le document reste parseable.
        if m.role == "assistant" {
            let v: Value = serde_json::from_str(&m.content)
                .expect("message assistant : JSON valide après redaction");
            assert!(v["calls"].is_array(), "codec intact : {v}");
        }
    }
    assert!(
        msgs.iter().any(|m| m.content.contains("[REDACTED]")),
        "marqueur présent dans les messages"
    );

    // 2. Tool-calls : args sans secret, JSON parseable, clé conservée.
    let calls = store.load_tool_calls("s1").await.unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].status, "completed");
    let args = &calls[0].args;
    assert!(!args.contains(SK_MARKER), "secret visible : {args:?}");
    assert!(!args.contains(QUOTED_MARKER), "secret visible : {args:?}");
    assert!(args.contains("[REDACTED]"), "args : {args:?}");
    let v: Value = serde_json::from_str(args).expect("args parseables en JSON après redaction");
    assert_eq!(v["path"], "a.txt");

    // 3. Résultat d'outil : sans secret et déjà redigé côté moteur — la
    // redaction à la frontière ne le change plus (idempotence implicite).
    let args = args.clone();
    let result = calls[0].result.clone().unwrap_or_default();
    assert!(!result.contains(SK_MARKER), "secret visible : {result:?}");
    assert!(
        !result.contains(QUOTED_MARKER),
        "secret visible : {result:?}"
    );
    assert_eq!(
        nexum_store::redact(&result),
        result,
        "la sortie d'outil persistée est stable par redaction"
    );
    assert_eq!(
        nexum_store::redact(&args),
        args,
        "les arguments persistés sont stables par redaction"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}
