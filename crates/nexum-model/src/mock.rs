//! Backend `mock` scripté et déterministe (backlog NX-020).
//!
//! Chaque appel à [`ModelProvider::complete`] consomme une étape de script.
//! Le mock sert les tests du moteur, les evals et le TCK : aucune latence,
//! aucune aléa, des identifiants d'appel d'outils déterministes.

use super::{
    ModelError, ModelEvent, ModelInfo, ModelProvider, ModelRequest, ModelStream, ModelToolCall,
    ToolSpec,
};
use futures::{StreamExt, stream};
use serde_json::Value;
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

/// Étape de script du mock.
#[derive(Debug, Clone, PartialEq)]
pub enum ScriptStep {
    /// Réponse texte seule : le tour se termine.
    Text(String),
    /// Réponse demandant des outils : `(nom, arguments)` par appel.
    ToolCalls(Vec<(String, Value)>),
    /// Réponse mixte : texte + appels d'outils.
    Mixed {
        /// Texte produit avant les appels.
        text: String,
        /// Appels d'outils demandés.
        calls: Vec<(String, Value)>,
    },
}

/// Provider scripté par une file d'étapes.
#[derive(Debug)]
pub struct MockProvider {
    steps: Arc<Mutex<VecDeque<ScriptStep>>>,
    info: ModelInfo,
    /// Compteur d'appels d'outils (identifiants déterministes).
    call_counter: Arc<Mutex<u32>>,
    /// Seed des identifiants d'appels (P0-A) : `None` → format historique
    /// `call-mock-{n}` ; `Some(s)` → `call-mock-{s:x}-{n}` (unicité
    /// inter-instances partageant un même store).
    call_id_seed: Option<u64>,
}

impl MockProvider {
    /// Construit un mock qui rejoue `steps` dans l'ordre.
    #[must_use]
    pub fn new(steps: Vec<ScriptStep>) -> Self {
        Self {
            steps: Arc::new(Mutex::new(VecDeque::from(steps))),
            info: ModelInfo::assumed("mock"),
            call_counter: Arc::new(Mutex::new(0)),
            call_id_seed: None,
        }
    }

    /// Mock dont les identifiants d'appels d'outils sont `call-mock-{seed:x}-{n}` :
    /// le seed (propre à l'instance) distingue les processus/instances partageant
    /// un même store (P0-A). Stable pendant la vie du provider.
    #[must_use]
    pub fn with_call_id_seed(steps: Vec<ScriptStep>, seed: u64) -> Self {
        Self {
            steps: Arc::new(Mutex::new(VecDeque::from(steps))),
            info: ModelInfo::assumed("mock"),
            call_counter: Arc::new(Mutex::new(0)),
            call_id_seed: Some(seed),
        }
    }

    /// Utilise des capacités de modèle explicites.
    #[must_use]
    pub fn with_info(mut self, info: ModelInfo) -> Self {
        self.info = info;
        self
    }

    /// Nombre d'étapes restantes (tests de non-épuisement).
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
        tools: &[ToolSpec],
    ) -> Result<Vec<Result<ModelEvent, ModelError>>, ModelError> {
        let (text, calls): (String, Vec<(String, Value)>) = match step {
            ScriptStep::Text(t) => (t, Vec::new()),
            ScriptStep::ToolCalls(c) => (String::new(), c),
            ScriptStep::Mixed { text, calls } => (text, calls),
        };

        // Les appels inconnus du registre sont laissés tels quels : le moteur
        // les signale en erreur structurée (NX-025).
        let tool_calls = calls
            .into_iter()
            .map(|(name, arguments)| {
                let _ = tools; // les specs ne filtrent pas : le dispatch gère l'inconnu
                let id = self.next_call_id()?;
                Ok(ModelToolCall {
                    id,
                    name,
                    arguments,
                })
            })
            .collect::<Result<Vec<_>, ModelError>>()?;

        // Le texte est émis par morceaux (streaming simulé, déterministe).
        // La concaténation des morceaux reproduit exactement le texte :
        // on coupe après un mot (l'espace restant en tête du reste). Les coupes
        // respectent les frontières de caractères UTF-8 ; le reste final
        // (< 32 octets) est émis en un seul morceau.
        let mut events = Vec::new();
        let mut rest = text.clone();
        while rest.len() >= 32 {
            // Bordure de caractère ≤ 32 octets.
            let mut bound = 32usize.min(rest.len());
            while bound > 0 && !rest.is_char_boundary(bound) {
                bound -= 1;
            }
            // Coupe avant le dernier espace des `bound` premiers octets
            // (l'espace reste en tête du reste) ; sinon à `bound`.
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
            let events = self.build_events(step, request.tools)?;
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

/// Seed propre à l'instance : nanos système + compteur statique + pid
/// (même pattern que `uuid_like()` des permissions). Deux appels consécutifs
/// dans un même processus renvoient des seeds distincts (le compteur).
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

    /// Consomme le stream et renvoie les IDs des appels de la réponse `Final`.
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

    /// P0-A : deux instances seedées (mêmes scripts, seeds distincts) ont des
    /// identifiants d'appels exacts et disjoints ; les compteurs repartent de 1.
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

    /// Même seed → mêmes identifiants (déterminisme pour rejeu/débug).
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

    /// Le seed d'instance est distinct à chaque appel (compteur statique).
    #[test]
    fn instance_seed_differs_between_calls() {
        assert_ne!(instance_seed(), instance_seed());
    }
}
