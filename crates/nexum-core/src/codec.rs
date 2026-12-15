//! Encoding of assistant/tool messages in the `content` column of the store.
//!
//! Self-descriptive JSON encoding (plain text stays plain text, re-detected
//! on load):
//! - assistant: `{"text": "…", "calls": [{"id","name","args"}]}`
//! - tool: `{"tool_call_id": "…", "text": "…"}`

use nexum_model::{ChatMessage, MessageRole, ModelToolCall};
use nexum_store::StoredMessage;
use serde_json::{Value, json};

/// Encodes an assistant message (text + optional calls).
#[must_use]
pub fn encode_assistant(msg: &ChatMessage) -> String {
    json!({
        "text": msg.content,
        "calls": msg.tool_calls.iter().map(|c| json!({
            "id": c.id,
            "name": c.name,
            "args": c.arguments,
        })).collect::<Vec<_>>(),
    })
    .to_string()
}

/// Encodes a tool message (reply to a call).
#[must_use]
pub fn encode_tool(call_id: &str, text: &str) -> String {
    json!({ "tool_call_id": call_id, "text": text }).to_string()
}

/// Decodes an assistant message encoded by [`encode_assistant`]
/// (`None` if the content is not the expected encoding).
#[must_use]
pub fn parse_assistant(content: &str) -> Option<ChatMessage> {
    let v: Value = serde_json::from_str(content).ok()?;
    if !v.is_object() {
        return None;
    }
    let text = v.get("text").and_then(Value::as_str)?;
    let calls = v
        .get("calls")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|c| {
                    Some(ModelToolCall {
                        id: c.get("id")?.as_str()?.to_owned(),
                        name: c.get("name")?.as_str()?.to_owned(),
                        arguments: c.get("args").cloned().unwrap_or(Value::Null),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Some(ChatMessage::assistant_with_calls(text.to_owned(), calls))
}

/// Projects a store message to the model context.
///
/// `None` if the message does not project (malformed tool). The
/// `compaction` role (summary inserted by the engine, M3) becomes a system
/// message.
#[must_use]
pub fn stored_to_chat(m: &StoredMessage) -> Option<ChatMessage> {
    match m.role.as_str() {
        "user" => Some(ChatMessage::text(MessageRole::User, &m.content)),
        "assistant" => Some(
            parse_assistant(&m.content)
                .unwrap_or_else(|| ChatMessage::text(MessageRole::Assistant, &m.content)),
        ),
        "compaction" => Some(ChatMessage::text(MessageRole::System, &m.content)),
        "tool" => {
            let Ok(v) = serde_json::from_str::<Value>(&m.content) else {
                return None;
            };
            let id = v.get("tool_call_id").and_then(Value::as_str).unwrap_or("");
            let text = v.get("text").and_then(Value::as_str).unwrap_or("");
            Some(ChatMessage::tool(id, text))
        }
        _ => None,
    }
}

/// Rebuilds the model history (system first) from the store.
#[must_use]
pub fn history_to_chat(system: &str, stored: &[StoredMessage]) -> Vec<ChatMessage> {
    let mut out = vec![ChatMessage::text(MessageRole::System, system)];
    for m in stored {
        if let Some(chat) = stored_to_chat(m) {
            out.push(chat);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assistant_roundtrip_with_calls() {
        let msg = ChatMessage::assistant_with_calls(
            "je vais lire",
            vec![ModelToolCall {
                id: "c1".into(),
                name: "fs".into(),
                arguments: json!({"op": "read", "path": "a.txt"}),
            }],
        );
        let enc = encode_assistant(&msg);
        let dec = parse_assistant(&enc).expect("décodage");
        assert_eq!(dec, msg);
    }

    #[test]
    fn assistant_plain_text_falls_back() {
        // Plain text (not the encoding) stays readable as text.
        let stored = StoredMessage {
            id: "m1".into(),
            seq: 1,
            role: "assistant".into(),
            content: "bonjour".into(),
            model: None,
        };
        let chat = history_to_chat("sys", &[stored]);
        assert_eq!(chat.last().unwrap().content, "bonjour");
        assert_eq!(chat.last().unwrap().role, MessageRole::Assistant);
    }

    #[test]
    fn tool_message_roundtrip() {
        let enc = encode_tool("c1", "contenu du fichier");
        let v: Value = serde_json::from_str(&enc).unwrap();
        let stored = StoredMessage {
            id: "m2".into(),
            seq: 2,
            role: "tool".into(),
            content: enc,
            model: None,
        };
        let chat = history_to_chat("sys", &[stored]);
        let last = chat.last().unwrap();
        assert_eq!(last.role, MessageRole::Tool);
        assert_eq!(last.tool_call_id.as_deref(), Some("c1"));
        assert_eq!(last.content, "contenu du fichier");
        assert!(v["tool_call_id"].is_string());
    }

    /// C14 (store → codec integration): the history repaired by
    /// `recover_session` projects to a provider-safe context — the
    /// call-bearing assistant is followed by ONE tool reply per call
    /// (validated result for the already `completed` call, terminal
    /// "uncertain effect" text for the others), with no gap or lost message.
    /// A late write added after the takeover (C14-8 limit: the lease is not
    /// an authentication) stays structurally projectable: it appends at the
    /// end of the history, without breaking the existing projection.
    #[tokio::test]
    async fn recovered_history_projects_provider_safe() {
        use nexum_store::Store;

        let path = std::env::temp_dir().join(format!("nexum-core-recover-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = Store::open(&path).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();
        store.begin_turn("t1", "s").await.unwrap();

        // Crash state: user, assistant with 2 calls, no tool message;
        // c1 `completed` with a validated result, c2 left `in_progress`.
        let seq = store.next_seq("s").await.unwrap();
        store
            .append_message(
                &format!("s-m-{seq}"),
                "s",
                "t1",
                seq,
                "user",
                "la question",
                None,
            )
            .await
            .unwrap();
        let seq = store.next_seq("s").await.unwrap();
        store
            .append_message(
                &format!("s-m-{seq}"),
                "s",
                "t1",
                seq,
                "assistant",
                &serde_json::json!({
                    "text": "je lance le batch",
                    "calls": [
                        {"id": "c1", "name": "shell", "args": {}},
                        {"id": "c2", "name": "shell", "args": {}},
                    ],
                })
                .to_string(),
                Some("mock"),
            )
            .await
            .unwrap();
        store
            .record_tool_call("c1", "s", "t1", 1, "execute", "in_progress", "{}", "shell")
            .await
            .unwrap();
        store
            .finish_tool_call("c1", "completed", Some("RÉSULTAT C1 VALIDÉ"))
            .await
            .unwrap();
        store
            .record_tool_call("c2", "s", "t1", 2, "execute", "in_progress", "{}", "shell")
            .await
            .unwrap();

        // Takeover: repairs the history (one reply per call).
        store.recover_session("s", "B", 1_000_000).await.unwrap();
        let stored = store.load_messages("s").await.unwrap();
        let chat = history_to_chat("sys", &stored);

        assert_eq!(
            chat.iter().map(|m| m.role).collect::<Vec<_>>(),
            [
                MessageRole::System,
                MessageRole::User,
                MessageRole::Assistant,
                MessageRole::Tool,
                MessageRole::Tool,
            ],
            "projection complète : {chat:?}"
        );
        // The assistant still carries its 2 calls (no batch loss).
        let call_ids: Vec<&str> = chat[2].tool_calls.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(call_ids, ["c1", "c2"]);
        // Reply of the finished call: the validated result, verbatim.
        assert_eq!(chat[3].tool_call_id.as_deref(), Some("c1"));
        assert_eq!(chat[3].content, "RÉSULTAT C1 VALIDÉ");
        // Reply of the interrupted call: terminal "uncertain effect" text.
        assert_eq!(chat[4].tool_call_id.as_deref(), Some("c2"));
        assert_eq!(
            chat[4].content,
            "exécution interrompue (crash) ; effet externe incertain"
        );
        // Structurally: a distinct tool_call_id per reply.
        let response_ids: Vec<&str> = chat[3..]
            .iter()
            .filter_map(|m| m.tool_call_id.as_deref())
            .collect();
        assert_eq!(response_ids, ["c1", "c2"]);

        // Late write (C14-8): added by a zombie after the takeover — the
        // existing projection is intact and the late write also projects
        // (documented limit: two replies for c1, never destructive).
        let seq = store.next_seq("s").await.unwrap();
        store
            .append_message(
                &format!("s-m-{seq}"),
                "s",
                "t1",
                seq,
                "tool",
                &encode_tool("c1", "écriture tardive A"),
                None,
            )
            .await
            .unwrap();
        let stored = store.load_messages("s").await.unwrap();
        let chat = history_to_chat("sys", &stored);
        assert_eq!(chat.len(), 6, "la tardive s'ajoute : {chat:?}");
        assert_eq!(
            chat[..5].iter().map(|m| m.role).collect::<Vec<_>>(),
            [
                MessageRole::System,
                MessageRole::User,
                MessageRole::Assistant,
                MessageRole::Tool,
                MessageRole::Tool,
            ],
            "l'existant est intact"
        );
        let last = chat.last().unwrap();
        assert_eq!(last.role, MessageRole::Tool);
        assert_eq!(last.tool_call_id.as_deref(), Some("c1"));
        assert_eq!(last.content, "écriture tardive A");

        drop(store);
        let _ = std::fs::remove_file(&path);
    }
}
