//! Client ACP minimal pour Nexum (extrait documenté, `NX-084`).
//!
//! Montre comment un client ACP se connecte à l'agent Nexum et pilote un tour
//! complet : `initialize` → `session/new` → `session/prompt` → lecture des
//! `session/update` → réponse finale. Utilise un provider **mock**
//! déterministe (aucune clé API) sur une connexion **en mémoire** — même
//! pattern que le TCK.
//!
//! Exécution : `cargo run -p nexum-acp --example acp_client`
//! Test     : `cargo test -p nexum-acp --example acp_client`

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

/// Client ACP minimal sur une connexion en mémoire (mêmes `Lines` que le TCK).
struct Client {
    incoming: mpsc::UnboundedSender<io::Result<String>>,
    outgoing: mpsc::UnboundedReceiver<String>,
    task: tokio::task::JoinHandle<Result<(), agent_client_protocol::Error>>,
}

impl Client {
    fn spawn(store: Store, provider: MockProvider) -> Self {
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

    fn send(&self, msg: &Value) {
        self.incoming
            .unbounded_send(Ok(msg.to_string()))
            .expect("l'agent lit encore le fil");
    }

    /// Un message de la connexion, en JSON.
    async fn next(&mut self) -> Value {
        let line = timeout(TIMEOUT, self.outgoing.next())
            .await
            .expect("timeout client ACP")
            .expect("l'agent a fermé le fil");
        serde_json::from_str(&line).expect("l'agent n'écrit pas du JSON")
    }

    /// La réponse à la requête d'`id` (les notifications intercalées sautées).
    async fn recv_response(&mut self, id: i64) -> Value {
        loop {
            let msg = self.next().await;
            if msg.get("id").and_then(Value::as_i64) == Some(id) {
                return msg;
            }
        }
    }
}

/// Un store temporaire dédié (chemin unique, nettoyage préalable).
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

/// Pilote un tour complet ; renvoie `(réponse finale, texte produit)`.
async fn drive_turn() -> (Value, String) {
    // cwd vide dédié : `repo_map` ne scanne pas le répertoire temporaire
    // partagé (lent) et la session reste isolée.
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

    // 4. Lire les `session/update` jusqu'à la réponse finale (id 3).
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

    /// Le client minimal se connecte et pilote un tour complet (NX-084).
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
