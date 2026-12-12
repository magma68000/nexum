//! Serveur ACP v1 de Nexum (backlog NX-011→014, NX-019).
//!
//! Sur la crate officielle `agent-client-protocol` : `initialize`,
//! `session/new`, `session/load` (rejeu en ordre `seq`), `session/prompt`
//! (un tour, streaming, usage), `session/cancel` (pas une erreur),
//! `session/request_permission` (voie de vote du gate NX-032).
//!
//! Codes d'erreur Nexum (§7.5) : `-32002` session inconnue,
//! `-32901` budget épuisé. `-32800` est produit par le SDK quand une
//! requête est annulée au niveau JSON-RPC.

#![cfg_attr(test, allow(unused_crate_dependencies))]

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use agent_client_protocol::v1::schema::{
    AgentCapabilities, CancelNotification, ClientCapabilities, Content as AcpContent, ContentBlock,
    ContentChunk, CreateElicitationRequest, CreateElicitationResponse, ElicitationAcceptAction,
    ElicitationAction, ElicitationContentValue, ElicitationFormMode, ElicitationSchema,
    ElicitationSessionScope, Implementation, InitializeRequest, InitializeResponse,
    LoadSessionRequest, LoadSessionResponse, MessageId, NewSessionRequest, NewSessionResponse,
    PermissionOption, PermissionOptionKind, PromptCapabilities, PromptRequest, PromptResponse,
    RequestPermissionOutcome, RequestPermissionRequest, SelectedPermissionOutcome, SessionId,
    SessionNotification, SessionUpdate, StopReason, StringPropertySchema, TextContent,
    ToolCall as AcpToolCall, ToolCallContent, ToolCallId, ToolCallStatus, ToolCallUpdate,
    ToolCallUpdateFields, ToolKind as AcpToolKind, UsageUpdate,
};
use agent_client_protocol::{
    Agent, Error, ErrorCode, Result, Stdio, on_receive_notification, on_receive_request,
};
use nexum_core::{
    Budgets, Elicit, EngineEvent, FsTool, ModelProvider, PermissionAsk, PermissionDecision,
    PermissionGate, Registry, ShellTool, SqlTool, StopReason as CoreStop, Store, StoredMessage,
    ToolCall, ToolKind, ToolStatus, TurnConfig, TurnEngine,
};
use serde_json::json;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

mod client_tools;

use client_tools::build_registry;

/// Délai de vote d'une `session/request_permission` (NX-015) : à l'issue,
/// l'agent refuse (deny + contenu explicite du tool refusé) ; un vote tardif
/// est ignoré (demande déjà résolue).
pub const PERMISSION_TIMEOUT: Duration = Duration::from_secs(30);

/// Délai de réponse d'une elicitation (NX-044) : à l'issue, l'agent applique
/// le **défaut explicite** (jamais de blocage du tour).
pub const ELICIT_TIMEOUT: Duration = Duration::from_secs(60);

/// Nom de la propriété de formulaire de l'elicitation « question → option ».
const ELICIT_PROPERTY: &str = "reponse";

/// Codes d'erreur Nexum (§7.5).
pub mod codes {
    /// Budget épuisé (tours, tokens ou durée).
    pub const BUDGET_EXHAUSTED: i32 = -32901;
    /// Refus de politique (M2 : locks de fichiers, quota).
    #[allow(dead_code)]
    pub const POLICY_DENIED: i32 = -32902;
    /// Conflit de lock de fichier (M2).
    #[allow(dead_code)]
    pub const FILE_LOCKED: i32 = -32903;
    /// Provider indisponible.
    #[allow(dead_code)]
    pub const PROVIDER_ERROR: i32 = -32904;
}

/// Identifiant court unique (session, tour).
fn new_id(prefix: &str) -> String {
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
    format!("{prefix}-{:016x}", hasher.finish())
}

/// État partagé des sessions actives.
#[derive(Clone)]
struct NexumState {
    store: Store,
    provider: Arc<dyn ModelProvider>,
    tools: Arc<Registry>,
    gate: Arc<PermissionGate>,
    /// Nom du modèle servi.
    model: String,
    sessions: Arc<Mutex<HashMap<String, SessionEntry>>>,
    /// Capacités client déclarées à `initialize` (NX-016) — une fois fixées.
    client_caps: Arc<OnceLock<ClientCapabilities>>,
}

/// Session active (annulation du tour en cours).
#[derive(Clone)]
struct SessionEntry {
    cwd: PathBuf,
    cancel: Arc<Mutex<Option<CancellationToken>>>,
}

impl NexumState {
    fn unknown_session(&self, id: &str) -> Error {
        Error::new(ErrorCode::RESOURCE_NOT_FOUND, "session inconnue")
            .data(json!({ "sessionId": id }))
    }
}

/// Agent ACP de Nexum (le wire ACP au-dessus du `TurnEngine`).
pub struct NexumAgent {
    state: Arc<NexumState>,
    /// Délai de vote des permissions (NX-015).
    permission_timeout: Duration,
}

impl NexumAgent {
    /// Construit l'agent sur un store et un provider.
    #[must_use]
    pub fn new(store: Store, provider: Arc<dyn ModelProvider>, model: &str) -> Self {
        let tools = Arc::new(
            Registry::new()
                .register(FsTool::tool())
                .register(ShellTool::tool())
                .register(SqlTool::tool(Arc::new(store.clone()))),
        );
        Self {
            state: Arc::new(NexumState {
                gate: Arc::new(PermissionGate::new(store.clone())),
                store,
                provider,
                tools,
                model: model.to_owned(),
                sessions: Arc::new(Mutex::new(HashMap::new())),
                client_caps: Arc::new(OnceLock::new()),
            }),
            permission_timeout: PERMISSION_TIMEOUT,
        }
    }

    /// Délai de vote des `session/request_permission` (défaut
    /// [`PERMISSION_TIMEOUT`]) — à l'issue, refus + contenu explicite.
    #[must_use]
    pub fn with_permission_timeout(mut self, timeout: Duration) -> Self {
        self.permission_timeout = timeout;
        self
    }

    /// Démarrage sur stdio (mode `--acp`).
    pub async fn run_stdio(self) -> Result<()> {
        self.serve(Stdio::new()).await
    }

    /// Branche l'agent sur un transport (stdio en production, en mémoire en test).
    pub async fn serve(
        &self,
        transport: impl agent_client_protocol::ConnectTo<agent_client_protocol::Agent> + 'static,
    ) -> Result<()> {
        let state = Arc::clone(&self.state);
        let perm_timeout = self.permission_timeout;
        Agent
            .v1()
            .name("nexum")
            .on_receive_request(
                {
                    let state = state.clone();
                    async move |req: InitializeRequest,
                                responder: agent_client_protocol::Responder<
                        InitializeResponse,
                        agent_client_protocol::V1,
                    >,
                                _cx: agent_client_protocol::v1::ConnectionTo<
                        agent_client_protocol::Client,
                    >| {
                        // §7.1 : la dernière version supportée (V1), jamais une erreur
                        // de version — le client se déconnecte s'il ne la supporte pas.
                        // NX-016 : les capacités client sont mémorisées une fois.
                        let _ = state.client_caps.set(req.client_capabilities.clone());
                        responder.respond(
                            InitializeResponse::new(
                                agent_client_protocol::schema::ProtocolVersion::V1,
                            )
                            .agent_capabilities(
                                AgentCapabilities::new()
                                    .load_session(true)
                                    .prompt_capabilities(
                                        PromptCapabilities::new().embedded_context(true),
                                    ),
                            )
                            .agent_info(Implementation::new("nexum", env!("CARGO_PKG_VERSION"))),
                        )
                    }
                },
                on_receive_request!(),
            )
            .on_receive_request(
                {
                    let state = state.clone();
                    async move |req: NewSessionRequest,
                                responder: agent_client_protocol::Responder<
                        NewSessionResponse,
                        agent_client_protocol::V1,
                    >,
                                _cx: agent_client_protocol::v1::ConnectionTo<
                        agent_client_protocol::Client,
                    >| {
                        let session_id = new_id("s");
                        let cwd = req.cwd.clone();
                        state
                            .store
                            .create_session(&session_id, &cwd.to_string_lossy(), &state.model)
                            .await
                            .map_err(|e| Error::internal_error().data(format!("store : {e}")))?;
                        match state.sessions.lock() {
                            Ok(mut sessions) => {
                                sessions.insert(
                                    session_id.clone(),
                                    SessionEntry {
                                        cwd,
                                        cancel: Arc::new(Mutex::new(None)),
                                    },
                                );
                            }
                            Err(_) => {
                                return responder.respond_with_error(
                                    Error::internal_error().data("état de session corrompu"),
                                );
                            }
                        }
                        responder.respond(NewSessionResponse::new(session_id))
                    }
                },
                on_receive_request!(),
            )
            .on_receive_request(
                {
                    let state = state.clone();
                    async move |req: LoadSessionRequest,
                                responder: agent_client_protocol::Responder<
                        LoadSessionResponse,
                        agent_client_protocol::V1,
                    >,
                                cx: agent_client_protocol::v1::ConnectionTo<
                        agent_client_protocol::Client,
                    >| {
                        let session_id = req.session_id.to_string();
                        let known = state
                            .sessions
                            .lock()
                            .ok()
                            .is_some_and(|s| s.contains_key(&session_id));
                        let messages =
                            state.store.load_messages(&session_id).await.map_err(|e| {
                                Error::internal_error().data(format!("store : {e}"))
                            })?;
                        if !known && messages.is_empty() {
                            return responder
                                .respond_with_error(state.unknown_session(&session_id));
                        }
                        let tool_calls = state
                            .store
                            .load_tool_calls(&session_id)
                            .await
                            .map_err(|e| Error::internal_error().data(format!("store : {e}")))?;
                        let statuses: HashMap<&str, (&str, Option<&str>)> = tool_calls
                            .iter()
                            .map(|t| (t.id.as_str(), (t.status.as_str(), t.result.as_deref())))
                            .collect();
                        // Rejeu en ordre `seq` : un message peut produire plusieurs
                        // updates (texte + tool-calls).
                        for m in &messages {
                            for update in replay_updates(m, &statuses) {
                                let _ = cx.send_notification(SessionNotification::new(
                                    SessionId::new(session_id.clone()),
                                    update,
                                ));
                            }
                        }
                        responder.respond(LoadSessionResponse::new())
                    }
                },
                on_receive_request!(),
            )
            .on_receive_request(
                {
                    let state = state.clone();
                    async move |req: PromptRequest,
                                responder: agent_client_protocol::Responder<
                        PromptResponse,
                        agent_client_protocol::V1,
                    >,
                                cx: agent_client_protocol::v1::ConnectionTo<
                        agent_client_protocol::Client,
                    >| {
                        let session_id = req.session_id.to_string();
                        let entry = match state.sessions.lock() {
                            Ok(g) => g.get(&session_id).cloned(),
                            Err(_) => {
                                return responder.respond_with_error(
                                    Error::internal_error().data("état de session corrompu"),
                                );
                            }
                        };
                        let Some(entry) = entry else {
                            return responder
                                .respond_with_error(state.unknown_session(&session_id));
                        };

                        // Message utilisateur : concaténation des blocs texte. Le
                        // moteur le persiste après `begin_turn` (unique écrivain,
                        // NX-009).
                        let user_message: String = req
                            .prompt
                            .iter()
                            .filter_map(|b| match b {
                                ContentBlock::Text(t) => Some(t.text.as_str()),
                                _ => None,
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        let turn_id = new_id("t");

                        let cancel = CancellationToken::new();
                        if let Ok(mut slot) = entry.cancel.lock() {
                            *slot = Some(cancel.clone());
                        }
                        let cfg = TurnConfig {
                            session_id: session_id.clone(),
                            turn_id: turn_id.clone(),
                            system_prompt: "Tu es Nexum, un agent de code. Sois concis.".to_owned(),
                            model: state.model.clone(),
                            cwd: entry.cwd,
                            budgets: Budgets::default(),
                            user_message: Some(user_message),
                            compact_pct: 0.85,
                            completion: None,
                        };

                        // Un seul canal d'événements : la pompe lit, le tour écrit.
                        let (tx, rx) = mpsc::unbounded_channel::<EngineEvent>();
                        // La pompe signale son vidage : la réponse au prompt n'est
                        // émise qu'après le dernier `session/update` (NX-010/014).
                        let (flush_tx, flush_rx) = tokio::sync::oneshot::channel::<()>();

                        // Pompe d'événements : EngineEvent → session/update.
                        cx.spawn({
                            let conn = cx.clone();
                            let session_id = session_id.clone();
                            let turn_id = turn_id.clone();
                            let window = state.provider.model_info().context_window as u64;
                            async move {
                                let mut rx = rx;
                                while let Some(ev) = rx.recv().await {
                                    if let Some(update) = map_event(&ev, &turn_id, window) {
                                        let _ = conn.send_notification(SessionNotification::new(
                                            SessionId::new(session_id.clone()),
                                            update,
                                        ));
                                    }
                                }
                                let _ = flush_tx.send(());
                                Ok(())
                            }
                        })?;

                        // Le tour : le responder est consigné ici, une réponse
                        // (succès ou erreur) est toujours émise.
                        cx.spawn({
                            let state = state.clone();
                            let conn = cx.clone();
                            async move {
                                // NX-016 : les tools sont éventuellement délégués au
                                // client (capacités déclarées à `initialize`).
                                let tools = build_registry(
                                    &state.tools,
                                    &conn,
                                    &session_id,
                                    state.client_caps.get(),
                                );
                                let ask = Arc::new(AcpAsk {
                                    conn: conn.clone(),
                                    session_id: session_id.clone(),
                                    timeout: perm_timeout,
                                });
                                let elicit = Arc::new(AcpElicit {
                                    conn: conn.clone(),
                                    session_id: session_id.clone(),
                                    timeout: ELICIT_TIMEOUT,
                                });
                                let engine = TurnEngine::new(
                                    state.provider.clone(),
                                    Arc::new(tools),
                                    state.gate.clone(),
                                    state.store.clone(),
                                    ask,
                                )
                                .with_elicit(elicit);
                                let turn = async {
                                    let reason = match engine.run_turn(&cfg, &cancel, tx).await {
                                        Ok(r) => r,
                                        Err(e) => {
                                            tracing::warn!(
                                                session = %session_id,
                                                "tour en erreur : {e}"
                                            );
                                            CoreStop::Error
                                        }
                                    };
                                    if let Ok(mut slot) = entry.cancel.lock() {
                                        *slot = None;
                                    }
                                    match reason {
                                        CoreStop::EndTurn => {
                                            Ok(PromptResponse::new(StopReason::EndTurn))
                                        }
                                        CoreStop::Cancelled => {
                                            Ok(PromptResponse::new(StopReason::Cancelled))
                                        }
                                        CoreStop::Budget => Err(Error::new(
                                            ErrorCode::new(codes::BUDGET_EXHAUSTED),
                                            "budget épuisé (tours, tokens ou durée)",
                                        )),
                                        CoreStop::Error | CoreStop::Verified => {
                                            Err(Error::internal_error()
                                                .data("erreur interne du moteur"))
                                        }
                                    }
                                };
                                tokio::pin!(turn);
                                let cancellation = responder.cancellation();
                                // L'annulation JSON-RPC (`$/cancel_request`) annule
                                // aussi le tour (PTY tué, outils arrêtés, statuts
                                // finaux écrits) ; la réponse est alors `-32800`
                                // (contrat du SDK), pas un stop reason.
                                let outcome: Result<PromptResponse, Error> = tokio::select! {
                                    outcome = &mut turn => outcome,
                                    _ = cancellation.cancelled() => {
                                        cancel.cancel();
                                        let _ = turn.as_mut().await;
                                        Err(Error::request_cancelled())
                                    }
                                };
                                let _ = flush_rx.await;
                                let _ = responder.respond_with_result(outcome);
                                Ok(())
                            }
                        })?;
                        Ok(())
                    }
                },
                on_receive_request!(),
            )
            .on_receive_notification(
                {
                    let state = state.clone();
                    async move |notif: CancelNotification, _cx| {
                        let session_id = notif.session_id.to_string();
                        if let Ok(sessions) = state.sessions.lock()
                            && let Some(entry) = sessions.get(&session_id)
                            && let Ok(mut slot) = entry.cancel.lock()
                            && let Some(token) = slot.take()
                        {
                            token.cancel();
                        }
                        Ok(())
                    }
                },
                on_receive_notification!(),
            )
            .connect_to(transport)
            .await
    }
}

/// Rejeu d'un message stocké (NX-012) : un message peut produire plusieurs
/// updates (texte agent + un ToolCall/ToolCallUpdate par appel d'outil).
fn replay_updates(
    m: &StoredMessage,
    statuses: &HashMap<&str, (&str, Option<&str>)>,
) -> Vec<SessionUpdate> {
    match m.role.as_str() {
        "user" => vec![SessionUpdate::UserMessageChunk(ContentChunk::new(
            ContentBlock::Text(TextContent::new(m.content.clone())),
        ))],
        "assistant" => {
            // Fallback texte simple (comme `history_to_chat`) : un contenu
            // non encodé se rejoue tel quel.
            let msg = match nexum_core::codec::parse_assistant(&m.content) {
                Some(msg) => msg,
                None => {
                    return vec![SessionUpdate::AgentMessageChunk(ContentChunk::new(
                        ContentBlock::Text(TextContent::new(m.content.clone())),
                    ))];
                }
            };
            let mut out = Vec::new();
            if !msg.content.is_empty() {
                out.push(SessionUpdate::AgentMessageChunk(ContentChunk::new(
                    ContentBlock::Text(TextContent::new(msg.content)),
                )));
            }
            for call in &msg.tool_calls {
                let (status, result) = statuses
                    .get(call.id.as_str())
                    .copied()
                    .unwrap_or(("in_progress", None));
                out.push(SessionUpdate::ToolCall(acp_tool_call(
                    &call.id,
                    &call.name,
                    &call.arguments,
                    status,
                    result,
                )));
                out.push(SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                    ToolCallId::new(call.id.clone()),
                    ToolCallUpdateFields::new()
                        .status(map_status_str(status))
                        .raw_output(result.map(|r| json!(r))),
                )));
            }
            out
        }
        // Les résultats d'outils sont repliés dans les ToolCallUpdate du
        // message assistant porteur des appels (ci-dessus).
        _ => Vec::new(),
    }
}

fn acp_tool_call(
    id: &str,
    name: &str,
    args: &serde_json::Value,
    status: &str,
    result: Option<&str>,
) -> AcpToolCall {
    let mut call = AcpToolCall::new(ToolCallId::new(id.to_owned()), name.to_owned())
        .name(name.to_owned())
        .raw_input(args.clone());
    if let Some(status) = map_status_str(status) {
        call = call.status(status);
    }
    if let Some(result) = result {
        call = call.raw_output(Some(json!(result)));
    }
    call
}

fn map_status_str(s: &str) -> Option<ToolCallStatus> {
    match s {
        "pending" | "in_progress" => Some(ToolCallStatus::InProgress),
        "completed" => Some(ToolCallStatus::Completed),
        "failed" | "denied" | "cancelled" => Some(ToolCallStatus::Failed),
        _ => None,
    }
}

fn map_event(ev: &EngineEvent, turn_id: &str, window: u64) -> Option<SessionUpdate> {
    match ev {
        EngineEvent::TextDelta(t) => Some(SessionUpdate::AgentMessageChunk(
            ContentChunk::new(ContentBlock::Text(TextContent::new(t.clone())))
                .message_id(MessageId::new(turn_id.to_owned())),
        )),
        EngineEvent::ToolCallStarted {
            id,
            name,
            title,
            kind,
            raw_input,
        } => Some(SessionUpdate::ToolCall(
            AcpToolCall::new(ToolCallId::new(id.clone()), title.clone())
                .name(name.clone())
                .kind(map_kind(*kind))
                .status(ToolCallStatus::InProgress)
                .raw_input(raw_input.clone()),
        )),
        EngineEvent::ToolCallFinished { id, status, output } => {
            Some(SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                ToolCallId::new(id.clone()),
                ToolCallUpdateFields::new()
                    .status(map_core_status(*status))
                    .content(vec![ToolCallContent::Content(AcpContent::new(
                        ContentBlock::Text(TextContent::new(output.clone())),
                    ))])
                    .raw_output(Some(json!(output))),
            )))
        }
        EngineEvent::Usage {
            input_tokens,
            output_tokens,
        } => Some(SessionUpdate::UsageUpdate(UsageUpdate::new(
            input_tokens + output_tokens,
            window,
        ))),
        // Seuil warn franchi : notification client via l'usage (donnée, pas
        // injonction). Le `CompactionUpdate` dédié requis la capacité
        // `session.compaction` du client (hors M3).
        EngineEvent::ContextWarning { estimated, .. } => Some(SessionUpdate::UsageUpdate(
            UsageUpdate::new(*estimated, window),
        )),
        // Compaction appliquée : persistée et tracée ; l'update ACP dédié est
        // conditionné à la capacité client (non émise pour l'instant).
        EngineEvent::Compacted { .. } => None,
    }
}

fn map_kind(k: ToolKind) -> AcpToolKind {
    match k {
        ToolKind::Read => AcpToolKind::Read,
        ToolKind::Edit => AcpToolKind::Edit,
        ToolKind::Execute => AcpToolKind::Execute,
        ToolKind::Query => AcpToolKind::Other,
        ToolKind::Other => AcpToolKind::Other,
    }
}

fn map_core_status(s: ToolStatus) -> ToolCallStatus {
    match s {
        ToolStatus::Completed => ToolCallStatus::Completed,
        ToolStatus::Failed | ToolStatus::Denied | ToolStatus::Cancelled => ToolCallStatus::Failed,
    }
}

/// Voie de vote du gate sur le fil ACP (`session/request_permission`).
struct AcpAsk {
    conn: agent_client_protocol::v1::ConnectionTo<agent_client_protocol::Client>,
    session_id: String,
    /// NX-015 : à l'issue, `deny` (la demande est résolue ; un vote tardif
    /// est ignoré côté client — déjà résolu).
    timeout: Duration,
}

impl PermissionAsk for AcpAsk {
    fn ask<'s>(
        &'s self,
        call: &'s ToolCall,
        _scope: &'s str,
        _target: &'s str,
    ) -> Pin<Box<dyn Future<Output = PermissionDecision> + Send + 's>> {
        let conn = self.conn.clone();
        let session_id = self.session_id.clone();
        let timeout = self.timeout;
        let tool_call = ToolCallUpdate::new(
            ToolCallId::new(call.id.clone()),
            ToolCallUpdateFields::new()
                .title(call.title.clone())
                .status(ToolCallStatus::InProgress)
                .raw_input(call.arguments.clone()),
        );
        let request = RequestPermissionRequest::new(
            SessionId::new(session_id),
            tool_call,
            vec![
                PermissionOption::new(
                    "allow_once",
                    "Autoriser une fois",
                    PermissionOptionKind::AllowOnce,
                ),
                PermissionOption::new(
                    "allow_always",
                    "Toujours autoriser",
                    PermissionOptionKind::AllowAlways,
                ),
                PermissionOption::new("reject_once", "Refuser", PermissionOptionKind::RejectOnce),
            ],
        );
        Box::pin(async move {
            let pending = conn.send_request(request).block_task();
            let resp = match tokio::select! {
                r = pending => r,
                _ = tokio::time::sleep(timeout) => {
                    // NX-015 : timeout → deny ; la « notice » est le contenu
                    // explicite du tool refusé, émis par le moteur.
                    return PermissionDecision::Deny;
                }
            } {
                Ok(resp) => resp,
                Err(_) => return PermissionDecision::Deny,
            };
            match resp.outcome {
                RequestPermissionOutcome::Cancelled => PermissionDecision::Deny,
                RequestPermissionOutcome::Selected(SelectedPermissionOutcome {
                    option_id, ..
                }) => match option_id.to_string().as_str() {
                    "allow_once" => PermissionDecision::AllowOnce,
                    "allow_always" => PermissionDecision::AllowAlways,
                    _ => PermissionDecision::Deny,
                },
                _ => PermissionDecision::Deny,
            }
        })
    }
}

/// Interprète une réponse d'elicitation (NX-044) : la valeur choisie pour la
/// propriété, ou le **défaut explicite** en cas de refus/annulation/autre ou
/// de contenu absent. Fonction pure (testable sans transport).
fn interpret_elicitation(resp: &CreateElicitationResponse, default: &str) -> String {
    let ElicitationAction::Accept(ElicitationAcceptAction { content, .. }) = &resp.action else {
        // Decline / Cancel / Other → défaut explicite.
        return default.to_owned();
    };
    content
        .as_ref()
        .and_then(|c| c.get(ELICIT_PROPERTY))
        .and_then(|v| match v {
            ElicitationContentValue::String(s) => Some(s.clone()),
            ElicitationContentValue::Integer(i) => Some(i.to_string()),
            ElicitationContentValue::Number(n) => Some(n.to_string()),
            ElicitationContentValue::Boolean(b) => Some(b.to_string()),
            ElicitationContentValue::StringArray(_) => None,
            _ => None,
        })
        .unwrap_or_else(|| default.to_owned())
}

/// Voie d'elicitation sur le fil ACP (`elicitation/create`, NX-044).
///
/// Une question avec options est rendue au client (formulaire à choix unique)
/// et répondue ; l'absence de réponse (refus, annulation, timeout, erreur)
/// renvoie le défaut explicite.
struct AcpElicit {
    conn: agent_client_protocol::v1::ConnectionTo<agent_client_protocol::Client>,
    session_id: String,
    timeout: Duration,
}

impl Elicit for AcpElicit {
    fn elicit<'s>(
        &'s self,
        question: &'s str,
        options: &'s [&'s str],
        default: &'s str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = String> + Send + 's>> {
        let conn = self.conn.clone();
        let session_id = self.session_id.clone();
        let timeout = self.timeout;
        let question = question.to_owned();
        let options: Vec<String> = options.iter().map(ToString::to_string).collect();
        let default = default.to_owned();
        Box::pin(async move {
            let scope = ElicitationSessionScope::new(SessionId::new(session_id));
            let prop = StringPropertySchema::new()
                .title("Votre réponse")
                .enum_values(options);
            let schema = ElicitationSchema::new().title(question.clone()).property(
                ELICIT_PROPERTY,
                prop,
                true,
            );
            let request =
                CreateElicitationRequest::new(ElicitationFormMode::new(scope, schema), question);
            let pending = conn.send_request(request).block_task();
            let resp = match tokio::select! {
                r = pending => r,
                _ = tokio::time::sleep(timeout) => {
                    // NX-044 : timeout → défaut explicite.
                    return default;
                }
            } {
                Ok(r) => r,
                Err(_) => return default,
            };
            interpret_elicitation(&resp, &default)
        })
    }
}

#[cfg(test)]
mod elicitation_tests {
    use super::*;
    use agent_client_protocol::v1::schema::ElicitationAcceptAction;
    use std::collections::BTreeMap;

    fn resp_accept(value: ElicitationContentValue) -> CreateElicitationResponse {
        let mut content = BTreeMap::new();
        content.insert(ELICIT_PROPERTY.to_owned(), value);
        CreateElicitationResponse::new(ElicitationAction::Accept(
            ElicitationAcceptAction::new().content(Some(content)),
        ))
    }

    /// Une réponse acceptée avec la valeur choisie → cette valeur.
    #[test]
    fn accept_returns_chosen_value() {
        let resp = resp_accept(ElicitationContentValue::String("option-b".to_owned()));
        assert_eq!(interpret_elicitation(&resp, "défaut"), "option-b");
    }

    /// Refus / annulation → défaut explicite.
    #[test]
    fn decline_and_cancel_return_default() {
        let decline = CreateElicitationResponse::new(ElicitationAction::Decline);
        let cancel = CreateElicitationResponse::new(ElicitationAction::Cancel);
        assert_eq!(interpret_elicitation(&decline, "défaut"), "défaut");
        assert_eq!(interpret_elicitation(&cancel, "défaut"), "défaut");
    }

    /// Acceptation sans contenu (ou contenu sans la propriété) → défaut.
    #[test]
    fn accept_without_content_returns_default() {
        let empty = CreateElicitationResponse::new(ElicitationAction::Accept(
            ElicitationAcceptAction::new(),
        ));
        assert_eq!(interpret_elicitation(&empty, "défaut"), "défaut");
    }
}
