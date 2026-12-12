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

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::StreamExt;
use nexum_compact::{
    Breaker, CompactMessage, CompactionAction, Role, compute_thresholds, estimate_tokens, evaluate,
    plan_retention, summary_max_output, summary_prompt,
};
use nexum_model::{
    ChatMessage, FinishReason, MessageRole, ModelError, ModelEvent, ModelRequest, ModelToolCall,
    ToolSpec,
};
use nexum_tools::{PermissionAction, TruncationPolicy};

// Facade hub (spec §5.2) : `nexum-acp` ne dépend que de `nexum-core` et
// récupère ici les types model/store/tools qu'il manipule.
pub use nexum_model::ModelInfo;
pub use nexum_model::ModelProvider;
pub use nexum_model::mock::{MockProvider, ScriptStep};
pub use nexum_model::openai::OpenAiProvider;
pub use nexum_store::{BudgetRow, Store, StoredMessage, ToolCallRow};
pub use nexum_tools::fs_tool::resolve_in_roots;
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
        self.store.begin_turn(&cfg.turn_id, &cfg.session_id).await?;
        // Le moteur est l'unique écrivain de l'historique (NX-009) : le
        // message utilisateur entre ici, après `begin_turn`.
        if let Some(user_message) = &cfg.user_message {
            let seq = self.store.next_seq(&cfg.session_id).await?;
            self.store
                .append_message(
                    &format!("m-{seq}"),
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
            Err(e) => {
                tracing::warn!(turn = %cfg.turn_id, "tour en erreur : {e}");
                StopReason::Error
            }
        };
        let _ = self.store.end_turn(&cfg.turn_id, reason.as_str()).await;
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
            let _ = self
                .store
                .bump_budget(
                    &cfg.session_id,
                    1,
                    i64::try_from(total_tokens).unwrap_or(i64::MAX),
                )
                .await;
            if total_tokens > cfg.budgets.max_tokens {
                return Ok(StopReason::Budget);
            }

            // Message assistant persisté (seq, NX-009).
            let assistant = ChatMessage::assistant_with_calls(content.clone(), tool_calls.clone());
            let seq = self.store.next_seq(&cfg.session_id).await?;
            self.store
                .append_message(
                    &format!("m-{seq}"),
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
                        &format!("m-{seq}"),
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

            // Résultats persistés et réinjectés dans l'historique.
            for ex in &executions {
                let seq = self.store.next_seq(&cfg.session_id).await?;
                self.store
                    .append_message(
                        &format!("m-{seq}"),
                        &cfg.session_id,
                        &cfg.turn_id,
                        seq,
                        "tool",
                        &codec::encode_tool(&ex.id, &ex.output),
                        None,
                    )
                    .await?;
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
        if split == 0 {
            return Ok(false); // historique trop court : rien à résumer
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

        // Store : le préfixe (dernier résumé inclus) sort du contexte, le
        // résumé prend sa place à la frontière (seq stable, préfixe stable).
        self.store
            .delete_messages_up_to(&cfg.session_id, boundary_seq)
            .await?;
        self.store
            .append_message(
                &format!("c-{boundary_seq}"),
                &cfg.session_id,
                &cfg.turn_id,
                boundary_seq,
                "compaction",
                &new_summary,
                None,
            )
            .await?;
        let trigger = if is_hard { "hard" } else { "auto" };
        let retained = (stored.len() - split) as i64;
        self.store
            .record_compaction(
                &cfg.session_id,
                boundary_seq,
                trigger,
                prefix_tokens as i64,
                &new_summary,
                retained,
            )
            .await?;
        // Compaction réussie (auto ou forcée) : le breaker se réinitialise.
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
    async fn execute_tools(
        &self,
        cfg: &TurnConfig,
        cancel: &CancellationToken,
        events: mpsc::UnboundedSender<EngineEvent>,
        calls: &[ModelToolCall],
    ) -> Result<Vec<ToolExecution>, EngineError> {
        const READ_PARALLELISM: usize = 4;
        let mut results: Vec<Option<ToolExecution>> = vec![None; calls.len()];
        let mut reads: JoinSet<(usize, Result<ToolExecution, EngineError>)> = JoinSet::new();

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
                let events = events.clone();
                reads.spawn(async move {
                    let res = execute_one(
                        &tools, &gate, &store, &ask, &session, &turn, &cwd, &cancel, &events, &call,
                    )
                    .await;
                    (idx, res)
                });
                // Borner la parallélisation des lectures (NX-008).
                if reads.len() >= READ_PARALLELISM
                    && let Some(Ok((i, r))) = reads.join_next().await
                {
                    results[i] = Some(r?);
                }
            } else {
                // Mutatif : sérialisé, jamais en parallèle d'un autre mutatif.
                let res = execute_one(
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
                .await?;
                results[idx] = Some(res);
            }
        }
        while let Some(Ok((i, r))) = reads.join_next().await {
            results[i] = Some(r?);
        }

        Ok(results.into_iter().flatten().collect())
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
        store
            .finish_tool_call(
                &call.id,
                ToolStatus::Denied.as_str(),
                Some("refusé par politique"),
            )
            .await?;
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
        let _ = gate.remember(Some(session), &scope, &target, true).await;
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
    store
        .finish_tool_call(&call.id, status.as_str(), Some(&output))
        .await?;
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
        artifacts_dir: cwd.join(".nexum").join("artifacts").join(session),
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
            let artifact = ctx
                .artifacts_dir
                .join(format!("{}-{}.txt", call.name, call.id));
            let (truncated, _) = policy.truncate(redacted, Some(&artifact));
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

/// Portée et cible d'un appel (pour le gate, NX-032).
fn scope_and_target(name: &str, args: &serde_json::Value) -> (String, String) {
    match name {
        "shell" => {
            let cmd = args
                .get("command")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let first = cmd.split_whitespace().next().unwrap_or("");
            ("shell".to_owned(), first.to_owned())
        }
        "fs" => {
            let op = args
                .get("op")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("read");
            let path = args
                .get("path")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            (format!("fs:{op}"), path.to_owned())
        }
        other => (other.to_owned(), String::new()),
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
    use nexum_tools::{FsTool, ShellTool};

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
}
