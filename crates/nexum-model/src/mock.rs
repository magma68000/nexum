//! Scripted and deterministic `mock` backend (backlog NX-020).
//!
//! Each call to [`ModelProvider::complete`] consumes one script step. The
//! mock serves the engine tests, the evals and the TCK: no latency, no
//! randomness, deterministic tool call identifiers.

use super::{
    ModelError, ModelEvent, ModelInfo, ModelProvider, ModelRequest, ModelStream, ModelToolCall,
};
use futures::{StreamExt, stream};
use serde_json::Value;
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

/// Script step of the mock.
#[derive(Debug, Clone, PartialEq)]
pub enum ScriptStep {
    /// Text-only response: the turn ends.
    Text(String),
    /// Response requesting tools: `(name, arguments)` per call.
    ToolCalls(Vec<(String, Value)>),
    /// Mixed response: text + tool calls.
    Mixed {
        /// Text produced before the calls.
        text: String,
        /// Requested tool calls.
        calls: Vec<(String, Value)>,
    },
}

/// Provider scripted by a queue of steps.
#[derive(Debug)]
pub struct MockProvider {
    steps: Arc<Mutex<VecDeque<ScriptStep>>>,
    info: ModelInfo,
    /// Tool call counter (deterministic identifiers).
    call_counter: Arc<Mutex<u32>>,
    /// Seed of the call identifiers (P0-A): `None` → historical format
    /// `call-mock-{n}`; `Some(s)` → `call-mock-{s:x}-{n}` (uniqueness
    /// between instances sharing the same store).
    call_id_seed: Option<u64>,
}

impl MockProvider {
    /// Builds a mock that replays `steps` in order.
    #[must_use]
    pub fn new(steps: Vec<ScriptStep>) -> Self {
        Self {
            steps: Arc::new(Mutex::new(VecDeque::from(steps))),
            info: ModelInfo::assumed("mock"),
            call_counter: Arc::new(Mutex::new(0)),
            call_id_seed: None,
        }
    }

    /// Mock whose tool call identifiers are `call-mock-{seed:x}-{n}`: the
    /// seed (instance-specific) distinguishes the processes/instances
    /// sharing the same store (P0-A). Stable during the provider's life.
    #[must_use]
    pub fn with_call_id_seed(steps: Vec<ScriptStep>, seed: u64) -> Self {
        Self {
            steps: Arc::new(Mutex::new(VecDeque::from(steps))),
            info: ModelInfo::assumed("mock"),
            call_counter: Arc::new(Mutex::new(0)),
            call_id_seed: Some(seed),
        }
    }

    /// Uses explicit model capabilities.
    #[must_use]
    pub fn with_info(mut self, info: ModelInfo) -> Self {
        self.info = info;
        self
    }

    /// Number of remaining steps (non-exhaustion tests).
    #[must_use]
    pub fn remaining_steps(&self) -> usize {
        let Ok(guard) = self.steps.lock() else {
            return 0;
        };
        guard.len()
    }

    fn next_step(&self) -> Result<ScriptStep, ModelError> {
        let mut guard = self
            .steps
            .lock()
            .map_err(|_| ModelError::Decode("mock : verrou empoisonné".to_owned()))?;
        guard.pop_front().ok_or(ModelError::ScriptExhausted)
    }

    fn next_call_id(&self) -> Result<String, ModelError> {
        let mut guard = self
            .call_counter
            .lock()
            .map_err(|_| ModelError::Decode("mock : verrou empoisonné (compteur)".to_owned()))?;
        *guard = guard.checked_add(1).ok_or(ModelError::ScriptExhausted)?;
        Ok(match self.call_id_seed {
            Some(seed) => format!("call-mock-{seed:x}-{guard}"),
            None => format!("call-mock-{guard}"),
        })
    }

    fn build_events(
        &self,
        step: ScriptStep,
    ) -> Result<Vec<Result<ModelEvent, ModelError>>, ModelError> {
        let (text, calls): (String, Vec<(String, Value)>) = match step {
            ScriptStep::Text(t) => (t, Vec::new()),
            ScriptStep::ToolCalls(c) => (String::new(), c),
            ScriptStep::Mixed { text, calls } => (text, calls),
        };

        // Unknown tools are passed through as-is: the engine reports them as a
        // structured error (NX-025).
        let tool_calls = calls
            .into_iter()
            .map(|(name, arguments)| {
                let id = self.next_call_id()?;
                Ok(ModelToolCall {
                    id,
                    name,
                    arguments,
                })
            })
            .collect::<Result<Vec<_>, ModelError>>()?;

        // The text is emitted in pieces (simulated streaming,
        // deterministic). The concatenation of the pieces reproduces the
        // text exactly: it cuts after a word (the space remaining at the
        // head of the rest). The cuts respect UTF-8 character boundaries;
        // the final remainder (< 32 bytes) is emitted in a single piece.
        let mut events = Vec::new();
        let mut rest = text.clone();
        while rest.len() >= 32 {
            // Character boundary ≤ 32 bytes.
            let mut bound = 32;
            while bound > 0 && !rest.is_char_boundary(bound) {
                bound -= 1;
            }
            // Cut before the last space of the first `bound` bytes (the
            // space stays at the head of the rest); otherwise at `bound`.
            let mut cut = rest[..bound].rfind(' ').unwrap_or(bound);
            if cut == 0 {
                cut = rest.chars().next().map_or(1, char::len_utf8);
            }
            let piece = rest[..cut].to_owned();
            rest.drain(..cut);
            events.push(Ok(ModelEvent::TextDelta(piece)));
        }
        if !rest.is_empty() {
            events.push(Ok(ModelEvent::TextDelta(rest)));
        }

        let usage = super::Usage {
            input_tokens: 12,
            output_tokens: text.chars().count() as u32,
        };
        let finish_reason = if tool_calls.is_empty() {
            super::FinishReason::Stop
        } else {
            super::FinishReason::ToolCalls
        };
        events.push(Ok(ModelEvent::Final {
            content: text,
            tool_calls,
            usage,
            finish_reason,
        }));
        Ok(events)
    }
}

impl ModelProvider for MockProvider {
    fn model_info(&self) -> ModelInfo {
        self.info.clone()
    }

    fn complete<'a>(
        &'a self,
        request: ModelRequest<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<ModelStream, ModelError>> + Send + 'a>> {
        Box::pin(async move {
            let step = self.next_step()?;
            let events = self.build_events(step)?;
            let stream: ModelStream = Box::pin(stream::iter(events).filter_map(move |event| {
                let cancel = request.cancel.clone();
                async move {
                    if cancel.is_cancelled() {
                        return Some(Err(ModelError::Aborted));
                    }
                    Some(event)
                }
            }));
            Ok(stream)
        })
    }
}

/// Instance-specific seed: system nanos + static counter + pid (same
/// pattern as the `uuid_like()` of the permissions). Two consecutive calls
/// in the same process return distinct seeds (the counter).
#[must_use]
pub fn instance_seed() -> u64 {
    use std::hash::{Hash, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
        .hash(&mut hasher);
    COUNTER.fetch_add(1, Ordering::Relaxed).hash(&mut hasher);
    std::process::id().hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ChatMessage, MessageRole};
    use futures::StreamExt;
    use serde_json::json;

    #[tokio::test]
    async fn mock_streams_text_in_order() {
        let provider = MockProvider::new(vec![ScriptStep::Text(
            "premier fragment long puis second fragment encore plus long".to_owned(),
        )]);
        let msgs = [ChatMessage::text(MessageRole::User, "salut")];
        let req = ModelRequest::new(&msgs, &[], 100);
        let mut stream = provider.complete(req).await.unwrap();
        let mut text = String::new();
        let mut final_event = false;
        while let Some(event) = stream.next().await {
            match event.unwrap() {
                ModelEvent::TextDelta(piece) => text.push_str(&piece),
                ModelEvent::Final {
                    content,
                    tool_calls,
                    ..
                } => {
                    final_event = true;
                    assert_eq!(
                        content,
                        "premier fragment long puis second fragment encore plus long"
                    );
                    assert!(tool_calls.is_empty());
                }
            }
        }
        assert!(final_event);
        assert_eq!(
            text,
            "premier fragment long puis second fragment encore plus long"
        );
        assert_eq!(provider.remaining_steps(), 0);
    }

    #[tokio::test]
    async fn mock_emits_tool_calls_with_stable_ids() {
        let provider = MockProvider::new(vec![ScriptStep::ToolCalls(vec![
            ("shell".to_owned(), json!({"command": "dir"})),
            ("fs".to_owned(), json!({"op": "list"})),
        ])]);
        let msgs = [ChatMessage::text(MessageRole::User, "x")];
        let req = ModelRequest::new(&msgs, &[], 100);
        let mut stream = provider.complete(req).await.unwrap();
        let mut calls = Vec::new();
        while let Some(event) = stream.next().await {
            if let ModelEvent::Final { tool_calls, .. } = event.unwrap() {
                calls = tool_calls;
            }
        }
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].id, "call-mock-1");
        assert_eq!(calls[1].id, "call-mock-2");
        assert_eq!(calls[0].name, "shell");
    }

    #[tokio::test]
    async fn mock_aborts_when_cancelled() {
        let provider = MockProvider::new(vec![ScriptStep::Text("texte".to_owned())]);
        let cancel = tokio_util::sync::CancellationToken::new();
        cancel.cancel();
        let msgs = [ChatMessage::text(MessageRole::User, "x")];
        let req = ModelRequest {
            messages: &msgs,
            tools: &[],
            max_output_tokens: 10,
            cancel,
        };
        let mut stream = provider.complete(req).await.unwrap();
        let event = stream.next().await;
        assert!(matches!(event, Some(Err(ModelError::Aborted))));
    }

    #[tokio::test]
    async fn mock_script_exhaustion_is_an_error() {
        let provider = MockProvider::new(Vec::new());
        let msgs = [ChatMessage::text(MessageRole::User, "x")];
        let req = ModelRequest::new(&msgs, &[], 10);
        match provider.complete(req).await {
            Err(err) => assert!(matches!(err, ModelError::ScriptExhausted)),
            Ok(_) => panic!("attendu une erreur de script épuisé"),
        }
    }

    /// Consumes the stream and returns the IDs of the calls of the `Final`
    /// response.
    async fn tool_call_ids(provider: &MockProvider) -> Vec<String> {
        let msgs = [ChatMessage::text(MessageRole::User, "x")];
        let req = ModelRequest::new(&msgs, &[], 100);
        let mut stream = provider.complete(req).await.unwrap();
        let mut calls = Vec::new();
        while let Some(event) = stream.next().await {
            if let ModelEvent::Final { tool_calls, .. } = event.unwrap() {
                calls = tool_calls;
            }
        }
        calls.into_iter().map(|c| c.id).collect()
    }

    /// P0-A: two seeded instances (same scripts, distinct seeds) have
    /// exact and disjoint call identifiers; the counters restart from 1.
    #[tokio::test]
    async fn seeded_instances_have_disjoint_call_ids() {
        let script = || {
            vec![ScriptStep::ToolCalls(vec![
                ("fs".to_owned(), json!({"op": "read", "path": "a.txt"})),
                ("shell".to_owned(), json!({"command": "dir"})),
            ])]
        };
        let p1 = MockProvider::with_call_id_seed(script(), 0xA1);
        let p2 = MockProvider::with_call_id_seed(script(), 0xB2);

        let ids1 = tool_call_ids(&p1).await;
        let ids2 = tool_call_ids(&p2).await;

        assert_eq!(ids1, vec!["call-mock-a1-1", "call-mock-a1-2"]);
        assert_eq!(ids2, vec!["call-mock-b2-1", "call-mock-b2-2"]);
        let all: Vec<&str> = ids1.iter().chain(&ids2).map(String::as_str).collect();
        let unique: std::collections::HashSet<&str> = all.iter().copied().collect();
        assert_eq!(unique.len(), all.len(), "IDs attendus disjoints : {all:?}");
    }

    /// Same seed → same identifiers (determinism for replay/debug).
    #[tokio::test]
    async fn same_seed_reproduces_same_ids() {
        let script = || {
            vec![ScriptStep::ToolCalls(vec![(
                "fs".to_owned(),
                json!({"op": "list"}),
            )])]
        };
        let p1 = MockProvider::with_call_id_seed(script(), 0x7F3);
        let p2 = MockProvider::with_call_id_seed(script(), 0x7F3);

        let ids1 = tool_call_ids(&p1).await;
        let ids2 = tool_call_ids(&p2).await;

        assert_eq!(ids1, vec!["call-mock-7f3-1"]);
        assert_eq!(ids1, ids2);
    }

    /// The instance seed is distinct at each call (static counter).
    #[test]
    fn instance_seed_differs_between_calls() {
        assert_ne!(instance_seed(), instance_seed());
    }
}
