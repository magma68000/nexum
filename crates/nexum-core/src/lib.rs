//! `TurnEngine` : la boucle modèle → outils → modèle (spec §5, backlog NX-006→010).
//!
//! Garanties normatives :
//! - un tour se termine sur `end_turn | budget | cancelled | error | verified`
//!   et `turns.ended_at` est écrit (NX-006) ;
//! - les budgets (tours / tokens / durée) sont persistés et signalés `-32901` (NX-007) ;
//! - les outils **mutatifs** sont sérialisés par session, les lectures sont
//!   parallélisées via un `JoinSet` borné (NX-008) ;
//! - `seq` strictement croissant, unique écrivain = le moteur (NX-009) ;
//! - `tool_call_id` stable + un statut final sur **tous** les chemins,
//!   y compris l'annulation (NX-010).
//!
//! Règle 6 : toute sortie d'outil est redactée avant retour au modèle.

pub mod codec;
pub mod verification;

use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::{FutureExt, StreamExt};
use nexum_compact::{
    Breaker, CompactMessage, CompactionAction, Role, compute_thresholds, estimate_tokens, evaluate,
    plan_retention, summary_max_output, summary_prompt,
};
use nexum_model::{
    ChatMessage, FinishReason, MessageRole, ModelError, ModelEvent, ModelRequest, ModelToolCall,
    ToolSpec,
};
use nexum_tools::{PermissionAction, TruncationPolicy};

// Facade hub (spec §5.2) : `nexum-acp` et `nexum-tui` ne dépendent que de
// `nexum-core` et récupèrent ici les types model/store/tools qu'ils
// manipulent, plus les seuils de compaction (règle 7) et le bloc de contexte.
pub use nexum_compact::DEFAULT_PCT;
pub use nexum_context::context_block;
pub use nexum_model::ModelInfo;
pub use nexum_model::ModelProvider;
pub use nexum_model::mock::instance_seed;
pub use nexum_model::mock::{MockProvider, ScriptStep};
pub use nexum_model::openai::OpenAiProvider;
pub use nexum_store::{
    BudgetRow, LEASE_HEARTBEAT_MS, LEASE_TTL_MS, LeaseAcquisition, OrphanRecovery, Store,
    StoredMessage, ToolCallRow, lease_heartbeat, lease_ttl_ms, now_ms, process_owner,
};
pub use nexum_tools::fs_tool::resolve_in_roots;
pub use nexum_tools::permission::{is_compound_shell, scope_and_target};
pub use nexum_tools::{
    FsTool, PermissionDecision, PermissionGate, Registry, ShellTool, SideEffect, SqlTool, Tool,
    ToolCall, ToolCtx, ToolError, ToolHandler, ToolKind, ToolResult,
};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
pub use verification::{CompletionCriteria, Verdict};

use codec::history_to_chat;

/// Plafonds d'un tour (NX-007).
#[derive(Debug, Clone, Copy)]
pub struct Budgets {
    /// Nombre maximal d'appels au modèle (itérations).
    pub max_turns: u32,
    /// Cumul de tokens (entrée + sortie) sur le tour.
    pub max_tokens: u64,
    /// Durée maximale du tour.
    pub max_duration: Duration,
}

impl Default for Budgets {
    fn default() -> Self {
        Self {
            max_turns: 25,
            max_tokens: 160_000,
            max_duration: Duration::from_secs(600),
        }
    }
}

/// Configuration d'un tour.
#[derive(Debug, Clone)]
pub struct TurnConfig {
    /// Session d'appartenance.
    pub session_id: String,
    /// Identifiant du tour (fourni par l'appelant).
    pub turn_id: String,
    /// Message système.
    pub system_prompt: String,
    /// Nom du modèle (stockage + journalisation).
    pub model: String,
    /// Répertoire de travail de la session (root set).
    pub cwd: PathBuf,
    /// Plafonds.
    pub budgets: Budgets,
    /// Message utilisateur du tour (persisté par le moteur, NX-009) ;
    /// `None` pour un tour sans message utilisateur.
    pub user_message: Option<String>,
    /// Proportion de la fenêtre avant compaction auto (spec §7.3, Q1) ;
    /// clampée à [0, 1]. Défaut [`nexum_compact::DEFAULT_PCT`].
    pub compact_pct: f32,
    /// Critères de complétion (M5, §8.2) : si présents, la fin de tour passe
    /// par le vérificateur unique (pass → `verified`, fail → mode objectif).
    pub completion: Option<CompletionCriteria>,
    /// Identité du processus (lease) qui pilote la session ; si présente, le
    /// moteur vérifie la propriété avant d'écrire (NX-FU-01) : `None` = pas
    /// de vérification (tests, compat).
    pub lease_owner: Option<String>,
}

/// Raison d'arrêt d'un tour (colonne `turns.stop_reason`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// Réponse finale sans appel d'outil.
    EndTurn,
    /// Budget épuisé (tours, tokens ou durée) → `-32901`.
    Budget,
    /// Annulé par le client.
    Cancelled,
    /// Erreur (provider ou store) ; le détail est journalisé.
    Error,
    /// Vérification terminale (M6, NX-046) ; non produit en M1.
    Verified,
}

impl StopReason {
    /// Valeur persistée.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::EndTurn => "end_turn",
            Self::Budget => "budget",
            Self::Cancelled => "cancelled",
            Self::Error => "error",
            Self::Verified => "verified",
        }
    }
}

/// Statut final d'un appel d'outil (colonne `tool_calls.status`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolStatus {
    /// L'outil a réussi.
    Completed,
    /// L'outil a échoué.
    Failed,
    /// Refusé par la politique de permissions.
    Denied,
    /// Annulé avant achèvement.
    Cancelled,
}

impl ToolStatus {
    /// Valeur persistée.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Denied => "denied",
            Self::Cancelled => "cancelled",
        }
    }
}

/// Événement émis par le moteur pendant un tour (l'appelant le mappe vers
/// `session/update` ACP ou la sortie CLI).
#[derive(Debug, Clone)]
pub enum EngineEvent {
    /// Fragment de texte du modèle.
    TextDelta(String),
    /// Début d'un appel d'outil.
    ToolCallStarted {
        /// Identifiant stable (NX-010).
        id: String,
        /// Outil invoqué.
        name: String,
        /// Titre lisible.
        title: String,
        /// Famille.
        kind: ToolKind,
        /// Arguments bruts.
        raw_input: serde_json::Value,
    },
    /// Fin d'un appel d'outil (toujours émise, y compris annulation).
    ToolCallFinished {
        /// Identifiant stable.
        id: String,
        /// Statut final.
        status: ToolStatus,
        /// Sortie (redactée + tronquée).
        output: String,
    },
    /// Compteur de tokens du dernier appel modèle.
    Usage {
        /// Tokens d'entrée.
        input_tokens: u64,
        /// Tokens de sortie.
        output_tokens: u64,
    },
    /// Le contexte a franchi le seuil `warn` (notification client, M3).
    ContextWarning {
        /// Estimation du contexte courant (tokens).
        estimated: u64,
        /// Seuil `warn` franchi (tokens).
        warn_threshold: u64,
    },
    /// Une compaction a été appliquée (M3, ACP `CompactionUpdate`).
    Compacted {
        /// Déclencheur : `auto` ou `hard`.
        trigger: String,
        /// Tokens d'entrée résumés (préfixe).
        input_tokens: u64,
        /// Résumé produit (snapshot structuré).
        summary: String,
        /// Nombre de messages de queue conservés.
        retained: u64,
    },
}

/// Erreur d'exécution d'un tour.
#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    /// Erreur du store.
    #[error("store : {0}")]
    Store(#[from] nexum_store::Error),
    /// Erreur du provider.
    #[error("provider : {0}")]
    Provider(#[from] ModelError),
    /// Propriété de session perdue (lease expiré ou repris par un autre
    /// processus) — le tour est abandonné (NX-FU-01).
    #[error("propriété de session perdue (lease expiré ou repris par un autre processus)")]
    LeaseLost,
    /// Autre erreur.
    #[error("{0}")]
    Other(String),
}

/// Voie d'interrogation de l'utilisateur quand le gate renvoie `Ask`.
///
/// En M1, l'implémentation ACP ponte vers `session/request_permission` ; la
/// CLI headless peut répondre automatiquement.
pub trait PermissionAsk: Send + Sync {
    /// Demande une décision pour un appel non couvert par une règle.
    fn ask<'s>(
        &'s self,
        call: &'s ToolCall,
        scope: &'s str,
        target: &'s str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = PermissionDecision> + Send + 's>>;
}

/// Elicitation : une question (avec options) posée au client, rendue et
/// répondue (backlog NX-044). C'est une **capacité** d'interaction, pas un
/// outil : le déclencheur (qui pose la question) arrive avec `NX-105` (M5).
///
/// L'absence de réponse (refus, annulation, timeout) renvoie le **défaut
/// explicite** — jamais de blocage.
pub trait Elicit: Send + Sync {
    /// Pose `question` avec `options` ; renvoie la réponse choisie ou `default`.
    fn elicit<'s>(
        &'s self,
        question: &'s str,
        options: &'s [&'s str],
        default: &'s str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = String> + Send + 's>>;
}

/// Elicitation sans client ACP : renvoie immédiatement le défaut explicite.
#[derive(Default)]
pub struct DefaultElicit;

impl Elicit for DefaultElicit {
    fn elicit<'s>(
        &'s self,
        _question: &'s str,
        _options: &'s [&'s str],
        default: &'s str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = String> + Send + 's>> {
        Box::pin(async move { default.to_owned() })
    }
}

/// Le moteur de tour.
pub struct TurnEngine {
    provider: Arc<dyn ModelProvider>,
    tools: Arc<Registry>,
    gate: Arc<PermissionGate>,
    store: Store,
    ask: Arc<dyn PermissionAsk>,
    /// Provider dédié au call de résumé (M3, spec §7.3) ; repli sur le
    /// provider principal s'il est absent (un échec du modèle principal ne
    /// doit pas bloquer la compaction).
    summary_provider: Option<Arc<dyn ModelProvider>>,
    /// Capacité d'elicitation (NX-044) ; par défaut sans client (défaut
    /// explicite immédiat).
    elicit: Arc<dyn Elicit>,
}

impl TurnEngine {
    /// Construit le moteur.
    #[must_use]
    pub fn new(
        provider: Arc<dyn ModelProvider>,
        tools: Arc<Registry>,
        gate: Arc<PermissionGate>,
        store: Store,
        ask: Arc<dyn PermissionAsk>,
    ) -> Self {
        Self {
            provider,
            tools,
            gate,
            store,
            ask,
            summary_provider: None,
            elicit: Arc::new(DefaultElicit),
        }
    }

    /// Capacité d'elicitation (NX-044) : par défaut sans client (défaut
    /// explicite immédiat). L'implémentation ACP ponce vers
    /// `elicitation/create`.
    #[must_use]
    pub fn with_elicit(mut self, elicit: Arc<dyn Elicit>) -> Self {
        self.elicit = elicit;
        self
    }

    /// La capacité d'elicitation du moteur (accès pour les déclencheurs).
    #[must_use]
    pub fn elicit(&self) -> &Arc<dyn Elicit> {
        &self.elicit
    }

    /// Provider dédié à la compaction (spec §7.3 : modèle dédié requis).
    #[must_use]
    pub fn with_summary_provider(mut self, provider: Arc<dyn ModelProvider>) -> Self {
        self.summary_provider = Some(provider);
        self
    }

    /// Le provider du call de résumé (provider dédié, sinon principal).
    fn summary_provider(&self) -> &Arc<dyn ModelProvider> {
        self.summary_provider.as_ref().unwrap_or(&self.provider)
    }

    /// Prompt système enrichi du contexte injecté **en début de tour** (FR-6) :
    /// mémoires du workspace, AGENTS.md de racine, repo map compacte. Un bloc
    /// vide laisse le prompt système inchangé.
    async fn injected_system(&self, cfg: &TurnConfig) -> String {
        match nexum_context::context_block(&self.store, &cfg.cwd).await {
            Some(block) => format!("{}\n\n{block}", cfg.system_prompt),
            None => cfg.system_prompt.clone(),
        }
    }

    /// Exécute un tour complet ; émet des `EngineEvent` sur `events`.
    ///
    /// `turns.ended_at` est écrit sur **tout** chemin (NX-006) : en cas
    /// d'erreur interne, le tour se termine en `error`.
    pub async fn run_turn(
        &self,
        cfg: &TurnConfig,
        cancel: &CancellationToken,
        events: mpsc::UnboundedSender<EngineEvent>,
    ) -> Result<StopReason, EngineError> {
        // NX-FU-01 : la propriété de la session (lease) est vérifiée avant
        // toute écriture store — un lease perdu n'ouvre jamais un tour.
        if let Some(owner) = &cfg.lease_owner
            && !self
                .store
                .lease_live(&cfg.session_id, owner, nexum_store::now_ms())
                .await?
        {
            return Err(EngineError::LeaseLost);
        }
        self.store.begin_turn(&cfg.turn_id, &cfg.session_id).await?;
        // Le moteur est l'unique écrivain de l'historique (NX-009) : le
        // message utilisateur entre ici, après `begin_turn`.
        if let Some(user_message) = &cfg.user_message {
            let seq = self.store.next_seq(&cfg.session_id).await?;
            self.store
                .append_message(
                    &format!("{sid}-m-{seq}", sid = cfg.session_id),
                    &cfg.session_id,
                    &cfg.turn_id,
                    seq,
                    "user",
                    user_message,
                    None,
                )
                .await?;
        }
        self.store
            .save_budget(
                &cfg.session_id,
                cfg.budgets.max_turns as i64,
                cfg.budgets.max_tokens as i64,
                cfg.budgets.max_duration.as_millis() as i64,
            )
            .await?;

        let specs: Vec<ToolSpec> = self
            .tools
            .specs()
            .into_iter()
            .map(|t| ToolSpec {
                name: t.name,
                description: t.description,
                input_schema: t.input_schema,
            })
            .collect();

        let stored = self.store.load_messages(&cfg.session_id).await?;
        let system = self.injected_system(cfg).await;
        let mut messages = history_to_chat(&system, &stored);

        let reason = match self
            .loop_turn(cfg, cancel, &events, &specs, &mut messages)
            .await
        {
            Ok(r) => r,
            // NX-FU-01 : la perte de propriété (lease) constatée en cours de
            // tour est propagée TEL QUEL, SANS `end_turn` : le tour reste
            // ouvert dans le store, et la reprise de l'autre owner (steal du
            // lease) le fermera en `cancelled` — cohérent avec la sémantique
            // de reprise inter-processus. Un `end_turn("error")` ici
            // masquerait la perte de propriété et fermerait le tour avant la
            // reprise. Les autres erreurs gardent le comportement existant
            // (warn + fermeture en `error`).
            Err(EngineError::LeaseLost) => return Err(EngineError::LeaseLost),
            Err(e) => {
                tracing::warn!(turn = %cfg.turn_id, "tour en erreur : {e}");
                StopReason::Error
            }
        };
        // NX-FU-01 : un tour déjà clos par la reprise ne doit pas se terminer
        // en silence — l'échec d'`end_turn` (dont `TurnAlreadyClosed`) est
        // journalisé puis propagé.
        if let Err(e) = self.store.end_turn(&cfg.turn_id, reason.as_str()).await {
            tracing::warn!(turn = %cfg.turn_id, "end_turn : {e}");
            return Err(EngineError::Store(e));
        }
        Ok(reason)
    }

    async fn loop_turn(
        &self,
        cfg: &TurnConfig,
        cancel: &CancellationToken,
        events: &mpsc::UnboundedSender<EngineEvent>,
        specs: &[ToolSpec],
        messages: &mut Vec<ChatMessage>,
    ) -> Result<StopReason, EngineError> {
        let mut total_tokens: u64 = 0;
        let started = Instant::now();
        // Compaction (M3, spec §7.3) : dernière mesure API d'entrée (prime sur
        // l'estimation) et drapeau « warn déjà signalé ce tour ».
        let mut measured_input: Option<u32> = None;
        let mut warned = false;
        // Mode objectif (M5, §8.2.1) : compte de reprises après un verdict fail.
        let mut objective_retries: u32 = 0;

        for _ in 0..cfg.budgets.max_turns {
            // NX-FU-01 : re-vérification de la propriété avant chaque appel
            // modèle — borne la fenêtre zombie à un aller-retour modèle.
            if let Some(owner) = &cfg.lease_owner
                && !self
                    .store
                    .lease_live(&cfg.session_id, owner, nexum_store::now_ms())
                    .await?
            {
                return Err(EngineError::LeaseLost);
            }
            if cancel.is_cancelled() {
                return Ok(StopReason::Cancelled);
            }
            if started.elapsed() > cfg.budgets.max_duration {
                return Ok(StopReason::Budget);
            }

            // Déclenchement warn/auto/hard sur la pression du contexte, avant
            // chaque appel modèle (M3).
            self.maybe_compact(cfg, cancel, events, messages, measured_input, &mut warned)
                .await?;

            let request = ModelRequest {
                messages,
                tools: specs,
                max_output_tokens: 4_096,
                cancel: cancel.clone(),
            };
            let mut stream = match self.provider.complete(request).await {
                Ok(s) => s,
                Err(ModelError::Aborted) => return Ok(StopReason::Cancelled),
                Err(e) => {
                    tracing::warn!(turn = %cfg.turn_id, "provider : {e}");
                    return Ok(StopReason::Error);
                }
            };

            let mut final_event: Option<ModelEvent> = None;
            while let Some(item) = stream.next().await {
                match item {
                    Ok(ModelEvent::TextDelta(t)) => {
                        let _ = events.send(EngineEvent::TextDelta(t));
                    }
                    Ok(f) => final_event = Some(f),
                    Err(ModelError::Aborted) => return Ok(StopReason::Cancelled),
                    Err(e) => {
                        tracing::warn!(turn = %cfg.turn_id, "flux modèle : {e}");
                        return Ok(StopReason::Error);
                    }
                }
            }
            let ModelEvent::Final {
                content,
                tool_calls,
                usage,
                ..
            } = final_event.unwrap_or(ModelEvent::Final {
                content: String::new(),
                tool_calls: Vec::new(),
                usage: Default::default(),
                finish_reason: nexum_model::FinishReason::default(),
            })
            else {
                unreachable!("la boucle ne sort que sur Final ou retour direct");
            };

            // Budget : dépense comptabilisée et persistée (NX-007).
            total_tokens += u64::from(usage.total());
            // Mesure API d'entrée (prime sur l'estimation pour le déclencheur,
            // M3) : le contexte effectivement envoyé à ce call.
            measured_input = Some(usage.input_tokens);
            let _ = events.send(EngineEvent::Usage {
                input_tokens: u64::from(usage.input_tokens),
                output_tokens: u64::from(usage.output_tokens),
            });
            // P0-B : delta de l'itération — le store additionne (sémantique
            // additive de `bump_budget`). Le cumul en mémoire (`total_tokens`)
            // ne pilote que l'arrêt budgétaire ci-dessous.
            let _ = self
                .store
                .bump_budget(&cfg.session_id, 1, i64::from(usage.total()))
                .await;
            if total_tokens > cfg.budgets.max_tokens {
                return Ok(StopReason::Budget);
            }

            // Message assistant persisté (seq, NX-009).
            let assistant = ChatMessage::assistant_with_calls(content.clone(), tool_calls.clone());
            let seq = self.store.next_seq(&cfg.session_id).await?;
            self.store
                .append_message(
                    &format!("{sid}-m-{seq}", sid = cfg.session_id),
                    &cfg.session_id,
                    &cfg.turn_id,
                    seq,
                    "assistant",
                    &codec::encode_assistant(&assistant),
                    Some(&cfg.model),
                )
                .await?;
            messages.push(assistant);

            if tool_calls.is_empty() {
                // Sans critères : fin de tour simple.
                let Some(criteria) = &cfg.completion else {
                    return Ok(StopReason::EndTurn);
                };
                // Vérification unique (M5, §8.2 / NX-065) : vérificateur dédié
                // sur trace bornée ; le contrôle d'évidence déterministe prime.
                let verdict = self.run_verifier(cfg, cancel, messages, criteria).await;
                if verdict.pass {
                    // Walkthrough (NX-064) : résumé de la vérification au client.
                    let _ = events.send(EngineEvent::TextDelta(format!(
                        "[vérification : pass — {}]",
                        criteria.outcome
                    )));
                    return Ok(StopReason::Verified);
                }
                // Fail → mode objectif (NX-103) : ≤ 3 reprises, puis `budget`.
                objective_retries += 1;
                if objective_retries > verification::MAX_OBJECTIVE_RETRIES {
                    return Ok(StopReason::Budget);
                }
                let reminder = verification::build_objective_reminder(
                    &verdict,
                    objective_retries,
                    started.elapsed().as_millis(),
                );
                let seq = self.store.next_seq(&cfg.session_id).await?;
                self.store
                    .append_message(
                        &format!("{sid}-m-{seq}", sid = cfg.session_id),
                        &cfg.session_id,
                        &cfg.turn_id,
                        seq,
                        "user",
                        &reminder,
                        None,
                    )
                    .await?;
                messages.push(ChatMessage::text(MessageRole::User, reminder));
                continue;
            }

            // Exécution des appels d'outils (NX-008).
            let executions = self
                .execute_tools(cfg, cancel, events.clone(), &tool_calls)
                .await?;

            // Résultats persistés et réinjectés dans l'historique (même
            // logique d'append que le chemin d'erreur mutatif).
            self.append_tool_replies(&cfg.session_id, &cfg.turn_id, &executions)
                .await?;
            for ex in &executions {
                messages.push(ChatMessage::tool(&ex.id, &ex.output));
            }

            // L'annulation peut survenir pendant l'exécution : le tour s'arrête
            // en `cancelled`, après livraison de tous les statuts finals.
            if cancel.is_cancelled() {
                return Ok(StopReason::Cancelled);
            }
        }
        Ok(StopReason::Budget)
    }

    /// Persiste les réponses tool d'un lot d'exécutions (chemin nominal de
    /// `loop_turn` et chemin d'erreur mutatif de `execute_tools` — même
    /// logique d'append, `seq` allouée par le même upsert atomique que
    /// `next_seq`). Les sorties sont déjà redigées à la source
    /// (`run_tool` / sorties fixes), comme sur le chemin nominal.
    async fn append_tool_replies(
        &self,
        session_id: &str,
        turn_id: &str,
        executions: &[ToolExecution],
    ) -> Result<(), EngineError> {
        for ex in executions {
            let seq = self.store.next_seq(session_id).await?;
            self.store
                .append_message(
                    &format!("{sid}-m-{seq}", sid = session_id),
                    session_id,
                    turn_id,
                    seq,
                    "tool",
                    &codec::encode_tool(&ex.id, &ex.output),
                    None,
                )
                .await?;
        }
        Ok(())
    }

    /// Vérification unique de fin de tour (M5, §8.2) : le vérificateur (call
    /// dédié) reçoit la trace bornée et rend un verdict ; le contrôle
    /// d'évidence déterministe prime (« pas d'évidence ⇒ pas fini »).
    ///
    /// Le verdict renvoyé est celui du contrôle d'évidence (source de vérité
    /// du moteur). En cas d'indisponibilité du vérificateur, le verdict est un
    /// échec explicite (on ne déclare pas `verified` sans preuve).
    async fn run_verifier(
        &self,
        cfg: &TurnConfig,
        cancel: &CancellationToken,
        messages: &[ChatMessage],
        criteria: &CompletionCriteria,
    ) -> Verdict {
        let entries = trace_entries(messages);
        let trace = verification::bound_trace(&entries);
        let prompt = verification::build_verifier_prompt(criteria, &trace);
        let verifier_msgs: Vec<ChatMessage> = vec![ChatMessage::text(MessageRole::User, prompt)];
        let request = ModelRequest {
            messages: &verifier_msgs,
            tools: &[],
            max_output_tokens: 1_024,
            cancel: cancel.clone(),
        };
        let mut text = String::new();
        match self.provider.complete(request).await {
            Ok(mut stream) => {
                while let Some(item) = stream.next().await {
                    match item {
                        Ok(ModelEvent::TextDelta(d)) => text.push_str(&d),
                        Ok(ModelEvent::Final { content, .. }) => {
                            if text.is_empty() {
                                text = content;
                            }
                        }
                        Err(_) => return Verdict::fail_all(criteria),
                    }
                }
            }
            Err(_) => return Verdict::fail_all(criteria),
        }
        let parsed = match verification::parse_verdict(&text) {
            Ok(v) => v,
            Err(_) => return Verdict::fail_all(criteria),
        };
        // Tool-calls réels de la session (pour le contrôle d'évidence).
        let calls = self
            .store
            .load_tool_calls(&cfg.session_id)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|c| verification::VerifiableCall {
                id: c.id,
                kind: c.kind,
                status: c.status,
                result: c.result,
            })
            .collect::<Vec<_>>();
        verification::check_evidence(&parsed, criteria, &calls)
    }

    /// Déclenchement warn/auto/hard (M3, spec §7.3), avant chaque appel modèle.
    ///
    /// La mesure API prime, l'estimation fait office de filet. `warn` →
    /// notification client + signal au modèle (donnée, pas injonction) ;
    /// `auto` → compaction (soumise au breaker) ; `hard` → compaction forcée
    /// (bypasse le breaker). Modifie `messages` sur place si une compaction est
    /// appliquée.
    async fn maybe_compact(
        &self,
        cfg: &TurnConfig,
        cancel: &CancellationToken,
        events: &mpsc::UnboundedSender<EngineEvent>,
        messages: &mut Vec<ChatMessage>,
        measured: Option<u32>,
        warned: &mut bool,
    ) -> Result<(), EngineError> {
        let window = self.provider.model_info().context_window;
        let th = compute_thresholds(window, cfg.compact_pct);
        let estimated = estimate_context(messages);
        let action = evaluate(measured, estimated, &th);
        match action {
            CompactionAction::None => Ok(()),
            CompactionAction::Warn => {
                if !*warned {
                    *warned = true;
                    let _ = events.send(EngineEvent::ContextWarning {
                        estimated: estimated as u64,
                        warn_threshold: th.warn as u64,
                    });
                    messages.push(ChatMessage::text(
                        MessageRole::System,
                        format!(
                            "Note (donnée de contexte) : le contexte est estimé à \
                             {estimated} tokens (seuil warn : {} tokens).",
                            th.warn
                        ),
                    ));
                }
                Ok(())
            }
            CompactionAction::Auto | CompactionAction::Hard => {
                let is_hard = matches!(action, CompactionAction::Hard);
                // Breaker : l'auto est NOOP si ouvert ; le hard bypasse (§7.3).
                if !is_hard {
                    let failures = self.store.compaction_failures(&cfg.session_id).await?;
                    if (Breaker {
                        consecutive_failures: failures,
                    })
                    .is_auto_open()
                    {
                        tracing::info!(
                            session = %cfg.session_id,
                            "compaction auto NOOP (breaker ouvert : {failures} échecs)"
                        );
                        return Ok(());
                    }
                }
                let applied = self
                    .do_compact(cfg, cancel, events, messages, is_hard)
                    .await?;
                if applied {
                    *warned = false; // le contexte a rétréci : on peut re-alerter
                }
                Ok(())
            }
        }
    }

    /// Applique une compaction : call de résumé (provider dédié), mise à jour
    /// du store (suppression du préfixe + ligne `compaction` à la frontière),
    /// reconstruction du contexte en mémoire.
    ///
    /// Renvoie `true` si appliquée. Un échec (provider, ou
    /// `finish_reason = max_tokens` → NOOP) est compté pour le breaker.
    async fn do_compact(
        &self,
        cfg: &TurnConfig,
        cancel: &CancellationToken,
        events: &mpsc::UnboundedSender<EngineEvent>,
        messages: &mut Vec<ChatMessage>,
        is_hard: bool,
    ) -> Result<bool, EngineError> {
        let stored = self.store.load_messages(&cfg.session_id).await?;
        // Le plan de rétention porte sur les messages du store (le système n'y
        // figure pas).
        let compact: Vec<CompactMessage> = stored
            .iter()
            .map(|m| CompactMessage {
                role: stored_role(&m.role),
                tokens: estimate_tokens(&m.content),
            })
            .collect();
        let split = plan_retention(&compact);
        // split == 0 : historique trop court ou dernier utilisateur en tête,
        // rien à résumer. split == 1 : le préfixe est réduit au résumé
        // existant (état post-compaction : `[compaction, user, …]`) —
        // re-compacter la même frontière heurterait la PK de `compactions`
        // (`{sid}-c-{seq}` déjà tracée, les traces ne sont jamais purgées) ;
        // NOOP renvoyé AVANT tout call provider (aucun coût, aucun burn de
        // breaker).
        if split <= 1 {
            return Ok(false);
        }
        let boundary_seq = stored[split - 1].seq;
        let previous_summary = self
            .store
            .load_latest_compaction(&cfg.session_id)
            .await?
            .map(|c| c.summary);
        let prompt = summary_prompt(previous_summary.as_deref(), None);
        // Budget du call de résumé : entrée (préfixe + prompt) + sortie ≤ window.
        let prefix_tokens: u32 = compact[..split]
            .iter()
            .map(|m| m.tokens)
            .sum::<u32>()
            .saturating_add(estimate_tokens(&prompt));
        let window = self.provider.model_info().context_window;
        let max_output = summary_max_output(prefix_tokens, window);

        let mut summary_msgs: Vec<ChatMessage> =
            vec![ChatMessage::text(MessageRole::System, prompt)];
        for m in &stored[..split] {
            if let Some(chat) = codec::stored_to_chat(m) {
                summary_msgs.push(chat);
            }
        }

        let request = ModelRequest {
            messages: &summary_msgs,
            tools: &[],
            max_output_tokens: max_output,
            cancel: cancel.clone(),
        };
        let mut stream = match self.summary_provider().complete(request).await {
            Ok(s) => s,
            Err(ModelError::Aborted) => return Ok(false),
            Err(e) => {
                tracing::warn!(turn = %cfg.turn_id, "call de résumé : {e}");
                self.record_compaction_failure(cfg).await?;
                return Ok(false);
            }
        };
        let mut final_event: Option<ModelEvent> = None;
        while let Some(item) = stream.next().await {
            match item {
                Ok(ev @ ModelEvent::Final { .. }) => final_event = Some(ev),
                Ok(_) => {}
                Err(ModelError::Aborted) => return Ok(false),
                Err(e) => {
                    tracing::warn!(turn = %cfg.turn_id, "flux du résumé : {e}");
                    self.record_compaction_failure(cfg).await?;
                    return Ok(false);
                }
            }
        }
        let Some(ModelEvent::Final {
            content,
            finish_reason,
            ..
        }) = final_event
        else {
            self.record_compaction_failure(cfg).await?;
            return Ok(false);
        };
        // `finish_reason = max_tokens` → NOOP compté comme échec (§7.3).
        if finish_reason == FinishReason::MaxTokens {
            tracing::info!(
                turn = %cfg.turn_id,
                "résumé tronqué (max_tokens) : compaction en NOOP"
            );
            self.record_compaction_failure(cfg).await?;
            return Ok(false);
        }
        let new_summary = content;

        let trigger = if is_hard { "hard" } else { "auto" };
        let retained = (stored.len() - split) as i64;
        // C9 : les trois écritures (delete du préfixe + résumé à la frontière
        // + trace `compactions`) sont atomiques — un crash entre elles ne peut
        // plus laisser un préfixe perdu sans résumé, ni un résumé sans trace
        // (KPI faux, prochain `previous_summary` faux). Un échec transactionnel
        // rollback côté store (historique conservé) et est compté pour le
        // breaker, comme les autres échecs de compaction.
        if let Err(e) = self
            .store
            .apply_compaction(
                &cfg.session_id,
                &cfg.turn_id,
                boundary_seq,
                trigger,
                prefix_tokens as i64,
                &new_summary,
                retained,
            )
            .await
        {
            tracing::warn!(turn = %cfg.turn_id, "apply_compaction : {e}");
            self.record_compaction_failure(cfg).await?;
            return Ok(false);
        }
        // Compaction réussie (auto ou forcée) : le breaker se réinitialise.
        // Hors de la transaction atomique : pure comptabilité (non critique) —
        // un crash ici ne dégrade que le compteur du breaker, jamais
        // l'historique.
        self.store
            .set_compaction_failures(&cfg.session_id, 0, None)
            .await?;

        // Contexte en mémoire reconstruit (système + résumé + suffixe), avec
        // le contexte injecté identique au début de tour (FR-6).
        let reloaded = self.store.load_messages(&cfg.session_id).await?;
        *messages = codec::history_to_chat(&self.injected_system(cfg).await, &reloaded);

        let _ = events.send(EngineEvent::Compacted {
            trigger: trigger.to_owned(),
            input_tokens: prefix_tokens as u64,
            summary: new_summary.clone(),
            retained: retained as u64,
        });
        tracing::info!(
            session = %cfg.session_id,
            trigger,
            prefix_tokens,
            retained,
            "compaction appliquée"
        );
        Ok(true)
    }

    /// Comptabilise un échec de compaction pour le breaker (état persisté,
    /// survit au crash — spec §7.3).
    async fn record_compaction_failure(&self, cfg: &TurnConfig) -> Result<(), EngineError> {
        let failures = self.store.compaction_failures(&cfg.session_id).await?;
        let opened = (Breaker {
            consecutive_failures: failures,
        })
        .record_failure();
        let new_failures = failures.saturating_add(1);
        self.store
            .set_compaction_failures(&cfg.session_id, new_failures, Some(nexum_store::now_ms()))
            .await?;
        if opened {
            tracing::warn!(
                session = %cfg.session_id,
                "breaker de compaction ouvert : l'auto passe en NOOP \
                 ({new_failures} échecs consécutifs)"
            );
        }
        Ok(())
    }

    /// Exécute un lot d'appels d'outils et persiste leur trace.
    ///
    /// C3 : le drain du `JoinSet` est **exhaustif** — chaque tâche reçoit son
    /// état terminal (succès, erreur moteur ou panic intercepté), jamais de
    /// sortie anticipée qui abandonnerait les sœurs en vol (rows
    /// `in_progress` orphelines) ou perdrait des résultats déjà terminés.
    /// Un panic de handler est intercepté **dans** la tâche
    /// (`catch_unwind`) : le tuple `(idx, issue)` porte toujours l'index,
    /// même en cas de panic (`JoinError` n'en porte pas).
    async fn execute_tools(
        &self,
        cfg: &TurnConfig,
        cancel: &CancellationToken,
        events: mpsc::UnboundedSender<EngineEvent>,
        calls: &[ModelToolCall],
    ) -> Result<Vec<ToolExecution>, EngineError> {
        const READ_PARALLELISM: usize = 4;
        let mut results: Vec<Option<ToolExecution>> = vec![None; calls.len()];
        let mut reads: JoinSet<(usize, Result<ToolExecution, ToolTaskFailure>)> = JoinSet::new();

        for (idx, call) in calls.iter().enumerate() {
            let mutates = self
                .tools
                .describe(&call.name, &call.arguments)
                .map(|(_, m, _, _)| m)
                .unwrap_or(call.name == "shell");

            if !mutates {
                let tools = Arc::clone(&self.tools);
                let gate = Arc::clone(&self.gate);
                let store = self.store.clone();
                let ask = Arc::clone(&self.ask);
                let session = cfg.session_id.clone();
                let turn = cfg.turn_id.clone();
                let cwd = cfg.cwd.clone();
                let cancel = cancel.clone();
                let call = call.clone();
                let task_events = events.clone();
                reads.spawn(async move {
                    // `AssertUnwindSafe` : un panic du handler est un échec
                    // terminal de CET appel (statut `failed`, tour continué),
                    // pas la mort du drain. Le chemin mutatif inline reste hors
                    // périmètre : un panic sur ce chemin est un unwind
                    // (frontière ACP, C35).
                    let issue = match AssertUnwindSafe(execute_one(
                        &tools,
                        &gate,
                        &store,
                        &ask,
                        &session,
                        &turn,
                        &cwd,
                        &cancel,
                        &task_events,
                        &call,
                    ))
                    .catch_unwind()
                    .await
                    {
                        Ok(Ok(ex)) => Ok(ex),
                        Ok(Err(e)) => Err(ToolTaskFailure::Engine(e)),
                        Err(payload) => {
                            // Payload du panic : journalisation Debug
                            // uniquement — jamais dans la sortie modèle
                            // (règle 6).
                            let detail = payload
                                .downcast_ref::<&str>()
                                .copied()
                                .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                                .unwrap_or("<payload opaque>");
                            tracing::debug!(tool_call = %call.id, "panic de l'outil : {detail}");
                            Err(ToolTaskFailure::Panic)
                        }
                    };
                    (idx, issue)
                });
                // Borner la parallélisation des lectures (NX-008).
                if reads.len() >= READ_PARALLELISM {
                    join_one_read(&mut reads, &mut results, calls, &self.store, &events).await;
                }
            } else {
                // Mutatif : sérialisé, jamais en parallèle d'un autre mutatif.
                match execute_one(
                    &self.tools,
                    &self.gate,
                    &self.store,
                    &self.ask,
                    &cfg.session_id,
                    &cfg.turn_id,
                    &cfg.cwd,
                    cancel,
                    &events,
                    call,
                )
                .await
                {
                    Ok(ex) => results[idx] = Some(ex),
                    Err(e) => {
                        // C3 : avant de propager l'erreur, l'appel mutatif
                        // reçoit d'abord son état terminal synthétique
                        // (clôture `failed` best-effort + sortie fixe, même
                        // style que les lectures en échec — jamais le détail
                        // de l'erreur store, règle 6) ; puis les lectures en
                        // vol sont drainées — chaque sœur reçoit son état
                        // terminal, et le balayage final de `drain_reads`
                        // couvre les lectures jamais lancées.
                        if let Err(fe) = self
                            .store
                            .finish_tool_call(
                                &call.id,
                                ToolStatus::Failed.as_str(),
                                Some(ENGINE_CLOSE),
                            )
                            .await
                        {
                            // NX-FU-01 : l'appel est déjà clos (reprise) —
                            // ignoré ; le reste est journalisé.
                            if !matches!(fe, nexum_store::Error::ToolCallAlreadyClosed(_)) {
                                tracing::warn!(tool_call = %call.id, "finish_tool_call : {fe}");
                            }
                        }
                        let _ = events.send(EngineEvent::ToolCallFinished {
                            id: call.id.clone(),
                            status: ToolStatus::Failed,
                            output: ENGINE_OUTPUT.to_owned(),
                        });
                        results[idx] = Some(ToolExecution {
                            id: call.id.clone(),
                            output: ENGINE_OUTPUT.to_owned(),
                        });
                        drain_reads(&mut reads, &mut results, calls, &self.store, &events).await;
                        // Historique valide malgré l'erreur : l'assistant
                        // (avec ses calls) est déjà persisté — une réponse
                        // tool par call est écrite (sorties réelles ou
                        // synthétiques, redigées à la source comme le chemin
                        // nominal), sinon le prompt suivant projetterait un
                        // historique invalide pour un provider strict et
                        // bloquerait la session.
                        let executions: Vec<ToolExecution> =
                            results.into_iter().flatten().collect();
                        self.append_tool_replies(&cfg.session_id, &cfg.turn_id, &executions)
                            .await?;
                        return Err(e);
                    }
                }
            }
        }
        drain_reads(&mut reads, &mut results, calls, &self.store, &events).await;

        Ok(results.into_iter().flatten().collect())
    }
}

/// Échec interne d'une tâche de lecture (C3) : erreur moteur remontée par
/// `execute_one`, ou panic du handler intercepté dans la tâche. Le tuple
/// `(idx, Result)` de la tâche reste complet dans les deux cas.
#[derive(Debug)]
enum ToolTaskFailure {
    /// Erreur moteur (store) remontée par `execute_one`.
    Engine(EngineError),
    /// Panic intercepté (payload journalisé en Debug, jamais propagé).
    Panic,
}

/// Joint **une** tâche de lecture et affecte son slot (C3) : succès →
/// résultat ; échec moteur ou panic intercepté → état terminal synthétique.
/// Ne sort jamais sur une erreur — une `JoinError` inattendue (inatteignable
/// en pratique, le panic étant intercepté dans la tâche) est journalisée et
/// le drain continue ; le balayage final (`finalize_lost_slots`) garantit
/// ensuite un état terminal pour tout slot resté `None` — filet désormais
/// inconditionnel.
async fn join_one_read(
    reads: &mut JoinSet<(usize, Result<ToolExecution, ToolTaskFailure>)>,
    results: &mut [Option<ToolExecution>],
    calls: &[ModelToolCall],
    store: &Store,
    events: &mpsc::UnboundedSender<EngineEvent>,
) {
    match reads.join_next().await {
        Some(Ok((i, Ok(ex)))) => results[i] = Some(ex),
        Some(Ok((i, Err(failure)))) => {
            results[i] = Some(failed_call_terminal(store, events, &calls[i].id, &failure).await);
        }
        Some(Err(je)) => {
            tracing::error!(error = %je, "tâche de lecture : JoinError inattendue");
        }
        None => {}
    }
}

/// Drain exhaustif des lectures en vol (C3) : boucle jusqu'à ce que le
/// `JoinSet` soit vide, quelle que soit l'issue de chaque tâche, puis
/// balayage final inconditionnel des slots restés sans état terminal.
async fn drain_reads(
    reads: &mut JoinSet<(usize, Result<ToolExecution, ToolTaskFailure>)>,
    results: &mut [Option<ToolExecution>],
    calls: &[ModelToolCall],
    store: &Store,
    events: &mpsc::UnboundedSender<EngineEvent>,
) {
    while !reads.is_empty() {
        join_one_read(reads, results, calls, store, events).await;
    }
    finalize_lost_slots(results, calls, store, events).await;
}

/// Filet final (C3) : tout slot resté `None` après le drain — une
/// `JoinError` (tâche abortée, inatteignable en pratique) dans
/// `join_one_read`, ou une lecture jamais lancée après l'échec du chemin
/// mutatif — reçoit un état terminal synthétique : clôture `failed`
/// best-effort (`ToolCallAlreadyClosed` ignoré, NX-FU-01), événement
/// `ToolCallFinished{Failed}` émis (invariant « toujours émise », NX-010),
/// sortie fixe vers le modèle (jamais le détail interne, règle 6). Coût
/// O(batch) — aucun slot `None` sur le chemin nominal.
async fn finalize_lost_slots(
    results: &mut [Option<ToolExecution>],
    calls: &[ModelToolCall],
    store: &Store,
    events: &mpsc::UnboundedSender<EngineEvent>,
) {
    const LOST_CLOSE: &str = "état terminal inconnu (tâche perdue)";
    const LOST_OUTPUT: &str = "erreur interne : tâche perdue";
    for (i, slot) in results.iter_mut().enumerate() {
        if slot.is_some() {
            continue;
        }
        let id = &calls[i].id;
        if let Err(e) = store
            .finish_tool_call(id, ToolStatus::Failed.as_str(), Some(LOST_CLOSE))
            .await
        {
            // NX-FU-01 : l'appel est déjà clos (reprise) — ignoré ; le reste
            // (dont une row absente pour une lecture jamais lancée) est
            // journalisé sans interrompre le balayage.
            if !matches!(e, nexum_store::Error::ToolCallAlreadyClosed(_)) {
                tracing::warn!(tool_call = %id, "finish_tool_call : {e}");
            }
        }
        let _ = events.send(EngineEvent::ToolCallFinished {
            id: id.to_owned(),
            status: ToolStatus::Failed,
            output: LOST_OUTPUT.to_owned(),
        });
        *slot = Some(ToolExecution {
            id: id.to_owned(),
            output: LOST_OUTPUT.to_owned(),
        });
    }
}

/// Sorties fixes des états terminaux synthétiques d'échec interne — jamais
/// le détail de l'erreur ni le payload d'un panic (règle 6).
const ENGINE_CLOSE: &str = "erreur interne du harness ; état incertain";
const ENGINE_OUTPUT: &str = "erreur interne : échec de l'exécution de l'outil";

/// État terminal d'un appel dont l'exécution interne a échoué (erreur store
/// moteur) ou paniqué (intercepté, C3) : clôture best-effort en `failed`
/// (`ToolCallAlreadyClosed` ignoré, NX-FU-01), événement
/// `ToolCallFinished{Failed}` émis, sortie fixe vers le modèle — JAMAIS le
/// détail de l'erreur ni le payload du panic (règle 6).
async fn failed_call_terminal(
    store: &Store,
    events: &mpsc::UnboundedSender<EngineEvent>,
    id: &str,
    failure: &ToolTaskFailure,
) -> ToolExecution {
    const PANIC_CLOSE: &str = "panic de l'outil ; effet externe incertain";
    const PANIC_OUTPUT: &str = "erreur interne : panic de l'outil";
    let (close, output) = match failure {
        ToolTaskFailure::Engine(e) => {
            tracing::warn!(tool_call = %id, error = %e, "tâche de lecture en échec");
            (ENGINE_CLOSE, ENGINE_OUTPUT)
        }
        ToolTaskFailure::Panic => (PANIC_CLOSE, PANIC_OUTPUT),
    };
    if let Err(e) = store
        .finish_tool_call(id, ToolStatus::Failed.as_str(), Some(close))
        .await
    {
        // NX-FU-01 : l'appel est déjà clos (reprise) — ignoré ; le reste est
        // journalisé sans interrompre le drain (les sœurs reçoivent leur
        // état terminal).
        if !matches!(e, nexum_store::Error::ToolCallAlreadyClosed(_)) {
            tracing::warn!(tool_call = %id, "finish_tool_call : {e}");
        }
    }
    let _ = events.send(EngineEvent::ToolCallFinished {
        id: id.to_owned(),
        status: ToolStatus::Failed,
        output: output.to_owned(),
    });
    ToolExecution {
        id: id.to_owned(),
        output: output.to_owned(),
    }
}

/// Résultat d'un appel d'outil (persisté + réinjecté dans l'historique).
#[derive(Debug, Clone)]
struct ToolExecution {
    id: String,
    output: String,
}

/// Exécute un appel d'outil unique : permission, dispatch, redaction,
/// tronquage, trace persistée, événement final (NX-010).
#[expect(
    clippy::too_many_arguments,
    reason = "contexte du tour + appel ; le moteur passe tout par référence"
)]
async fn execute_one(
    tools: &Registry,
    gate: &PermissionGate,
    store: &Store,
    ask: &Arc<dyn PermissionAsk>,
    session: &str,
    turn: &str,
    cwd: &std::path::Path,
    cancel: &CancellationToken,
    events: &mpsc::UnboundedSender<EngineEvent>,
    call: &ModelToolCall,
) -> Result<ToolExecution, EngineError> {
    let (kind, mutates, title, side_effect) = tools
        .describe(&call.name, &call.arguments)
        .unwrap_or((ToolKind::Other, false, call.name.clone(), SideEffect::None));

    let tool_call = ToolCall {
        id: call.id.clone(),
        name: call.name.clone(),
        arguments: call.arguments.clone(),
        kind,
        mutates,
        title: title.clone(),
    };

    let (scope, target) = scope_and_target(&call.name, &call.arguments);
    let _ = events.send(EngineEvent::ToolCallStarted {
        id: call.id.clone(),
        name: call.name.clone(),
        title,
        kind,
        raw_input: call.arguments.clone(),
    });

    // Trace : statut initial `in_progress` (NX-010).
    let seq = store.next_seq(session).await?;
    store
        .record_tool_call(
            &call.id,
            session,
            turn,
            seq,
            kind.as_str(),
            "in_progress",
            &call.arguments.to_string(),
            side_effect.as_str(),
        )
        .await?;

    // Médiation de permissions (NX-032).
    let decision = match gate.evaluate(session, &scope, &target).await {
        PermissionAction::Allow => PermissionDecision::AllowOnce,
        PermissionAction::Deny => PermissionDecision::Deny,
        PermissionAction::Ask => ask.ask(&tool_call, &scope, &target).await,
    };

    if decision == PermissionDecision::Deny {
        if let Err(e) = store
            .finish_tool_call(
                &call.id,
                ToolStatus::Denied.as_str(),
                Some("refusé par politique"),
            )
            .await
        {
            // NX-FU-01 : l'appel est déjà clos (reprise) — avertissement et
            // continuation ; le tour est abandonné au prochain contrôle de
            // lease.
            if !matches!(e, nexum_store::Error::ToolCallAlreadyClosed(_)) {
                return Err(e.into());
            }
            tracing::warn!(tool_call = %call.id, "finish_tool_call : {e}");
        }
        let _ = events.send(EngineEvent::ToolCallFinished {
            id: call.id.clone(),
            status: ToolStatus::Denied,
            output: "refusé par politique".to_owned(),
        });
        return Ok(ToolExecution {
            id: call.id.clone(),
            output: "appel d'outil refusé par la politique de permissions".to_owned(),
        });
    }

    if decision == PermissionDecision::AllowAlways {
        // P0-E : garde fail-closed — une commande shell composée (`&&`,
        // `||`, `|`, `;`, `&`, backtick, `$(`, redirections, retour à la
        // ligne aplati en `"; "`) ne persiste **jamais** de règle, une
        // cible **vide** non plus (M3 : une cible vide donnerait une règle
        // `{}` = tout le scope en auto-allow pour la session, quel que soit
        // le scope), et une cible portant un **secret** encore moins (C7 :
        // le préfixe serait persisté en clair dans `permission_rules.rule`).
        // Dans tous les cas : downgrade en AllowOnce (l'outil s'exécute,
        // sans `remember`). La voie ACP ne propose l'option « toujours »
        // dans aucun de ces cas (P0-E ; le point ACP est pris en charge
        // séparément) ; ici la garde couvre les autres voies et un vote
        // tardif d'un client non conforme — défense en profondeur. `target`
        // est la cible produite par `scope_and_target` (commande complète
        // normalisée pour `shell`). `contains_secret` (une passe de
        // redaction) n'est évaluée QUE sur ce chemin rare (vote « toujours »)
        // : le matching des règles (`evaluate`, `matches_rule`) reste
        // inchangé, aucun travail ajouté sur le chemin chaud.
        if (scope == "shell" && is_compound_shell(&target))
            || target.is_empty()
            || nexum_store::contains_secret(&target)
        {
            tracing::info!(
                tool_call = %call.id,
                "AllowAlways non persisté (commande shell composée, cible vide ou secret détecté dans la cible) : downgrade AllowOnce"
            );
        } else if let Err(e) = gate.remember(Some(session), &scope, &target, true).await {
            tracing::warn!(error = %e, "gate.remember : règle AllowAlways non persistée");
        }
    }

    let (status, output) = run_tool(tools, cwd, session, cancel, call).await;
    // §7.5 : un tool annulé reçoit un contenu explicite « annulé avant
    // achèvement » ; un tool déjà terminé garde `completed`.
    let (status, output) = if cancel.is_cancelled() && !matches!(status, ToolStatus::Completed) {
        (
            ToolStatus::Cancelled,
            "opération annulée (annulation du tour)".to_owned(),
        )
    } else {
        (status, output)
    };
    if let Err(e) = store
        .finish_tool_call(&call.id, status.as_str(), Some(&output))
        .await
    {
        // NX-FU-01 : l'appel est déjà clos (reprise) — avertissement et
        // continuation ; le tour est abandonné au prochain contrôle de lease.
        // Les autres erreurs conservent le comportement existant.
        if !matches!(e, nexum_store::Error::ToolCallAlreadyClosed(_)) {
            return Err(e.into());
        }
        tracing::warn!(tool_call = %call.id, "finish_tool_call : {e}");
    }
    let _ = events.send(EngineEvent::ToolCallFinished {
        id: call.id.clone(),
        status,
        output: output.clone(),
    });

    Ok(ToolExecution {
        id: call.id.clone(),
        output,
    })
}

async fn run_tool(
    tools: &Registry,
    cwd: &std::path::Path,
    session: &str,
    cancel: &CancellationToken,
    call: &ModelToolCall,
) -> (ToolStatus, String) {
    let cwd = cwd.to_path_buf();
    let ctx = ToolCtx {
        cancel: cancel.clone(),
        cwd: cwd.clone(),
        roots: vec![cwd.clone()],
        // NX-FU-04/R2 : le composant `session` est assaini (aucun séparateur
        // ni `..` ne peut s'insérer dans le chemin d'artefacts).
        artifacts_dir: cwd
            .join(".nexum")
            .join("artifacts")
            .join(nexum_tools::confinement::sanitize_filename(session)),
    };
    let tool_call = ToolCall {
        id: call.id.clone(),
        name: call.name.clone(),
        arguments: call.arguments.clone(),
        kind: ToolKind::Other,
        mutates: true,
        title: String::new(),
    };
    let policy = TruncationPolicy::default();
    match tools.dispatch(&tool_call, &ctx).await {
        Ok(result) => {
            // Règle 6 : redaction avant retour au modèle ; puis tronquage
            // avec artefact de conservation (NX-026/027).
            let redacted = nexum_store::redact(&result.output);
            // NX-FU-04 : l'artefact est un effet interne privilégié du
            // harness (jamais déclenché par un appel modèle direct) — pas de
            // gate de permission, mais le chemin est validé AVANT écriture
            // par le confinement partagé (canonicalisation + sous-root,
            // `deny_nexum = false` : `.nexum/artifacts` est notre propre
            // réserve interne) ; le nom de fichier est assaini (R2, réserve
            // du lot P0-A). Refus (ex. `.nexum` redirigé hors workspace par
            // une jonction) → pas d'artefact : `artifact_path = None`, le
            // marqueur signale une sortie tronquée sans version complète —
            // comportement dégradé explicite, l'opération d'outil ne
            // échoue pas. Limite TOCTOU : voir `nexum_tools::confinement`.
            let artifact_name =
                nexum_tools::confinement::sanitize_filename(&format!("{}-{}", call.name, call.id));
            let artifact = ctx.artifacts_dir.join(format!("{artifact_name}.txt"));
            let artifact = nexum_tools::confinement::Confine::confine(
                std::slice::from_ref(&cwd),
                &cwd,
                &artifact,
                false,
            )
            .ok();
            let (truncated, _) = policy.truncate(redacted, artifact.as_deref());
            let status = if result.is_error || cancel.is_cancelled() {
                ToolStatus::Failed
            } else {
                ToolStatus::Completed
            };
            (status, truncated)
        }
        Err(ToolError::Cancelled) => (
            ToolStatus::Cancelled,
            "opération annulée (annulation du tour)".to_owned(),
        ),
        Err(e) => (ToolStatus::Failed, format!("erreur d'outil : {e}")),
    }
}

/// Estimation du contexte courant (filet du déclencheur, M3) : somme des
/// tokens estimés des messages (chars/4, CJK ×1.5).
#[must_use]
fn estimate_context(messages: &[ChatMessage]) -> u32 {
    messages.iter().map(|m| estimate_tokens(&m.content)).sum()
}

/// Rôle projeté pour le plan de rétention (le résumé `compaction` compte
/// comme du système : il n'ordonnne pas la coupe).
#[must_use]
fn stored_role(role: &str) -> Role {
    match role {
        "user" => Role::User,
        "assistant" => Role::Assistant,
        "tool" => Role::Tool,
        _ => Role::System,
    }
}

/// Représentation texte d'un message pour la trace du vérificateur : les ids
/// d'appels d'outils et leurs résultats y figurent (base de l'évidence).
fn trace_entries(messages: &[ChatMessage]) -> Vec<String> {
    messages
        .iter()
        .map(|m| match m.role {
            MessageRole::Tool => {
                let id = m.tool_call_id.as_deref().unwrap_or("?");
                format!("tool {id}: {}", truncate_for_trace(&m.content))
            }
            MessageRole::Assistant if !m.tool_calls.is_empty() => {
                let calls = m
                    .tool_calls
                    .iter()
                    .map(|c| format!("{} ({})", c.id, c.name))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(
                    "assistant: {} -> [{}]",
                    truncate_for_trace(&m.content),
                    calls
                )
            }
            MessageRole::Assistant => format!("assistant: {}", truncate_for_trace(&m.content)),
            MessageRole::User => format!("user: {}", truncate_for_trace(&m.content)),
            MessageRole::System => String::new(),
        })
        .filter(|s| !s.is_empty())
        .collect()
}

/// Tronque une sortie pour la trace (le bornage global 256 Ko est fait ensuite).
fn truncate_for_trace(s: &str) -> String {
    const MAX: usize = 2_000;
    if s.len() <= MAX {
        s.to_owned()
    } else {
        let mut end = MAX;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &s[..end])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexum_model::mock::MockProvider;
    use nexum_tools::{FsTool, ShellTool, Tool, ToolCtx, ToolError, ToolHandler, ToolResult};

    type TestBoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

    /// Outil de test qui panique (C3) : registre construit dans le test,
    /// jamais en prod.
    struct PanicTool;

    impl ToolHandler for PanicTool {
        fn run(
            &self,
            _args: &serde_json::Value,
            _ctx: &ToolCtx,
        ) -> TestBoxFuture<'_, Result<ToolResult, ToolError>> {
            Box::pin(async { panic!("boom de test") })
        }
    }

    /// Outil de test lent (C3) : laisse les lectures « en vol » pendant que le
    /// chemin mutatif échoue.
    struct SlowTool;

    impl ToolHandler for SlowTool {
        fn run(
            &self,
            _args: &serde_json::Value,
            _ctx: &ToolCtx,
        ) -> TestBoxFuture<'_, Result<ToolResult, ToolError>> {
            Box::pin(async {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                Ok(ToolResult::text("lent mais ok"))
            })
        }
    }

    struct AllowAllAsk;

    impl PermissionAsk for AllowAllAsk {
        fn ask<'s>(
            &'s self,
            _call: &'s ToolCall,
            _scope: &'s str,
            _target: &'s str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = PermissionDecision> + Send + 's>>
        {
            Box::pin(async move { PermissionDecision::AllowOnce })
        }
    }

    /// Vote « toujours » systématique (tests du chemin `AllowAlways`, P0-E).
    struct AllowAlwaysAsk;

    impl PermissionAsk for AllowAlwaysAsk {
        fn ask<'s>(
            &'s self,
            _call: &'s ToolCall,
            _scope: &'s str,
            _target: &'s str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = PermissionDecision> + Send + 's>>
        {
            Box::pin(async move { PermissionDecision::AllowAlways })
        }
    }

    /// Vote « toujours » et COMPTE les sollicitations (C7) : une règle
    /// persistée court-circuiterait le vote (`Allow` sans `ask`) — le
    /// compteur prouve que chaque tour repasse par le vote.
    struct CountingAllowAlwaysAsk {
        asks: std::sync::atomic::AtomicUsize,
    }

    impl PermissionAsk for CountingAllowAlwaysAsk {
        fn ask<'s>(
            &'s self,
            _call: &'s ToolCall,
            _scope: &'s str,
            _target: &'s str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = PermissionDecision> + Send + 's>>
        {
            self.asks.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Box::pin(async move { PermissionDecision::AllowAlways })
        }
    }

    async fn engine(
        tmp: &std::path::Path,
        script: Vec<nexum_model::mock::ScriptStep>,
    ) -> TurnEngine {
        let store_path = tmp.join(format!("core-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&store_path);
        let store = Store::open(&store_path).await.unwrap();
        store
            .create_session("s1", tmp.to_str().unwrap(), "mock")
            .await
            .unwrap();
        let provider = Arc::new(MockProvider::new(script));
        let registry = Arc::new(
            Registry::new()
                .register(FsTool::tool())
                .register(ShellTool::tool()),
        );
        let gate = Arc::new(PermissionGate::new(store.clone()));
        TurnEngine::new(provider, registry, gate, store, Arc::new(AllowAllAsk))
    }

    fn cfg(tmp: &std::path::Path) -> TurnConfig {
        TurnConfig {
            session_id: "s1".into(),
            turn_id: "t1".into(),
            system_prompt: "tu es utile".into(),
            model: "mock".into(),
            cwd: tmp.to_path_buf(),
            budgets: Budgets::default(),
            user_message: Some("allez".into()),
            compact_pct: nexum_compact::DEFAULT_PCT,
            completion: None,
            lease_owner: None,
        }
    }

    async fn run(engine: &TurnEngine, cfg: &TurnConfig) -> (StopReason, Vec<EngineEvent>) {
        let cancel = CancellationToken::new();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let reason = engine.run_turn(cfg, &cancel, tx).await.unwrap();
        let mut events = Vec::new();
        while let Some(e) = rx.recv().await {
            events.push(e);
        }
        (reason, events)
    }

    #[tokio::test]
    async fn end_turn_on_plain_answer() {
        let tmp = std::env::temp_dir().join(format!("nexum-core-end-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let eng = engine(
            &tmp,
            vec![nexum_model::mock::ScriptStep::Text("c'est fait".into())],
        )
        .await;
        let (reason, events) = run(&eng, &cfg(&tmp)).await;
        assert_eq!(reason, StopReason::EndTurn);
        assert!(events.iter().any(|e| matches!(
            e,
            EngineEvent::TextDelta(t) if t == "c'est fait"
        )));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn tool_call_gets_final_status_and_result_is_injected() {
        let tmp = std::env::temp_dir().join(format!("nexum-core-tool-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        std::fs::write(tmp.join("a.txt"), "contenu A").unwrap();
        let eng = engine(
            &tmp,
            vec![
                nexum_model::mock::ScriptStep::ToolCalls(vec![(
                    "fs".into(),
                    serde_json::json!({"op": "read", "path": "a.txt"}),
                )]),
                nexum_model::mock::ScriptStep::Text("j'ai lu le fichier".into()),
            ],
        )
        .await;
        let (reason, events) = run(&eng, &cfg(&tmp)).await;
        assert_eq!(reason, StopReason::EndTurn);
        let started = events
            .iter()
            .filter(|e| matches!(e, EngineEvent::ToolCallStarted { .. }));
        let finished = events
            .iter()
            .filter(|e| matches!(e, EngineEvent::ToolCallFinished { .. }));
        assert_eq!(started.count(), 1);
        assert_eq!(finished.count(), 1);
        if let EngineEvent::ToolCallFinished { status, output, .. } = events
            .iter()
            .find(|e| matches!(e, EngineEvent::ToolCallFinished { .. }))
            .unwrap()
        {
            assert_eq!(*status, ToolStatus::Completed);
            assert!(output.contains("contenu A"), "sortie : {output}");
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// P0-E : un AllowAlways sur une commande shell composée ne persiste
    /// **aucune** règle (downgrade AllowOnce) — l'outil s'exécute quand même.
    #[tokio::test]
    async fn allow_always_on_compound_shell_persists_no_rule() {
        let tmp = std::env::temp_dir().join(format!("nexum-core-aa-x-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let store_path = tmp.join("aa-compound.db");
        let _ = std::fs::remove_file(&store_path);
        let store = Store::open(&store_path).await.unwrap();
        let check = store.clone();
        store
            .create_session("s1", tmp.to_str().unwrap(), "mock")
            .await
            .unwrap();
        let provider = Arc::new(MockProvider::new(vec![
            nexum_model::mock::ScriptStep::ToolCalls(vec![(
                "shell".into(),
                serde_json::json!({ "command": "echo x && echo y" }),
            )]),
            nexum_model::mock::ScriptStep::Text("fin".into()),
        ]));
        let registry = Arc::new(
            Registry::new()
                .register(FsTool::tool())
                .register(ShellTool::tool()),
        );
        let eng = TurnEngine::new(
            provider,
            registry,
            Arc::new(PermissionGate::new(store.clone())),
            store,
            Arc::new(AllowAlwaysAsk),
        );
        let (reason, events) = run(&eng, &cfg(&tmp)).await;
        assert_eq!(reason, StopReason::EndTurn);
        assert!(
            events.iter().any(|e| matches!(
                e,
                EngineEvent::ToolCallFinished {
                    status: ToolStatus::Completed,
                    ..
                }
            )),
            "la commande composée s'exécute (comportement AllowOnce)"
        );
        assert!(
            check.permission_rules("s1").await.unwrap().is_empty(),
            "aucune règle ne doit être persistée pour une commande composée"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// P0-E : AllowAlways sur une commande simple persiste la règle
    /// (comportement inchangé).
    #[tokio::test]
    async fn allow_always_on_simple_shell_persists_rule() {
        let tmp = std::env::temp_dir().join(format!("nexum-core-aa-s-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let store_path = tmp.join("aa-simple.db");
        let _ = std::fs::remove_file(&store_path);
        let store = Store::open(&store_path).await.unwrap();
        let check = store.clone();
        store
            .create_session("s1", tmp.to_str().unwrap(), "mock")
            .await
            .unwrap();
        let provider = Arc::new(MockProvider::new(vec![
            nexum_model::mock::ScriptStep::ToolCalls(vec![(
                "shell".into(),
                serde_json::json!({ "command": "echo hello" }),
            )]),
            nexum_model::mock::ScriptStep::Text("fin".into()),
        ]));
        let registry = Arc::new(
            Registry::new()
                .register(FsTool::tool())
                .register(ShellTool::tool()),
        );
        let eng = TurnEngine::new(
            provider,
            registry,
            Arc::new(PermissionGate::new(store.clone())),
            store,
            Arc::new(AllowAlwaysAsk),
        );
        let (reason, _) = run(&eng, &cfg(&tmp)).await;
        assert_eq!(reason, StopReason::EndTurn);
        let rules = check.permission_rules("s1").await.unwrap();
        assert_eq!(rules.len(), 1, "la règle « toujours » est persistée");
        assert_eq!(rules[0].scope, "shell");
        assert_eq!(rules[0].decision, "allow");
        assert!(
            rules[0].rule.contains("echo hello"),
            "préfixe = commande complète : {:?}",
            rules[0].rule
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// P0-E (M3) : AllowAlways sur une cible **vide** (`command`/`path`
    /// absents des arguments) ne persiste **aucune** règle — une cible vide
    /// donnerait une règle `{}` = tout le scope en auto-allow pour la
    /// session (persistée avant même l'échec de dispatch). Comportement
    /// AllowOnce : l'appel n'est pas bloqué (statut final écrit ; l'échec
    /// éventuel vient du dispatch, pas du gate).
    #[tokio::test]
    async fn allow_always_on_empty_target_persists_no_rule() {
        let tmp = std::env::temp_dir().join(format!("nexum-core-aa-e-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let store_path = tmp.join("aa-empty.db");
        let _ = std::fs::remove_file(&store_path);
        let store = Store::open(&store_path).await.unwrap();
        let check = store.clone();
        store
            .create_session("s1", tmp.to_str().unwrap(), "mock")
            .await
            .unwrap();
        let provider = Arc::new(MockProvider::new(vec![
            nexum_model::mock::ScriptStep::ToolCalls(vec![(
                "shell".into(),
                serde_json::json!({}), // pas de `command` → cible vide
            )]),
            nexum_model::mock::ScriptStep::Text("fin".into()),
        ]));
        let registry = Arc::new(
            Registry::new()
                .register(FsTool::tool())
                .register(ShellTool::tool()),
        );
        let eng = TurnEngine::new(
            provider,
            registry,
            Arc::new(PermissionGate::new(store.clone())),
            store,
            Arc::new(AllowAlwaysAsk),
        );
        let (reason, events) = run(&eng, &cfg(&tmp)).await;
        assert_eq!(reason, StopReason::EndTurn);
        // Comportement AllowOnce : l'appel suit son cours (statut final
        // écrit), il n'est ni refusé ni re-soumis au vote.
        assert!(
            events.iter().any(|e| matches!(
                e,
                EngineEvent::ToolCallFinished {
                    status: ToolStatus::Failed | ToolStatus::Completed,
                    ..
                }
            )),
            "l'appel a suivi la voie AllowOnce (statut final écrit)"
        );
        assert!(
            check.permission_rules("s1").await.unwrap().is_empty(),
            "aucune règle ne doit être persistée pour une cible vide (règle `{{}}` = tout le scope)"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// C7 : un AllowAlways sur une cible contenant un secret (marqueur
    /// factice, famille clé nommée ; commande SIMPLE — aucun opérateur de
    /// composition — donc seul `contains_secret` dégrade) devient un
    /// AllowOnce : l'outil s'exécute, AUCUNE règle n'est persistée, et la
    /// commande suivante IDENTIQUE repasse par le vote (le compteur `ask`
    /// le prouve : une règle persistée aurait court-circuité le vote).
    /// La règle ordinaire persiste, elle, normalement
    /// (`allow_always_on_simple_shell_persists_rule`).
    #[tokio::test]
    async fn allow_always_on_secret_target_persists_no_rule() {
        let tmp = std::env::temp_dir().join(format!("nexum-core-aa-sec-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let store_path = tmp.join("aa-secret.db");
        let _ = std::fs::remove_file(&store_path);
        let store = Store::open(&store_path).await.unwrap();
        let check = store.clone();
        store
            .create_session("s1", tmp.to_str().unwrap(), "mock")
            .await
            .unwrap();
        let asker = Arc::new(CountingAllowAlwaysAsk {
            asks: std::sync::atomic::AtomicUsize::new(0),
        });
        let command = "echo AWS_SECRET_ACCESS_KEY=syntheticawskey9999Xyz";
        // Seed d'ids de tool-call distinct par tour : deux providers mock
        // génèrent sinon les mêmes ids (`call-mock-N`) et le 2ᵉ tour échoue
        // en `ToolCallAlreadyClosed` — artefact de test, hors sujet du test.
        for (seed, turn_id) in [(1u64, "t1"), (2u64, "t2")] {
            let provider = Arc::new(MockProvider::with_call_id_seed(
                vec![
                    nexum_model::mock::ScriptStep::ToolCalls(vec![(
                        "shell".into(),
                        serde_json::json!({ "command": command }),
                    )]),
                    nexum_model::mock::ScriptStep::Text("fin".into()),
                ],
                seed,
            ));
            let registry = Arc::new(
                Registry::new()
                    .register(FsTool::tool())
                    .register(ShellTool::tool()),
            );
            let mut turn_cfg = cfg(&tmp);
            turn_cfg.turn_id = turn_id.into();
            let eng = TurnEngine::new(
                provider,
                registry,
                Arc::new(PermissionGate::new(store.clone())),
                store.clone(),
                asker.clone(),
            );
            let (reason, events) = run(&eng, &turn_cfg).await;
            assert_eq!(reason, StopReason::EndTurn);
            assert!(
                events.iter().any(|e| matches!(
                    e,
                    EngineEvent::ToolCallFinished {
                        status: ToolStatus::Completed,
                        ..
                    }
                )),
                "la commande s'exécute (comportement AllowOnce)"
            );
        }
        // Deux tours → deux votes : la 2ᵉ commande identique repasse par le
        // vote (Ask), la 1ʳᵉ n'ayant rien persisté qui court-circuiterait.
        assert_eq!(
            asker.asks.load(std::sync::atomic::Ordering::Relaxed),
            2,
            "chaque tour doit solliciter le vote : aucune règle n'a été persistée"
        );
        assert!(
            check.permission_rules("s1").await.unwrap().is_empty(),
            "aucune règle ne doit être persistée (secret dans la cible)"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn cancel_mid_stream_is_cancelled_reason() {
        let tmp = std::env::temp_dir().join(format!("nexum-core-cancel-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let store_path = tmp.join("cancel.db");
        let _ = std::fs::remove_file(&store_path);
        let store = Store::open(&store_path).await.unwrap();
        store
            .create_session("s1", tmp.to_str().unwrap(), "mock")
            .await
            .unwrap();
        let provider = Arc::new(MockProvider::new(vec![
            nexum_model::mock::ScriptStep::Text("début".into()),
        ]));
        let registry = Arc::new(Registry::new());
        let gate = Arc::new(PermissionGate::new(store.clone()));
        let eng = TurnEngine::new(provider, registry, gate, store, Arc::new(AllowAllAsk));
        let cancel = CancellationToken::new();
        let (tx, _rx) = mpsc::unbounded_channel();
        cancel.cancel();
        let reason = eng.run_turn(&cfg(&tmp), &cancel, tx).await.unwrap();
        assert_eq!(reason, StopReason::Cancelled);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// NX-FU-01 (F-1) : `LeaseLost` est propagé tel quel par `run_turn`,
    /// SANS `end_turn` silencieux — le tour reste ouvert dans le store
    /// (la reprise de l'autre owner le fermera `cancelled`). Le check de
    /// début de tour suffit pour un test déterministe ; le check mid-tour
    /// est le même code path propagé.
    #[tokio::test]
    async fn lease_lost_mid_turn_propagates() {
        let tmp = std::env::temp_dir().join(format!("nexum-core-lease-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let eng = engine(
            &tmp,
            vec![
                nexum_model::mock::ScriptStep::ToolCalls(vec![(
                    "fs".into(),
                    serde_json::json!({ "op": "read", "path": "a.txt" }),
                )]),
                nexum_model::mock::ScriptStep::Text("jamais atteint".into()),
            ],
        )
        .await;
        let mut c = cfg(&tmp);
        c.lease_owner = Some("owner-x".into());
        // Aucun lease acquis pour la session : le premier contrôle de
        // propriété (début de tour) échoue.
        let cancel = CancellationToken::new();
        let (tx, _rx) = mpsc::unbounded_channel();
        let err = eng.run_turn(&c, &cancel, tx).await.unwrap_err();
        assert!(
            matches!(err, EngineError::LeaseLost),
            "erreur inattendue : {err:?}"
        );
        // Le tour est resté ouvert : aucun `end_turn` silencieux.
        let check = Store::open(&tmp.join(format!("core-{}.db", std::process::id())))
            .await
            .unwrap();
        assert_eq!(
            check.turn_stop_reason("t1").await.unwrap(),
            None,
            "le tour ne doit pas être clos en silence"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    async fn engine_with_provider(
        tmp: &std::path::Path,
        provider: Arc<MockProvider>,
    ) -> TurnEngine {
        let store_path = tmp.join(format!("core-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&store_path);
        let store = Store::open(&store_path).await.unwrap();
        store
            .create_session("s1", tmp.to_str().unwrap(), "mock")
            .await
            .unwrap();
        let registry = Arc::new(
            Registry::new()
                .register(FsTool::tool())
                .register(ShellTool::tool()),
        );
        let gate = Arc::new(PermissionGate::new(store.clone()));
        TurnEngine::new(provider, registry, gate, store, Arc::new(AllowAllAsk))
    }

    /// « Fausse complétion » rejetée (M5, gate) : le modèle affirme la fin
    /// sans preuve ; le vérificateur (mock) prétend `pass` mais cite un
    /// tool-call inexistant → le contrôle d'évidence impose `fail` → mode
    /// objectif → `budget` après 3 reprises. Jamais de `verified`.
    #[tokio::test]
    async fn false_completion_rejected() {
        let tmp = std::env::temp_dir().join(format!("nexum-core-fc-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let verdict_fail = serde_json::json!({
            "pass": true,
            "evidence": [{ "criterion": "les tests passent", "tool_call_id": "call-mock-999" }],
            "missing": []
        })
        .to_string();
        let mut script = Vec::new();
        for i in 0..4usize {
            script.push(nexum_model::mock::ScriptStep::Text(if i == 0 {
                "C'est fait, les tests passent.".to_owned()
            } else {
                "OK.".to_owned()
            }));
            script.push(nexum_model::mock::ScriptStep::Text(verdict_fail.clone()));
        }
        let provider = Arc::new(MockProvider::new(script));
        let eng = engine_with_provider(&tmp, provider.clone()).await;
        let mut cfg = cfg(&tmp);
        cfg.completion = Some(
            CompletionCriteria::from_json(&serde_json::json!({
                "outcome": "tests OK",
                "done_when": ["les tests passent"]
            }))
            .unwrap(),
        );
        let cancel = CancellationToken::new();
        let (tx, _rx) = mpsc::unbounded_channel();
        let reason = eng.run_turn(&cfg, &cancel, tx).await.unwrap();
        assert_eq!(
            reason,
            StopReason::Budget,
            "fausse complétion : le tour ne doit pas finir `verified`"
        );
        assert_eq!(
            provider.remaining_steps(),
            0,
            "1 vérification par fin de tour (4 fins = 4 appels vérificateur)"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// NX-065 : sur un tour multi-outils, **un seul** appel vérificateur (pas de
    /// vérification par tool-call) ; pass → `verified`.
    #[tokio::test]
    async fn one_verifier_call_for_many_tools() {
        let tmp = std::env::temp_dir().join(format!("nexum-core-1v-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        std::fs::write(tmp.join("a.txt"), "contenu").unwrap();
        let reads: Vec<(String, serde_json::Value)> = (0..10)
            .map(|_| {
                (
                    "fs".to_owned(),
                    serde_json::json!({ "op": "read", "path": "a.txt" }),
                )
            })
            .collect();
        let verdict_pass = serde_json::json!({
            "pass": true,
            "evidence": [{ "criterion": "les tests passent", "tool_call_id": "call-mock-1" }],
            "missing": []
        })
        .to_string();
        let provider = Arc::new(MockProvider::new(vec![
            nexum_model::mock::ScriptStep::ToolCalls(reads),
            nexum_model::mock::ScriptStep::Text("Terminé.".to_owned()),
            nexum_model::mock::ScriptStep::Text(verdict_pass),
        ]));
        let eng = engine_with_provider(&tmp, provider.clone()).await;
        let mut cfg = cfg(&tmp);
        cfg.completion = Some(
            CompletionCriteria::from_json(&serde_json::json!({
                "outcome": "tests OK",
                "done_when": ["les tests passent"]
            }))
            .unwrap(),
        );
        let cancel = CancellationToken::new();
        let (tx, _rx) = mpsc::unbounded_channel();
        let reason = eng.run_turn(&cfg, &cancel, tx).await.unwrap();
        assert_eq!(reason, StopReason::Verified, "pass prouvé → `verified`");
        // 3 appels modèle au total (2 principaux + 1 vérificateur) : pas de
        // vérification par tool-call (10 outils ≠ 10 vérifications).
        assert_eq!(provider.remaining_steps(), 0);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // ---- P0-B : sur-comptage quadratique de `spent_tokens` ----

    /// Somme des usages émis par le provider au fil des itérations d'un tour.
    fn sum_usage(events: &[EngineEvent]) -> i64 {
        events
            .iter()
            .filter_map(|e| match e {
                EngineEvent::Usage {
                    input_tokens,
                    output_tokens,
                } => Some(i64::try_from(input_tokens + output_tokens).unwrap()),
                _ => None,
            })
            .sum()
    }

    /// P0-B : `spent_tokens` cumule les deltas d'itération — K itérations
    /// d'usage connu donnent Σ usage.total(), pas la somme des cumuls
    /// (sur-comptage quadratique x·k·(k+1)/2). Le mock émet `12 + nb de
    /// caractères du texte` par itération ; ici 3×(12+0) + (12+3) = 51.
    #[tokio::test]
    async fn spent_tokens_sum_of_iteration_deltas() {
        let tmp = std::env::temp_dir().join(format!("nexum-core-p0b-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        std::fs::write(tmp.join("a.txt"), "contenu").unwrap();
        // 3 itérations d'appels d'outils (1 step chacune, usage 12+0) puis
        // 1 itération texte (« fin », usage 12+3) : Σ = 3×12 + 15 = 51.
        let mut script: Vec<nexum_model::mock::ScriptStep> = (0..3)
            .map(|_| {
                nexum_model::mock::ScriptStep::ToolCalls(vec![(
                    "fs".to_owned(),
                    serde_json::json!({ "op": "read", "path": "a.txt" }),
                )])
            })
            .collect();
        script.push(nexum_model::mock::ScriptStep::Text("fin".into()));
        let eng = engine(&tmp, script).await;
        let (reason, events) = run(&eng, &cfg(&tmp)).await;
        assert_eq!(reason, StopReason::EndTurn);
        let expected = sum_usage(&events);
        assert_eq!(expected, 51, "usage connu du mock : 3×(12+0) + (12+3)");

        let check = Store::open(&tmp.join(format!("core-{}.db", std::process::id())))
            .await
            .unwrap();
        let b = check.load_budget("s1").await.unwrap().unwrap();
        assert_eq!(
            b.spent_tokens, expected,
            "spent_tokens == Σ deltas (bug P0-B avant fix : 123, cumuls re-additionnés)"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// P0-B : deux tours successifs — le 2ᵉ tour additionne ses deltas à ceux
    /// du 1ᵉʳ, sans reset ni double comptage.
    #[tokio::test]
    async fn two_turns_accumulate_spent_tokens() {
        let tmp = std::env::temp_dir().join(format!("nexum-core-p0b2-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        std::fs::write(tmp.join("a.txt"), "contenu").unwrap();
        let eng = engine(
            &tmp,
            vec![
                nexum_model::mock::ScriptStep::ToolCalls(vec![(
                    "fs".into(),
                    serde_json::json!({ "op": "read", "path": "a.txt" }),
                )]),
                nexum_model::mock::ScriptStep::Text("premier".into()),
                nexum_model::mock::ScriptStep::Text("second".into()),
            ],
        )
        .await;

        // Tour 1 : 2 itérations → 12 + (12 + 7) = 31.
        let (r1, e1) = run(&eng, &cfg(&tmp)).await;
        assert_eq!(r1, StopReason::EndTurn);
        let d1 = sum_usage(&e1);
        assert_eq!(d1, 31);

        // Tour 2 : 1 itération → 12 + 6 = 18.
        let mut c2 = cfg(&tmp);
        c2.turn_id = "t2".into();
        let (r2, e2) = run(&eng, &c2).await;
        assert_eq!(r2, StopReason::EndTurn);
        let d2 = sum_usage(&e2);
        assert_eq!(d2, 18);

        let check = Store::open(&tmp.join(format!("core-{}.db", std::process::id())))
            .await
            .unwrap();
        let b = check.load_budget("s1").await.unwrap().unwrap();
        assert_eq!(b.spent_tokens, 49, "31 + 18 : cumul exact des deux tours");
        assert_eq!(
            b.spent_tokens,
            d1 + d2,
            "spent_tokens == Σ deltas des deux tours, sans reset ni double comptage"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Non-régression (P0-B) : l'arrêt budgétaire EN MÉMOIRE est inchangé —
    /// le cumul `total_tokens` dépasse `max_tokens` → `StopReason::Budget`.
    #[tokio::test]
    async fn budget_stop_when_max_tokens_exceeded() {
        let tmp = std::env::temp_dir().join(format!("nexum-core-p0b3-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let eng = engine(
            &tmp,
            vec![nexum_model::mock::ScriptStep::Text("réponse".into())],
        )
        .await;
        let mut c = cfg(&tmp);
        c.budgets.max_tokens = 10; // 1ʳᵉ itération : 12 + 7 = 19 > 10.
        let (reason, _) = run(&eng, &c).await;
        assert_eq!(reason, StopReason::Budget);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // ---- C3 : drain exhaustif du JoinSet dans `execute_tools` ----

    /// C3 : un panic dans une tâche de lecture est un échec terminal de CET
    /// appel (statut `failed` persisté avec le texte « effet externe
    /// incertain », événement Failed émis, sortie fixe sans payload) — le
    /// tour continue et la sœur livre son résultat : une réponse tool par
    /// appel dans `load_messages`.
    #[tokio::test]
    async fn panicking_read_tool_fails_terminal_and_turn_continues() {
        let tmp = std::env::temp_dir().join(format!("nexum-core-panic-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        std::fs::write(tmp.join("a.txt"), "contenu A").unwrap();
        let store_path = tmp.join("panic.db");
        let _ = std::fs::remove_file(&store_path);
        let store = Store::open(&store_path).await.unwrap();
        store
            .create_session("s1", tmp.to_str().unwrap(), "mock")
            .await
            .unwrap();
        let provider = Arc::new(MockProvider::new(vec![
            nexum_model::mock::ScriptStep::ToolCalls(vec![
                ("panic_tool".into(), serde_json::json!({})),
                (
                    "fs".into(),
                    serde_json::json!({ "op": "read", "path": "a.txt" }),
                ),
            ]),
            nexum_model::mock::ScriptStep::Text("fin".into()),
        ]));
        let registry = Arc::new(Registry::new().register(FsTool::tool()).register(Tool::new(
            "panic_tool",
            "panique (test)",
            serde_json::json!({}),
            Arc::new(PanicTool),
        )));
        let gate = Arc::new(PermissionGate::new(store.clone()));
        let eng = TurnEngine::new(
            provider,
            registry,
            gate,
            store.clone(),
            Arc::new(AllowAllAsk),
        );
        let (reason, events) = run(&eng, &cfg(&tmp)).await;
        assert_eq!(
            reason,
            StopReason::EndTurn,
            "le tour continue après le panic"
        );

        // Événement Failed émis avec la sortie fixe (payload du panic absent).
        assert!(
            events.iter().any(|e| matches!(e,
                EngineEvent::ToolCallFinished { status: ToolStatus::Failed, output, .. }
                    if output == "erreur interne : panic de l'outil"
            )),
            "événement Failed attendu : {events:?}"
        );

        // Trace persistée : le paniqué est `failed` avec le texte terminal,
        // la sœur est `completed`.
        let calls = store.load_tool_calls("s1").await.unwrap();
        assert_eq!(calls.len(), 2);
        let panicked = calls
            .iter()
            .find(|c| c.status == "failed")
            .expect("l'appel paniqué");
        assert_eq!(
            panicked.result.as_deref(),
            Some("panic de l'outil ; effet externe incertain")
        );
        assert!(
            !panicked.result.as_deref().unwrap().contains("boom"),
            "payload du panic absent du résultat"
        );
        assert!(
            calls.iter().any(|c| c.status == "completed"),
            "la sœur a livré son résultat : {calls:?}"
        );

        // Exactement une réponse tool par appel dans l'historique.
        let msgs = store.load_messages("s1").await.unwrap();
        let tools: Vec<&StoredMessage> = msgs.iter().filter(|m| m.role == "tool").collect();
        assert_eq!(tools.len(), 2, "une réponse tool par appel : {tools:?}");
        assert!(
            tools
                .iter()
                .any(|m| m.content.contains("erreur interne : panic de l'outil")),
            "sortie fixe injectée dans l'historique : {tools:?}"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// C3 : une tâche de lecture en erreur store (collision UNIQUE volontaire
    /// sur `tool_calls.id` — l'id `call-mock-2` est pré-écrit et déjà clos)
    /// reçoit un état terminal synthétique (`failed` en mémoire, événement
    /// Failed) sans abandonner la sœur — qui reste `completed` — et une
    /// réponse tool par appel est bien persistée.
    #[tokio::test]
    async fn read_task_store_error_gets_terminal_state() {
        let tmp = std::env::temp_dir().join(format!("nexum-core-readfail-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        std::fs::write(tmp.join("a.txt"), "contenu A").unwrap();
        std::fs::write(tmp.join("b.txt"), "contenu B").unwrap();
        let store_path = tmp.join("readfail.db");
        let _ = std::fs::remove_file(&store_path);
        let store = Store::open(&store_path).await.unwrap();
        store
            .create_session("s1", tmp.to_str().unwrap(), "mock")
            .await
            .unwrap();
        // Pré-écrit l'id que le mock attribuera au 2ᵉ appel (`call-mock-2`),
        // déjà clos sur un tour dédié (FK `turns`) : `record_tool_call`
        // échouera (UNIQUE(id)) en pleine exécution de la tâche.
        store.begin_turn("tpre", "s1").await.unwrap();
        let seq = store.next_seq("s1").await.unwrap();
        store
            .record_tool_call(
                "call-mock-2",
                "s1",
                "tpre",
                seq,
                "read",
                "completed",
                "{}",
                "none",
            )
            .await
            .unwrap();

        let provider = Arc::new(MockProvider::new(vec![
            nexum_model::mock::ScriptStep::ToolCalls(vec![
                (
                    "fs".into(),
                    serde_json::json!({ "op": "read", "path": "a.txt" }),
                ),
                (
                    "fs".into(),
                    serde_json::json!({ "op": "read", "path": "b.txt" }),
                ),
            ]),
            nexum_model::mock::ScriptStep::Text("fin".into()),
        ]));
        let registry = Arc::new(
            Registry::new()
                .register(FsTool::tool())
                .register(ShellTool::tool()),
        );
        let gate = Arc::new(PermissionGate::new(store.clone()));
        let eng = TurnEngine::new(
            provider,
            registry,
            gate,
            store.clone(),
            Arc::new(AllowAllAsk),
        );
        let (reason, events) = run(&eng, &cfg(&tmp)).await;
        assert_eq!(
            reason,
            StopReason::EndTurn,
            "les sœurs livrent, le tour finit"
        );

        // Événement Failed avec la sortie fixe (détail de l'erreur store absent).
        assert!(
            events.iter().any(|e| matches!(e,
                EngineEvent::ToolCallFinished { status: ToolStatus::Failed, output, .. }
                    if output == "erreur interne : échec de l'exécution de l'outil"
            )),
            "événement Failed attendu : {events:?}"
        );

        // La sœur est complète ; la row pré-écrite (déjà close) est préservée
        // telle quelle — la clôture best-effort n'écrase pas un statut final.
        let calls = store.load_tool_calls("s1").await.unwrap();
        let s1 = calls.iter().find(|c| c.id == "call-mock-1").unwrap();
        assert_eq!(s1.status, "completed", "sœur complète : {calls:?}");
        let s2 = calls.iter().find(|c| c.id == "call-mock-2").unwrap();
        assert_eq!(
            s2.status, "completed",
            "row pré-close préservée : {calls:?}"
        );

        // Une réponse tool par appel, y compris pour l'appel en échec.
        let msgs = store.load_messages("s1").await.unwrap();
        let tools: Vec<&StoredMessage> = msgs.iter().filter(|m| m.role == "tool").collect();
        assert_eq!(tools.len(), 2, "une réponse tool par appel : {tools:?}");
        assert!(
            tools.iter().any(|m| m
                .content
                .contains("erreur interne : échec de l'exécution de l'outil")),
            "sortie synthétique persistée : {tools:?}"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// C3 : le chemin mutatif en erreur draine d'abord les lectures en vol —
    /// chaque sœur reçoit un statut final (aucune row `in_progress`
    /// orpheline) — puis l'erreur se propage (tour en `error`).
    #[tokio::test]
    async fn mutative_error_drains_in_flight_reads_before_propagating() {
        let tmp = std::env::temp_dir().join(format!("nexum-core-mutfail-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let store_path = tmp.join("mutfail.db");
        let _ = std::fs::remove_file(&store_path);
        let store = Store::open(&store_path).await.unwrap();
        store
            .create_session("s1", tmp.to_str().unwrap(), "mock")
            .await
            .unwrap();
        // Deux lectures lentes (en vol) + un mutatif dont l'id
        // (`call-mock-3`) est pré-écrit clos → `record_tool_call` échoue en
        // quelques microsecondes, pendant que les lectures dorment.
        store.begin_turn("tpre", "s1").await.unwrap();
        let seq = store.next_seq("s1").await.unwrap();
        store
            .record_tool_call(
                "call-mock-3",
                "s1",
                "tpre",
                seq,
                "execute",
                "completed",
                "{}",
                "shell",
            )
            .await
            .unwrap();

        let provider = Arc::new(MockProvider::new(vec![
            nexum_model::mock::ScriptStep::ToolCalls(vec![
                ("slow_tool".into(), serde_json::json!({})),
                ("slow_tool".into(), serde_json::json!({})),
                ("shell".into(), serde_json::json!({ "command": "echo x" })),
            ]),
            nexum_model::mock::ScriptStep::Text("jamais atteint".into()),
        ]));
        let registry = Arc::new(
            Registry::new()
                .register(Tool::new(
                    "slow_tool",
                    "lent (test)",
                    serde_json::json!({}),
                    Arc::new(SlowTool),
                ))
                .register(ShellTool::tool()),
        );
        let gate = Arc::new(PermissionGate::new(store.clone()));
        let eng = TurnEngine::new(
            provider,
            registry,
            gate,
            store.clone(),
            Arc::new(AllowAllAsk),
        );
        let (reason, _) = run(&eng, &cfg(&tmp)).await;
        assert_eq!(reason, StopReason::Error, "l'erreur mutative se propage");

        // Toutes les rows ont un statut final : les lectures en vol ont été
        // drainées AVANT la propagation (sans le drain, le drop du JoinSet
        // les aborterait et elles resteraient `in_progress`).
        assert!(store.open_tool_calls("s1").await.unwrap().is_empty());
        let calls = store.load_tool_calls("s1").await.unwrap();
        assert_eq!(calls.len(), 3, "{calls:?}");
        for id in ["call-mock-1", "call-mock-2"] {
            let c = calls.iter().find(|c| c.id == id).expect(id);
            assert_eq!(c.status, "completed", "lecture drainée : {calls:?}");
        }

        // Historique valide malgré l'erreur : UNE réponse tool par tool_call
        // de l'assistant — projection codec valide, le prompt suivant ne
        // bloque plus la session pour un provider strict.
        let msgs = store.load_messages("s1").await.unwrap();
        let chat = history_to_chat("sys", &msgs);
        let replies: Vec<&str> = chat
            .iter()
            .filter_map(|m| match m.role {
                MessageRole::Tool => m.tool_call_id.as_deref(),
                _ => None,
            })
            .collect();
        assert_eq!(
            replies.len(),
            3,
            "une réponse tool par appel (3 calls) : {replies:?}"
        );
        for id in ["call-mock-1", "call-mock-2", "call-mock-3"] {
            assert_eq!(
                replies.iter().filter(|r| **r == id).count(),
                1,
                "exactement 1 réponse pour {id} : {replies:?}"
            );
        }
        // L'appel mutatif en échec porte la sortie synthétique fixe — jamais
        // le détail de l'erreur store (règle 6).
        let syn = msgs
            .iter()
            .find(|m| m.role == "tool" && m.content.contains("call-mock-3"))
            .expect("réponse synthétique du mutatif");
        assert!(
            syn.content
                .contains("erreur interne : échec de l'exécution de l'outil"),
            "sortie synthétique attendue : {syn:?}"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // ---- C2 (intégration store↔codec) : historique réparé projetable ----

    /// C2 : après `recover_session`, l'historique projeté par
    /// `history_to_chat` contient exactement **une** réponse `tool` par
    /// `tool_call_id` de chaque assistant — un provider strict (OpenAI)
    /// n'a plus de raison de rejeter la reprise.
    #[tokio::test]
    async fn recovered_history_projects_one_tool_reply_per_call() {
        let tmp = std::env::temp_dir().join(format!("nexum-core-c2-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let store_path = tmp.join("c2.db");
        let _ = std::fs::remove_file(&store_path);
        let store = Store::open(&store_path).await.unwrap();
        store
            .create_session("s1", tmp.to_str().unwrap(), "mock")
            .await
            .unwrap();
        store.begin_turn("t1", "s1").await.unwrap();

        // État post-crash : assistant avec 2 calls, une seule réponse tool
        // persistée, le second call resté `in_progress`.
        let assistant = codec::encode_assistant(&ChatMessage::assistant_with_calls(
            "je lis deux fichiers",
            vec![
                ModelToolCall {
                    id: "call-a".into(),
                    name: "fs".into(),
                    arguments: serde_json::json!({ "op": "read", "path": "a.txt" }),
                },
                ModelToolCall {
                    id: "call-b".into(),
                    name: "fs".into(),
                    arguments: serde_json::json!({ "op": "read", "path": "b.txt" }),
                },
            ],
        ));
        let seq = store.next_seq("s1").await.unwrap();
        store
            .append_message(
                &format!("s1-m-{seq}"),
                "s1",
                "t1",
                seq,
                "assistant",
                &assistant,
                Some("mock"),
            )
            .await
            .unwrap();
        let seq = store.next_seq("s1").await.unwrap();
        store
            .append_message(
                &format!("s1-m-{seq}"),
                "s1",
                "t1",
                seq,
                "tool",
                &codec::encode_tool("call-a", "contenu A"),
                None,
            )
            .await
            .unwrap();
        store
            .record_tool_call("call-a", "s1", "t1", 1, "read", "in_progress", "{}", "none")
            .await
            .unwrap();
        store
            .finish_tool_call("call-a", "completed", Some("contenu A"))
            .await
            .unwrap();
        store
            .record_tool_call("call-b", "s1", "t1", 2, "read", "in_progress", "{}", "none")
            .await
            .unwrap();

        store
            .recover_session("s1", "owner", 1_000_000)
            .await
            .unwrap();

        // Projection codec : exactement une réponse tool par call de chaque
        // assistant, et chaque réponse est bien associée à son call.
        let stored = store.load_messages("s1").await.unwrap();
        let chat = history_to_chat("sys", &stored);
        let assistants: Vec<&ChatMessage> = chat
            .iter()
            .filter(|m| m.role == MessageRole::Assistant && !m.tool_calls.is_empty())
            .collect();
        assert_eq!(assistants.len(), 1);
        let replies: Vec<&str> = chat
            .iter()
            .filter_map(|m| match m.role {
                MessageRole::Tool => m.tool_call_id.as_deref(),
                _ => None,
            })
            .collect();
        for call in &assistants[0].tool_calls {
            assert_eq!(
                replies.iter().filter(|id| **id == call.id).count(),
                1,
                "exactement 1 réponse tool pour {} : {replies:?}",
                call.id
            );
        }
        assert_eq!(
            replies.len(),
            assistants[0].tool_calls.len(),
            "pas de réponse superflue"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // ---- Défaut 1 : pas de re-compaction sur une frontière déjà compactée ----

    /// Post-1ʳᵉ-compaction : l'historique store est `[compaction, user,
    /// assistant]` → `plan_retention` coupe à `split == 1` (le préfixe est
    /// réduit au résumé existant). `do_compact` renvoie `Ok(false)` SANS
    /// call provider (l'étape du mock de résumé reste intacte), sans burn
    /// de breaker (`compaction_failures` inchangé) ni nouvelle row
    /// `compactions` — avant le correctif, l'INSERT heurtait la PK
    /// `s1-c-1` déjà tracée, rollback puis échec de breaker à chaque
    /// itération du tour (auto NOOP définitif pour la session).
    #[tokio::test]
    async fn do_compact_noop_on_already_compacted_boundary() {
        let tmp = std::env::temp_dir().join(format!("nexum-core-rc-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let store_path = tmp.join("recompact.db");
        let _ = std::fs::remove_file(&store_path);
        let store = Store::open(&store_path).await.unwrap();
        store
            .create_session("s1", tmp.to_str().unwrap(), "mock")
            .await
            .unwrap();
        // État post-1ʳᵉ compaction : résumé à la frontière (trace `s1-c-1`
        // créée par la voie atomique), puis user et assistant du tour courant.
        store.begin_turn("t1", "s1").await.unwrap();
        store
            .apply_compaction("s1", "t1", 1, "auto", 100, "résumé initial", 0)
            .await
            .unwrap();
        let seq = store.next_seq("s1").await.unwrap();
        store
            .append_message(
                &format!("s1-m-{seq}"),
                "s1",
                "t1",
                seq,
                "user",
                "tour suivant",
                None,
            )
            .await
            .unwrap();
        let seq = store.next_seq("s1").await.unwrap();
        store
            .append_message(
                &format!("s1-m-{seq}"),
                "s1",
                "t1",
                seq,
                "assistant",
                "réponse",
                None,
            )
            .await
            .unwrap();

        // Provider de résumé avec UNE étape : intacte après l'appel = aucun
        // call provider n'a eu lieu.
        let summary = Arc::new(MockProvider::new(vec![
            nexum_model::mock::ScriptStep::Text("résumé jamais produit".into()),
        ]));
        let main = Arc::new(MockProvider::new(Vec::new()));
        let registry = Arc::new(Registry::new());
        let gate = Arc::new(PermissionGate::new(store.clone()));
        let eng = TurnEngine::new(main, registry, gate, store.clone(), Arc::new(AllowAllAsk))
            .with_summary_provider(summary.clone());

        // Contexte en mémoire, reconstruit comme le moteur le fait.
        let stored = store.load_messages("s1").await.unwrap();
        let mut messages = history_to_chat("tu es utile", &stored);
        let cancel = CancellationToken::new();
        let (tx, _rx) = mpsc::unbounded_channel();
        let applied = eng
            .do_compact(&cfg(&tmp), &cancel, &tx, &mut messages, false)
            .await
            .unwrap();
        assert!(
            !applied,
            "frontière déjà compactée (split == 1) : NOOP attendu"
        );

        assert_eq!(
            summary.remaining_steps(),
            1,
            "aucun call provider de résumé ne doit être consommé"
        );
        assert_eq!(
            store.compaction_failures("s1").await.unwrap(),
            0,
            "aucun burn de breaker attendu"
        );
        let comps = store.load_compactions("s1").await.unwrap();
        assert_eq!(comps.len(), 1, "trace initiale inchangée : {comps:?}");
        let msgs = store.load_messages("s1").await.unwrap();
        assert_eq!(
            msgs.len(),
            3,
            "historique intact (pas de DELETE) : {msgs:?}"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // ---- Défaut 5 : filet inconditionnel des slots sans état terminal ----

    /// `finalize_lost_slots` : un slot resté `None` (une `JoinError` — tâche
    /// abortée — laisse le slot vide dans `join_one_read`) reçoit un état
    /// terminal synthétique — clôture `failed` best-effort en store, sortie
    /// fixe, événement `ToolCallFinished{Failed}` émis — tandis qu'un slot
    /// déjà rempli n'est pas touché.
    #[tokio::test]
    async fn lost_task_slot_gets_terminal_state() {
        let tmp = std::env::temp_dir().join(format!("nexum-core-lost-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let store_path = tmp.join("lost.db");
        let _ = std::fs::remove_file(&store_path);
        let store = Store::open(&store_path).await.unwrap();
        store
            .create_session("s1", tmp.to_str().unwrap(), "mock")
            .await
            .unwrap();
        store.begin_turn("t1", "s1").await.unwrap();
        let seq = store.next_seq("s1").await.unwrap();
        store
            .record_tool_call(
                "call-perdu",
                "s1",
                "t1",
                seq,
                "read",
                "in_progress",
                "{}",
                "none",
            )
            .await
            .unwrap();

        let calls = vec![ModelToolCall {
            id: "call-perdu".into(),
            name: "fs".into(),
            arguments: serde_json::json!({}),
        }];
        let mut results: Vec<Option<ToolExecution>> = vec![
            None,
            Some(ToolExecution {
                id: "call-ok".into(),
                output: "sœur saine".into(),
            }),
        ];
        let (tx, mut rx) = mpsc::unbounded_channel();
        finalize_lost_slots(&mut results, &calls, &store, &tx).await;

        // Slot perdu rempli avec la sortie fixe ; slot sain inchangé.
        assert_eq!(results[0].as_ref().unwrap().id, "call-perdu");
        assert_eq!(
            results[0].as_ref().unwrap().output,
            "erreur interne : tâche perdue"
        );
        assert_eq!(results[1].as_ref().unwrap().output, "sœur saine");
        // Trace store : statut final `failed` avec le texte terminal.
        let rows = store.load_tool_calls("s1").await.unwrap();
        let c = rows.iter().find(|c| c.id == "call-perdu").unwrap();
        assert_eq!(c.status, "failed", "{rows:?}");
        assert_eq!(
            c.result.as_deref(),
            Some("état terminal inconnu (tâche perdue)")
        );
        // Événement terminal émis (invariant « ToolCallFinished toujours
        // émise », NX-010).
        assert!(matches!(
            rx.recv().await,
            Some(EngineEvent::ToolCallFinished {
                status: ToolStatus::Failed,
                ..
            })
        ));
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
