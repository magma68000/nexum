//! Tests du fil ACP — porte M1 (NX-007, NX-012, NX-013, NX-014, NX-032).
//!
//! Le test joue le client ACP : lignes JSON-RPC brutes sur un transport en
//! mémoire (`Lines`), sans dépendance au TCK.

#![allow(unused_crate_dependencies)]

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use agent_client_protocol::Lines;
use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema as v1;
use futures::{SinkExt, StreamExt, channel::mpsc};
use nexum_acp::NexumAgent;
use nexum_core::Store;
use nexum_model::mock::{MockProvider, ScriptStep};
use serde_json::{Value, json};
use tokio::time::timeout;

const TIMEOUT: Duration = Duration::from_secs(30);

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn fresh_path(kind: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("nexum-acp-{kind}-{}-{n}", std::process::id()))
}

fn fresh_dir(kind: &str) -> PathBuf {
    let dir = fresh_path(kind);
    let _ = std::fs::create_dir_all(&dir);
    dir
}

async fn fresh_store(kind: &str) -> Store {
    Store::open(fresh_path(&format!("{kind}.sqlite")))
        .await
        .expect("store de test")
}

fn request(id: i64, method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

fn notification(method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "method": method, "params": params })
}

fn long_sleep_cmd() -> &'static str {
    if cfg!(windows) {
        "timeout /t 30 /nobreak >nul"
    } else {
        "sleep 30"
    }
}

/// Règle `allow` sur `fs:read` pour la session (pas de vote de permission
/// dans les tests de streaming ; la voie de vote a son propre test).
async fn allow_fs_read(store: &Store, session_id: &str) {
    store
        .add_permission_rule("r-fs-read", Some(session_id), "fs:read", "{}", "allow")
        .await
        .expect("règle fs:read");
}

/// Une extrémité d'une connexion JSON-RPC newline-délimitée vers l'agent.
struct Harness {
    incoming: mpsc::UnboundedSender<io::Result<String>>,
    outgoing: mpsc::UnboundedReceiver<String>,
    task: tokio::task::JoinHandle<Result<(), agent_client_protocol::Error>>,
}

impl Harness {
    async fn spawn(store: Store, provider: MockProvider) -> Self {
        let agent = NexumAgent::new(store, Arc::new(provider), "mock");
        let (incoming, incoming_rx) = mpsc::unbounded::<io::Result<String>>();
        let (outgoing_tx, outgoing) = mpsc::unbounded::<String>();
        let lines = Lines::new(outgoing_tx.sink_map_err(io::Error::other), incoming_rx);
        let task = tokio::spawn(async move { agent.serve(lines).await });
        Self {
            incoming,
            outgoing,
            task,
        }
    }

    fn send(&self, message: &Value) {
        self.incoming
            .unbounded_send(Ok(message.to_string()))
            .expect("l'agent lit encore le fil");
    }

    async fn recv(&mut self) -> Value {
        let line = timeout(TIMEOUT, self.outgoing.next())
            .await
            .expect("l'agent doit répondre en temps utile")
            .expect("l'agent a fermé le fil");
        serde_json::from_str(&line).expect("l'agent écrit du JSON")
    }

    /// Ligne suivante jusqu'à la réponse (ou erreur) portant l'id donné.
    async fn recv_response(&mut self, id: i64) -> Value {
        loop {
            let msg = self.recv().await;
            if msg.get("id").and_then(Value::as_i64) == Some(id) {
                return msg;
            }
        }
    }

    /// Ligne suivante jusqu'à un `session/update` ; tout le reste est une erreur.
    async fn recv_update(&mut self) -> Value {
        loop {
            let msg = self.recv().await;
            match msg.get("method").and_then(Value::as_str) {
                Some("session/update") => return msg["params"]["update"].clone(),
                Some(m) => panic!("message inattendu avant l'update : {m} {msg}"),
                None => panic!("réponse inattendue avant l'update : {msg}"),
            }
        }
    }

    /// Un `session/update` de type `kind` (les `usage_update` et deltas de
    /// texte intercalés sont tolérés — ordre du moteur).
    async fn recv_update_of(&mut self, kind: &str) -> Value {
        loop {
            let u = self.recv_update().await;
            match u["sessionUpdate"].as_str().expect("tag sessionUpdate") {
                k if k == kind => return u,
                "usage_update" | "agent_message_chunk" => {}
                other => panic!("update inattendue avant {kind} : {other}"),
            }
        }
    }

    /// Ligne suivante jusqu'à la requête agent→client `method`.
    ///
    /// L'id est conservé tel quel (le SDK génère des ids UUID en string).
    async fn recv_request(&mut self, method: &str) -> (Value, Value) {
        loop {
            let msg = self.recv().await;
            match (
                msg.get("method").and_then(Value::as_str),
                msg.get("id").cloned(),
            ) {
                (Some(m), Some(id)) if m == method => return (id, msg["params"].clone()),
                (Some("session/update"), None) => {}
                _ => panic!("message inattendu avant la requête {method} : {msg}"),
            }
        }
    }

    async fn initialize(&mut self) {
        let params = serde_json::to_value(v1::InitializeRequest::new(ProtocolVersion::V1))
            .expect("sérialise initialize");
        self.send(&request(1, "initialize", params));
        let resp = self.recv_response(1).await;
        assert!(resp.get("error").is_none(), "initialize en erreur : {resp}");
    }

    async fn new_session(&mut self, cwd: &Path) -> String {
        let params =
            serde_json::to_value(v1::NewSessionRequest::new(cwd)).expect("sérialise session/new");
        self.send(&request(2, "session/new", params));
        let resp = self.recv_response(2).await;
        assert!(
            resp.get("error").is_none(),
            "session/new en erreur : {resp}"
        );
        resp["result"]["sessionId"]
            .as_str()
            .expect("sessionId dans la réponse")
            .to_owned()
    }

    fn prompt(&self, id: i64, session_id: &str, text: &str) {
        let req = v1::PromptRequest::new(
            v1::SessionId::new(session_id),
            vec![v1::ContentBlock::Text(v1::TextContent::new(text))],
        );
        let params = serde_json::to_value(&req).expect("sérialise session/prompt");
        self.send(&request(id, "session/prompt", params));
    }

    fn vote_permission(&self, id: &Value, option: &str) {
        let resp = v1::RequestPermissionResponse::new(v1::RequestPermissionOutcome::Selected(
            v1::SelectedPermissionOutcome::new(option.to_owned()),
        ));
        let result = serde_json::to_value(&resp).expect("sérialise le vote");
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "result": result }));
    }

    async fn finish(mut self) {
        drop(self.incoming);
        match timeout(Duration::from_secs(10), &mut self.task).await {
            Ok(Ok(Ok(()))) => {}
            other => panic!("la tâche agent n'a pas terminé proprement : {other:?}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn initialize_reports_capabilities() {
    let store = fresh_store("init").await;
    let mut h = Harness::spawn(store, MockProvider::new(Vec::new())).await;
    let params = serde_json::to_value(v1::InitializeRequest::new(ProtocolVersion::V1))
        .expect("sérialise initialize");
    h.send(&request(1, "initialize", params));
    let resp = h.recv_response(1).await;
    assert_eq!(resp["result"]["protocolVersion"], 1);
    assert_eq!(resp["result"]["agentCapabilities"]["loadSession"], true);
    assert_eq!(resp["result"]["agentInfo"]["name"], "nexum");
    h.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn prompt_unknown_session_is_32002() {
    let store = fresh_store("unknown").await;
    let mut h = Harness::spawn(store, MockProvider::new(Vec::new())).await;
    h.initialize().await;
    h.prompt(3, "s-inconnu", "salut");
    let resp = h.recv_response(3).await;
    assert_eq!(resp["error"]["code"], -32002, "réponse : {resp}");
    assert_eq!(resp["error"]["data"]["sessionId"], "s-inconnu");
    h.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn full_turn_streams_tool_usage_and_end_turn() {
    // NX-013 : un tour complet (mock) produit chunks, tool_calls, résultat,
    // usage — et le store porte la trace complète.
    let dir = fresh_dir("fullturn");
    std::fs::write(dir.join("hello.txt"), "salut le monde").expect("écrit le fichier");
    let store = fresh_store("fullturn").await;
    let check_store = store.clone();
    let steps = vec![
        ScriptStep::ToolCalls(vec![(
            "fs".to_owned(),
            json!({ "op": "read", "path": "hello.txt" }),
        )]),
        ScriptStep::Text("Fichier lu, tout va bien.".to_owned()),
    ];
    let mut h = Harness::spawn(store, MockProvider::new(steps)).await;
    h.initialize().await;
    let sid = h.new_session(&dir).await;
    allow_fs_read(&check_store, &sid).await;
    h.prompt(3, &sid, "Lis hello.txt");

    let mut kinds = Vec::new();
    let mut tool_started = false;
    let mut tool_finished = false;
    let mut saw_agent_text = false;
    let mut saw_usage = false;
    loop {
        let msg = h.recv().await;
        if let Some(_id) = msg.get("id") {
            // Réponse finale du prompt.
            assert_eq!(msg["result"]["stopReason"], "end_turn", "réponse : {msg}");
            break;
        }
        assert_eq!(msg["method"], "session/update", "message : {msg}");
        let u = &msg["params"]["update"];
        let kind = u["sessionUpdate"]
            .as_str()
            .expect("tag sessionUpdate")
            .to_owned();
        match kind.as_str() {
            "tool_call" => {
                assert_eq!(u["toolCallId"], "call-mock-1");
                assert_eq!(u["status"], "in_progress");
                assert_eq!(u["rawInput"]["op"], "read");
                tool_started = true;
            }
            "tool_call_update" => {
                assert_eq!(u["toolCallId"], "call-mock-1");
                assert_eq!(u["status"], "completed");
                tool_finished = true;
            }
            "agent_message_chunk" => {
                let text = u["content"]["text"].as_str().unwrap_or("");
                saw_agent_text |= text.contains("Fichier lu");
            }
            "usage_update" => {
                saw_usage = true;
            }
            other => panic!("update inattendue : {other}"),
        }
        kinds.push(kind);
    }
    assert!(tool_started, "tool_call absent du flux : {kinds:?}");
    assert!(tool_finished, "tool_call_update absent : {kinds:?}");
    assert!(saw_agent_text, "texte agent absent : {kinds:?}");
    assert!(saw_usage, "usage_update absent : {kinds:?}");
    let i_start = kinds
        .iter()
        .position(|k| k == "tool_call")
        .expect("tool_call");
    let i_end = kinds
        .iter()
        .position(|k| k == "tool_call_update")
        .expect("tool_call_update");
    assert!(i_start < i_end, "l'update finale doit suivre le tool_call");

    // Trace store : l'appel d'outil a un statut final + résultat (NX-010).
    let calls = check_store.load_tool_calls(&sid).await.expect("tool_calls");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].id, "call-mock-1");
    assert_eq!(calls[0].status, "completed");
    assert!(
        calls[0]
            .result
            .as_deref()
            .unwrap_or("")
            .contains("salut le monde"),
        "résultat du read : {:?}",
        calls[0].result
    );
    h.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn budget_exhaustion_is_32901() {
    // NX-007 : 25 itérations (max_turns par défaut) → erreur -32901.
    let dir = fresh_dir("budget");
    std::fs::write(dir.join("f.txt"), "x").expect("écrit le fichier");
    let store = fresh_store("budget").await;
    let steps = (0..25)
        .map(|_| {
            ScriptStep::ToolCalls(vec![(
                "fs".to_owned(),
                json!({ "op": "read", "path": "f.txt" }),
            )])
        })
        .collect();
    let mut h = Harness::spawn(store.clone(), MockProvider::new(steps)).await;
    h.initialize().await;
    let sid = h.new_session(&dir).await;
    allow_fs_read(&store, &sid).await;
    h.prompt(3, &sid, "lis encore");
    let resp = h.recv_response(3).await;
    assert_eq!(resp["error"]["code"], -32901, "réponse : {resp}");
    h.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_mid_turn_is_cancelled_stop_reason() {
    // NX-014 : `session/cancel` en cours de tour → stop reason `cancelled`,
    // aucune erreur -32xxx, statut final écrit (NX-010).
    let dir = fresh_dir("cancel");
    let store = fresh_store("cancel").await;
    let check_store = store.clone();
    let steps = vec![
        ScriptStep::ToolCalls(vec![(
            "shell".to_owned(),
            json!({ "command": long_sleep_cmd() }),
        )]),
        ScriptStep::Text("jamais atteint".to_owned()),
    ];
    let mut h = Harness::spawn(store, MockProvider::new(steps)).await;
    h.initialize().await;
    let sid = h.new_session(&dir).await;
    h.prompt(3, &sid, "dors");

    // Le tool_call est émis avant le vote de permission.
    let _ = h.recv_update_of("tool_call").await;
    // Le gate (sans règle) interroge le client.
    let (perm_id, perm) = h.recv_request("session/request_permission").await;
    assert_eq!(perm["toolCall"]["toolCallId"], "call-mock-1");
    h.vote_permission(&perm_id, "allow_once");

    // L'outil (sleep 30) tourne ; on annule le tour.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let cancel = notification(
        "session/cancel",
        serde_json::to_value(v1::CancelNotification::new(v1::SessionId::new(
            sid.as_str(),
        )))
        .expect("sérialise session/cancel"),
    );
    h.send(&cancel);
    let resp = h.recv_response(3).await;
    assert!(
        resp.get("error").is_none(),
        "annulation : aucune erreur JSON-RPC attendue : {resp}"
    );
    assert_eq!(
        resp["result"]["stopReason"], "cancelled",
        "réponse : {resp}"
    );

    // NX-010 : le tool-call porte un statut final dans le store.
    let calls = check_store.load_tool_calls(&sid).await.expect("tool_calls");
    assert_eq!(calls.len(), 1);
    assert_ne!(calls[0].status, "in_progress", "statut : {:?}", calls[0]);
    h.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn jsonrpc_cancel_returns_32800() {
    // NX-014 : `$/cancel_request` (annulation JSON-RPC) → erreur -32800,
    // émise sans attendre la fin du tour ; le tour est arrêté.
    let dir = fresh_dir("jrpc-cancel");
    let store = fresh_store("jrpc-cancel").await;
    let check_store = store.clone();
    let steps = vec![
        ScriptStep::ToolCalls(vec![(
            "shell".to_owned(),
            json!({ "command": long_sleep_cmd() }),
        )]),
        ScriptStep::Text("jamais atteint".to_owned()),
    ];
    let mut h = Harness::spawn(store, MockProvider::new(steps)).await;
    h.initialize().await;
    let sid = h.new_session(&dir).await;
    h.prompt(3, &sid, "dors encore");

    let _ = h.recv_update_of("tool_call").await;
    let (perm_id, _perm) = h.recv_request("session/request_permission").await;
    h.vote_permission(&perm_id, "allow_once");
    tokio::time::sleep(Duration::from_millis(500)).await;

    h.send(&json!({
        "jsonrpc": "2.0",
        "method": "$/cancel_request",
        "params": { "requestId": 3 }
    }));
    let resp = h.recv_response(3).await;
    assert_eq!(resp["error"]["code"], -32800, "réponse : {resp}");

    // Le tour a été arrêté proprement : statut final dans le store.
    let calls = check_store.load_tool_calls(&sid).await.expect("tool_calls");
    assert_eq!(calls.len(), 1);
    assert_ne!(calls[0].status, "in_progress", "statut : {:?}", calls[0]);
    h.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn load_replays_history_in_seq_order() {
    // NX-012 : un `load` sur une session de 20 messages rejoue l'historique
    // dans l'ordre `seq`.
    let dir = fresh_dir("load");
    let store = fresh_store("load").await;
    let sid = "s-load";
    store
        .create_session(sid, dir.to_str().expect("utf-8"), "mock")
        .await
        .expect("create_session");
    store.begin_turn("t-load", sid).await.expect("begin_turn");
    for i in 0..20 {
        let role = if i % 2 == 0 { "user" } else { "assistant" };
        let content = format!("{role} message {i}");
        store
            .append_message(
                &format!("m-{}", i + 1),
                sid,
                "t-load",
                i as i64 + 1,
                role,
                &content,
                None,
            )
            .await
            .expect("append_message");
    }
    let mut h = Harness::spawn(store, MockProvider::new(Vec::new())).await;
    h.initialize().await;
    let req = v1::LoadSessionRequest::new(v1::SessionId::new(sid), dir.clone());
    let params = serde_json::to_value(&req).expect("sérialise session/load");
    h.send(&request(3, "session/load", params));

    let mut seen = Vec::new();
    loop {
        let msg = h.recv().await;
        if let Some(_id) = msg.get("id") {
            assert!(msg.get("error").is_none(), "session/load en erreur : {msg}");
            break;
        }
        assert_eq!(msg["method"], "session/update");
        let u = &msg["params"]["update"];
        match u["sessionUpdate"].as_str().expect("tag") {
            "user_message_chunk" => seen.push((
                "user",
                u["content"]["text"].as_str().unwrap_or("").to_owned(),
            )),
            "agent_message_chunk" => seen.push((
                "agent",
                u["content"]["text"].as_str().unwrap_or("").to_owned(),
            )),
            other => panic!("update inattendue au rejeu : {other}"),
        }
    }
    assert_eq!(seen.len(), 20, "rejeu incomplet : {seen:?}");
    for (i, (tag, text)) in seen.iter().enumerate() {
        // user_message_chunk → "user", gent_message_chunk → "agent".
        let expected_tag = if i % 2 == 0 { "user" } else { "agent" };
        let stored_role = if i % 2 == 0 { "user" } else { "assistant" };
        assert_eq!(*tag, expected_tag, "ordre du rejeu : {seen:?}");
        assert_eq!(text, &format!("{stored_role} message {i}"));
    }
    h.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn permission_vote_allow_once_runs_tool() {
    // NX-032 : sans règle, le gate envoie `session/request_permission` ;
    // le vote `allow_once` fait courir l'outil, le tour se termine.
    let dir = fresh_dir("perm");
    let store = fresh_store("perm").await;
    let steps = vec![
        ScriptStep::ToolCalls(vec![(
            "shell".to_owned(),
            json!({ "command": "echo nexum-perm" }),
        )]),
        ScriptStep::Text("ok, c'est fait".to_owned()),
    ];
    let mut h = Harness::spawn(store, MockProvider::new(steps)).await;
    h.initialize().await;
    let sid = h.new_session(&dir).await;
    h.prompt(3, &sid, "dis bonjour à la shell");

    let _ = h.recv_update_of("tool_call").await;
    let (perm_id, perm) = h.recv_request("session/request_permission").await;
    assert_eq!(perm["toolCall"]["toolCallId"], "call-mock-1");
    let options: Vec<String> = perm["options"]
        .as_array()
        .expect("options")
        .iter()
        .map(|o| o["optionId"].as_str().expect("optionId").to_owned())
        .collect();
    assert_eq!(options, vec!["allow_once", "allow_always", "reject_once"]);
    h.vote_permission(&perm_id, "allow_once");

    let mut saw_done = false;
    loop {
        let msg = h.recv().await;
        if let Some(_id) = msg.get("id") {
            assert_eq!(msg["result"]["stopReason"], "end_turn", "réponse : {msg}");
            break;
        }
        let u = &msg["params"]["update"];
        if u["sessionUpdate"] == "tool_call_update"
            && u["toolCallId"] == "call-mock-1"
            && u["status"] == "completed"
        {
            saw_done = true;
        }
    }
    assert!(saw_done, "tool_call_update completed absent");
    h.finish().await;
}
