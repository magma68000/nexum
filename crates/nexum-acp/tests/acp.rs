//! Tests du fil ACP — porte M1 (NX-007, NX-012, NX-013, NX-014, NX-032).
//!
//! Le test joue le client ACP : lignes JSON-RPC brutes sur un transport en
//! mémoire (`Lines`), sans dépendance au TCK.

#![allow(unused_crate_dependencies)]

use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use agent_client_protocol::Lines;
use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema as v1;
use futures::{SinkExt, StreamExt, channel::mpsc};
use nexum_acp::NexumAgent;
use nexum_core::{LeaseAcquisition, Store, now_ms, process_owner};
use nexum_model::mock::{MockProvider, ScriptStep};
use nexum_model::{ModelError, ModelInfo, ModelProvider, ModelRequest, ModelStream};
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

/// Tool « long » mais court (~2 s) : le tour reste `in_progress` le temps
/// d'intercaler une 2ᵉ `session/load` (test F-2).
fn short_sleep_cmd() -> &'static str {
    if cfg!(windows) {
        "ping -n 3 127.0.0.1 > nul"
    } else {
        "sleep 2"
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
    /// Spawne l'agent sur n'importe quel provider (mock scripté, ou provider
    /// de test spécialisé comme `PanicOnceProvider`).
    async fn spawn<P: ModelProvider + 'static>(store: Store, provider: P) -> Self {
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

/// Provider de test (C35) : la 1ʳᵉ complétion panique, les suivantes sont
/// déléguées au mock scripté (la connexion doit survivre au panic).
struct PanicOnceProvider {
    panicked: std::sync::atomic::AtomicBool,
    inner: MockProvider,
}

impl ModelProvider for PanicOnceProvider {
    fn model_info(&self) -> ModelInfo {
        self.inner.model_info()
    }

    fn complete<'a>(
        &'a self,
        request: ModelRequest<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<ModelStream, ModelError>> + Send + 'a>> {
        use std::sync::atomic::Ordering;
        if !self.panicked.swap(true, Ordering::SeqCst) {
            fn panique() -> Result<ModelStream, ModelError> {
                panic!("panic scripté : le provider explose");
            }
            Box::pin(async { panique() })
        } else {
            self.inner.complete(request)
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
    // C12 : la capacité `session/close` est annoncée.
    assert_eq!(
        resp["result"]["agentCapabilities"]["sessionCapabilities"]["close"],
        json!({}),
        "capabilities : {resp}"
    );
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

/// P0-E : une commande shell composée (`&&`, `|`, ... ) ne propose PAS
/// l'option « toujours » (`allow_always` absent des options) ; le vote
/// `allow_once` fait courir l'outil et le tour se termine normalement.
#[tokio::test(flavor = "multi_thread")]
async fn compound_shell_permission_has_no_allow_always_option() {
    let dir = fresh_dir("perm-compound");
    let store = fresh_store("perm-compound").await;
    let steps = vec![
        ScriptStep::ToolCalls(vec![(
            "shell".to_owned(),
            json!({ "command": "echo x && echo y" }),
        )]),
        ScriptStep::Text("ok, c'est fait".to_owned()),
    ];
    let mut h = Harness::spawn(store, MockProvider::new(steps)).await;
    h.initialize().await;
    let sid = h.new_session(&dir).await;
    h.prompt(3, &sid, "compose");

    let _ = h.recv_update_of("tool_call").await;
    let (perm_id, perm) = h.recv_request("session/request_permission").await;
    let options: Vec<String> = perm["options"]
        .as_array()
        .expect("options")
        .iter()
        .map(|o| o["optionId"].as_str().expect("optionId").to_owned())
        .collect();
    assert_eq!(
        options,
        vec!["allow_once", "reject_once"],
        "pas d'option « toujours » pour une commande composée : {perm}"
    );
    h.vote_permission(&perm_id, "allow_once");
    let resp = h.recv_response(3).await;
    assert_eq!(resp["result"]["stopReason"], "end_turn", "réponse : {resp}");
    h.finish().await;
}

/// P0-E : pour une commande simple, l'option « toujours » annonce la portée
/// exacte de la règle qui serait persistée (préfixe = commande complète) ;
/// un vote `allow_always` est accepté et fait courir l'outil.
#[tokio::test(flavor = "multi_thread")]
async fn simple_shell_permission_label_shows_exact_scope() {
    let dir = fresh_dir("perm-scope");
    let store = fresh_store("perm-scope").await;
    let steps = vec![
        ScriptStep::ToolCalls(vec![(
            "shell".to_owned(),
            json!({ "command": "echo nexum-scope" }),
        )]),
        ScriptStep::Text("ok, c'est fait".to_owned()),
    ];
    let mut h = Harness::spawn(store, MockProvider::new(steps)).await;
    h.initialize().await;
    let sid = h.new_session(&dir).await;
    h.prompt(3, &sid, "affiche");

    let _ = h.recv_update_of("tool_call").await;
    let (perm_id, perm) = h.recv_request("session/request_permission").await;
    let always = perm["options"]
        .as_array()
        .expect("options")
        .iter()
        .find(|o| o["optionId"] == "allow_always")
        .expect("option « toujours » présente pour une commande simple");
    let label = always["name"].as_str().expect("libellé de l'option");
    assert!(
        label.contains("préfixe « echo nexum-scope »"),
        "portée exacte attendue dans le libellé : {label}"
    );
    h.vote_permission(&perm_id, "allow_always");
    let resp = h.recv_response(3).await;
    assert_eq!(resp["result"]["stopReason"], "end_turn", "réponse : {resp}");
    h.finish().await;
}

/// P0-E (M3) : cible **vide** (`command` absent des arguments de l'outil
/// `shell`) → l'option « toujours » n'est PAS proposée (une règle `{}` = tout
/// le scope en auto-allow) ; le vote `allow_once` laisse l'appel suivre son
/// cours (échec de dispatch explicite, pas un refus de permission) et aucune
/// règle n'est persistée.
#[tokio::test(flavor = "multi_thread")]
async fn empty_target_permission_has_no_allow_always_option() {
    let dir = fresh_dir("perm-empty");
    let store = fresh_store("perm-empty").await;
    let check_store = store.clone();
    let steps = vec![
        ScriptStep::ToolCalls(vec![("shell".to_owned(), json!({}))]),
        ScriptStep::Text("fin".to_owned()),
    ];
    let mut h = Harness::spawn(store, MockProvider::new(steps)).await;
    h.initialize().await;
    let sid = h.new_session(&dir).await;
    h.prompt(3, &sid, "sans commande");

    let _ = h.recv_update_of("tool_call").await;
    let (perm_id, perm) = h.recv_request("session/request_permission").await;
    let options: Vec<String> = perm["options"]
        .as_array()
        .expect("options")
        .iter()
        .map(|o| o["optionId"].as_str().expect("optionId").to_owned())
        .collect();
    assert_eq!(
        options,
        vec!["allow_once", "reject_once"],
        "pas d'option « toujours » pour une cible vide : {perm}"
    );
    h.vote_permission(&perm_id, "allow_once");
    let resp = h.recv_response(3).await;
    assert_eq!(resp["result"]["stopReason"], "end_turn", "réponse : {resp}");
    let rules = check_store.permission_rules(&sid).await.expect("règles");
    assert!(rules.is_empty(), "aucune règle attendue : {rules:?}");
    h.finish().await;
}

/// C7-ACP : une commande simple (non composée, cible non vide) mais
/// contenant un **secret** (`sk-...` du catalogue de redaction) ne propose
/// PAS l'option « toujours » — on ne persiste jamais une règle d'auto-allow
/// construite sur une chaîne portant un secret. Le vote `allow_once` laisse
/// le tour suivre son cours normalement.
#[tokio::test(flavor = "multi_thread")]
async fn secret_target_permission_has_no_allow_always_option() {
    let dir = fresh_dir("perm-secret");
    let store = fresh_store("perm-secret").await;
    let steps = vec![
        ScriptStep::ToolCalls(vec![(
            "shell".to_owned(),
            json!({ "command": "curl -s -H \"Authorization: Bearer sk-abcDEF1234567890xyz\"" }),
        )]),
        ScriptStep::Text("fin".to_owned()),
    ];
    let mut h = Harness::spawn(store, MockProvider::new(steps)).await;
    h.initialize().await;
    let sid = h.new_session(&dir).await;
    h.prompt(3, &sid, "appelle l'api");

    let _ = h.recv_update_of("tool_call").await;
    let (perm_id, perm) = h.recv_request("session/request_permission").await;
    let options: Vec<String> = perm["options"]
        .as_array()
        .expect("options")
        .iter()
        .map(|o| o["optionId"].as_str().expect("optionId").to_owned())
        .collect();
    assert_eq!(
        options,
        vec!["allow_once", "reject_once"],
        "pas d'option « toujours » pour une cible contenant un secret : {perm}"
    );
    h.vote_permission(&perm_id, "allow_once");
    let resp = h.recv_response(3).await;
    assert_eq!(resp["result"]["stopReason"], "end_turn", "réponse : {resp}");
    h.finish().await;
}

/// QA D4 : un client NON conforme vote `allow_always` (option_id) sur une
/// commande composée malgré l'absence de l'option → la garde moteur
/// downgrade en AllowOnce : l'outil s'exécute et **aucune** règle n'est
/// persistée (défense en profondeur).
#[tokio::test(flavor = "multi_thread")]
async fn nonconforming_allow_always_vote_on_compound_persists_no_rule() {
    let dir = fresh_dir("perm-d4");
    let store = fresh_store("perm-d4").await;
    let check_store = store.clone();
    let steps = vec![
        ScriptStep::ToolCalls(vec![(
            "shell".to_owned(),
            json!({ "command": "echo x && echo y" }),
        )]),
        ScriptStep::Text("ok, c'est fait".to_owned()),
    ];
    let mut h = Harness::spawn(store, MockProvider::new(steps)).await;
    h.initialize().await;
    let sid = h.new_session(&dir).await;
    h.prompt(3, &sid, "compose");

    let _ = h.recv_update_of("tool_call").await;
    let (perm_id, perm) = h.recv_request("session/request_permission").await;
    let options: Vec<String> = perm["options"]
        .as_array()
        .expect("options")
        .iter()
        .map(|o| o["optionId"].as_str().expect("optionId").to_owned())
        .collect();
    assert!(
        !options.contains(&"allow_always".to_owned()),
        "l'option « toujours » ne doit pas être proposée : {perm}"
    );
    // Vote non conforme : l'option était absente, le client répond quand même.
    h.vote_permission(&perm_id, "allow_always");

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
    assert!(saw_done, "l'outil doit s'exécuter (comportement AllowOnce)");
    let rules = check_store.permission_rules(&sid).await.expect("règles");
    assert!(
        rules.is_empty(),
        "aucune règle ne doit être persistée : {rules:?}"
    );
    h.finish().await;
}

/// NX-FU-01 : un `session/load` réhydrate la session (entrée en mémoire +
/// cwd du store) ; le `session/prompt` suivant réussit (pas de `-32002`).
#[tokio::test(flavor = "multi_thread")]
async fn load_then_prompt_succeeds() {
    let dir = fresh_dir("loadprompt");
    let store = fresh_store("loadprompt").await;
    let sid = "s-loadprompt";
    store
        .create_session(sid, dir.to_str().expect("utf-8"), "mock")
        .await
        .expect("create_session");
    store.begin_turn("t1", sid).await.expect("begin_turn");
    store
        .append_message("m1", sid, "t1", 1, "user", "salut", None)
        .await
        .expect("append_message");
    store
        .append_message("m2", sid, "t1", 2, "assistant", "bonjour", Some("mock"))
        .await
        .expect("append_message");
    store
        .record_tool_call("tc1", sid, "t1", 3, "read", "completed", "{}", "none")
        .await
        .expect("record_tool_call");
    store.end_turn("t1", "end_turn").await.expect("end_turn");

    let steps = vec![ScriptStep::Text("toujours là".to_owned())];
    let mut h = Harness::spawn(store, MockProvider::new(steps)).await;
    h.initialize().await;

    // `session/load` : OK, rejeu du message user + assistant.
    let req = v1::LoadSessionRequest::new(v1::SessionId::new(sid), dir.clone());
    let params = serde_json::to_value(&req).expect("sérialise session/load");
    h.send(&request(2, "session/load", params));
    let mut replayed = 0usize;
    loop {
        let msg = h.recv().await;
        if msg.get("id").is_some() {
            assert!(msg.get("error").is_none(), "session/load en erreur : {msg}");
            break;
        }
        assert_eq!(msg["method"], "session/update");
        replayed += 1;
    }
    assert_eq!(replayed, 2, "rejeu incomplet : {replayed} update(s)");

    // `session/prompt` : la session est réhydratée → tour normal, end_turn.
    h.prompt(3, sid, "continue");
    let resp = h.recv_response(3).await;
    assert!(resp.get("error").is_none(), "réponse : {resp}");
    assert_eq!(resp["result"]["stopReason"], "end_turn", "réponse : {resp}");
    h.finish().await;
}

/// NX-FU-01 : un lease valide d'un autre owner → `-32905` avec
/// `data.sessionId` ; ni insert ni rejeu (la première ligne est la réponse).
#[tokio::test(flavor = "multi_thread")]
async fn load_conflict_held_by_other_is_32905() {
    let dir = fresh_dir("loadheld");
    let store = fresh_store("loadheld").await;
    let sid = "s-loadheld";
    store
        .create_session(sid, dir.to_str().expect("utf-8"), "mock")
        .await
        .expect("create_session");
    store.begin_turn("t1", sid).await.expect("begin_turn");
    store
        .append_message("m1", sid, "t1", 1, "user", "salut", None)
        .await
        .expect("append_message");
    store.end_turn("t1", "end_turn").await.expect("end_turn");
    assert_eq!(
        store
            .acquire_lease(sid, "autre-processus", 60_000, now_ms())
            .await
            .expect("acquire_lease"),
        LeaseAcquisition::Acquired
    );

    let mut h = Harness::spawn(store, MockProvider::new(Vec::new())).await;
    h.initialize().await;
    let req = v1::LoadSessionRequest::new(v1::SessionId::new(sid), dir.clone());
    let params = serde_json::to_value(&req).expect("sérialise session/load");
    h.send(&request(3, "session/load", params));
    let msg = h.recv().await;
    assert_eq!(msg["error"]["code"], -32905, "réponse : {msg}");
    assert_eq!(msg["error"]["data"]["sessionId"], sid);
    h.finish().await;
}

/// NX-FU-01 : un lease périmé (process mort) est repris — le `session/load`
/// réussit (steal de l'expiré).
#[tokio::test(flavor = "multi_thread")]
async fn load_expired_lease_then_ok() {
    let dir = fresh_dir("loadexpired");
    let store = fresh_store("loadexpired").await;
    let sid = "s-loadexpired";
    store
        .create_session(sid, dir.to_str().expect("utf-8"), "mock")
        .await
        .expect("create_session");
    store.begin_turn("t1", sid).await.expect("begin_turn");
    store
        .append_message("m1", sid, "t1", 1, "user", "salut", None)
        .await
        .expect("append_message");
    store.end_turn("t1", "end_turn").await.expect("end_turn");
    assert_eq!(
        store
            .acquire_lease(sid, "mort", 1, now_ms())
            .await
            .expect("acquire_lease"),
        LeaseAcquisition::Acquired
    );
    // Le lease (TTL 1 ms) est périmé : le serveur le re-steal.
    tokio::time::sleep(Duration::from_millis(10)).await;

    let mut h = Harness::spawn(store, MockProvider::new(Vec::new())).await;
    h.initialize().await;
    let req = v1::LoadSessionRequest::new(v1::SessionId::new(sid), dir.clone());
    let params = serde_json::to_value(&req).expect("sérialise session/load");
    h.send(&request(3, "session/load", params));
    let resp = h.recv_response(3).await;
    assert!(
        resp.get("error").is_none(),
        "session/load en erreur : {resp}"
    );
    h.finish().await;
}

/// `session/load` sur une session inconnue → `-32002` avec `data.sessionId`.
#[tokio::test(flavor = "multi_thread")]
async fn load_unknown_session_is_32002() {
    let store = fresh_store("loadunknown").await;
    let mut h = Harness::spawn(store, MockProvider::new(Vec::new())).await;
    h.initialize().await;
    let req = v1::LoadSessionRequest::new(v1::SessionId::new("s-inconnu"), PathBuf::from("/tmp"));
    let params = serde_json::to_value(&req).expect("sérialise session/load");
    h.send(&request(3, "session/load", params));
    let resp = h.recv_response(3).await;
    assert_eq!(resp["error"]["code"], -32002, "réponse : {resp}");
    assert_eq!(resp["error"]["data"]["sessionId"], "s-inconnu");
    h.finish().await;
}

/// F-2 : un 2ᵉ `session/load` sur une session DÉJÀ en mémoire (le tour est
/// `in_progress`) ne doit pas déclencher `recover_session` — sinon le tour
/// serait clos `cancelled` dans le store et le tool-call `failed`.
#[tokio::test(flavor = "multi_thread")]
async fn load_active_session_twice_does_not_destroy_turn() {
    let dir = fresh_dir("loadactive");
    let store = fresh_store("loadactive").await;
    let check_store = store.clone();
    let steps = vec![
        ScriptStep::ToolCalls(vec![(
            "shell".to_owned(),
            json!({ "command": short_sleep_cmd() }),
        )]),
        ScriptStep::Text("fin".to_owned()),
    ];
    let mut h = Harness::spawn(store, MockProvider::new(steps)).await;
    h.initialize().await;
    let sid = h.new_session(&dir).await;
    h.prompt(3, &sid, "dors 2 s");

    // Le tool_call est émis avant le vote de permission.
    let _ = h.recv_update_of("tool_call").await;
    let (perm_id, _perm) = h.recv_request("session/request_permission").await;
    h.vote_permission(&perm_id, "allow_once");

    // Pendant le tour (tool ~2 s) : un 2ᵉ `session/load` sur la même session
    // — doit réussir SANS détruire le tour.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let req = v1::LoadSessionRequest::new(v1::SessionId::new(sid.as_str()), dir.clone());
    let params = serde_json::to_value(&req).expect("sérialise session/load");
    h.send(&request(4, "session/load", params));
    loop {
        let msg = h.recv().await;
        if msg.get("id").and_then(Value::as_i64) == Some(4) {
            assert!(msg.get("error").is_none(), "session/load en erreur : {msg}");
            break;
        }
        assert_eq!(msg["method"], "session/update", "message : {msg}");
    }

    // Le prompt finit normalement : `end_turn` (PAS `cancelled`).
    let resp = h.recv_response(3).await;
    assert!(resp.get("error").is_none(), "réponse : {resp}");
    assert_eq!(resp["result"]["stopReason"], "end_turn", "réponse : {resp}");

    // Le tool call shell est `completed` (PAS `failed` — la reprise n'a pas
    // clos le tour).
    let calls = check_store.load_tool_calls(&sid).await.expect("tool_calls");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].status, "completed", "statut : {:?}", calls[0]);
    // Le tour est clos (plus de tour en cours).
    assert!(
        check_store
            .in_progress_turns(&sid)
            .await
            .unwrap()
            .is_empty(),
        "tour encore ouvert après le prompt"
    );
    h.finish().await;
}

/// C10 : un 2ᵉ `session/prompt` pendant un tour en cours reçoit `-32906`
/// (SessionBusy) avec `data.sessionId` ; le 1ᵉʳ tour se termine
/// normalement (`end_turn`).
#[tokio::test(flavor = "multi_thread")]
async fn second_prompt_while_turn_running_gets_busy_error() {
    let dir = fresh_dir("busy");
    let store = fresh_store("busy").await;
    let steps = vec![
        ScriptStep::ToolCalls(vec![(
            "shell".to_owned(),
            json!({ "command": short_sleep_cmd() }),
        )]),
        ScriptStep::Text("fin du premier tour".to_owned()),
    ];
    let mut h = Harness::spawn(store, MockProvider::new(steps)).await;
    h.initialize().await;
    let sid = h.new_session(&dir).await;
    h.prompt(3, &sid, "premier tour (tool ~2 s)");

    let _ = h.recv_update_of("tool_call").await;
    let (perm_id, _perm) = h.recv_request("session/request_permission").await;
    h.vote_permission(&perm_id, "allow_once");

    // Pendant le tour (~2 s) : le 2ᵉ prompt est refusé, sans écraser le
    // token du tour en cours.
    h.prompt(4, &sid, "deuxième prompt concurrent");
    let busy = h.recv_response(4).await;
    assert_eq!(
        busy["error"]["code"], -32906,
        "code SessionBusy attendu : {busy}"
    );
    assert_eq!(busy["error"]["data"]["sessionId"], sid, "busy : {busy}");

    // Le 1ᵉʳ tour se termine normalement.
    let resp = h.recv_response(3).await;
    assert!(resp.get("error").is_none(), "réponse : {resp}");
    assert_eq!(resp["result"]["stopReason"], "end_turn", "réponse : {resp}");
    h.finish().await;
}

/// C10 : après un refus `-32906`, `session/cancel` annule toujours le tour
/// d'origine (le token du tour en cours n'a pas été écrasé).
#[tokio::test(flavor = "multi_thread")]
async fn cancel_still_works_after_refused_prompt() {
    let dir = fresh_dir("busy-cancel");
    let store = fresh_store("busy-cancel").await;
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

    let _ = h.recv_update_of("tool_call").await;
    let (perm_id, _perm) = h.recv_request("session/request_permission").await;
    h.vote_permission(&perm_id, "allow_once");
    tokio::time::sleep(Duration::from_millis(500)).await;

    // 2ᵉ prompt refusé (busy), puis annulation du tour d'origine.
    h.prompt(4, &sid, "refusé");
    let busy = h.recv_response(4).await;
    assert_eq!(busy["error"]["code"], -32906, "réponse : {busy}");

    let cancel = notification(
        "session/cancel",
        serde_json::to_value(v1::CancelNotification::new(v1::SessionId::new(
            sid.as_str(),
        )))
        .expect("sérialise session/cancel"),
    );
    h.send(&cancel);
    let resp = h.recv_response(3).await;
    assert!(resp.get("error").is_none(), "annulation : {resp}");
    assert_eq!(
        resp["result"]["stopReason"], "cancelled",
        "réponse : {resp}"
    );

    // Le tool-call porte un statut final (l'annulation a bien pris).
    let calls = check_store.load_tool_calls(&sid).await.expect("tool_calls");
    assert_eq!(calls.len(), 1);
    assert_ne!(calls[0].status, "in_progress", "statut : {:?}", calls[0]);
    h.finish().await;
}

/// C35 : un panic du provider pendant un tour → réponse d'erreur interne
/// explicite (`data.reason == "panic"`, `data.turnId`), tour clos `error`
/// en store, et la connexion reste utilisable (2ᵉ prompt réussi → le slot
/// cancel a bien été libéré).
#[tokio::test(flavor = "multi_thread")]
async fn panic_in_turn_gets_explicit_internal_error_and_connection_survives() {
    let dir = fresh_dir("panic");
    let store = fresh_store("panic").await;
    let check_store = store.clone();
    let provider = PanicOnceProvider {
        panicked: std::sync::atomic::AtomicBool::new(false),
        inner: MockProvider::new(vec![ScriptStep::Text("la connexion a survécu".to_owned())]),
    };
    let mut h = Harness::spawn(store, provider).await;
    h.initialize().await;
    let sid = h.new_session(&dir).await;
    h.prompt(3, &sid, "fait paniquer le provider");
    let resp = h.recv_response(3).await;
    assert_eq!(
        resp["error"]["code"], -32603,
        "erreur interne attendue : {resp}"
    );
    assert_eq!(resp["error"]["data"]["reason"], "panic", "réponse : {resp}");
    let turn_id = resp["error"]["data"]["turnId"]
        .as_str()
        .expect("turnId dans data")
        .to_owned();
    assert!(!turn_id.is_empty());

    // Le tour est clos `error` en store (best-effort end_turn du handler).
    assert_eq!(
        check_store
            .turn_stop_reason(&turn_id)
            .await
            .expect("turn_stop_reason"),
        Some("error".to_owned()),
        "le tour doit être clos error : {turn_id}"
    );
    assert!(
        check_store
            .in_progress_turns(&sid)
            .await
            .unwrap()
            .is_empty(),
        "aucun tour ne doit rester ouvert"
    );

    // La connexion survit : le 2ᵉ prompt réussit (slot cancel libéré —
    // sinon il aurait reçu -32906).
    h.prompt(4, &sid, "second prompt");
    let resp = h.recv_response(4).await;
    assert!(resp.get("error").is_none(), "réponse : {resp}");
    assert_eq!(resp["result"]["stopReason"], "end_turn", "réponse : {resp}");
    h.finish().await;
}

/// C12 : `session/close` annule le tour en cours, libère le lease
/// (owner-scoped), retire l'entrée en mémoire — et un 2ᵉ `session/load`
/// redevient possible (réhydratation depuis le store).
#[tokio::test(flavor = "multi_thread")]
async fn close_session_cancels_turn_releases_lease_and_removes_entry() {
    let dir = fresh_dir("close");
    let store = fresh_store("close").await;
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
    let _ = h.recv_update_of("tool_call").await;
    let (perm_id, _perm) = h.recv_request("session/request_permission").await;
    h.vote_permission(&perm_id, "allow_once");
    tokio::time::sleep(Duration::from_millis(500)).await;
    // Le lease de la session est bien détenu par CE processus avant close.
    assert!(
        check_store
            .lease_live(&sid, &process_owner(), now_ms())
            .await
            .expect("lease_live"),
        "le lease doit être vivant avant close"
    );

    let close = v1::CloseSessionRequest::new(v1::SessionId::new(sid.as_str()));
    let params = serde_json::to_value(&close).expect("sérialise session/close");
    h.send(&request(5, "session/close", params));

    // Deux réponses attendues (ordre libre) : le close (OK) et le prompt
    // annulé (stopReason `cancelled`).
    let mut got_close = false;
    let mut got_prompt = false;
    for _ in 0..40 {
        let msg = h.recv().await;
        match msg.get("id").and_then(Value::as_i64) {
            Some(5) => {
                assert!(
                    msg.get("error").is_none(),
                    "session/close en erreur : {msg}"
                );
                got_close = true;
            }
            Some(3) => {
                assert_eq!(msg["result"]["stopReason"], "cancelled", "réponse : {msg}");
                got_prompt = true;
            }
            _ => {}
        }
        if got_close && got_prompt {
            break;
        }
    }
    assert!(got_close, "réponse session/close absente");
    assert!(got_prompt, "réponse du prompt annulé absente");

    // Le lease est libéré (owner-scoped) et aucun tour ne reste ouvert.
    assert!(
        !check_store
            .lease_live(&sid, &process_owner(), now_ms())
            .await
            .expect("lease_live"),
        "le lease doit être libéré après close"
    );
    assert!(
        check_store
            .in_progress_turns(&sid)
            .await
            .unwrap()
            .is_empty(),
        "aucun tour ne doit rester ouvert après close"
    );

    // La session est retirée de la mémoire : un 2ᵉ `session/load` est
    // possible (réhydratation depuis le store — les données persistent).
    let req = v1::LoadSessionRequest::new(v1::SessionId::new(sid.as_str()), dir.clone());
    let params = serde_json::to_value(&req).expect("sérialise session/load");
    h.send(&request(6, "session/load", params));
    let resp = h.recv_response(6).await;
    assert!(
        resp.get("error").is_none(),
        "session/load après close : {resp}"
    );
    h.finish().await;
}

/// ACP-3 : un panic pendant un tour répare l'historique (C2) — un état
/// post-panic (assistant portant 2 tool calls sans réponses : c1
/// `completed` avec résultat persisté mais sans message tool, c2
/// `in_progress` sans rien) est réparé PAR LA BRANCHE DE PANIC (le test
/// n'appelle jamais `repair_history` avant les assertions) :
/// - le tour paniqué reste une ERREUR explicite (jamais un succès apparent) ;
/// - le résultat `completed` est préservé, l'appel resté ouvert reçoit le
///   texte terminal ;
/// - réparation idempotente ;
/// - l'historique reconstruit est accepté par le codec (`stored_to_chat`) ;
/// - un nouveau prompt réussit ensuite.
#[tokio::test(flavor = "multi_thread")]
async fn panic_branch_repairs_history_and_next_prompt_succeeds() {
    let dir = fresh_dir("panic-repair");
    let store = fresh_store("panic-repair").await;
    let check_store = store.clone();
    let provider = PanicOnceProvider {
        panicked: std::sync::atomic::AtomicBool::new(false),
        inner: MockProvider::new(vec![ScriptStep::Text("tour suivant réussi".to_owned())]),
    };
    let mut h = Harness::spawn(store, provider).await;
    h.initialize().await;
    let sid = h.new_session(&dir).await;

    // État post-panic simulé — exactement celui laissé par un panic entre
    // la persistance de l'assistant et l'append des réponses tool (chemin
    // mutatif d'un outil, frontière C35) : tour ouvert, assistant avec 2
    // calls, c1 terminé avec résultat persisté mais SANS message tool, c2
    // ouvert sans message.
    check_store
        .begin_turn("t-seed", &sid)
        .await
        .expect("begin_turn");
    let seq = check_store.next_seq(&sid).await.expect("next_seq");
    check_store
        .append_message(
            &format!("{sid}-m-{seq}"),
            &sid,
            "t-seed",
            seq,
            "user",
            "question initiale",
            None,
        )
        .await
        .expect("append user");
    let seq = check_store.next_seq(&sid).await.expect("next_seq");
    let assistant = json!({
        "text": "j'appelle deux outils",
        "calls": [
            {"id": "c1", "name": "fs", "args": {}},
            {"id": "c2", "name": "fs", "args": {}},
        ],
    })
    .to_string();
    check_store
        .append_message(
            &format!("{sid}-m-{seq}"),
            &sid,
            "t-seed",
            seq,
            "assistant",
            &assistant,
            Some("mock"),
        )
        .await
        .expect("append assistant");
    check_store
        .record_tool_call("c1", &sid, "t-seed", 1, "read", "in_progress", "{}", "none")
        .await
        .expect("record c1");
    check_store
        .finish_tool_call("c1", "completed", Some("RÉSULTAT C1 VALIDÉ"))
        .await
        .expect("finish c1");
    check_store
        .record_tool_call("c2", &sid, "t-seed", 2, "read", "in_progress", "{}", "none")
        .await
        .expect("record c2");

    // Prompt → panic du provider → réponse d'erreur explicite.
    h.prompt(3, &sid, "fait paniquer le provider");
    let resp = h.recv_response(3).await;
    assert_eq!(resp["error"]["code"], -32603, "réponse : {resp}");
    assert_eq!(resp["error"]["data"]["reason"], "panic", "réponse : {resp}");
    let turn_id = resp["error"]["data"]["turnId"]
        .as_str()
        .expect("turnId dans data")
        .to_owned();
    assert_eq!(
        check_store
            .turn_stop_reason(&turn_id)
            .await
            .expect("turn_stop_reason"),
        Some("error".to_owned()),
        "le tour paniqué doit être clos error : {turn_id}"
    );

    // Réparation effectuée PAR LA BRANCHE DE PANIC : une réponse par call —
    // c1 porte le résultat validé (jamais remplacé), c2 le texte terminal.
    let msgs = check_store.load_messages(&sid).await.expect("messages");
    let tools: Vec<&nexum_core::StoredMessage> = msgs.iter().filter(|m| m.role == "tool").collect();
    assert_eq!(tools.len(), 2, "une réponse tool par appel : {tools:?}");
    let mut by_id = std::collections::HashMap::new();
    for m in &tools {
        let v: serde_json::Value = serde_json::from_str(&m.content).expect("JSON tool");
        by_id.insert(
            v["tool_call_id"].as_str().expect("tool_call_id").to_owned(),
            v["text"].as_str().expect("text").to_owned(),
        );
    }
    assert_eq!(
        by_id.get("c1").map(String::as_str),
        Some("RÉSULTAT C1 VALIDÉ"),
        "le résultat completed doit être préservé : {by_id:?}"
    );
    assert_eq!(
        by_id.get("c2").map(String::as_str),
        Some("exécution interrompue (crash) ; effet externe incertain"),
        "texte terminal pour l'appel resté ouvert : {by_id:?}"
    );

    // Idempotence : un second passage ne duplique rien.
    assert_eq!(
        check_store.repair_history(&sid).await.expect("repair"),
        0,
        "idempotence"
    );
    let msgs = check_store.load_messages(&sid).await.expect("messages");
    assert_eq!(msgs.iter().filter(|m| m.role == "tool").count(), 2);

    // Historique reconstruit accepté par le codec : chaque message se
    // projette en message modèle, et les deux réponses tool portent les
    // bons ids (contrat d'un provider strict type OpenAI).
    let chat: Vec<_> = msgs
        .iter()
        .filter_map(nexum_core::codec::stored_to_chat)
        .collect();
    assert_eq!(
        chat.len(),
        msgs.len(),
        "tout le message doit se projeter par le codec"
    );
    let tool_ids: Vec<String> = chat.iter().filter_map(|m| m.tool_call_id.clone()).collect();
    assert!(
        tool_ids.contains(&"c1".to_owned()) && tool_ids.contains(&"c2".to_owned()),
        "ids tool dans l'historique reconstruit : {tool_ids:?}"
    );

    // Un nouveau prompt réussit (le provider ne panique qu'une fois) — la
    // session est réutilisable après réparation.
    h.prompt(4, &sid, "second prompt");
    let resp = h.recv_response(4).await;
    assert!(resp.get("error").is_none(), "réponse : {resp}");
    assert_eq!(resp["result"]["stopReason"], "end_turn", "réponse : {resp}");
    h.finish().await;
}
