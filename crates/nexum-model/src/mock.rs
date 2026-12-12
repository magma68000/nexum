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
}

impl MockProvider {
    /// Construit un mock qui rejoue `steps` dans l'ordre.
    #[must_use]
    pub fn new(steps: Vec<ScriptStep>) -> Self {
        Self {
            steps: Arc::new(Mutex::new(VecDeque::from(steps))),
            info: ModelInfo::assumed("mock"),
            call_counter: Arc::new(Mutex::new(0)),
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
        Ok(format!("call-mock-{guard}"))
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
}
