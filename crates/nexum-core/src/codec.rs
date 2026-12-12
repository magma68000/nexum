//! Codage des messages assistant/outil dans la colonne `content` du store.
//!
//! Encodage JSON auto-descriptif (un texte simple reste un texte simple,
//! re-détecté au chargement) :
//! - assistant : `{"text": "…", "calls": [{"id","name","args"}]}`
//! - outil : `{"tool_call_id": "…", "text": "…"}`

use nexum_model::{ChatMessage, MessageRole, ModelToolCall};
use nexum_store::StoredMessage;
use serde_json::{Value, json};

/// Encode un message assistant (texte + appels éventuels).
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

/// Encode un message outil (réponse à un appel).
#[must_use]
pub fn encode_tool(call_id: &str, text: &str) -> String {
    json!({ "tool_call_id": call_id, "text": text }).to_string()
}

/// Décode un message assistant encodé par [`encode_assistant`]
/// (`None` si le contenu n'est pas l'encodage attendu).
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

/// Projece un message du store vers le contexte modèle.
///
/// `None` si le message ne se projette pas (outil mal formé). Le rôle
/// `compaction` (résumé inséré par le moteur, M3) devient un message système.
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

/// Reconstruit l'historique modèle (système en premier) depuis le store.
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
        // Un texte simple (pas de l'encodage) reste lisible en texte.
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
}
