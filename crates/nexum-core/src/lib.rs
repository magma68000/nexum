//! `TurnEngine`: the model → tools → model loop (spec §5, backlog NX-006→010).
//!
//! Normative guarantees:
//! - a turn ends on `end_turn | budget | cancelled | error | verified` and
//!   `turns.ended_at` is written (NX-006);
//! - budgets (turns / tokens / duration) are persisted and reported as
//!   `-32901` (NX-007);
//! - **mutative** tools are serialized per session, reads are parallelized
//!   through a bounded `JoinSet` (NX-008);
//! - `seq` strictly increasing, sole writer = the engine (NX-009);
//! - stable `tool_call_id` + a final status on **every** path, including
//!   cancellation (NX-010).
//!
//! Rule 6: every tool output is redacted before returning to the model.

pub mod codec;
pub mod verification;

use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::{FutureExt, StreamExt};
use nexum_compact::{
    Breaker, CompactMessage, CompactionAction, MAX_CONSECUTIVE_FAILURES, Role, compute_thresholds,
    estimate_tokens, evaluate, plan_retention, summary_max_output, summary_prompt,
};
use nexum_model::{
    ChatMessage, FinishReason, MessageRole, ModelError, ModelEvent, ModelRequest, ModelToolCall,
    ToolSpec,
};
use nexum_tools::{PermissionAction, TruncationPolicy};

// Hub facade (spec §5.2): `nexum-acp` and `nexum-tui` depend only on
// `nexum-core` and pick up here the model/store/tools types they
// manipulate, plus the compaction thresholds (rule 7) and the context block.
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

/// System prompt shared by every Nexum front end (TUI, REPL, headless `run`,
/// ACP server) — single source of truth for the agent identity.
pub const SYSTEM_PROMPT: &str = "Tu es Nexum, un agent de code. Sois concis.";

/// Per-turn ceilings (NX-007).
#[derive(Debug, Clone, Copy)]
pub struct Budgets {
    /// Maximum number of model calls (iterations).
    pub max_turns: u32,
    /// Token total (input + output) over the turn.
    pub max_tokens: u64,
    /// Maximum turn duration.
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

/// Turn configuration.
#[derive(Debug, Clone)]
pub struct TurnConfig {
    /// Owning session.
    pub session_id: String,
    /// Turn identifier (provided by the caller).
    pub turn_id: String,
    /// System message.
    pub system_prompt: String,
    /// Model name (storage + logging).
    pub model: String,
    /// Working directory of the session (root set).
    pub cwd: PathBuf,
    /// Ceilings.
    pub budgets: Budgets,
    /// User message of the turn (persisted by the engine, NX-009);
    /// `None` for a turn without a user message.
    pub user_message: Option<String>,
    /// Fraction of the window before auto compaction (spec §7.3, Q1);
    /// clamped to [0, 1]. Default [`nexum_compact::DEFAULT_PCT`].
    pub compact_pct: f32,
    /// Completion criteria (M5, §8.2): if present, turn end goes through the
    /// single verifier (pass → `verified`, fail → objective mode).
    pub completion: Option<CompletionCriteria>,
    /// Identity of the process (lease) driving the session; if present, the
    /// engine verifies ownership before writing (NX-FU-01): `None` = no
    /// verification (tests, compat).
    pub lease_owner: Option<String>,
}

/// Turn stop reason (`turns.stop_reason` column).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// Final answer without any tool call.
    EndTurn,
    /// Budget exhausted (turns, tokens or duration) → `-32901`.
    Budget,
    /// Cancelled by the client.
    Cancelled,
    /// Error (provider or store); the detail is logged.
    Error,
    /// Terminal verification (M6, NX-046); not produced in M1.
    Verified,
}

impl StopReason {
    /// Persisted value.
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

/// Final status of a tool call (`tool_calls.status` column).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolStatus {
    /// The tool succeeded.
    Completed,
    /// The tool failed.
    Failed,
    /// Denied by the permission policy.
    Denied,
    /// Cancelled before completion.
    Cancelled,
}

impl ToolStatus {
    /// Persisted value.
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

/// Event emitted by the engine during a turn (the caller maps it to the
/// ACP `session/update` or the CLI output).
#[derive(Debug, Clone)]
pub enum EngineEvent {
    /// Model text fragment.
    TextDelta(String),
    /// Start of a tool call.
    ToolCallStarted {
        /// Stable identifier (NX-010).
        id: String,
        /// Invoked tool.
        name: String,
        /// Human-readable title.
        title: String,
        /// Family.
        kind: ToolKind,
        /// Raw arguments.
        raw_input: serde_json::Value,
    },
    /// End of a tool call (always emitted, including cancellation).
    ToolCallFinished {
        /// Stable identifier.
        id: String,
        /// Final status.
        status: ToolStatus,
        /// Output (redacted + truncated).
        output: String,
    },
    /// Token counters of the last model call.
    Usage {
        /// Input tokens.
        input_tokens: u64,
        /// Output tokens.
        output_tokens: u64,
    },
    /// The context crossed the `warn` threshold (client notification, M3).
    ContextWarning {
        /// Estimate of the current context (tokens).
        estimated: u64,
        /// `warn` threshold crossed (tokens).
        warn_threshold: u64,
    },
    /// A compaction was applied (M3, ACP `CompactionUpdate`).
    Compacted {
        /// Trigger: `auto` or `hard`.
        trigger: String,
        /// Input tokens summarized (prefix).
        input_tokens: u64,
        /// Produced summary (structured snapshot).
        summary: String,
        /// Number of retained tail messages.
        retained: u64,
    },
}

/// Turn execution error.
#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    /// Store error.
    #[error("store : {0}")]
    Store(#[from] nexum_store::Error),
    /// Provider error.
    #[error("provider : {0}")]
    Provider(#[from] ModelError),
    /// Lost session ownership (lease expired or taken over by another
    /// process) — the turn is dropped (NX-FU-01).
    #[error("propriété de session perdue (lease expiré ou repris par un autre processus)")]
    LeaseLost,
    /// Other error.
    #[error("{0}")]
    Other(String),
}

/// Path to query the user when the gate returns `Ask`.
///
/// In M1, the ACP implementation bridges to `session/request_permission`;
/// the headless CLI can answer automatically.
pub trait PermissionAsk: Send + Sync {
    /// Asks for a decision on a call not covered by a rule.
    fn ask<'s>(
        &'s self,
        call: &'s ToolCall,
        scope: &'s str,
        target: &'s str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = PermissionDecision> + Send + 's>>;
}

/// Elicitation: a question (with options) posed to the client, rendered and
/// answered (backlog NX-044). This is an interaction **capability**, not a
/// tool: the trigger (who poses the question) arrives with `NX-105` (M5).
///
/// A missing answer (refusal, cancellation, timeout) returns the **explicit
/// default** — never blocking.
pub trait Elicit: Send + Sync {
    /// Poses `question` with `options`; returns the chosen answer or `default`.
    fn elicit<'s>(
        &'s self,
        question: &'s str,
        options: &'s [&'s str],
        default: &'s str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = String> + Send + 's>>;
}

/// Elicitation without an ACP client: immediately returns the explicit default.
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

/// The turn engine.
pub struct TurnEngine {
    provider: Arc<dyn ModelProvider>,
    tools: Arc<Registry>,
    gate: Arc<PermissionGate>,
    store: Store,
    ask: Arc<dyn PermissionAsk>,
    /// Provider dedicated to the summary call (M3, spec §7.3); falls back to
    /// the main provider if absent (a main model failure must not block
    /// compaction).
    summary_provider: Option<Arc<dyn ModelProvider>>,
    /// Elicitation capability (NX-044); by default without a client (immediate
    /// explicit default).
    elicit: Arc<dyn Elicit>,
}

impl TurnEngine {
    /// Builds the engine.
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

    /// Elicitation capability (NX-044): by default without a client (immediate
    /// explicit default). The ACP implementation bridges to
    /// `elicitation/create`.
    #[must_use]
    pub fn with_elicit(mut self, elicit: Arc<dyn Elicit>) -> Self {
        self.elicit = elicit;
        self
    }

    /// The engine's elicitation capability (access for triggers).
    #[must_use]
    pub fn elicit(&self) -> &Arc<dyn Elicit> {
        &self.elicit
    }

    /// Provider dedicated to compaction (spec §7.3: dedicated model required).
    #[must_use]
    pub fn with_summary_provider(mut self, provider: Arc<dyn ModelProvider>) -> Self {
        self.summary_provider = Some(provider);
        self
    }

    /// The summary-call provider (dedicated provider, or the main one).
    fn summary_provider(&self) -> &Arc<dyn ModelProvider> {
        self.summary_provider.as_ref().unwrap_or(&self.provider)
    }

    /// System prompt enriched with the context injected **at turn start** (FR-6):
    /// workspace memories, root AGENTS.md, compact repo map. An empty block
    /// leaves the system prompt unchanged.
    async fn injected_system(&self, cfg: &TurnConfig) -> String {
        match nexum_context::context_block(&self.store, &cfg.cwd).await {
            Some(block) => format!("{}\n\n{block}", cfg.system_prompt),
            None => cfg.system_prompt.clone(),
        }
    }

    /// Runs a full turn; emits `EngineEvent`s on `events`.
    ///
    /// `turns.ended_at` is written on **every** path (NX-006): on internal
    /// error, the turn ends in `error`.
    pub async fn run_turn(
        &self,
        cfg: &TurnConfig,
        cancel: &CancellationToken,
        events: mpsc::UnboundedSender<EngineEvent>,
    ) -> Result<StopReason, EngineError> {
        // NX-FU-01: session ownership (lease) is checked before any store
        // write — a lost lease never opens a turn.
        if let Some(owner) = &cfg.lease_owner
            && !self
                .store
                .lease_live(&cfg.session_id, owner, nexum_store::now_ms())
                .await?
        {
            return Err(EngineError::LeaseLost);
        }
        self.store.begin_turn(&cfg.turn_id, &cfg.session_id).await?;
        // The engine is the sole writer of the history (NX-009): the user
        // message enters here, after `begin_turn`.
        if let Some(user_message) = &cfg.user_message {
            self.append_message_row(&cfg.session_id, &cfg.turn_id, "user", user_message, None)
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
            // NX-FU-01: ownership (lease) loss detected mid-turn is
            // propagated AS-IS, WITHOUT `end_turn`: the turn stays open in
            // the store, and the other owner's takeover (lease steal) will
            // close it as `cancelled` — consistent with inter-process
            // takeover semantics. An `end_turn("error")` here would mask the
            // ownership loss and close the turn before the takeover. Other
            // errors keep the existing behavior (warn + close as `error`).
            Err(EngineError::LeaseLost) => return Err(EngineError::LeaseLost),
            Err(e) => {
                tracing::warn!(turn = %cfg.turn_id, "tour en erreur : {e}");
                StopReason::Error
            }
        };
        // NX-FU-01: a turn already closed by the takeover must not end
        // silently — the `end_turn` failure (including `TurnAlreadyClosed`)
        // is logged then propagated.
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
        // Compaction (M3, spec §7.3): last API input measurement (takes
        // precedence over the estimate) and the "warn already signaled this
        // turn" flag.
        let mut measured_input: Option<u32> = None;
        let mut warned = false;
        // Objective mode (M5, §8.2.1): retry count after a fail verdict.
        let mut objective_retries: u32 = 0;

        for _ in 0..cfg.budgets.max_turns {
            // NX-FU-01: ownership re-check before each model call — bounds
            // the zombie window to one model round trip.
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

            // warn/auto/hard trigger on context pressure, before each model
            // call (M3).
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

            // Budget: spend counted and persisted (NX-007).
            total_tokens += u64::from(usage.total());
            // API input measurement (takes precedence over the estimate for
            // the trigger, M3): the context actually sent to this call.
            measured_input = Some(usage.input_tokens);
            let _ = events.send(EngineEvent::Usage {
                input_tokens: u64::from(usage.input_tokens),
                output_tokens: u64::from(usage.output_tokens),
            });
            // P0-B: iteration delta — the store adds (additive semantics of
            // `bump_budget`). The in-memory running total (`total_tokens`)
            // only drives the budget stop below.
            let _ = self
                .store
                .bump_budget(&cfg.session_id, 1, i64::from(usage.total()))
                .await;
            if total_tokens > cfg.budgets.max_tokens {
                return Ok(StopReason::Budget);
            }

            // Persisted assistant message (seq, NX-009).
            let assistant = ChatMessage::assistant_with_calls(content.clone(), tool_calls.clone());
            self.append_message_row(
                &cfg.session_id,
                &cfg.turn_id,
                "assistant",
                &codec::encode_assistant(&assistant),
                Some(&cfg.model),
            )
            .await?;
            messages.push(assistant);

            if tool_calls.is_empty() {
                // No criteria: plain turn end.
                let Some(criteria) = &cfg.completion else {
                    return Ok(StopReason::EndTurn);
                };
                // Single verification (M5, §8.2 / NX-065): dedicated verifier
                // on a bounded trace; the deterministic evidence check takes
                // precedence.
                let verdict = self.run_verifier(cfg, cancel, messages, criteria).await;
                if verdict.pass {
                    // Walkthrough (NX-064): verification summary to the client.
                    let _ = events.send(EngineEvent::TextDelta(format!(
                        "[vérification : pass — {}]",
                        criteria.outcome
                    )));
                    return Ok(StopReason::Verified);
                }
                // Fail → objective mode (NX-103): ≤ 3 retries, then `budget`.
                objective_retries += 1;
                if objective_retries > verification::MAX_OBJECTIVE_RETRIES {
                    return Ok(StopReason::Budget);
                }
                let reminder = verification::build_objective_reminder(
                    &verdict,
                    objective_retries,
                    started.elapsed().as_millis(),
                );
                self.append_message_row(&cfg.session_id, &cfg.turn_id, "user", &reminder, None)
                    .await?;
                messages.push(ChatMessage::text(MessageRole::User, reminder));
                continue;
            }

            // Tool call execution (NX-008).
            let executions = self
                .execute_tools(cfg, cancel, events.clone(), &tool_calls)
                .await?;

            // Results persisted and re-injected into the history (same
            // append logic as the mutative error path).
            self.append_tool_replies(&cfg.session_id, &cfg.turn_id, &executions)
                .await?;
            for ex in &executions {
                messages.push(ChatMessage::tool(&ex.id, &ex.output));
            }

            // Cancellation may occur during execution: the turn stops as
            // `cancelled`, after all final statuses have been delivered.
            if cancel.is_cancelled() {
                return Ok(StopReason::Cancelled);
            }
        }
        Ok(StopReason::Budget)
    }

    /// Persists one message row with the next sequence number (NX-009, the
    /// engine is the sole writer): the id follows the
    /// `{session_id}-m-{seq}` convention shared by every engine-written row.
    async fn append_message_row(
        &self,
        session_id: &str,
        turn_id: &str,
        role: &str,
        content: &str,
        model: Option<&str>,
    ) -> Result<(), EngineError> {
        let seq = self.store.next_seq(session_id).await?;
        self.store
            .append_message(
                &format!("{session_id}-m-{seq}"),
                session_id,
                turn_id,
                seq,
                role,
                content,
                model,
            )
            .await?;
        Ok(())
    }

    /// Persists the tool replies of a batch of executions (`loop_turn`
    /// nominal path and `execute_tools` mutative error path — same append
    /// logic, `seq` allocated by the same atomic upsert as `next_seq`).
    /// Outputs are already redacted at the source (`run_tool` / fixed
    /// outputs), as on the nominal path.
    async fn append_tool_replies(
        &self,
        session_id: &str,
        turn_id: &str,
        executions: &[ToolExecution],
    ) -> Result<(), EngineError> {
        for ex in executions {
            self.append_message_row(
                session_id,
                turn_id,
                "tool",
                &codec::encode_tool(&ex.id, &ex.output),
                None,
            )
            .await?;
        }
        Ok(())
    }

    /// Single end-of-turn verification (M5, §8.2): the verifier (dedicated
    /// call) receives the bounded trace and renders a verdict; the
    /// deterministic evidence check takes precedence ("no evidence ⇒
    /// not done").
    ///
    /// The returned verdict is that of the evidence check (the engine's
    /// source of truth). If the verifier is unavailable, the verdict is an
    /// explicit failure (we do not declare `verified` without proof).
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
        // Actual tool calls of the session (for the evidence check).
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

    /// warn/auto/hard trigger (M3, spec §7.3), before each model call.
    ///
    /// The API measurement takes precedence, the estimate acts as a safety
    /// net. `warn` → client notification + signal to the model (data, not
    /// an injunction); `auto` → compaction (subject to the breaker);
    /// `hard` → forced compaction (bypasses the breaker). Mutates `messages`
    /// in place if a compaction is applied.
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
                // Breaker: auto is NOOP if open; hard bypasses (§7.3).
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
                    *warned = false; // the context shrank: we can re-alert
                }
                Ok(())
            }
        }
    }

    /// Applies a compaction: summary call (dedicated provider), store update
    /// (prefix deletion + `compaction` row at the boundary), in-memory
    /// context rebuild.
    ///
    /// Returns `true` if applied. A failure (provider, or
    /// `finish_reason = max_tokens` → NOOP) is counted for the breaker.
    async fn do_compact(
        &self,
        cfg: &TurnConfig,
        cancel: &CancellationToken,
        events: &mpsc::UnboundedSender<EngineEvent>,
        messages: &mut Vec<ChatMessage>,
        is_hard: bool,
    ) -> Result<bool, EngineError> {
        let stored = self.store.load_messages(&cfg.session_id).await?;
        // The retention plan covers store messages (the system message is
        // not among them).
        let compact: Vec<CompactMessage> = stored
            .iter()
            .map(|m| CompactMessage {
                role: stored_role(&m.role),
                tokens: estimate_tokens(&m.content),
            })
            .collect();
        let split = plan_retention(&compact);
        // split == 0: history too short or last user message at the front,
        // nothing to summarize. split == 1: the prefix is reduced to the
        // existing summary (post-compaction state: `[compaction, user, …]`)
        // — re-compacting the same boundary would hit the PK of
        // `compactions` (`{sid}-c-{seq}` already traced, traces are never
        // purged); NOOP returned BEFORE any provider call (no cost, no
        // breaker burn).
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
        // Summary call budget: input (prefix + prompt) + output ≤ window.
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
        // `finish_reason = max_tokens` → NOOP counted as a failure (§7.3).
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
        // C9: the three writes (prefix delete + summary at the boundary +
        // `compactions` trace) are atomic — a crash between them can no
        // longer leave a lost prefix without a summary, or a summary without
        // a trace (false KPI, false next `previous_summary`). A transactional
        // failure rolls back on the store side (history preserved) and is
        // counted for the breaker, like the other compaction failures.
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
        // Successful compaction (auto or forced): the breaker resets.
        // Outside the atomic transaction: pure bookkeeping (non-critical) —
        // a crash here only degrades the breaker counter, never the history.
        self.store
            .set_compaction_failures(&cfg.session_id, 0, None)
            .await?;

        // In-memory context rebuilt (system + summary + suffix), with the
        // injected context identical to turn start (FR-6).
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

    /// Records a compaction failure for the breaker (persisted state,
    /// survives the crash — spec §7.3).
    async fn record_compaction_failure(&self, cfg: &TurnConfig) -> Result<(), EngineError> {
        let failures = self.store.compaction_failures(&cfg.session_id).await?;
        let new_failures = failures.saturating_add(1);
        let opened = new_failures == MAX_CONSECUTIVE_FAILURES;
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

    /// Executes a batch of tool calls and persists their trace.
    ///
    /// C3: the drain of the `JoinSet` is **exhaustive** — every task receives
    /// its terminal state (success, engine error or intercepted panic), never
    /// an early exit that would abandon in-flight sisters (orphaned
    /// `in_progress` rows) or lose already-finished results. A handler panic
    /// is intercepted **inside** the task (`catch_unwind`): the
    /// `(idx, issue)` tuple always carries the index, even on panic
    /// (`JoinError` does not).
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
            // Tool metadata is derived ONCE per call: the routing decision
            // (serialized mutative vs parallel read) and the tuple handed to
            // `execute_one`.
            let desc = self.tools.describe(&call.name, &call.arguments);
            let mutates = desc
                .as_ref()
                .map(|(_, m, _, _)| *m)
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
                    // `AssertUnwindSafe`: a handler panic is a terminal
                    // failure of THIS call (status `failed`, turn continued),
                    // not the death of the drain. The inline mutative path
                    // stays out of scope: a panic on that path is an unwind
                    // (ACP boundary, C35).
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
                        desc,
                    ))
                    .catch_unwind()
                    .await
                    {
                        Ok(Ok(ex)) => Ok(ex),
                        Ok(Err(e)) => Err(ToolTaskFailure::Engine(e)),
                        Err(payload) => {
                            // Panic payload: Debug logging only — never in
                            // the model output (rule 6).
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
                // Bound the read parallelism (NX-008).
                if reads.len() >= READ_PARALLELISM {
                    join_one_read(&mut reads, &mut results, calls, &self.store, &events).await;
                }
            } else {
                // Mutative: serialized, never parallel with another mutative.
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
                    desc,
                )
                .await
                {
                    Ok(ex) => results[idx] = Some(ex),
                    Err(e) => {
                        // C3: before propagating the error, the mutative
                        // call first receives its synthetic terminal state
                        // (best-effort `failed` close + fixed output, same
                        // style as failed reads — never the store error
                        // detail, rule 6); then the in-flight reads are
                        // drained — every sister receives its terminal
                        // state, and the final sweep of `drain_reads`
                        // covers the reads never launched.
                        let failure = ToolTaskFailure::Engine(e);
                        results[idx] = Some(
                            failed_call_terminal(&self.store, &events, &call.id, &failure).await,
                        );
                        drain_reads(&mut reads, &mut results, calls, &self.store, &events).await;
                        // Valid history despite the error: the assistant
                        // (with its calls) is already persisted — a tool
                        // reply per call is written (actual or synthetic
                        // outputs, redacted at the source like the nominal
                        // path), otherwise the next prompt would project an
                        // invalid history for a strict provider and block
                        // the session.
                        let executions: Vec<ToolExecution> =
                            results.into_iter().flatten().collect();
                        self.append_tool_replies(&cfg.session_id, &cfg.turn_id, &executions)
                            .await?;
                        // `failure` carries the exact engine error to
                        // propagate (`Panic` is only produced by read tasks,
                        // never on this mutative path).
                        return Err(match failure {
                            ToolTaskFailure::Engine(e) => e,
                            ToolTaskFailure::Panic => {
                                unreachable!("mutative path only carries engine errors")
                            }
                        });
                    }
                }
            }
        }
        drain_reads(&mut reads, &mut results, calls, &self.store, &events).await;

        Ok(results.into_iter().flatten().collect())
    }
}

/// Internal failure of a read task (C3): engine error surfaced by
/// `execute_one`, or handler panic intercepted inside the task. The task's
/// `(idx, Result)` tuple stays complete in both cases.
#[derive(Debug)]
enum ToolTaskFailure {
    /// Engine (store) error surfaced by `execute_one`.
    Engine(EngineError),
    /// Intercepted panic (payload logged in Debug, never propagated).
    Panic,
}

/// Joins **one** read task and fills its slot (C3): success → result;
/// engine failure or intercepted panic → synthetic terminal state.
/// Never exits on an error — an unexpected `JoinError` (unreachable in
/// practice, the panic being intercepted inside the task) is logged and the
/// drain continues; the final sweep (`finalize_lost_slots`) then guarantees
/// a terminal state for every slot left `None` — a net that is now
/// unconditional.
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

/// Exhaustive drain of in-flight reads (C3): loop until the `JoinSet` is
/// empty, whatever the outcome of each task, then unconditional final sweep
/// of the slots left without a terminal state.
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

/// Final safety net (C3): every slot left `None` after the drain — a
/// `JoinError` (aborted task, unreachable in practice) in
/// `join_one_read`, or a read never launched after the mutative path
/// failure — receives a synthetic terminal state: best-effort `failed`
/// close (`ToolCallAlreadyClosed` ignored, NX-FU-01),
/// `ToolCallFinished{Failed}` event emitted ("always emitted" invariant,
/// NX-010), fixed output to the model (never the internal detail, rule 6).
/// O(batch) cost — no `None` slot on the nominal path.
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
        finish_best_effort(store, id, ToolStatus::Failed.as_str(), Some(LOST_CLOSE)).await;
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

/// Fixed outputs of the synthetic terminal states for internal failure —
/// never the error detail nor a panic payload (rule 6).
const ENGINE_CLOSE: &str = "erreur interne du harness ; état incertain";
const ENGINE_OUTPUT: &str = "erreur interne : échec de l'exécution de l'outil";

/// Best-effort terminal close of a tool call (NX-010): a call already
/// closed by a takeover is silently ignored (`ToolCallAlreadyClosed`,
/// NX-FU-01); any other store error is logged and the caller continues.
async fn finish_best_effort(store: &Store, id: &str, status: &str, close: Option<&str>) {
    if let Err(e) = store.finish_tool_call(id, status, close).await
        && !matches!(e, nexum_store::Error::ToolCallAlreadyClosed(_))
    {
        tracing::warn!(tool_call = %id, "finish_tool_call : {e}");
    }
}

/// Propagating terminal close of a tool call (NX-010): a call already
/// closed by a takeover is warned and swallowed (NX-FU-01 — the turn is
/// dropped at the next lease check); any other store error is propagated.
async fn finish_or_err(
    store: &Store,
    id: &str,
    status: &str,
    close: Option<&str>,
) -> Result<(), EngineError> {
    match store.finish_tool_call(id, status, close).await {
        Ok(()) => Ok(()),
        Err(e) if matches!(e, nexum_store::Error::ToolCallAlreadyClosed(_)) => {
            tracing::warn!(tool_call = %id, "finish_tool_call : {e}");
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}

/// Terminal state of a call whose internal execution failed (engine store
/// error) or panicked (intercepted, C3): best-effort `failed` close
/// (`ToolCallAlreadyClosed` ignored, NX-FU-01),
/// `ToolCallFinished{Failed}` event emitted, fixed output to the model —
/// NEVER the error detail nor the panic payload (rule 6).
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
            tracing::warn!(tool_call = %id, error = %e, "tool execution failed");
            (ENGINE_CLOSE, ENGINE_OUTPUT)
        }
        ToolTaskFailure::Panic => (PANIC_CLOSE, PANIC_OUTPUT),
    };
    finish_best_effort(store, id, ToolStatus::Failed.as_str(), Some(close)).await;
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

/// Result of a tool call (persisted + re-injected into the history).
#[derive(Debug, Clone)]
struct ToolExecution {
    id: String,
    output: String,
}

/// Executes a single tool call: permission, dispatch, redaction,
/// truncation, persisted trace, final event (NX-010).
#[expect(
    clippy::too_many_arguments,
    reason = "turn context + call; the engine passes everything by reference"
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
    desc: Option<(ToolKind, bool, String, SideEffect)>,
) -> Result<ToolExecution, EngineError> {
    // Fallback intentionally diverging from the routing decision in
    // `execute_tools` (unknown tool: routed by `call.name == "shell"` there,
    // `mutates = false` here for the trace).
    let (kind, mutates, title, side_effect) =
        desc.unwrap_or((ToolKind::Other, false, call.name.clone(), SideEffect::None));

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

    // Trace: initial status `in_progress` (NX-010).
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

    // Permission mediation (NX-032).
    let decision = match gate.evaluate(session, &scope, &target).await {
        PermissionAction::Allow => PermissionDecision::AllowOnce,
        PermissionAction::Deny => PermissionDecision::Deny,
        PermissionAction::Ask => ask.ask(&tool_call, &scope, &target).await,
    };

    if decision == PermissionDecision::Deny {
        finish_or_err(
            store,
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
        // P0-E: fail-closed guard — a compound shell command (`&&`, `||`,
        // `|`, `;`, `&`, backtick, `$(`, redirections, newline flattened
        // into `"; "`) never persists **any** rule, neither does an
        // **empty** target (M3: an empty target would yield a rule `{}` =
        // the whole scope auto-allowed for the session, whatever the scope),
        // and a target carrying a **secret** even less (C7: the prefix would
        // be persisted in clear in `permission_rules.rule`). In every case:
        // downgrade to AllowOnce (the tool runs, without `remember`). The
        // ACP path does not offer the "always" option in any of these cases
        // (P0-E; the ACP side is handled separately); here the guard covers
        // the other paths and a late vote from a non-compliant client —
        // defense in depth. `target` is the target produced by
        // `scope_and_target` (full normalized command for `shell`).
        // `contains_secret` (one redaction pass) is evaluated ONLY on this
        // rare path ("always" vote): rule matching (`evaluate`,
        // `matches_rule`) is unchanged, no work added on the hot path.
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

    let (status, output) = run_tool(tools, cwd, session, cancel, &tool_call).await;
    // §7.5: a cancelled tool receives explicit "cancelled before completion"
    // content; a tool already finished keeps `completed`.
    let (status, output) = if cancel.is_cancelled() && !matches!(status, ToolStatus::Completed) {
        (
            ToolStatus::Cancelled,
            "opération annulée (annulation du tour)".to_owned(),
        )
    } else {
        (status, output)
    };
    finish_or_err(store, &call.id, status.as_str(), Some(&output)).await?;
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
    tool_call: &ToolCall,
) -> (ToolStatus, String) {
    let cwd = cwd.to_path_buf();
    let ctx = ToolCtx {
        cancel: cancel.clone(),
        cwd: cwd.clone(),
        roots: vec![cwd.clone()],
        // NX-FU-04/R2: the `session` component is sanitized (no separator or
        // `..` can be inserted into the artifact path).
        artifacts_dir: cwd
            .join(".nexum")
            .join("artifacts")
            .join(nexum_tools::confinement::sanitize_filename(session)),
    };
    let policy = TruncationPolicy::default();
    match tools.dispatch(tool_call, &ctx).await {
        Ok(result) => {
            // Rule 6: redaction before returning to the model; then
            // truncation with a retention artifact (NX-026/027).
            let redacted = nexum_store::redact(&result.output);
            // NX-FU-04: the artifact is a privileged internal effect of the
            // harness (never triggered by a direct model call) — no
            // permission gate, but the path is validated BEFORE writing by
            // the shared confinement (canonicalization + under-root,
            // `deny_nexum = false`: `.nexum/artifacts` is our own internal
            // store); the file name is sanitized (R2, P0-A batch
            // reservation). Refusal (e.g. `.nexum` redirected out of the
            // workspace by a junction) → no artifact: `artifact_path =
            // None`, the marker signals a truncated output without a
            // complete version — explicit degraded behavior, the tool
            // operation does not fail. TOCTOU limit: see
            // `nexum_tools::confinement`.
            let artifact_name = nexum_tools::confinement::sanitize_filename(&format!(
                "{}-{}",
                tool_call.name, tool_call.id
            ));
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

/// Current context estimate (trigger safety net, M3): sum of the estimated
/// tokens of the messages (chars/4, CJK ×1.5).
#[must_use]
fn estimate_context(messages: &[ChatMessage]) -> u32 {
    messages.iter().map(|m| estimate_tokens(&m.content)).sum()
}

/// Role projected for the retention plan (the `compaction` summary counts
/// as system: it does not drive the cut).
#[must_use]
fn stored_role(role: &str) -> Role {
    match role {
        "user" => Role::User,
        "assistant" => Role::Assistant,
        "tool" => Role::Tool,
        _ => Role::System,
    }
}

/// Text representation of a message for the verifier trace: tool call ids
/// and their results are included (basis of the evidence).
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

/// Truncates an output for the trace (the global 256 KiB bound is applied
/// afterwards).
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

    /// Test tool that panics (C3): registry built in the test, never in prod.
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

    /// Slow test tool (C3): keeps the reads "in flight" while the mutative
    /// path fails.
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

    /// Systematic "always" vote (tests of the `AllowAlways` path, P0-E).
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

    /// "Always" vote that COUNTS the solicitations (C7): a persisted rule
    /// would short-circuit the vote (`Allow` without `ask`) — the counter
    /// proves that every turn goes through the vote again.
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

    /// P0-E: an AllowAlways on a compound shell command persists **no**
    /// rule (downgrade to AllowOnce) — the tool still runs.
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

    /// P0-E: AllowAlways on a simple command persists the rule (unchanged
    /// behavior).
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

    /// P0-E (M3): AllowAlways on an **empty** target (`command`/`path`
    /// absent from the arguments) persists **no** rule — an empty target
    /// would yield a rule `{}` = the whole scope auto-allowed for the
    /// session (persisted before the dispatch failure even happens).
    /// AllowOnce behavior: the call is not blocked (final status written;
    /// any failure comes from the dispatch, not from the gate).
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
        // AllowOnce behavior: the call proceeds (final status written), it
        // is neither denied nor re-submitted to the vote.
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

    /// C7: an AllowAlways on a target containing a secret (dummy marker,
    /// named key family; SIMPLE command — no composition operator — so only
    /// `contains_secret` degrades it) becomes an AllowOnce: the tool runs,
    /// NO rule is persisted, and the next IDENTICAL command goes through
    /// the vote again (the `ask` counter proves it: a persisted rule would
    /// have short-circuited the vote). The ordinary rule, in contrast,
    /// persists normally (`allow_always_on_simple_shell_persists_rule`).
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
        // Distinct tool-call id seed per turn: two mock providers would
        // otherwise generate the same ids (`call-mock-N`) and the 2nd turn
        // fails with `ToolCallAlreadyClosed` — test artifact, off-topic
        // for the test.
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
        // Two turns → two votes: the 2nd identical command goes through the
        // vote (Ask) again, the 1st having persisted nothing that would
        // short-circuit it.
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

    /// NX-FU-01 (F-1): `LeaseLost` is propagated as-is by `run_turn`,
    /// WITHOUT a silent `end_turn` — the turn stays open in the store (the
    /// other owner's takeover will close it `cancelled`). The turn-start
    /// check is enough for a deterministic test; the mid-turn check is the
    /// same propagated code path.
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
        // No lease acquired for the session: the first ownership check
        // (turn start) fails.
        let cancel = CancellationToken::new();
        let (tx, _rx) = mpsc::unbounded_channel();
        let err = eng.run_turn(&c, &cancel, tx).await.unwrap_err();
        assert!(
            matches!(err, EngineError::LeaseLost),
            "erreur inattendue : {err:?}"
        );
        // The turn stayed open: no silent `end_turn`.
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

    /// "False completion" rejected (M5, gate): the model claims the end
    /// without proof; the verifier (mock) claims `pass` but cites a
    /// non-existent tool call → the evidence check forces `fail` →
    /// objective mode → `budget` after 3 retries. Never `verified`.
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

    /// NX-065: on a multi-tool turn, **a single** verifier call (no
    /// per-tool-call verification); pass → `verified`.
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
        // 3 model calls in total (2 main + 1 verifier): no per-tool-call
        // verification (10 tools ≠ 10 verifications).
        assert_eq!(provider.remaining_steps(), 0);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // ---- P0-B: quadratic over-counting of `spent_tokens` ----

    /// Sum of the usages emitted by the provider across the iterations of a
    /// turn.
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

    /// P0-B: `spent_tokens` accumulates the iteration deltas — K iterations
    /// of known usage yield Σ usage.total(), not the sum of the running
    /// totals (quadratic over-counting x·k·(k+1)/2). The mock emits
    /// `12 + number of characters in the text` per iteration; here
    /// 3×(12+0) + (12+3) = 51.
    #[tokio::test]
    async fn spent_tokens_sum_of_iteration_deltas() {
        let tmp = std::env::temp_dir().join(format!("nexum-core-p0b-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        std::fs::write(tmp.join("a.txt"), "contenu").unwrap();
        // 3 tool-call iterations (1 step each, usage 12+0) then 1 text
        // iteration ("fin", usage 12+3): Σ = 3×12 + 15 = 51.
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

    /// P0-B: two successive turns — the 2nd turn adds its deltas to the
    /// 1st's, without reset or double counting.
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

        // Turn 1: 2 iterations → 12 + (12 + 7) = 31.
        let (r1, e1) = run(&eng, &cfg(&tmp)).await;
        assert_eq!(r1, StopReason::EndTurn);
        let d1 = sum_usage(&e1);
        assert_eq!(d1, 31);

        // Turn 2: 1 iteration → 12 + 6 = 18.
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

    /// Non-regression (P0-B): the IN-MEMORY budget stop is unchanged — the
    /// `total_tokens` running total exceeds `max_tokens` →
    /// `StopReason::Budget`.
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
        c.budgets.max_tokens = 10; // 1st iteration: 12 + 7 = 19 > 10.
        let (reason, _) = run(&eng, &c).await;
        assert_eq!(reason, StopReason::Budget);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // ---- C3: exhaustive JoinSet drain in `execute_tools` ----

    /// C3: a panic in a read task is a terminal failure of THIS call (status
    /// `failed` persisted with the "uncertain external effect" text, Failed
    /// event emitted, fixed output without payload) — the turn continues and
    /// the sister delivers its result: one tool reply per call in
    /// `load_messages`.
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

        // Failed event emitted with the fixed output (panic payload absent).
        assert!(
            events.iter().any(|e| matches!(e,
                EngineEvent::ToolCallFinished { status: ToolStatus::Failed, output, .. }
                    if output == "erreur interne : panic de l'outil"
            )),
            "événement Failed attendu : {events:?}"
        );

        // Persisted trace: the panicked one is `failed` with the terminal
        // text, the sister is `completed`.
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

        // Exactly one tool reply per call in the history.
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

    /// C3: a read task with a store error (intentional UNIQUE collision on
    /// `tool_calls.id` — the id `call-mock-2` is pre-written and already
    /// closed) receives a synthetic terminal state (`failed` in memory,
    /// Failed event) without abandoning the sister — which stays
    /// `completed` — and one tool reply per call is properly persisted.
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
        // Pre-writes the id the mock will assign to the 2nd call
        // (`call-mock-2`), already closed on a dedicated turn (FK `turns`):
        // `record_tool_call` will fail (UNIQUE(id)) mid-task execution.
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

        // Failed event with the fixed output (store error detail absent).
        assert!(
            events.iter().any(|e| matches!(e,
                EngineEvent::ToolCallFinished { status: ToolStatus::Failed, output, .. }
                    if output == "erreur interne : échec de l'exécution de l'outil"
            )),
            "événement Failed attendu : {events:?}"
        );

        // The sister is complete; the pre-written row (already closed) is
        // preserved as-is — the best-effort close does not overwrite a
        // final status.
        let calls = store.load_tool_calls("s1").await.unwrap();
        let s1 = calls.iter().find(|c| c.id == "call-mock-1").unwrap();
        assert_eq!(s1.status, "completed", "sœur complète : {calls:?}");
        let s2 = calls.iter().find(|c| c.id == "call-mock-2").unwrap();
        assert_eq!(
            s2.status, "completed",
            "row pré-close préservée : {calls:?}"
        );

        // One tool reply per call, including for the failed call.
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

    /// C3: the mutative error path first drains the in-flight reads — each
    /// sister receives a final status (no orphaned `in_progress` row) —
    /// then the error propagates (turn in `error`).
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
        // Two slow reads (in flight) + a mutative call whose id
        // (`call-mock-3`) is pre-written closed → `record_tool_call` fails
        // within a few microseconds, while the reads sleep.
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

        // Every row has a final status: the in-flight reads were drained
        // BEFORE propagation (without the drain, the JoinSet drop would
        // abort them and they would remain `in_progress`).
        assert!(store.open_tool_calls("s1").await.unwrap().is_empty());
        let calls = store.load_tool_calls("s1").await.unwrap();
        assert_eq!(calls.len(), 3, "{calls:?}");
        for id in ["call-mock-1", "call-mock-2"] {
            let c = calls.iter().find(|c| c.id == id).expect(id);
            assert_eq!(c.status, "completed", "lecture drainée : {calls:?}");
        }

        // Valid history despite the error: ONE tool reply per assistant
        // tool_call — valid codec projection, the next prompt no longer
        // blocks the session for a strict provider.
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
        // The failed mutative call carries the fixed synthetic output —
        // never the store error detail (rule 6).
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

    // ---- C2 (store↔codec integration): repaired history projectable ----

    /// C2: after `recover_session`, the history projected by
    /// `history_to_chat` contains exactly **one** `tool` reply per
    /// `tool_call_id` of each assistant — a strict provider (OpenAI) no
    /// longer has a reason to reject the takeover.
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

        // Post-crash state: assistant with 2 calls, only one tool reply
        // persisted, the second call left `in_progress`.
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

        // Codec projection: exactly one tool reply per call of each
        // assistant, and each reply is properly associated with its call.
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

    // ---- Defect 1: no re-compaction on an already-compacted boundary ----

    /// Post-1st-compaction: the store history is `[compaction, user,
    /// assistant]` → `plan_retention` cuts at `split == 1` (the prefix is
    /// reduced to the existing summary). `do_compact` returns `Ok(false)`
    /// WITHOUT a provider call (the summary mock step stays intact), no
    /// breaker burn (`compaction_failures` unchanged) and no new
    /// `compactions` row — before the fix, the INSERT hit the
    /// already-traced PK `s1-c-1`, rollback then breaker failure at each
    /// turn iteration (definitive auto NOOP for the session).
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
        // Post-1st-compaction state: summary at the boundary (trace
        // `s1-c-1` created by the atomic path), then user and assistant of
        // the current turn.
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

        // Summary provider with ONE step: intact after the call = no
        // provider call happened.
        let summary = Arc::new(MockProvider::new(vec![
            nexum_model::mock::ScriptStep::Text("résumé jamais produit".into()),
        ]));
        let main = Arc::new(MockProvider::new(Vec::new()));
        let registry = Arc::new(Registry::new());
        let gate = Arc::new(PermissionGate::new(store.clone()));
        let eng = TurnEngine::new(main, registry, gate, store.clone(), Arc::new(AllowAllAsk))
            .with_summary_provider(summary.clone());

        // In-memory context, rebuilt as the engine does.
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

    // ---- Defect 5: unconditional net for slots without a terminal state ----

    /// `finalize_lost_slots`: a slot left `None` (a `JoinError` — aborted
    /// task — leaves the slot empty in `join_one_read`) receives a
    /// synthetic terminal state — best-effort `failed` close in the store,
    /// fixed output, `ToolCallFinished{Failed}` event emitted — while an
    /// already filled slot is untouched.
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

        // Lost slot filled with the fixed output; healthy slot unchanged.
        assert_eq!(results[0].as_ref().unwrap().id, "call-perdu");
        assert_eq!(
            results[0].as_ref().unwrap().output,
            "erreur interne : tâche perdue"
        );
        assert_eq!(results[1].as_ref().unwrap().output, "sœur saine");
        // Store trace: final status `failed` with the terminal text.
        let rows = store.load_tool_calls("s1").await.unwrap();
        let c = rows.iter().find(|c| c.id == "call-perdu").unwrap();
        assert_eq!(c.status, "failed", "{rows:?}");
        assert_eq!(
            c.result.as_deref(),
            Some("état terminal inconnu (tâche perdue)")
        );
        // Terminal event emitted ("ToolCallFinished always emitted"
        // invariant, NX-010).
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
