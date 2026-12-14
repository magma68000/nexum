//! Minimal ACP client for Nexum (documented extract, `NX-084`).
//!
//! Shows how an ACP client connects to the Nexum agent and drives a full
//! turn: `initialize` → `session/new` → `session/prompt` → reading the
//! `session/update` → final response. Uses a **mock** deterministic provider
//! (no API key) over an **in-memory** connection — same pattern as the TCK.
//!
//! Run      : `cargo run -p nexum-acp --example acp_client`
//! Test     : `cargo test -p nexum-acp --example acp_client`
// `unused_crate_dependencies` is allowed for this example target only: it
// uses a subset of the crate dependencies — `nexum-store`, `tokio-util` and
// `tracing` serve the library target, not this example.
#![allow(unused_crate_dependencies)]

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use agent_client_protocol::Lines;
use agent_client_protocol::v1::schema::{
    ContentBlock, NewSessionRequest, PromptRequest, SessionId, TextContent,
};
use futures::channel::mpsc;
use futures::{SinkExt, StreamExt};
use nexum_acp::NexumAgent;
use nexum_core::Store;
use nexum_model::mock::{MockProvider, ScriptStep};
use serde_json::{Value, json};
use tokio::time::timeout;

const TIMEOUT: Duration = Duration::from_secs(10);
static SEQ: AtomicU64 = AtomicU64::new(0);

/// Minimal ACP client on an in-memory connection (same `Lines` as the TCK).
struct Client {
    incoming: mpsc::UnboundedSender<io::Result<String>>,
    outgoing: mpsc::UnboundedReceiver<String>,
}

impl Client {
    fn spawn(store: Store, provider: MockProvider) -> Self {
        let agent = NexumAgent::new(store, Arc::new(provider), "mock");
        let (incoming, incoming_rx) = mpsc::unbounded::<io::Result<String>>();
        let (outgoing_tx, outgoing) = mpsc::unbounded::<String>();
        let lines = Lines::new(outgoing_tx.sink_map_err(io::Error::other), incoming_rx);
        // The agent task runs in the background; the client only needs the
        // channels, not the `JoinHandle` (never joined). Dropping the handle
        // does not abort the task, so the agent keeps serving. `std::mem::drop`
        // (rather than `let _ =`) keeps clippy's `let_underscore_future` quiet,
        // since a `JoinHandle` is itself a future.
        std::mem::drop(tokio::spawn(async move { agent.serve(lines).await }));
        Self { incoming, outgoing }
    }

    fn send(&self, msg: &Value) {
        self.incoming
            .unbounded_send(Ok(msg.to_string()))
            .expect("l'agent lit encore le fil");
    }

    /// A message from the connection, as JSON.
    async fn next(&mut self) -> Value {
        let line = timeout(TIMEOUT, self.outgoing.next())
            .await
            .expect("timeout client ACP")
            .expect("l'agent a fermé le fil");
        serde_json::from_str(&line).expect("l'agent n'écrit pas du JSON")
    }

    /// The response for the `id` request (interleaved notifications skipped).
    async fn recv_response(&mut self, id: i64) -> Value {
        loop {
            let msg = self.next().await;
            if msg.get("id").and_then(Value::as_i64) == Some(id) {
                return msg;
            }
        }
    }
}

/// A dedicated temporary store (unique path, cleaned up beforehand).
async fn fresh_store() -> Store {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "nexum-acp-example-{}-{n}.sqlite",
        std::process::id()
    ));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    Store::open(&path).await.expect("ouvre le store temporaire")
}

/// Drives a full turn; returns `(final response, produced text)`.
async fn drive_turn() -> (Value, String) {
    // Dedicated empty cwd: `repo_map` does not scan the shared (slow)
    // temporary directory, and the session stays isolated.
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let cwd =
        std::env::temp_dir().join(format!("nexum-acp-example-cwd-{}-{n}", std::process::id()));
    let _ = std::fs::create_dir_all(&cwd);

    let store = fresh_store().await;
    let provider = MockProvider::new(vec![ScriptStep::Text(
        "Bonjour, tour ACP terminé.".to_owned(),
    )]);
    let mut client = Client::spawn(store, provider);

    // 1. initialize
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "protocolVersion": 1 }
    }));
    let _init = client.recv_response(1).await;

    // 2. session/new
    let new_params = serde_json::to_value(NewSessionRequest::new(&cwd)).expect("série session/new");
    client
        .send(&json!({ "jsonrpc": "2.0", "id": 2, "method": "session/new", "params": new_params }));
    let sess = client.recv_response(2).await;
    let session_id = sess["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_owned();

    // 3. session/prompt
    let prompt = PromptRequest::new(
        SessionId::new(session_id.as_str()),
        vec![ContentBlock::Text(TextContent::new("Salut"))],
    );
    let prompt_params = serde_json::to_value(prompt).expect("série session/prompt");
    client.send(
        &json!({ "jsonrpc": "2.0", "id": 3, "method": "session/prompt", "params": prompt_params }),
    );

    // 4. Read the `session/update` until the final response (id 3).
    let mut text = String::new();
    loop {
        let msg = client.next().await;
        if msg.get("id").and_then(Value::as_i64) == Some(3) {
            return (msg, text);
        }
        if msg["method"] == "session/update" {
            let u = &msg["params"]["update"];
            if u["sessionUpdate"] == "agent_message_chunk" {
                text.push_str(u["content"]["text"].as_str().unwrap_or(""));
            }
        }
    }
}

#[tokio::main]
async fn main() {
    let (resp, text) = drive_turn().await;
    println!("=== Client ACP minimal — Nexum ===");
    println!(
        "stopReason : {}",
        resp["result"]["stopReason"].as_str().unwrap_or("?")
    );
    println!("texte    : {text:?}");
}

#[cfg(test)]
mod tests {
    use super::drive_turn;

    /// The minimal client connects and drives a full turn (NX-084).
    #[tokio::test]
    async fn client_drives_a_full_turn() {
        let (resp, text) = drive_turn().await;
        assert!(
            resp.get("error").is_none(),
            "erreur JSON-RPC inattendue : {resp}"
        );
        assert_eq!(
            resp["result"]["stopReason"], "end_turn",
            "fin de tour attendue, reçu : {resp}"
        );
        assert!(
            text.contains("Bonjour"),
            "texte du modèle absent de la réponse : {text:?}"
        );
    }
}
