//! `ModelProvider` : trait de complétion + backends (spec §7.2, backlog NX-020→023).
//!
//! Le moteur de tour (`nexum-core`) ne dépend que de ce trait ; les backends
//! sont interchangeables. Le backend `mock` est scripté et déterministe
//! (tests, evals, TCK).
//!
//! Règle 6 : aucune donnée sensible (clé API, corps de réponse) ne figure
//! dans un message d'erreur.

pub mod mock;
pub mod model_info;
pub mod openai;

use futures::Stream;
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::pin::Pin;

pub use model_info::ModelInfo;

/// Rôle d'un message de la conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRole {
    /// Message système (personnalité, contraintes).
    System,
    /// Message de l'utilisateur.
    User,
    /// Message de l'assistant.
    Assistant,
    /// Résultat d'un outil (répond à `tool_call_id`).
    Tool,
}

/// Appel d'outil demandé par l'assistant.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelToolCall {
    /// Identifiant stable attribué par le provider (NX-010).
    pub id: String,
    /// Nom de l'outil invoqué.
    pub name: String,
    /// Arguments JSON de l'appel.
    pub arguments: serde_json::Value,
}

/// Message de la conversation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatMessage {
    /// Rôle de l'émetteur.
    pub role: MessageRole,
    /// Contenu texte (vide pour un message assistant portant seulement des appels d'outils).
    pub content: String,
    /// Appels d'outils demandés (messages assistant uniquement).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ModelToolCall>,
    /// Identifiant de l'appel d'outils auquel répond ce message (messages outil).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl ChatMessage {
    /// Construit un message texte simple.
    #[must_use]
    pub fn text(role: MessageRole, content: impl Into<String>) -> Self {
        Self {
            role,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
        }
    }

    /// Construit un message assistant avec appels d'outils.
    #[must_use]
    pub fn assistant_with_calls(content: impl Into<String>, calls: Vec<ModelToolCall>) -> Self {
        Self {
            role: MessageRole::Assistant,
            content: content.into(),
            tool_calls: calls,
            tool_call_id: None,
        }
    }

    /// Construit le résultat d'un outil.
    #[must_use]
    pub fn tool(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: MessageRole::Tool,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: Some(tool_call_id.into()),
        }
    }
}

/// Spécification d'outil exposée au modèle (schéma JSON d'entrées).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    /// Nom de l'outil (identique au registre).
    pub name: String,
    /// Description lisible par le modèle.
    pub description: String,
    /// Schéma JSON des paramètres.
    pub input_schema: serde_json::Value,
}

/// Demande de complétion.
#[derive(Debug, Clone)]
pub struct ModelRequest<'a> {
    /// Historique de la conversation (système en premier).
    pub messages: &'a [ChatMessage],
    /// Outils disponibles (vide si aucun).
    pub tools: &'a [ToolSpec],
    /// Sortie maximale demandée (borne par [`ModelInfo::max_output_tokens`]).
    pub max_output_tokens: u32,
    /// Arrêt du tour en cours (le flux émet alors [`ModelError::Aborted`]).
    pub cancel: tokio_util::sync::CancellationToken,
}

impl<'a> ModelRequest<'a> {
    /// Construit une demande sans annulation (tests).
    #[must_use]
    pub fn new(messages: &'a [ChatMessage], tools: &'a [ToolSpec], max_output_tokens: u32) -> Self {
        Self {
            messages,
            tools,
            max_output_tokens,
            cancel: tokio_util::sync::CancellationToken::new(),
        }
    }
}

/// Comptage de tokens d'une complétion.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// Tokens d'entrée consommés.
    pub input_tokens: u32,
    /// Tokens de sortie produits.
    pub output_tokens: u32,
}

impl Usage {
    /// Total des deux compteurs.
    #[must_use]
    pub fn total(&self) -> u32 {
        self.input_tokens.saturating_add(self.output_tokens)
    }
}

/// Raison de fin d'une complétion (spécifiée par le provider).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FinishReason {
    /// Fin normale (texte seul).
    #[default]
    Stop,
    /// Le modèle a demandé des appels d'outils.
    ToolCalls,
    /// Plafond de sortie atteint (troncature) — `max_tokens` côté API.
    MaxTokens,
    /// Filtre de contenu.
    ContentFilter,
    /// Autre (non modélisée).
    Other,
}

impl FinishReason {
    /// Mapping depuis la chaîne `finish_reason` des APIs OpenAI-compatibles.
    #[must_use]
    pub fn from_api(s: &str) -> Self {
        match s {
            "stop" => Self::Stop,
            "tool_calls" | "function_call" => Self::ToolCalls,
            "length" => Self::MaxTokens,
            "content_filter" => Self::ContentFilter,
            _ => Self::Other,
        }
    }
}

/// Événement produit par le flux d'une complétion.
#[derive(Debug, Clone, PartialEq)]
pub enum ModelEvent {
    /// Fragment de texte streamé (dans l'ordre de production).
    TextDelta(String),
    /// Fin de la réponse : contenu complet + appels d'outils + usage.
    Final {
        /// Texte complet de la réponse (concaténation des deltas).
        content: String,
        /// Appels d'outils demandés (vide si la réponse est texte seul).
        tool_calls: Vec<ModelToolCall>,
        /// Comptage de tokens.
        usage: Usage,
        /// Raison de fin (notamment [`FinishReason::MaxTokens`] → le résumé
        /// en NOOP, spec §7.3).
        finish_reason: FinishReason,
    },
}

/// Flux d'événements d'une complétion.
pub type ModelStream = Pin<Box<dyn Stream<Item = Result<ModelEvent, ModelError>> + Send>>;

/// Erreur d'un backend de modèle.
#[derive(Debug, thiserror::Error)]
pub enum ModelError {
    /// Échec HTTP du provider (statut ; le corps de réponse n'est jamais repris).
    #[error("provider HTTP : statut {status} sur {path}")]
    Http {
        /// Statut HTTP renvoyé.
        status: u16,
        /// Chemin de la ressource (jamais l'URL complète, jamais de jeton).
        path: String,
    },
    /// Échec de connexion au provider.
    #[error("provider : connexion impossible ({0})")]
    Connect(String),
    /// Réponse du provider illisible.
    #[error("provider : réponse illisible ({0})")]
    Decode(String),
    /// La complétion a été annulée (annulation du tour).
    #[error("complétion annulée")]
    Aborted,
    /// Le script du mock est épuisé.
    #[error("mock : script épuisé (plus d'étapes de script)")]
    ScriptExhausted,
}

/// Fournisseur de complétion (spec §7.2).
///
/// Une implémentation est stateless du point de vue de la conversation :
/// tout l'historique est porté par [`ModelRequest`].
pub trait ModelProvider: Send + Sync {
    /// Métadonnées du modèle servi (fenêtre, sortie maximale).
    fn model_info(&self) -> ModelInfo;

    /// Lance une complétion ; renvoie le flux à consommer.
    ///
    /// Future boxée (object-safe) : le moteur tient un `dyn ModelProvider`.
    /// La future produite est `Send` (consommée dans des tâches tokio).
    fn complete<'a>(
        &'a self,
        request: ModelRequest<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<ModelStream, ModelError>> + Send + 'a>>;
}
