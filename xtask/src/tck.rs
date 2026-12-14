//! ACP TCK (NX-018) — conformance kit.
//!
//! Drives the Nexum agent (`nexum-acp`) as an ACP client and asserts the
//! §7.1 / §7.5 properties of the spec: first over an **in-memory**
//! connection (22 scenarios), then over a **real stdio transport**
//! (`nexum --acp` spawned — see `tck_stdio`). Produces:
//! - an MD report `target/tck/tck-report.md` (overridden by the
//!   `NEXUM_TCK_REPORT_DIR` environment variable; lists the known gaps —
//!   the official TCK is experimental);
//! - a JSON report `target/tck/report.json`;
//! - an exit code `0` only if there is **no failure** and **no scenario
//!   not run** (the known gaps, referenced by issue, are listed but do
//!   not fail the gate).

use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use agent_client_protocol::Lines;
use agent_client_protocol::v1::schema as v1;
use futures::channel::mpsc;
use futures::{SinkExt, StreamExt};
use nexum_acp::{NexumAgent, codes};
use nexum_core::Store;
use nexum_model::mock::{MockProvider, ScriptStep};
use serde_json::{Value, json};
use tokio::time::timeout;

const TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) type ScenResult = Result<(), String>;
type BoxFut = Pin<Box<dyn Future<Output = ScenResult> + Send>>;

static COUNTER: AtomicU32 = AtomicU32::new(0);

// --------------------------------------------------------------------------
// Scenarios
// --------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Status {
    Pass,
    Fail,
    Gap,
    /// Not run (e.g. binary missing for the stdio transport) — never
    /// counted as a « pass ».
    NotRun,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
            Self::Gap => "écart",
            Self::NotRun => "non exécuté",
        }
    }
}

struct Scenario {
    id: &'static str,
    description: &'static str,
    /// Reference issue if the scenario is a known gap (not implemented).
    gap: Option<&'static str>,
}

pub(crate) struct ScenarioResult {
    pub(crate) id: &'static str,
    pub(crate) description: &'static str,
    pub(crate) status: Status,
    pub(crate) detail: Option<String>,
}

/// Section of the report (in-memory, stdio transport…).
pub(crate) struct Section {
    pub(crate) name: &'static str,
    pub(crate) results: Vec<ScenarioResult>,
}

fn gap(id: &'static str, description: &'static str, issue: &'static str) -> Scenario {
    Scenario {
        id,
        description,
        gap: Some(issue),
    }
}

// --------------------------------------------------------------------------
// Harness (ACP client on an in-memory connection — same wire as the tests)
// --------------------------------------------------------------------------

pub(crate) fn check(cond: bool, msg: impl Into<String>) -> ScenResult {
    if cond { Ok(()) } else { Err(msg.into()) }
}

pub(crate) fn fresh_path(kind: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("nexum-tck-{kind}-{}-{n}", std::process::id()))
}

pub(crate) fn fresh_dir(kind: &str) -> PathBuf {
    let dir = fresh_path(kind);
    std::fs::create_dir_all(&dir).expect("crée le répertoire de test");
    dir
}

async fn fresh_store(kind: &str) -> Store {
    Store::open(fresh_path(&format!("{kind}.sqlite")))
        .await
        .expect("store de test")
}

pub(crate) fn request(id: i64, method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

fn notification(method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "method": method, "params": params })
}

fn sleep_cmd() -> &'static str {
    if cfg!(windows) {
        "timeout /t 30 /nobreak >nul"
    } else {
        "sleep 30"
    }
}

async fn allow_fs_read(store: &Store, session_id: &str) {
    store
        .add_permission_rule("r-fs-read", Some(session_id), "fs:read", "{}", "allow")
        .await
        .expect("règle fs:read");
}

async fn allow_fs_write(store: &Store, session_id: &str) {
    store
        .add_permission_rule("r-fs-write", Some(session_id), "fs:write", "{}", "allow")
        .await
        .expect("règle fs:write");
}

async fn allow_shell(store: &Store, session_id: &str) {
    store
        .add_permission_rule("r-shell", Some(session_id), "shell", "{}", "allow")
        .await
        .expect("règle shell");
}

struct Harness {
    incoming: mpsc::UnboundedSender<io::Result<String>>,
    outgoing: mpsc::UnboundedReceiver<String>,
    task: tokio::task::JoinHandle<Result<(), agent_client_protocol::Error>>,
}

impl Harness {
    async fn spawn(store: Store, provider: MockProvider) -> Self {
        Self::spawn_perm(store, provider, None).await
    }

    /// Like `spawn`, with a permission voting delay (NX-015).
    async fn spawn_perm(
        store: Store,
        provider: MockProvider,
        perm_timeout: Option<Duration>,
    ) -> Self {
        let mut agent = NexumAgent::new(store, Arc::new(provider), "mock");
        if let Some(t) = perm_timeout {
            agent = agent.with_permission_timeout(t);
        }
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

    async fn recv(&mut self) -> Result<Value, String> {
        let line = timeout(TIMEOUT, self.outgoing.next())
            .await
            .map_err(|_| "l'agent n'a pas répondu en temps utile")?
            .ok_or_else(|| "l'agent a fermé le fil".to_owned())?;
        serde_json::from_str(&line).map_err(|e| format!("l'agent n'écrit pas du JSON : {e}"))
    }

    async fn recv_response(&mut self, id: i64) -> Result<Value, String> {
        loop {
            let msg = self.recv().await?;
            if msg.get("id").and_then(Value::as_i64) == Some(id) {
                return Ok(msg);
            }
        }
    }

    /// A `session/update` of type `kind`; interleaved `usage_update`,
    /// deltas and `$/cancel_request` are tolerated (engine/SDK ordering).
    async fn recv_update_of(&mut self, kind: &str, max: usize) -> Result<Value, String> {
        for _ in 0..max {
            let msg = self.recv().await?;
            match (msg.get("method").and_then(Value::as_str), msg.get("id")) {
                (Some("session/update"), None) => {
                    let u = &msg["params"]["update"];
                    match u["sessionUpdate"]
                        .as_str()
                        .ok_or("tag sessionUpdate absent")?
                    {
                        k if k == kind => return Ok(u.clone()),
                        "usage_update" | "agent_message_chunk" => {}
                        other => return Err(format!("update inattendue avant {kind} : {other}")),
                    }
                }
                // JSON-RPC cancellation of an agent→client request (the SDK
                // emits it when the agent abandons the request, e.g. the
                // NX-015 timeout).
                (Some("$/cancel_request"), None) => {}
                (Some(m), Some(id)) => {
                    return Err(format!(
                        "requête inattendue avant l'update {kind} : {m} (id {id})"
                    ));
                }
                _ => return Err(format!("message inattendu avant l'update {kind} : {msg}")),
            }
        }
        Err(format!("aucune update {kind} dans les {max} messages"))
    }

    /// The agent→client request `method` (id kept as-is: UUID string).
    async fn recv_request(&mut self, method: &str, max: usize) -> Result<(Value, Value), String> {
        for _ in 0..max {
            let msg = self.recv().await?;
            match (msg.get("method").and_then(Value::as_str), msg.get("id")) {
                (Some(m), Some(id)) if m == method => {
                    return Ok((id.clone(), msg["params"].clone()));
                }
                (Some("session/update"), None) => {}
                // JSON-RPC cancellation (same as `recv_update_of`).
                (Some("$/cancel_request"), None) => {}
                _ => {
                    return Err(format!(
                        "message inattendu avant la requête {method} : {msg}"
                    ));
                }
            }
        }
        Err(format!("aucune requête {method} dans les {max} messages"))
    }

    async fn initialize(&mut self, protocol_version: Value) -> Result<Value, String> {
        self.initialize_caps(protocol_version, json!({})).await
    }

    /// `initialize` with client capabilities (NX-016).
    async fn initialize_caps(
        &mut self,
        protocol_version: Value,
        caps: Value,
    ) -> Result<Value, String> {
        let params = json!({ "protocolVersion": protocol_version, "clientCapabilities": caps });
        self.send(&request(1, "initialize", params));
        let resp = self.recv_response(1).await?;
        if let Some(e) = resp.get("error") {
            return Err(format!("initialize en erreur : {e}"));
        }
        Ok(resp)
    }

    async fn new_session(&mut self, cwd: &Path) -> Result<String, String> {
        let params =
            serde_json::to_value(v1::NewSessionRequest::new(cwd)).expect("sérialise session/new");
        self.send(&request(2, "session/new", params));
        let resp = self.recv_response(2).await?;
        if let Some(e) = resp.get("error") {
            return Err(format!("session/new en erreur : {e}"));
        }
        resp["result"]["sessionId"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| format!("pas de sessionId dans la réponse : {resp}"))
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

    /// `cancelled` vote (turn cancellation during the request, §7.5).
    fn vote_cancelled(&self, id: &Value) {
        let resp = v1::RequestPermissionResponse::new(v1::RequestPermissionOutcome::Cancelled);
        let result = serde_json::to_value(&resp).expect("sérialise le vote");
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "result": result }));
    }

    /// Answers an agent→client request (`fs/*`, `terminal/*` — NX-016).
    fn respond_client(&self, id: &Value, result: Value) {
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "result": result }));
    }

    fn cancel_notification(&self, session_id: &str) {
        let params =
            serde_json::to_value(v1::CancelNotification::new(v1::SessionId::new(session_id)))
                .expect("sérialise session/cancel");
        self.send(&notification("session/cancel", params));
    }

    async fn finish(mut self) {
        drop(self.incoming);
        let _ = timeout(Duration::from_secs(10), &mut self.task).await;
    }
}

// --------------------------------------------------------------------------
// Scenario implementations
// --------------------------------------------------------------------------

fn init_last_supported_version() -> BoxFut {
    Box::pin(async move {
        let store = fresh_store("init1").await;
        let mut h = Harness::spawn(store, MockProvider::new(Vec::new())).await;
        let resp = h.initialize(json!(1)).await?;
        let r = check(
            resp["result"]["protocolVersion"] == 1,
            format!("protocolVersion attendu 1, reçu : {resp}"),
        );
        h.finish().await;
        r
    })
}

fn init_unknown_version_never_errors() -> BoxFut {
    // §7.1: unsupported requested version → the last supported version,
    // never a version error (the client would disconnect then).
    Box::pin(async move {
        let store = fresh_store("init2").await;
        let mut h = Harness::spawn(store, MockProvider::new(Vec::new())).await;
        let resp = h.initialize(json!(999)).await?;
        let r = check(
            resp["result"]["protocolVersion"] == 1,
            format!(
                "version non supportée : il faut répondre 1 (dernière supportée), reçu : {resp}"
            ),
        );
        h.finish().await;
        r
    })
}

fn init_advertises_agent_capabilities() -> BoxFut {
    Box::pin(async move {
        let store = fresh_store("init3").await;
        let mut h = Harness::spawn(store, MockProvider::new(Vec::new())).await;
        let resp = h.initialize(json!(1)).await?;
        let caps = &resp["result"]["agentCapabilities"];
        check(
            caps["loadSession"] == true,
            format!("loadSession absent : {resp}"),
        )?;
        check(
            caps["promptCapabilities"]["embeddedContext"] == true,
            format!("promptCapabilities.embeddedContext absent : {resp}"),
        )?;
        check(
            resp["result"]["agentInfo"]["name"] == "nexum",
            format!("agentInfo.name != nexum : {resp}"),
        )?;
        h.finish().await;
        Ok(())
    })
}

fn session_new_returns_id() -> BoxFut {
    Box::pin(async move {
        let store = fresh_store("new").await;
        let dir = fresh_dir("new");
        let mut h = Harness::spawn(store, MockProvider::new(Vec::new())).await;
        h.initialize(json!(1)).await?;
        let sid = h.new_session(&dir).await?;
        let r = check(!sid.is_empty(), "sessionId vide");
        h.finish().await;
        r
    })
}

fn prompt_unknown_session_is_32002() -> BoxFut {
    Box::pin(async move {
        let store = fresh_store("unknown").await;
        let mut h = Harness::spawn(store, MockProvider::new(Vec::new())).await;
        h.initialize(json!(1)).await?;
        h.prompt(3, "s-inconnu", "salut");
        let resp = h.recv_response(3).await?;
        let r = check(
            resp["error"]["code"] == -32002 && resp["error"]["data"]["sessionId"] == "s-inconnu",
            format!("-32002 + data.sessionId attendus, reçu : {resp}"),
        );
        h.finish().await;
        r
    })
}

fn unknown_method_is_32601() -> BoxFut {
    Box::pin(async move {
        let store = fresh_store("meth").await;
        let mut h = Harness::spawn(store, MockProvider::new(Vec::new())).await;
        h.initialize(json!(1)).await?;
        h.send(&request(9, "bogus/method", json!({})));
        let resp = h.recv_response(9).await?;
        let r = check(
            resp["error"]["code"] == -32601,
            format!("code attendu -32601, reçu : {resp}"),
        );
        h.finish().await;
        r
    })
}

fn full_turn_streams_tool_calls_and_usage() -> BoxFut {
    Box::pin(async move {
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
        h.initialize(json!(1)).await?;
        let sid = h.new_session(&dir).await?;
        allow_fs_read(&check_store, &sid).await;
        h.prompt(3, &sid, "Lis hello.txt");

        let mut kinds: Vec<String> = Vec::new();
        let mut saw_agent_text = false;
        let resp = loop {
            let msg = h.recv().await?;
            if msg.get("id").is_some() {
                break msg;
            }
            let u = &msg["params"]["update"];
            let kind = u["sessionUpdate"]
                .as_str()
                .ok_or("tag sessionUpdate absent")?;
            kinds.push(kind.to_owned());
            match kind {
                "tool_call" => {}
                "tool_call_update" => {
                    check(
                        u["status"] == "completed",
                        format!("statut final attendu completed : {u}"),
                    )?;
                }
                "agent_message_chunk" => {
                    let text = u["content"]["text"].as_str().unwrap_or("");
                    saw_agent_text |= text.contains("Fichier lu");
                }
                "usage_update" => {}
                other => {
                    h.finish().await;
                    return Err(format!("update inattendue : {other}"));
                }
            }
        };
        check(
            resp.get("error").is_none() && resp["result"]["stopReason"] == "end_turn",
            format!("réponse du prompt : {resp}"),
        )?;
        let i_call = kinds
            .iter()
            .position(|k| k == "tool_call")
            .ok_or("tool_call absent du flux")?;
        let i_update = kinds
            .iter()
            .position(|k| k == "tool_call_update")
            .ok_or("tool_call_update absent du flux")?;
        check(
            i_call < i_update,
            format!("l'update finale doit suivre le tool_call : {kinds:?}"),
        )?;
        check(
            kinds.iter().any(|k| k == "usage_update"),
            format!("usage_update absent du flux : {kinds:?}"),
        )?;
        check(saw_agent_text, format!("texte agent absent : {kinds:?}"))?;
        // Store trace: the tool call has a final status + result (NX-010).
        let calls = check_store
            .load_tool_calls(&sid)
            .await
            .expect("tool_calls du store");
        check(
            calls.len() == 1,
            format!("trace : {} tool_calls", calls.len()),
        )?;
        check(
            calls[0].status == "completed",
            format!("statut trace : {:?}", calls[0]),
        )?;
        h.finish().await;
        Ok(())
    })
}

fn cancel_mid_turn_is_clean() -> BoxFut {
    // §7.5: cancellation → stop reason `cancelled`, no error, all
    // unfinished tool calls receive their final `tool_call_update`.
    Box::pin(async move {
        let dir = fresh_dir("cancel");
        let store = fresh_store("cancel").await;
        let check_store = store.clone();
        let steps = vec![
            ScriptStep::ToolCalls(vec![(
                "shell".to_owned(),
                json!({ "command": sleep_cmd() }),
            )]),
            ScriptStep::Text("jamais atteint".to_owned()),
        ];
        let mut h = Harness::spawn(store, MockProvider::new(steps)).await;
        h.initialize(json!(1)).await?;
        let sid = h.new_session(&dir).await?;
        h.prompt(3, &sid, "dors");
        h.recv_update_of("tool_call", 20).await?;
        let (perm_id, _perm) = h.recv_request("session/request_permission", 20).await?;
        h.vote_permission(&perm_id, "allow_once");
        tokio::time::sleep(Duration::from_millis(500)).await;
        h.cancel_notification(&sid);
        let resp = h.recv_response(3).await?;
        check(
            resp.get("error").is_none(),
            format!("annulation en erreur : {resp}"),
        )?;
        let r = check(
            resp["result"]["stopReason"] == "cancelled",
            format!("stopReason attendu cancelled : {resp}"),
        );
        // Final status written in the store (NX-010).
        let calls = check_store
            .load_tool_calls(&sid)
            .await
            .expect("tool_calls du store");
        let r = check(
            calls.len() == 1 && calls[0].status != "in_progress",
            format!("statut final manquant : {calls:?}"),
        )
        .and(r);
        h.finish().await;
        r
    })
}

fn cancelled_tool_maps_to_failed_with_explicit_content() -> BoxFut {
    // §7.5: on the ACP wire, `cancelled` → `failed` with explicit content,
    // emitted before the cancellation response.
    Box::pin(async move {
        let dir = fresh_dir("cancelmap");
        let store = fresh_store("cancelmap").await;
        let steps = vec![ScriptStep::ToolCalls(vec![(
            "shell".to_owned(),
            json!({ "command": sleep_cmd() }),
        )])];
        let mut h = Harness::spawn(store, MockProvider::new(steps)).await;
        h.initialize(json!(1)).await?;
        let sid = h.new_session(&dir).await?;
        h.prompt(3, &sid, "dors encore");
        h.recv_update_of("tool_call", 20).await?;
        let (perm_id, _perm) = h.recv_request("session/request_permission", 20).await?;
        h.vote_permission(&perm_id, "allow_once");
        tokio::time::sleep(Duration::from_millis(500)).await;
        h.cancel_notification(&sid);

        // The tool's final update arrives before the cancellation response.
        let update = h.recv_update_of("tool_call_update", 20).await?;
        check(
            update["status"] == "failed",
            format!("statut volée attendu failed : {update}"),
        )?;
        let content = update["content"][0]["content"]["text"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        check(
            content.contains("annul"),
            format!("contenu explicite d'annulation attendu : {content:?}"),
        )?;
        let resp = h.recv_response(3).await?;
        let r = check(
            resp["result"]["stopReason"] == "cancelled",
            format!("réponse : {resp}"),
        );
        h.finish().await;
        r
    })
}

fn jsonrpc_cancel_pending_is_32800() -> BoxFut {
    Box::pin(async move {
        let dir = fresh_dir("jrpc");
        let store = fresh_store("jrpc").await;
        let steps = vec![ScriptStep::ToolCalls(vec![(
            "shell".to_owned(),
            json!({ "command": sleep_cmd() }),
        )])];
        let mut h = Harness::spawn(store, MockProvider::new(steps)).await;
        h.initialize(json!(1)).await?;
        let sid = h.new_session(&dir).await?;
        h.prompt(3, &sid, "dors une dernière fois");
        h.recv_update_of("tool_call", 20).await?;
        let (perm_id, _perm) = h.recv_request("session/request_permission", 20).await?;
        h.vote_permission(&perm_id, "allow_once");
        tokio::time::sleep(Duration::from_millis(500)).await;
        h.send(&json!({
            "jsonrpc": "2.0",
            "method": "$/cancel_request",
            "params": { "requestId": 3 }
        }));
        let resp = h.recv_response(3).await?;
        let r = check(
            resp["error"]["code"] == -32800,
            format!("code attendu -32800, reçu : {resp}"),
        );
        h.finish().await;
        r
    })
}

fn budget_exhausted_is_32901() -> BoxFut {
    Box::pin(async move {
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
        h.initialize(json!(1)).await?;
        let sid = h.new_session(&dir).await?;
        allow_fs_read(&store, &sid).await;
        h.prompt(3, &sid, "lis encore");
        let resp = h.recv_response(3).await?;
        let r = check(
            resp["error"]["code"] == -32901,
            format!("code attendu -32901, reçu : {resp}"),
        );
        h.finish().await;
        r
    })
}

fn permission_allow_once_runs_tool() -> BoxFut {
    Box::pin(async move {
        let dir = fresh_dir("perm-allow");
        let store = fresh_store("perm-allow").await;
        let steps = vec![
            ScriptStep::ToolCalls(vec![(
                "shell".to_owned(),
                json!({ "command": "echo nexum-tck" }),
            )]),
            ScriptStep::Text("ok, c'est fait".to_owned()),
        ];
        let mut h = Harness::spawn(store, MockProvider::new(steps)).await;
        h.initialize(json!(1)).await?;
        let sid = h.new_session(&dir).await?;
        h.prompt(3, &sid, "dis bonjour à la shell");
        h.recv_update_of("tool_call", 20).await?;
        let (perm_id, perm) = h.recv_request("session/request_permission", 20).await?;
        check(
            perm["toolCall"]["toolCallId"] == "call-mock-1",
            format!("toolCall manquant dans la requête : {perm}"),
        )?;
        let options: Vec<String> = perm["options"]
            .as_array()
            .ok_or("options absentes")?
            .iter()
            .map(|o| o["optionId"].as_str().expect("optionId").to_owned())
            .collect();
        check(
            options == vec!["allow_once", "allow_always", "reject_once"],
            format!("options inattendues : {options:?}"),
        )?;
        h.vote_permission(&perm_id, "allow_once");

        let mut saw_done = false;
        let resp = loop {
            let msg = h.recv().await?;
            if msg.get("id").is_some() {
                break msg;
            }
            let u = &msg["params"]["update"];
            if u["sessionUpdate"] == "tool_call_update" && u["status"] == "completed" {
                saw_done = true;
            }
        };
        check(saw_done, "tool_call_update completed absent")?;
        check(
            resp["result"]["stopReason"] == "end_turn",
            format!("réponse : {resp}"),
        )?;
        h.finish().await;
        Ok(())
    })
}

fn permission_reject_fails_tool_with_explicit_content() -> BoxFut {
    Box::pin(async move {
        let dir = fresh_dir("perm-deny");
        let store = fresh_store("perm-deny").await;
        let steps = vec![
            ScriptStep::ToolCalls(vec![(
                "shell".to_owned(),
                json!({ "command": "echo jamais-execute" }),
            )]),
            ScriptStep::Text("très bien".to_owned()),
        ];
        let mut h = Harness::spawn(store, MockProvider::new(steps)).await;
        h.initialize(json!(1)).await?;
        let sid = h.new_session(&dir).await?;
        h.prompt(3, &sid, "essaie la shell");
        h.recv_update_of("tool_call", 20).await?;
        let (perm_id, _perm) = h.recv_request("session/request_permission", 20).await?;
        h.vote_permission(&perm_id, "reject_once");
        let update = h.recv_update_of("tool_call_update", 20).await?;
        check(
            update["status"] == "failed",
            format!("statut volée attendu failed : {update}"),
        )?;
        let content = update["content"][0]["content"]["text"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        let r = check(
            content.contains("refus"),
            format!("contenu explicite de refus attendu : {content:?}"),
        );
        h.finish().await;
        r
    })
}

fn permission_timeout_denies_with_notice() -> BoxFut {
    // NX-015: no vote before the deadline → `deny` + notice (explicit
    // content of the refused tool); the turn continues without error.
    Box::pin(async move {
        let dir = fresh_dir("perm-timeout");
        let store = fresh_store("perm-timeout").await;
        let steps = vec![
            ScriptStep::ToolCalls(vec![(
                "fs".to_owned(),
                json!({ "op": "read", "path": "f.txt" }),
            )]),
            ScriptStep::Text("sans vote, on n'avance pas plus loin".to_owned()),
        ];
        let mut h = Harness::spawn_perm(
            store,
            MockProvider::new(steps),
            Some(Duration::from_millis(1)),
        )
        .await;
        h.initialize(json!(1)).await?;
        let sid = h.new_session(&dir).await?;
        h.prompt(3, &sid, "lis sans vote");
        h.recv_update_of("tool_call", 20).await?;
        let (_perm_id, _perm) = h.recv_request("session/request_permission", 20).await?;
        // No vote: the agent must resolve the request on its own (timeout → deny).
        let update = h.recv_update_of("tool_call_update", 20).await?;
        check(
            update["status"] == "failed",
            format!("statut failed attendu après timeout : {update}"),
        )?;
        let content = update["content"][0]["content"]["text"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        check(
            content.contains("refus"),
            format!("contenu explicite de refus (notice) attendu : {content:?}"),
        )?;
        let resp = h.recv_response(3).await?;
        let r = check(
            resp.get("error").is_none() && resp["result"]["stopReason"] == "end_turn",
            format!("réponse du prompt après timeout : {resp}"),
        );
        h.finish().await;
        r
    })
}

fn permission_cancelled_outcome_no_error() -> BoxFut {
    // NX-015: `cancelled` vote (turn cancellation during the request) →
    // `deny`, no `-32xxx` error.
    Box::pin(async move {
        let dir = fresh_dir("perm-cancelled");
        let store = fresh_store("perm-cancelled").await;
        let steps = vec![
            ScriptStep::ToolCalls(vec![(
                "fs".to_owned(),
                json!({ "op": "read", "path": "f.txt" }),
            )]),
            ScriptStep::Text("annulé".to_owned()),
        ];
        let mut h = Harness::spawn(store, MockProvider::new(steps)).await;
        h.initialize(json!(1)).await?;
        let sid = h.new_session(&dir).await?;
        h.prompt(3, &sid, "annule la demande");
        h.recv_update_of("tool_call", 20).await?;
        let (perm_id, _perm) = h.recv_request("session/request_permission", 20).await?;
        h.vote_cancelled(&perm_id);
        let update = h.recv_update_of("tool_call_update", 20).await?;
        check(
            update["status"] == "failed",
            format!("statut failed attendu après vote cancelled : {update}"),
        )?;
        let resp = h.recv_response(3).await?;
        let r = check(
            resp.get("error").is_none() && resp["result"]["stopReason"] == "end_turn",
            format!("aucune erreur attendue après vote cancelled : {resp}"),
        );
        h.finish().await;
        r
    })
}

fn permission_double_vote_resolved_once() -> BoxFut {
    // NX-015: double vote → the first vote wins, the tool runs **once**;
    // the second vote (same id) is ignored (request already resolved).
    Box::pin(async move {
        let dir = fresh_dir("perm-double");
        let store = fresh_store("perm-double").await;
        let check_store = store.clone();
        std::fs::write(dir.join("f.txt"), "contenu").expect("écrit le fichier");
        let steps = vec![
            ScriptStep::ToolCalls(vec![(
                "fs".to_owned(),
                json!({ "op": "read", "path": "f.txt" }),
            )]),
            ScriptStep::Text("lu".to_owned()),
        ];
        let mut h = Harness::spawn(store, MockProvider::new(steps)).await;
        h.initialize(json!(1)).await?;
        let sid = h.new_session(&dir).await?;
        h.prompt(3, &sid, "double vote");
        h.recv_update_of("tool_call", 20).await?;
        let (perm_id, _perm) = h.recv_request("session/request_permission", 20).await?;
        h.vote_permission(&perm_id, "allow_once");
        tokio::time::sleep(Duration::from_millis(200)).await;
        // Second vote, same id: the request is already resolved.
        h.vote_permission(&perm_id, "reject_once");
        let resp = h.recv_response(3).await?;
        check(
            resp.get("error").is_none() && resp["result"]["stopReason"] == "end_turn",
            format!("réponse après double vote : {resp}"),
        )?;
        let calls = check_store
            .load_tool_calls(&sid)
            .await
            .expect("tool_calls du store");
        let r = check(
            calls.len() == 1 && calls[0].status == "completed",
            format!("l'outil a dû courir exactement une fois (completed) : {calls:?}"),
        );
        h.finish().await;
        r
    })
}

fn client_fs_read_delegated() -> BoxFut {
    // NX-016: `fs.readTextFile` capability declared →
    // `fs/read_text_file` request to the client; the local content (set
    // dressing) does not appear.
    Box::pin(async move {
        let dir = fresh_dir("caps-read");
        let store = fresh_store("caps-read").await;
        let check_store = store.clone();
        std::fs::write(dir.join("hello.txt"), "contenu local (décor)").expect("écrit le fichier");
        let steps = vec![
            ScriptStep::ToolCalls(vec![(
                "fs".to_owned(),
                json!({ "op": "read", "path": "hello.txt" }),
            )]),
            ScriptStep::Text("lu côté client".to_owned()),
        ];
        let mut h = Harness::spawn(store, MockProvider::new(steps)).await;
        h.initialize_caps(json!(1), json!({ "fs": { "readTextFile": true } }))
            .await?;
        let sid = h.new_session(&dir).await?;
        allow_fs_read(&check_store, &sid).await;
        h.prompt(3, &sid, "lis hello.txt");
        h.recv_update_of("tool_call", 20).await?;
        let (req_id, params) = h.recv_request("fs/read_text_file", 20).await?;
        check(
            params["sessionId"] == sid,
            format!("sessionId manquant dans la requête client : {params}"),
        )?;
        check(
            params["path"]
                .as_str()
                .is_some_and(|p| p.ends_with("hello.txt")),
            format!("chemin absolu attendu : {params}"),
        )?;
        h.respond_client(&req_id, json!({ "content": "contenu côté client" }));
        let update = h.recv_update_of("tool_call_update", 20).await?;
        check(
            update["status"] == "completed",
            format!("statut completed attendu : {update}"),
        )?;
        let calls = check_store
            .load_tool_calls(&sid)
            .await
            .expect("tool_calls du store");
        check(
            calls.len() == 1
                && calls[0].status == "completed"
                && calls[0]
                    .result
                    .as_deref()
                    .is_some_and(|r| r.contains("contenu côté client"))
                && !calls[0]
                    .result
                    .as_deref()
                    .is_some_and(|r| r.contains("décor")),
            format!("résultat client attendu dans la trace (pas le local) : {calls:?}"),
        )?;
        let resp = h.recv_response(3).await?;
        let r = check(
            resp.get("error").is_none() && resp["result"]["stopReason"] == "end_turn",
            format!("réponse : {resp}"),
        );
        h.finish().await;
        r
    })
}

fn client_fs_write_delegated() -> BoxFut {
    // NX-016: `fs.writeTextFile` capability declared →
    // `fs/write_text_file` request to the client; the local disk is
    // untouched.
    Box::pin(async move {
        let dir = fresh_dir("caps-write");
        let store = fresh_store("caps-write").await;
        let steps = vec![
            ScriptStep::ToolCalls(vec![(
                "fs".to_owned(),
                json!({ "op": "write", "path": "note.txt", "content": "bonjour le client" }),
            )]),
            ScriptStep::Text("écrit côté client".to_owned()),
        ];
        let check_store = store.clone();
        let mut h = Harness::spawn(store, MockProvider::new(steps)).await;
        h.initialize_caps(json!(1), json!({ "fs": { "writeTextFile": true } }))
            .await?;
        let sid = h.new_session(&dir).await?;
        allow_fs_write(&check_store, &sid).await;
        h.prompt(3, &sid, "écris note.txt");
        h.recv_update_of("tool_call", 20).await?;
        let (req_id, params) = h.recv_request("fs/write_text_file", 20).await?;
        check(
            params["content"] == "bonjour le client",
            format!("content manquant dans la requête client : {params}"),
        )?;
        h.respond_client(&req_id, json!({}));
        let update = h.recv_update_of("tool_call_update", 20).await?;
        check(
            update["status"] == "completed",
            format!("statut completed attendu : {update}"),
        )?;
        check(
            !dir.join("note.txt").exists(),
            "le fichier ne doit pas être écrit en local (délégation)",
        )?;
        let resp = h.recv_response(3).await?;
        let r = check(
            resp.get("error").is_none() && resp["result"]["stopReason"] == "end_turn",
            format!("réponse : {resp}"),
        );
        h.finish().await;
        r
    })
}

fn client_terminal_delegated() -> BoxFut {
    // NX-016: `terminal` capability declared → execution in a client
    // terminal (create → wait_for_exit → output → release); no local PTY.
    Box::pin(async move {
        let dir = fresh_dir("caps-term");
        let store = fresh_store("caps-term").await;
        let check_store = store.clone();
        let steps = vec![
            ScriptStep::ToolCalls(vec![(
                "shell".to_owned(),
                json!({ "command": "echo ping" }),
            )]),
            ScriptStep::Text("ping reçu".to_owned()),
        ];
        let mut h = Harness::spawn(store, MockProvider::new(steps)).await;
        h.initialize_caps(json!(1), json!({ "terminal": true }))
            .await?;
        let sid = h.new_session(&dir).await?;
        allow_shell(&check_store, &sid).await;
        h.prompt(3, &sid, "dis ping");
        h.recv_update_of("tool_call", 20).await?;
        let (create_id, create) = h.recv_request("terminal/create", 20).await?;
        let bin = if cfg!(windows) { "cmd" } else { "sh" };
        check(
            create["command"] == bin,
            format!("binaire shell attendu : {create}"),
        )?;
        let flag = if cfg!(windows) { "/C" } else { "-c" };
        let args: Vec<String> = create["args"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .filter_map(|a| a.as_str().map(str::to_owned))
            .collect();
        check(
            args == vec![flag.to_owned(), "echo ping".to_owned()],
            format!("args attendus [flag, command] : {args:?}"),
        )?;
        h.respond_client(&create_id, json!({ "terminalId": "term-1" }));
        let (wait_id, wait) = h.recv_request("terminal/wait_for_exit", 20).await?;
        check(
            wait["terminalId"] == "term-1",
            format!("terminalId attendu : {wait}"),
        )?;
        h.respond_client(&wait_id, json!({ "exitCode": 0 }));
        let (out_id, _out) = h.recv_request("terminal/output", 20).await?;
        h.respond_client(&out_id, json!({ "output": "ping\n", "truncated": false }));
        let (rel_id, _rel) = h.recv_request("terminal/release", 20).await?;
        h.respond_client(&rel_id, json!({}));
        let update = h.recv_update_of("tool_call_update", 20).await?;
        check(
            update["status"] == "completed",
            format!("statut completed attendu : {update}"),
        )?;
        let calls = check_store
            .load_tool_calls(&sid)
            .await
            .expect("tool_calls du store");
        check(
            calls.len() == 1
                && calls[0].status == "completed"
                && calls[0]
                    .result
                    .as_deref()
                    .is_some_and(|r| r.contains("ping")),
            format!("sortie du terminal client attendue dans la trace : {calls:?}"),
        )?;
        let resp = h.recv_response(3).await?;
        let r = check(
            resp.get("error").is_none() && resp["result"]["stopReason"] == "end_turn",
            format!("réponse : {resp}"),
        );
        h.finish().await;
        r
    })
}

fn local_backend_without_caps() -> BoxFut {
    // NX-016: no capability declared → local backend; no `fs/*` /
    // `terminal/*` request goes to the client (any unexpected request
    // fails the harness).
    Box::pin(async move {
        let dir = fresh_dir("caps-none");
        let store = fresh_store("caps-none").await;
        let check_store = store.clone();
        std::fs::write(dir.join("hello.txt"), "contenu local").expect("écrit le fichier");
        let steps = vec![
            ScriptStep::ToolCalls(vec![(
                "fs".to_owned(),
                json!({ "op": "read", "path": "hello.txt" }),
            )]),
            ScriptStep::Text("lu localement".to_owned()),
        ];
        let mut h = Harness::spawn(store, MockProvider::new(steps)).await;
        h.initialize(json!(1)).await?; // clientCapabilities: {}
        let sid = h.new_session(&dir).await?;
        allow_fs_read(&check_store, &sid).await;
        h.prompt(3, &sid, "lis hello.txt");
        h.recv_update_of("tool_call", 20).await?;
        let update = h.recv_update_of("tool_call_update", 20).await?;
        check(
            update["status"] == "completed",
            format!("statut completed attendu : {update}"),
        )?;
        let calls = check_store
            .load_tool_calls(&sid)
            .await
            .expect("tool_calls du store");
        check(
            calls.len() == 1
                && calls[0]
                    .result
                    .as_deref()
                    .is_some_and(|r| r.contains("contenu local")),
            format!("contenu local attendu dans la trace : {calls:?}"),
        )?;
        let resp = h.recv_response(3).await?;
        let r = check(
            resp.get("error").is_none() && resp["result"]["stopReason"] == "end_turn",
            format!("réponse : {resp}"),
        );
        h.finish().await;
        r
    })
}

fn load_replays_history_in_seq_order() -> BoxFut {
    Box::pin(async move {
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
        h.initialize(json!(1)).await?;
        let req = v1::LoadSessionRequest::new(v1::SessionId::new(sid), dir.clone());
        let params = serde_json::to_value(&req).expect("sérialise session/load");
        h.send(&request(3, "session/load", params));

        let mut seen = Vec::new();
        let resp = loop {
            let msg = h.recv().await?;
            if msg.get("id").is_some() {
                break msg;
            }
            let u = &msg["params"]["update"];
            match u["sessionUpdate"].as_str().ok_or("tag absent")? {
                "user_message_chunk" => seen.push((
                    "user",
                    u["content"]["text"].as_str().unwrap_or("").to_owned(),
                )),
                "agent_message_chunk" => seen.push((
                    "agent",
                    u["content"]["text"].as_str().unwrap_or("").to_owned(),
                )),
                other => {
                    h.finish().await;
                    return Err(format!("update inattendue au rejeu : {other}"));
                }
            }
        };
        check(
            resp.get("error").is_none(),
            format!("session/load en erreur : {resp}"),
        )?;
        check(
            seen.len() == 20,
            format!("rejeu incomplet : {}", seen.len()),
        )?;
        for (i, (tag, text)) in seen.iter().enumerate() {
            let expected_tag = if i % 2 == 0 { "user" } else { "agent" };
            let stored_role = if i % 2 == 0 { "user" } else { "assistant" };
            check(
                *tag == expected_tag,
                format!("ordre du rejeu ({i}) : {seen:?}"),
            )?;
            check(
                *text == format!("{stored_role} message {i}"),
                format!("contenu du rejeu ({i}) : {text:?}"),
            )?;
        }
        h.finish().await;
        Ok(())
    })
}

/// §7.5: the Nexum custom codes are outside the reserved ranges
/// (`-32768..-32000` and `-32899..-32800`).
fn custom_codes_outside_reserved_ranges() -> BoxFut {
    Box::pin(async move {
        // `nexum-acp` constants (single source of the §7.5 codes) rather
        // than duplicated literals.
        for code in [
            codes::BUDGET_EXHAUSTED,
            codes::POLICY_DENIED,
            codes::FILE_LOCKED,
            codes::PROVIDER_ERROR,
            codes::SESSION_HELD,
        ] {
            check(
                !(-32768i32..=-32000).contains(&code) && !(-32899i32..=-32800).contains(&code),
                format!("code {code} dans une plage réservée"),
            )?;
        }
        Ok(())
    })
}

// --------------------------------------------------------------------------
// Launch + report
// --------------------------------------------------------------------------

struct ScenRunner {
    id: &'static str,
    description: &'static str,
    run: fn() -> BoxFut,
}

fn runner(id: &'static str, description: &'static str, f: fn() -> BoxFut) -> ScenRunner {
    ScenRunner {
        id,
        description,
        run: f,
    }
}

fn runners() -> Vec<ScenRunner> {
    vec![
        runner(
            "init-last-supported-version",
            "initialize répond la version demandée si supportée (§7.1)",
            init_last_supported_version,
        ),
        runner(
            "init-unknown-version-never-errors",
            "version non supportée → dernière version supportée, jamais une erreur (§7.1)",
            init_unknown_version_never_errors,
        ),
        runner(
            "init-advertises-agent-capabilities",
            "agentCapabilities : loadSession + promptCapabilities.embeddedContext (§7.1)",
            init_advertises_agent_capabilities,
        ),
        runner(
            "session-new-returns-id",
            "session/new crée une session et renvoie son identifiant",
            session_new_returns_id,
        ),
        runner(
            "prompt-unknown-session-32002",
            "session/prompt inconnue → -32002 avec data.sessionId (§7.5)",
            prompt_unknown_session_is_32002,
        ),
        runner(
            "unknown-method-32601",
            "méthode inconnue → -32601 (§7.5)",
            unknown_method_is_32601,
        ),
        runner(
            "full-turn-streams-tool-calls-and-usage",
            "un tour : tool_call → tool_call_update, chunks, usage, end_turn ; trace store (§7.1, NX-010)",
            full_turn_streams_tool_calls_and_usage,
        ),
        runner(
            "cancel-mid-turn-is-clean",
            "session/cancel → stopReason cancelled, sans erreur, statuts finaux (§7.5)",
            cancel_mid_turn_is_clean,
        ),
        runner(
            "cancelled-tool-failed-explicit-content",
            "tool annulé → failed à la volée + contenu explicite, avant la réponse (§7.5)",
            cancelled_tool_maps_to_failed_with_explicit_content,
        ),
        runner(
            "jsonrpc-cancel-pending-32800",
            "annulation JSON-RPC d'une demande en attente → -32800 (§7.5)",
            jsonrpc_cancel_pending_is_32800,
        ),
        runner(
            "budget-exhausted-32901",
            "budget de tours épuisé → -32901 (§7.5)",
            budget_exhausted_is_32901,
        ),
        runner(
            "permission-allow-once-runs-tool",
            "request_permission : options, vote allow_once → l'outil court (NX-015/NX-032)",
            permission_allow_once_runs_tool,
        ),
        runner(
            "permission-reject-fails-tool-explicit",
            "vote reject_once → tool failed + contenu explicite de refus (§7.5)",
            permission_reject_fails_tool_with_explicit_content,
        ),
        runner(
            "permission-timeout-denies-with-notice",
            "request_permission sans vote avant le délai → deny + notice (NX-015)",
            permission_timeout_denies_with_notice,
        ),
        runner(
            "permission-cancelled-outcome-no-error",
            "vote cancelled → deny, sans erreur -32xxx (NX-015)",
            permission_cancelled_outcome_no_error,
        ),
        runner(
            "permission-double-vote-resolved-once",
            "double vote → le premier vote gagne, l'outil court une fois (NX-015)",
            permission_double_vote_resolved_once,
        ),
        runner(
            "client-fs-read-delegated",
            "capacité fs.readTextFile → fs/read_text_file au client (NX-016)",
            client_fs_read_delegated,
        ),
        runner(
            "client-fs-write-delegated",
            "capacité fs.writeTextFile → fs/write_text_file au client, pas de disque local (NX-016)",
            client_fs_write_delegated,
        ),
        runner(
            "client-terminal-delegated",
            "capacité terminal → terminal/create,wait_for_exit,output,release (NX-016)",
            client_terminal_delegated,
        ),
        runner(
            "local-backend-without-caps",
            "aucune capacité → backend local, aucune requête client (NX-016)",
            local_backend_without_caps,
        ),
        runner(
            "load-replays-seq-order",
            "session/load rejoue 20 messages dans l'ordre seq (NX-012)",
            load_replays_history_in_seq_order,
        ),
        runner(
            "custom-codes-outside-reserved-ranges",
            "codes custom -32901..-32905 hors des plages réservées (§7.5)",
            custom_codes_outside_reserved_ranges,
        ),
    ]
}

fn known_gaps() -> Vec<Scenario> {
    vec![gap(
        "plan-updates",
        "chaque changement d'état d'un artifact plan/request émet une mise à jour plan (le producteur d'artifacts plan/request arrive avec NX-071, M5)",
        "NX-017",
    )]
}

/// Report directory: `target/tck` under the workspace root by default,
/// overridden by the `NEXUM_TCK_REPORT_DIR` environment variable.
fn report_dir_for(workspace: &Path, env: Option<&std::ffi::OsStr>) -> PathBuf {
    match env {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => workspace.join("target").join("tck"),
    }
}

fn report_dir(workspace: &Path) -> PathBuf {
    report_dir_for(
        workspace,
        std::env::var_os("NEXUM_TCK_REPORT_DIR").as_deref(),
    )
}

/// Global totals over all sections.
fn count_status(sections: &[Section], want: Status) -> usize {
    sections
        .iter()
        .flat_map(|s| s.results.iter())
        .filter(|r| r.status == want)
        .count()
}

/// Writes the JSON report (`report.json`) and the MD report
/// (`tck-report.md`) under the report directory. Returns the MD path or a
/// clean error — the scenarios' verdict is independent of the report's
/// write success.
fn write_reports(sections: &[Section]) -> Result<PathBuf, String> {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("racine du workspace");
    let generated = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let n_pass = count_status(sections, Status::Pass);
    let n_fail = count_status(sections, Status::Fail);
    let n_gap = count_status(sections, Status::Gap);
    let n_notrun = count_status(sections, Status::NotRun);
    let gate = n_fail == 0 && n_notrun == 0;

    // JSON report (machine).
    let report = json!({
        "generated_at": generated,
        "protocol": "ACP v1 (agent-client-protocol 5.8.0)",
        "summary": {
            "pass": n_pass,
            "fail": n_fail,
            "gaps": n_gap,
            "not_run": n_notrun,
            "gate": gate,
        },
        "sections": sections.iter().map(|s| json!({
            "name": s.name,
            "summary": {
                "pass": s.results.iter().filter(|r| r.status == Status::Pass).count(),
                "fail": s.results.iter().filter(|r| r.status == Status::Fail).count(),
                "gaps": s.results.iter().filter(|r| r.status == Status::Gap).count(),
                "not_run": s.results.iter().filter(|r| r.status == Status::NotRun).count(),
            },
            "scenarios": s.results.iter().map(|r| json!({
                "id": r.id,
                "description": r.description,
                "status": r.status.as_str(),
                "detail": r.detail,
            })).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
    });
    let dir = report_dir(workspace);
    std::fs::create_dir_all(&dir).map_err(|e| format!("crée {} : {e}", dir.display()))?;
    let json_path = dir.join("report.json");
    std::fs::write(
        &json_path,
        serde_json::to_string_pretty(&report).expect("sérialise le rapport"),
    )
    .map_err(|e| format!("écrit {} : {e}", json_path.display()))?;

    // MD report (under target/tck by default — no more dependency on docs/spec/).
    let mut md = String::new();
    md.push_str("# Rapport TCK — Nexum ACP (NX-018)\n\n");
    md.push_str(
        "> Généré automatiquement par `cargo run -p xtask -- tck` — ne pas éditer à la main.\n",
    );
    md.push_str(&format!(
        "> Version : {generated} · ACP v1 (`agent-client-protocol` 5.8.0) · nexum 0.1.0 · rapport : `{}` (surcharge : `NEXUM_TCK_REPORT_DIR`)\n\n",
        dir.display()
    ));
    let verdict = if gate { "VERT" } else { "ROUGE" };
    md.push_str(&format!(
        "**Gate** : {n_pass} pass / {n_fail} fail / {n_gap} écarts connus / {n_notrun} non exécutés → **{verdict}**\n\n"
    ));
    for s in sections {
        md.push_str(&format!("## {}\n\n", s.name));
        md.push_str("| Scénario | Propriété | Statut | Détail |\n");
        md.push_str("|---|---|---|---|\n");
        for r in &s.results {
            let detail = r.detail.clone().unwrap_or_else(|| "-".to_owned());
            let detail = detail.replace('|', "\\|");
            let detail = if detail.chars().count() > 80 {
                format!("{}…", detail.chars().take(80).collect::<String>())
            } else {
                detail
            };
            md.push_str(&format!(
                "| `{}` | {} | {} | {} |\n",
                r.id,
                r.description,
                r.status.as_str(),
                detail
            ));
        }
        md.push('\n');
    }
    md.push_str("## Écarts connus (TCK expérimental)\n\n");
    for g in known_gaps() {
        md.push_str(&format!(
            "- `{}` : {} ({})\n",
            g.id,
            g.description,
            g.gap.expect("issue")
        ));
    }
    let md_path = dir.join("tck-report.md");
    std::fs::write(&md_path, md).map_err(|e| format!("écrit {} : {e}", md_path.display()))?;
    Ok(md_path)
}

/// Runs the TCK (NX-018): the in-memory scenarios (100 % gate) THEN the
/// stdio transport scenarios on the real binary.
pub fn run() -> std::process::ExitCode {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime tokio");
    let mut memoire = Vec::new();
    for r in runners() {
        eprintln!("tck : {} …", r.id);
        let res = rt.block_on((r.run)());
        match res {
            Ok(()) => memoire.push(ScenarioResult {
                id: r.id,
                description: r.description,
                status: Status::Pass,
                detail: None,
            }),
            Err(detail) => {
                eprintln!("    ÉCHEC : {detail}");
                memoire.push(ScenarioResult {
                    id: r.id,
                    description: r.description,
                    status: Status::Fail,
                    detail: Some(detail),
                });
            }
        }
    }
    // The known gaps are listed (official TCK is experimental).
    for g in known_gaps() {
        memoire.push(ScenarioResult {
            id: g.id,
            description: g.description,
            status: Status::Gap,
            detail: g.gap.map(str::to_owned),
        });
    }

    // Stdio transport: the real binary (spawn per scenario, never per message).
    let (transport, action_requise) = crate::tck_stdio::run_transport_scenarios();
    let sections = vec![
        Section {
            name: "mémoire (agent in-process)",
            results: memoire,
        },
        Section {
            name: "transport stdio (binaire réel `nexum --acp`)",
            results: transport,
        },
    ];
    let n_pass = count_status(&sections, Status::Pass);
    let n_fail = count_status(&sections, Status::Fail);
    let n_gap = count_status(&sections, Status::Gap);
    let n_notrun = count_status(&sections, Status::NotRun);
    eprintln!(
        "tck : {n_pass} pass / {n_fail} fail / {n_gap} écarts connus / {n_notrun} non exécutés"
    );

    // The scenarios' verdict is printed BEFORE any report write:
    // a write failure never masks the verdict (console summary + JSON).
    let report = write_reports(&sections);
    match &report {
        Ok(path) => eprintln!("tck : rapport : {}", path.display()),
        Err(e) => eprintln!("tck : écriture du rapport impossible : {e}"),
    }
    if let Some(msg) = action_requise {
        eprintln!("tck : ACTION REQUISE : {msg}");
    }
    if n_fail == 0 && n_notrun == 0 && report.is_ok() {
        std::process::ExitCode::SUCCESS
    } else {
        std::process::ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Report directory resolution follows the `NEXUM_TCK_REPORT_DIR`
    /// override (variable absent or empty → default `target/tck`).
    #[test]
    fn report_dir_suit_la_surcharge_env() {
        let ws = Path::new("racine-fictive");
        assert_eq!(
            report_dir_for(ws, None),
            PathBuf::from("racine-fictive").join("target").join("tck")
        );
        assert_eq!(
            report_dir_for(ws, Some("rapports-tck".as_ref())),
            PathBuf::from("rapports-tck")
        );
        assert_eq!(
            report_dir_for(ws, Some("".as_ref())),
            PathBuf::from("racine-fictive").join("target").join("tck")
        );
    }
}
