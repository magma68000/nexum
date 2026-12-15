//! P0-G: redaction at the persistence boundaries — full path.
//!
//! A full turn (`TurnEngine`, mock provider) whose user message and the
//! arguments of an `fs` tool call carry synthetic markers; after the turn,
//! the store is re-read: the secrets are absent from `messages.content`
//! and `tool_calls.args` / `result`, the JSON documents (codec, arguments)
//! remain parseable, `[REDACTED]` is present, and redaction is idempotent
//! (an already redacted tool output no longer changes).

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

/// Synthetic markers (test fixtures, never a real secret).
const SK_MARKER: &str = "sk-abcDEF1234567890xyz";
const QUOTED_MARKER: &str = "quoted-secret-9";

/// P0-G: after a full turn, no store persistence boundary lets the secrets
/// through.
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
                "content": format!("API_KEY=\"{QUOTED_MARKER}\" and {SK_MARKER}"),
            }),
        )]),
        ScriptStep::Text("end of turn".to_owned()),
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
        system_prompt: "you are helpful".into(),
        model: "mock".into(),
        cwd: tmp.clone(),
        budgets: Budgets::default(),
        user_message: Some(format!(
            "deploy with {SK_MARKER} and API_KEY=\"{QUOTED_MARKER}\""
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
    .expect("the turn must finish")
    .expect("the turn must succeed");
    assert_eq!(reason, StopReason::EndTurn);
    // The channel is drained to free the sender (turn end reached).
    while rx.recv().await.is_some() {}

    // 1. Messages: secrets absent everywhere, `[REDACTED]` present.
    let msgs = store.load_messages("s1").await.unwrap();
    assert!(msgs.len() >= 3, "messages : {}", msgs.len());
    for m in &msgs {
        assert!(
            !m.content.contains(SK_MARKER),
            "secret visible in {}: {:?}",
            m.role,
            m.content
        );
        assert!(
            !m.content.contains(QUOTED_MARKER),
            "secret visible in {}: {:?}",
            m.role,
            m.content
        );
        // The assistant message is encoded by the codec (host JSON string
        // containing the escaped args): the document stays parseable.
        if m.role == "assistant" {
            let v: Value = serde_json::from_str(&m.content)
                .expect("assistant message: valid JSON after redaction");
            assert!(v["calls"].is_array(), "codec intact : {v}");
        }
    }
    assert!(
        msgs.iter().any(|m| m.content.contains("[REDACTED]")),
        "marker present in messages"
    );

    // 2. Tool calls: args without secret, JSON parseable, key preserved.
    let calls = store.load_tool_calls("s1").await.unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].status, "completed");
    let args = &calls[0].args;
    assert!(!args.contains(SK_MARKER), "secret visible : {args:?}");
    assert!(!args.contains(QUOTED_MARKER), "secret visible : {args:?}");
    assert!(args.contains("[REDACTED]"), "args : {args:?}");
    let v: Value = serde_json::from_str(args).expect("args parseable as JSON after redaction");
    assert_eq!(v["path"], "a.txt");

    // 3. Tool result: without secret and already redacted on the engine
    // side — the boundary redaction no longer changes it (implicit
    // idempotency).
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
        "persisted tool output is redaction-stable"
    );
    assert_eq!(
        nexum_store::redact(&args),
        args,
        "persisted arguments are redaction-stable"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}
