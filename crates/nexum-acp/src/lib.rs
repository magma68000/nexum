//! Nexum's ACP v1 server (backlog NX-011→014, NX-019).
//!
//! Built on the official `agent-client-protocol` crate: `initialize`,
//! `session/new`, `session/load` (replay in `seq` order), `session/prompt`
//! (one turn, streaming, usage), `session/cancel` (not an error),
//! `session/request_permission` (voting path of the NX-032 gate).
//!
//! Nexum error codes (§7.5): `-32002` unknown session,
//! `-32901` budget exhausted, `-32905` session held by another process
//! (valid lease, NX-FU-01), `-32906` session busy (a turn is already running,
//! C10). `-32800` is produced by the SDK when a request is cancelled at the
//! JSON-RPC level.

#![cfg_attr(test, allow(unused_crate_dependencies))]

use std::collections::HashMap;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use agent_client_protocol::v1::schema::{
    AgentCapabilities, CancelNotification, ClientCapabilities, CloseSessionRequest,
    CloseSessionResponse, Content as AcpContent, ContentBlock, ContentChunk,
    CreateElicitationRequest, CreateElicitationResponse, ElicitationAcceptAction,
    ElicitationAction, ElicitationContentValue, ElicitationFormMode, ElicitationSchema,
    ElicitationSessionScope, Implementation, InitializeRequest, InitializeResponse,
    LoadSessionRequest, LoadSessionResponse, MessageId, NewSessionRequest, NewSessionResponse,
    PermissionOption, PermissionOptionKind, PromptCapabilities, PromptRequest, PromptResponse,
    RequestPermissionOutcome, RequestPermissionRequest, SelectedPermissionOutcome,
    SessionCapabilities, SessionCloseCapabilities, SessionId, SessionNotification, SessionUpdate,
    StopReason, StringPropertySchema, TextContent, ToolCall as AcpToolCall, ToolCallContent,
    ToolCallId, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields, ToolKind as AcpToolKind,
    UsageUpdate,
};
use agent_client_protocol::{
    Agent, Error, ErrorCode, Result, Stdio, on_receive_notification, on_receive_request,
};
use futures::FutureExt;
use nexum_core::{
    Budgets, DEFAULT_PCT, Elicit, EngineError, EngineEvent, FsTool, LEASE_HEARTBEAT_MS,
    LeaseAcquisition, ModelProvider, OrphanRecovery, PermissionAsk, PermissionDecision,
    PermissionGate, Registry, SYSTEM_PROMPT, ShellTool, SqlTool, StopReason as CoreStop, Store,
    StoredMessage, ToolCall, ToolKind, ToolStatus, TurnConfig, TurnEngine, is_compound_shell,
    lease_heartbeat, lease_ttl_ms, now_ms, process_owner,
};
use nexum_store::{Error as StoreError, contains_secret};
use serde_json::json;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

mod client_tools;

use client_tools::build_registry;

/// Voting timeout for a `session/request_permission` (NX-015): once elapsed,
/// the agent denies (deny + explicit content of the refused tool); a late
/// vote is ignored (request already resolved).
const PERMISSION_TIMEOUT: Duration = Duration::from_secs(30);

/// Elicitation response timeout (NX-044): once elapsed, the agent applies
/// the **explicit default** (never blocks the turn).
const ELICIT_TIMEOUT: Duration = Duration::from_secs(60);

/// Name of the elicitation form property for "question → option".
const ELICIT_PROPERTY: &str = "reponse";

/// Nexum error codes (§7.5).
pub mod codes {
    /// Budget exhausted (turns, tokens or duration).
    pub const BUDGET_EXHAUSTED: i32 = -32901;
    /// Policy refusal (M2: file locks, quota).
    pub const POLICY_DENIED: i32 = -32902;
    /// File lock conflict (M2).
    pub const FILE_LOCKED: i32 = -32903;
    /// Provider unavailable.
    pub const PROVIDER_ERROR: i32 = -32904;
    /// Session held by another active process (valid lease) — the client can
    /// retry after the TTL expires (NX-FU-01).
    pub const SESSION_HELD: i32 = -32905;
    /// Session busy: a turn is already running (C10) — the client can cancel
    /// it (`session/cancel`) or wait for the turn to finish.
    pub const SESSION_BUSY: i32 = -32906;
}

/// Grace window of a `session/close` (C12): after cancelling the active
/// turn, it waits (bounded) for the turn to finalize its statuses in the
/// store before releasing the lease — never blocking the close beyond this
/// delay.
const CLOSE_TURN_GRACE: Duration = Duration::from_secs(2);

/// Inactivity threshold of the sweep (C12): **deliberately generous**
/// (5 minutes). A purge is not destructive: the data persists in the store
/// (a `session/load` rehydrates the session) and the lease is TTL-bounded
/// (it expires on its own if the process dies). The sweep only bounds the
/// process memory and lease renewals of sessions that were genuinely
/// abandoned — 5 minutes is well above any human latency between two
/// prompts, while avoiding indefinite accumulation.
const SESSION_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

// --------------------------------------------------------------------------
// C38-acp: guard recovery on mutexes (poison)
//
// The guarded state is structurally self-validating: the sessions `HashMap`
// and the `Option<CancellationToken>` of an entry cannot be corrupted by a
// lock holder panicking. A poisoned mutex is therefore recovered
// (`PoisonError::into_inner`) with a `tracing::warn!` that keeps the trace of
// the bug — rather than a silent failure (empty heartbeat collect, shutdown
// without ids, ignored cancel) or a destructive false negative (`known` false
// in `session/load` → `recover_session` on a session alive in
// memory). The lock paths that used to answer "corrupted session state"
// are gone: the case no longer exists by construction.
// --------------------------------------------------------------------------

/// Locks the sessions map, recovering the guard if poisoned.
fn sessions_lock(
    sessions: &Mutex<HashMap<String, SessionEntry>>,
) -> MutexGuard<'_, HashMap<String, SessionEntry>> {
    match sessions.lock() {
        Ok(guard) => guard,
        Err(poisoned) => {
            tracing::warn!("verrou empoisonné, garde récupérée (sessions)");
            poisoned.into_inner()
        }
    }
}

/// Locks a session's cancel slot (guard recovery).
fn cancel_lock(
    cancel: &Mutex<Option<CancellationToken>>,
) -> MutexGuard<'_, Option<CancellationToken>> {
    match cancel.lock() {
        Ok(guard) => guard,
        Err(poisoned) => {
            tracing::warn!("verrou empoisonné, garde récupérée (slot d'annulation)");
            poisoned.into_inner()
        }
    }
}

/// Pure decision of the inactivity sweep (C12, testable without transport): a
/// session is purged if it has **no active turn** (NEVER purge a running
/// turn) and if its inactivity exceeds the threshold.
fn should_purge(entry: &SessionEntry, now: Instant, threshold: Duration) -> bool {
    let sans_tour = cancel_lock(&entry.cancel).is_none();
    sans_tour && now.duration_since(entry.last_activity) > threshold
}

// --------------------------------------------------------------------------
// ACP-1/ACP-2: cancel slot lifecycle
//
// Concurrency invariant: EVERY path that takes both locks takes them in the
// order `sessions → cancel` (prompt setup, sweep, session/cancel). No path
// takes `cancel` then `sessions` — no cycle, no deadlock. Setting the slot
// is ATOMIC under the `sessions` lock: between reading the entry and setting
// the slot, the sweep can neither observe an empty slot nor remove the
// session (it blocks on `sessions`) — the former sequence (clone the entry
// under `sessions`, then set under the `cancel` lock alone) left the sweep a
// window to purge the session: orphaned turn on an entry removed from the
// map whose lease had just been released.
// --------------------------------------------------------------------------

/// Outcome of the atomic cancel slot setup ([`pose_cancel_slot`]).
enum PoseSlot {
    /// Slot set — the turn is reserved; returns the session cwd and the
    /// shared slot (end-of-turn or spawn-failure cleanup relies on this same
    /// `Arc`, even if the entry is purged in between).
    Posed(PathBuf, Arc<Mutex<Option<CancellationToken>>>),
    /// Session unknown to the map (never created, purged or closed).
    Unknown,
    /// Turn already in progress (slot occupied) → `-32906` without
    /// overwriting the token.
    Busy,
}

/// ATOMIC setup of the cancel slot UNDER the `sessions` lock (locking order
/// `sessions → cancel`, identical to the C12 sweep). The session activity
/// (`last_activity`) is marked under the same lock.
fn pose_cancel_slot(
    sessions: &Mutex<HashMap<String, SessionEntry>>,
    session_id: &str,
    cancel: &CancellationToken,
) -> PoseSlot {
    let mut sessions = sessions_lock(sessions);
    let Some(entry) = sessions.get_mut(session_id) else {
        return PoseSlot::Unknown;
    };
    let mut slot = cancel_lock(&entry.cancel);
    if slot.is_some() {
        return PoseSlot::Busy;
    }
    *slot = Some(cancel.clone());
    entry.last_activity = Instant::now();
    PoseSlot::Posed(entry.cwd.clone(), Arc::clone(&entry.cancel))
}

/// Inactivity sweep (decision part + memory removal of the heartbeat tick,
/// C12) — extracted to be testable deterministically (barriers and joins, no
/// arbitrary sleeps). Locking order `sessions → cancel` via [`should_purge`].
/// Returns the purged ids; the lease release (owner-scoped) stays in the
/// production closure ([`NexumAgent::run_stdio`]).
fn sweep_inactive(
    sessions: &Mutex<HashMap<String, SessionEntry>>,
    now: Instant,
    threshold: Duration,
) -> Vec<String> {
    let mut sessions = sessions_lock(sessions);
    let purged: Vec<String> = sessions
        .iter()
        .filter(|(_, e)| should_purge(e, now, threshold))
        .map(|(id, _)| id.clone())
        .collect();
    for id in &purged {
        sessions.remove(id);
    }
    purged
}

/// ACP-2: conditional cleanup of the cancel slot — the slot is returned
/// only if it still holds the token of THIS turn (`PartialEq` on
/// `CancellationToken` = `Arc::ptr_eq`). Used at end of turn AND after a
/// `cx.spawn` failure (no task will be able to finish the turn: without
/// cleanup, the session would stay `-32906` forever, ghost slot). An empty
/// slot (taken by a `session/cancel`) or one re-filled by a more recent
/// turn is never touched.
fn clear_cancel_slot_if_owned(slot: &Mutex<Option<CancellationToken>>, cancel: &CancellationToken) {
    let mut guard = cancel_lock(slot);
    if guard.as_ref() == Some(cancel) {
        *guard = None;
    }
}

/// Short unique identifier (session, turn).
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

/// Shared state of the active sessions.
#[derive(Clone)]
struct NexumState {
    store: Store,
    provider: Arc<dyn ModelProvider>,
    tools: Arc<Registry>,
    gate: Arc<PermissionGate>,
    /// Name of the served model.
    model: String,
    /// Process identity (session leases, NX-FU-01): stable for the life of
    /// the process.
    owner: String,
    sessions: Arc<Mutex<HashMap<String, SessionEntry>>>,
    /// Client capabilities declared at `initialize` (NX-016) — set once.
    client_caps: Arc<OnceLock<ClientCapabilities>>,
}

/// Active session (cancellation of the running turn).
#[derive(Clone)]
struct SessionEntry {
    cwd: PathBuf,
    cancel: Arc<Mutex<Option<CancellationToken>>>,
    /// Last activity (accepted prompt or `session/cancel`) — inactivity
    /// sweep (C12), purged by the existing heartbeat tick.
    last_activity: Instant,
}

impl NexumState {
    fn unknown_session(&self, id: &str) -> Error {
        Error::new(ErrorCode::RESOURCE_NOT_FOUND, "session inconnue")
            .data(json!({ "sessionId": id }))
    }

    /// Marks the session activity (inactivity sweep, C12).
    fn touch_session(&self, id: &str) {
        if let Some(entry) = sessions_lock(&self.sessions).get_mut(id) {
            entry.last_activity = Instant::now();
        }
    }
}

/// Nexum's ACP agent (the ACP wire on top of the `TurnEngine`).
pub struct NexumAgent {
    state: Arc<NexumState>,
    /// Permission voting timeout (NX-015).
    permission_timeout: Duration,
}

impl NexumAgent {
    /// Builds the agent over a store and a provider.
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
                owner: process_owner(),
                sessions: Arc::new(Mutex::new(HashMap::new())),
                client_caps: Arc::new(OnceLock::new()),
            }),
            permission_timeout: PERMISSION_TIMEOUT,
        }
    }

    /// Voting timeout for `session/request_permission` (default
    /// [`PERMISSION_TIMEOUT`]) — once elapsed, refusal + explicit content.
    #[must_use]
    pub fn with_permission_timeout(mut self, timeout: Duration) -> Self {
        self.permission_timeout = timeout;
        self
    }

    /// Startup on stdio (`--acp` mode).
    ///
    /// Lease lifecycle (NX-FU-01, production only — the test harness goes
    /// through [`Self::serve`]): orphan recovery at process startup,
    /// renewal heartbeat during the server's life, lease release on clean
    /// shutdown.
    pub async fn run_stdio(self) -> Result<()> {
        // Recovery at process startup.
        let report = match self
            .state
            .store
            .recover_orphans(&self.state.owner, now_ms())
            .await
        {
            Ok(r) => r,
            Err(e) => {
                tracing::error!("reprise au démarrage : {e}");
                OrphanRecovery::default()
            }
        };
        if report != OrphanRecovery::default() {
            tracing::warn!("reprise au démarrage : {report:?}");
        }
        let state = Arc::clone(&self.state);
        let collect_state = Arc::clone(&state);
        let collect = Arc::new(move || {
            // C12: the inactivity sweep lives in the EXISTING heartbeat tick
            // (no new periodic task): each tick purges sessions with no
            // active turn and inactive beyond the threshold (memory removal
            // by [`sweep_inactive`] — locking `sessions → cancel`, the same
            // order as prompt setup, ACP-1), then the leases of the purged
            // ones are released owner-scoped.
            let purged = sweep_inactive(
                &collect_state.sessions,
                Instant::now(),
                SESSION_IDLE_TIMEOUT,
            );
            // The guard is released (end of `sweep_inactive`) before any
            // `await` (here: before the spawns).
            for id in &purged {
                tracing::info!(session = %id, "sweep : session inactive purgée");
                // Owner-scoped release (`release_lease(id, owner)` NEVER
                // touches another process's lease); spawn because the
                // heartbeat closure is synchronous (it runs in the runtime).
                let store = collect_state.store.clone();
                let owner = collect_state.owner.clone();
                let id = id.clone();
                tokio::spawn(async move {
                    let _ = store.release_lease(&id, &owner).await;
                });
            }
            // Survivors: only they are renewed.
            sessions_lock(&collect_state.sessions)
                .keys()
                .cloned()
                .collect()
        });
        let ttl = lease_ttl_ms();
        let interval = std::cmp::min(LEASE_HEARTBEAT_MS, ttl / 3);
        let hb = lease_heartbeat(
            state.store.clone(),
            state.owner.clone(),
            collect,
            interval,
            ttl,
            // Real clock: injection is only useful for the store's tests (C6).
            Arc::new(now_ms as fn() -> i64),
        )
        .await;
        let r = self.serve(Stdio::new()).await;
        hb.abort();
        // C38-acp: guard recovered if poisoned — no more empty list that
        // left leases unreleased at shutdown. The guard is released before
        // the `await`s (no lock held across an await point).
        let ids: Vec<String> = sessions_lock(&state.sessions).keys().cloned().collect();
        for id in ids {
            let _ = state.store.release_lease(&id, &state.owner).await;
        }
        r
    }

    /// Wires the agent to a transport (stdio in production, in-memory in tests).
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
                        // §7.1: the latest supported version (V1), never a version
                        // error — the client disconnects if it doesn't support it.
                        // NX-016: client capabilities are stored once.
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
                                    )
                                    // C12: `session/close` supported — cancellation
                                    // of the active turn, owner-scoped lease release,
                                    // removal from process memory.
                                    .session_capabilities(
                                        SessionCapabilities::new()
                                            .close(SessionCloseCapabilities::new()),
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
                        // NX-FU-01: the server holds the lease of the session
                        // it created, acquired BEFORE the in-memory insert —
                        // on acquisition failure, no lease-less entry
                        // persists. `HeldByOther` is theoretically impossible
                        // (fresh id) — a conflict remains an unexpected
                        // internal error.
                        match state
                            .store
                            .acquire_lease(&session_id, &state.owner, lease_ttl_ms(), now_ms())
                            .await
                        {
                            Ok(LeaseAcquisition::Acquired) => {}
                            _ => {
                                return responder.respond_with_error(
                                    Error::internal_error()
                                        .data("session : conflit de lease inattendu"),
                                );
                            }
                        }
                        // C38-acp / ACP-4a: the lock can no longer fail
                        // (guard recovered) — there is no longer any error
                        // path between lease acquisition and insertion
                        // (insertion into the `HashMap` is infallible), the
                        // lease can no longer "dangle".
                        sessions_lock(&state.sessions).insert(
                            session_id.clone(),
                            SessionEntry {
                                cwd,
                                cancel: Arc::new(Mutex::new(None)),
                                last_activity: Instant::now(),
                            },
                        );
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
                        // C38-acp (destructive fail-open): the guard is
                        // recovered if the mutex is poisoned — `known` can
                        // no longer be a false negative that would trigger
                        // `recover_session` on a session alive in memory
                        // (closing its running turn in the store).
                        let known = sessions_lock(&state.sessions).contains_key(&session_id);
                        let messages =
                            state.store.load_messages(&session_id).await.map_err(|e| {
                                Error::internal_error().data(format!("store : {e}"))
                            })?;
                        if !known && messages.is_empty() {
                            return responder
                                .respond_with_error(state.unknown_session(&session_id));
                        }
                        // NX-FU-01: the session is held by another
                        // active process (valid lease) → `-32905`, neither
                        // insert nor replay.
                        match state
                            .store
                            .acquire_lease(&session_id, &state.owner, lease_ttl_ms(), now_ms())
                            .await
                        {
                            Ok(LeaseAcquisition::Acquired) => {}
                            Ok(LeaseAcquisition::HeldByOther) => {
                                return responder.respond_with_error(
                                    Error::new(
                                        ErrorCode::new(codes::SESSION_HELD),
                                        "session détenue par un autre processus actif",
                                    )
                                    .data(json!({ "sessionId": session_id })),
                                );
                            }
                            Err(e) => {
                                return responder.respond_with_error(
                                    Error::internal_error().data(format!("store : {e}")),
                                );
                            }
                        }
                        // Scoped recovery (M1 architect): only if the
                        // session is NOT already in THIS process's memory —
                        // hot recovery applies only to real
                        // cross-process rehydration (the server is
                        // long-lived, a third-party process may have
                        // crashed since startup). If the session is known
                        // here, its turn (if any) is ALIVE in this process:
                        // closing it in the store (turns `cancelled`, tools
                        // `failed`) would deprive the running turn of its
                        // trace and break its `end_turn`.
                        if !known {
                            let report = match state
                                .store
                                .recover_session(&session_id, &state.owner, now_ms())
                                .await
                            {
                                Ok(r) => r,
                                Err(e) => {
                                    return responder.respond_with_error(
                                        Error::internal_error().data(format!("store : {e}")),
                                    );
                                }
                            };
                            if report.turns_closed > 0 || report.tool_calls_failed > 0 {
                                tracing::warn!(
                                    session = %session_id,
                                    "reprise à chaud : {report:?}"
                                );
                            }
                        }
                        // Rehydration: the store is authoritative for the
                        // session's cwd (a different cwd provided is only a
                        // warning, not a protocol error).
                        let cwd =
                            state.store.session_cwd(&session_id).await.map_err(|e| {
                                Error::internal_error().data(format!("store : {e}"))
                            })?;
                        if req.cwd.to_string_lossy() != cwd {
                            tracing::warn!(
                                session = %session_id,
                                fourni = %req.cwd.display(),
                                stocké = %cwd,
                                "session/load : le cwd fourni diffère du cwd stocké \
                                 (le store fait foi)"
                            );
                        }
                        sessions_lock(&state.sessions).insert(
                            session_id.clone(),
                            SessionEntry {
                                cwd: PathBuf::from(cwd),
                                cancel: Arc::new(Mutex::new(None)),
                                last_activity: Instant::now(),
                            },
                        );
                        let tool_calls = state
                            .store
                            .load_tool_calls(&session_id)
                            .await
                            .map_err(|e| Error::internal_error().data(format!("store : {e}")))?;
                        let statuses: HashMap<&str, (&str, Option<&str>)> = tool_calls
                            .iter()
                            .map(|t| (t.id.as_str(), (t.status.as_str(), t.result.as_deref())))
                            .collect();
                        // Replay in `seq` order: a message can produce several
                        // updates (text + tool-calls).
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
                    async move |req: CloseSessionRequest,
                                responder: agent_client_protocol::Responder<
                        CloseSessionResponse,
                        agent_client_protocol::V1,
                    >,
                                _cx: agent_client_protocol::v1::ConnectionTo<
                        agent_client_protocol::Client,
                    >| {
                        // C12 — close semantics: cancel the ongoing work
                        // then free resources (the SDK's "MUST cancel any
                        // ongoing work then free resources"), respond
                        // OK. Idempotent: a session unknown to the process
                        // has nothing to cancel or release — the release is
                        // owner-scoped (it NEVER touches another process's
                        // lease), responding OK is side-effect free.
                        let session_id = req.session_id.to_string();
                        // C38-acp: the guard is released before the awaits
                        // (the entry is cloned out of the lock).
                        let entry = sessions_lock(&state.sessions).get(&session_id).cloned();
                        if let Some(entry) = entry {
                            // 1. Cancellation of the active turn: take() the slot
                            // (a later cancel/close becomes a no-op),
                            // then cancel the token.
                            let token = cancel_lock(&entry.cancel).take();
                            if let Some(token) = token {
                                token.cancel();
                                // 2. Short and BOUNDED grace: the cancelled turn
                                // finalizes its statuses in the store (the engine
                                // writes the tool_calls and `end_turn` during
                                // shutdown) — we avoid removing the lease
                                // from under it. A turn that does not die
                                // within this delay does not prevent the close:
                                // the in-flight finalization stays owner-scoped
                                // and has no effect for the client. No lock
                                // is held across these `await`s.
                                let deadline = tokio::time::Instant::now() + CLOSE_TURN_GRACE;
                                while tokio::time::Instant::now() < deadline {
                                    match state.store.in_progress_turns(&session_id).await {
                                        Ok(turns) if turns.is_empty() => break,
                                        _ => tokio::time::sleep(Duration::from_millis(10)).await,
                                    }
                                }
                            }
                        }
                        // 3. Lease release (owner-scoped) + removal from
                        // process memory. The cancelled turn's eventual
                        // finalization continues in the background without this
                        // entry (it depends only on its Arc clones).
                        let _ = state.store.release_lease(&session_id, &state.owner).await;
                        sessions_lock(&state.sessions).remove(&session_id);
                        responder.respond(CloseSessionResponse::new())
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
                        // User message: concatenation of the text blocks. The
                        // engine persists it after `begin_turn` (single writer,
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

                        // C10 + ACP-1: ATOMIC setting of the token under the
                        // `sessions` lock (locking order `sessions → cancel`,
                        // identical to the sweep) — if a turn is already running
                        // (slot occupied), explicit refusal `-32906` WITHOUT
                        // overwriting the running turn's token (the old code
                        // overwrote the slot: two concurrent turns, ambiguous
                        // `session/cancel`, interleaved responses); and the sweep
                        // can no longer purge the session between reading the
                        // entry and setting the slot (race window closed —
                        // the old sequence cloned the entry under `sessions`
                        // then set the slot under the `cancel` lock alone).
                        // The activity is marked under the same lock (the sweep
                        // will not purge a session that just accepted a
                        // prompt; it is protected anyway: slot
                        // occupied).
                        let (cwd, cancel_slot) =
                            match pose_cancel_slot(&state.sessions, &session_id, &cancel) {
                                PoseSlot::Posed(cwd, cancel_slot) => (cwd, cancel_slot),
                                PoseSlot::Unknown => {
                                    return responder
                                        .respond_with_error(state.unknown_session(&session_id));
                                }
                                PoseSlot::Busy => {
                                    return responder.respond_with_error(
                                        Error::new(
                                            ErrorCode::new(codes::SESSION_BUSY),
                                            "un tour est déjà en cours sur cette session",
                                        )
                                        .data(json!({ "sessionId": session_id })),
                                    );
                                }
                            };
                        let cfg = TurnConfig {
                            session_id: session_id.clone(),
                            turn_id: turn_id.clone(),
                            system_prompt: SYSTEM_PROMPT.to_owned(),
                            model: state.model.clone(),
                            cwd,
                            budgets: Budgets::default(),
                            user_message: Some(user_message),
                            compact_pct: DEFAULT_PCT,
                            completion: None,
                            lease_owner: Some(state.owner.clone()),
                        };

                        // A single event channel: the pump reads, the turn writes.
                        let (tx, rx) = mpsc::unbounded_channel::<EngineEvent>();
                        // The pump signals its drainage: the prompt response is
                        // emitted only after the last `session/update` (NX-010/014).
                        let (flush_tx, flush_rx) = tokio::sync::oneshot::channel::<()>();

                        // Event pump: EngineEvent → session/update.
                        if let Err(e) = cx.spawn({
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
                        }) {
                            // ACP-2: the slot is already set — if the spawn
                            // fails, no task will be able to finish it;
                            // without cleanup the session would stay
                            // `-32906` forever (ghost slot, no
                            // prompt possible anymore). Conditional cleanup
                            // (never another turn's slot), then
                            // propagation of the initial error without
                            // masking it. `rx` is dropped on exit: no
                            // channel leaks.
                            clear_cancel_slot_if_owned(&cancel_slot, &cancel);
                            return Err(e);
                        }

                        // The turn: the responder is committed here, a response
                        // (success or error) is always emitted.
                        if let Err(e) = cx.spawn({
                            let state = state.clone();
                            let conn = cx.clone();
                            let cancel_slot = cancel_slot.clone();
                            // Clone for the task: same inner `Arc` as the
                            // set token (the `PartialEq` = `Arc::ptr_eq` of
                            // the conditional clear stays valid), while the
                            // original stays available in the handler
                            // for the ACP-2 cleanup after a spawn
                            // failure.
                            let cancel = cancel.clone();
                            async move {
                                // NX-016: tools are optionally delegated to the
                                // client (capabilities declared at `initialize`).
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
                                    // C35: the turn's FUTURE is wrapped in
                                    // `catch_unwind` — a panic from the
                                    // engine/provider does not kill the task:
                                    // the client ALWAYS receives an explicit
                                    // response (never a success, never the
                                    // payload). The select with the responder
                                    // cancellation is NOT wrapped.
                                    // Unwind profile verified (no
                                    // `panic = "abort"` in the workspace):
                                    // the guarantee would disappear if
                                    // `panic = "abort"` were introduced.
                                    // `AssertUnwindSafe`: promise — no
                                    // in-memory state of the turn is reused
                                    // after the panic; we only respond to the
                                    // client and close the turn in the store.
                                    // NOTE scope: the headless CLI `run`
                                    // has no response contract — a panic
                                    // there remains a clean crash, acceptable.
                                    let outcome: Result<PromptResponse, Error> =
                                        match AssertUnwindSafe(engine.run_turn(&cfg, &cancel, tx))
                                            .catch_unwind()
                                            .await
                                        {
                                            Ok(Ok(r)) => prompt_response_for(r),
                                            // NX-FU-01: ownership of the
                                            // session was lost (taken over by
                                            // another process) → `-32905`,
                                            // not an internal error.
                                            Ok(Err(EngineError::LeaseLost)) => Err(Error::new(
                                                ErrorCode::new(codes::SESSION_HELD),
                                                "session perdue : détenu par un autre processus",
                                            )
                                            .data(json!({ "sessionId": session_id.clone() }))),
                                            Ok(Err(e)) => {
                                                tracing::warn!(
                                                    session = %session_id,
                                                    "tour en erreur : {e}"
                                                );
                                                Err(Error::internal_error()
                                                    .data("erreur interne du moteur"))
                                            }
                                            Err(payload) => {
                                                // Payload logged in
                                                // Debug only: it NEVER
                                                // crosses the wire to the
                                                // client (rule 6 — no
                                                // secrets in what is
                                                // returned to the model/client).
                                                tracing::error!(
                                                    session = %session_id,
                                                    turn = %turn_id,
                                                    "panic pendant le tour : {payload:?}"
                                                );
                                                // Best-effort: close the turn
                                                // in the store (`error`) —
                                                // `TurnAlreadyClosed` tolerated
                                                // (the engine may have closed
                                                // it before the panic).
                                                if let Err(e) =
                                                    state.store.end_turn(&turn_id, "error").await
                                                    && !matches!(
                                                        e,
                                                        StoreError::TurnAlreadyClosed(_)
                                                    )
                                                {
                                                    tracing::warn!(
                                                        turn = %turn_id,
                                                        "panic : end_turn en store a échoué : {e}"
                                                    );
                                                }
                                                // ACP-3: history repair
                                                // (C2) after the
                                                // panic — an assistant carrying
                                                // tool calls without responses
                                                // (panic between persisting
                                                // the assistant and appending
                                                // the responses, mutating tool
                                                // path) would leave
                                                // the history rejected by a
                                                // strict provider. Same
                                                // repair as the recovery
                                                // after crash
                                                // (`Store::repair_history` —
                                                // strict reuse:
                                                // completed results
                                                // preserved, only the
                                                // missing responses are
                                                // synthesized, redaction and
                                                // idempotency), best-effort:
                                                // a failure is logged without
                                                // masking the initial panic nor
                                                // the ACP error response.
                                                match state.store.repair_history(&session_id).await
                                                {
                                                    Ok(0) => {}
                                                    Ok(repaired) => tracing::info!(
                                                        session = %session_id,
                                                        repaired,
                                                        "panic : réponses tool \
                                                         manquantes insérées"
                                                    ),
                                                    Err(e) => tracing::warn!(
                                                        session = %session_id,
                                                        "panic : réparation de \
                                                         l'historique a échoué : {e}"
                                                    ),
                                                }
                                                Err(Error::internal_error().data(json!({
                                                    "reason": "panic",
                                                    "turnId": turn_id,
                                                })))
                                            }
                                        };
                                    // C10: turn end — the conditional clear
                                    // (ACP-2, single invariant
                                    // `clear_cancel_slot_if_owned`) returns only
                                    // ITS token (`PartialEq` on
                                    // `CancellationToken` = `Arc::ptr_eq`),
                                    // never that of a newer turn.
                                    // Documented residual window: between a
                                    // `session/cancel` `slot.take()` (or a
                                    // close) and the actual end of the turn, a
                                    // new prompt may re-pose a token while the
                                    // previous turn is still finalizing; the
                                    // conditional clear narrows this window
                                    // (the old code cleared unconditionally) —
                                    // acceptable.
                                    clear_cancel_slot_if_owned(&cancel_slot, &cancel);
                                    outcome
                                };
                                tokio::pin!(turn);
                                let cancellation = responder.cancellation();
                                // JSON-RPC cancellation (`$/cancel_request`)
                                // cancels the turn as well (PTY killed, tools
                                // stopped, final statuses written); the response
                                // is then `-32800` (SDK contract), not a stop
                                // reason.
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
                        }) {
                            // ACP-2: same cleanup as the pump — the slot is
                            // released only if it still holds THIS turn's
                            // token, then the initial error is propagated
                            // without masking it. The already-spawned pump
                            // ends by itself: `tx` is dropped when leaving the
                            // handler, `rx.recv()` returns `None`.
                            clear_cancel_slot_if_owned(&cancel_slot, &cancel);
                            return Err(e);
                        }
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
                        // C12: activity marked (a session being cancelled was
                        // just used).
                        state.touch_session(&session_id);
                        // C38-acp: guards recovered if poisoned — cancellation
                        // is no longer silently ignored. A missing entry
                        // remains a legitimate no-op (turn already finished,
                        // unknown or already-closed session).
                        //
                        // ACP-1: the `sessions → cancel` nesting below is
                        // LOAD-BEARING — the `sessions_lock` guard is a
                        // temporary of the let-chain scrutinee, it lives until
                        // the end of the statement (hence through the
                        // `cancel_lock(...).take()`). This nesting serializes
                        // the token take against `pose_cancel_slot`: without
                        // it (e.g. guard bound to a variable then dropped
                        // before the take), a take could grab the token of a
                        // NEWER turn than the one intended. Do not split this
                        // expression into two statements.
                        if let Some(entry) =
                            sessions_lock(&state.sessions).get(&session_id).cloned()
                            && let Some(token) = cancel_lock(&entry.cancel).take()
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

/// Maps the engine stop reason to a `session/prompt` response (NX-FU-01).
///
/// `Verified` is a **success** → `end_turn` (no more `-32603`). This is the
/// defensive path: `completion` is `Some` nowhere in production (core tests
/// only) — no route (ACP, CLI, TUI) configures a verifier today.
fn prompt_response_for(reason: CoreStop) -> Result<PromptResponse, Error> {
    match reason {
        CoreStop::EndTurn | CoreStop::Verified => Ok(PromptResponse::new(StopReason::EndTurn)),
        CoreStop::Cancelled => Ok(PromptResponse::new(StopReason::Cancelled)),
        CoreStop::Budget => Err(Error::new(
            ErrorCode::new(codes::BUDGET_EXHAUSTED),
            "budget épuisé (tours, tokens ou durée)",
        )),
        CoreStop::Error => Err(Error::internal_error().data("erreur interne du moteur")),
    }
}

/// Replay of a stored message (NX-012): a message can produce several
/// updates (agent text + one ToolCall/ToolCallUpdate pair per tool call).
fn replay_updates(
    m: &StoredMessage,
    statuses: &HashMap<&str, (&str, Option<&str>)>,
) -> Vec<SessionUpdate> {
    match m.role.as_str() {
        "user" => vec![SessionUpdate::UserMessageChunk(ContentChunk::new(
            ContentBlock::Text(TextContent::new(m.content.clone())),
        ))],
        "assistant" => {
            // Simple text fallback (like `history_to_chat`): non-encoded
            // content is replayed as-is.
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
        // Tool results are folded into the ToolCallUpdates of the assistant
        // message carrying the calls (above).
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
        // Warn threshold crossed: client notification via usage (data, not
        // command). The dedicated `CompactionUpdate` requires the client's
        // `session.compaction` capability (out of scope for M3).
        EngineEvent::ContextWarning { estimated, .. } => Some(SessionUpdate::UsageUpdate(
            UsageUpdate::new(*estimated, window),
        )),
        // Compaction applied: persisted and traced; the dedicated ACP update
        // is gated on the client capability (not emitted for now).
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

/// Gate voting path over the ACP wire (`session/request_permission`).
struct AcpAsk {
    conn: agent_client_protocol::v1::ConnectionTo<agent_client_protocol::Client>,
    session_id: String,
    /// NX-015: on expiry, `deny` (the request is resolved; a late vote is
    /// ignored client-side — already resolved).
    timeout: Duration,
}

impl PermissionAsk for AcpAsk {
    fn ask<'s>(
        &'s self,
        call: &'s ToolCall,
        scope: &'s str,
        target: &'s str,
    ) -> Pin<Box<dyn Future<Output = PermissionDecision> + Send + 's>> {
        let conn = self.conn.clone();
        let session_id = self.session_id.clone();
        let timeout = self.timeout;
        // P0-E / C7-ACP: the vote advertises the exact scope of the rule
        // that would be persisted (prefix = production target). No
        // "always" option for a compound shell command (`&&`, `||`, `|`,
        // `;`, `&`, backtick, `$(`, redirections, newline), for an **empty**
        // target (M3: an empty target would yield a `{}` rule
        // = the whole scope in auto-allow), nor for a target **containing a
        // secret** (rule 6: never persist an auto-allow rule built on a
        // string carrying a secret) — force Ask or
        // AllowOnce; if a non-conformant client answered `allow_always`
        // anyway, the engine guard in nexum-core downgrades to
        // AllowOnce for compound/empty target (defense in depth,
        // checked — not duplicated here).
        let compound = scope == "shell" && is_compound_shell(target);
        let mut options = vec![PermissionOption::new(
            "allow_once",
            "Autoriser une fois",
            PermissionOptionKind::AllowOnce,
        )];
        if !compound && !target.is_empty() && !contains_secret(target) {
            options.push(PermissionOption::new(
                "allow_always",
                format!("Autoriser systématiquement — portée : préfixe « {target} »"),
                PermissionOptionKind::AllowAlways,
            ));
        }
        options.push(PermissionOption::new(
            "reject_once",
            "Refuser",
            PermissionOptionKind::RejectOnce,
        ));
        let tool_call = ToolCallUpdate::new(
            ToolCallId::new(call.id.clone()),
            ToolCallUpdateFields::new()
                .title(call.title.clone())
                .status(ToolCallStatus::InProgress)
                .raw_input(call.arguments.clone()),
        );
        let request = RequestPermissionRequest::new(SessionId::new(session_id), tool_call, options);
        Box::pin(async move {
            let pending = conn.send_request(request).block_task();
            let resp = match tokio::select! {
                r = pending => r,
                _ = tokio::time::sleep(timeout) => {
                    // NX-015: timeout → deny; the "notice" is the explicit
                    // content of the denied tool, emitted by the engine.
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

/// Interprets an elicitation response (NX-044): the value chosen for the
/// property, or the **explicit default** on decline/cancel/other or absent
/// content. Pure function (testable without a transport).
fn interpret_elicitation(resp: &CreateElicitationResponse, default: &str) -> String {
    let ElicitationAction::Accept(ElicitationAcceptAction { content, .. }) = &resp.action else {
        // Decline / Cancel / Other → explicit default.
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

/// Elicitation path over the ACP wire (`elicitation/create`, NX-044).
///
/// A question with options is rendered to the client (single-choice form)
/// and answered; a missing response (decline, cancel, timeout, error)
/// returns the explicit default.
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
                    // NX-044: timeout → explicit default.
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

    /// An accepted response with the chosen value → that value.
    #[test]
    fn accept_returns_chosen_value() {
        let resp = resp_accept(ElicitationContentValue::String("option-b".to_owned()));
        assert_eq!(interpret_elicitation(&resp, "défaut"), "option-b");
    }

    /// Decline / cancel → explicit default.
    #[test]
    fn decline_and_cancel_return_default() {
        let decline = CreateElicitationResponse::new(ElicitationAction::Decline);
        let cancel = CreateElicitationResponse::new(ElicitationAction::Cancel);
        assert_eq!(interpret_elicitation(&decline, "défaut"), "défaut");
        assert_eq!(interpret_elicitation(&cancel, "défaut"), "défaut");
    }

    /// Acceptance without content (or content lacking the property) → default.
    #[test]
    fn accept_without_content_returns_default() {
        let empty = CreateElicitationResponse::new(ElicitationAction::Accept(
            ElicitationAcceptAction::new(),
        ));
        assert_eq!(interpret_elicitation(&empty, "défaut"), "défaut");
    }
}

#[cfg(test)]
mod prompt_tests {
    use super::*;

    /// NX-FU-01: the five engine reasons → prompt response; `Verified` is a
    /// success (`end_turn`, no more `-32603`), `Budget` → `-32901`,
    /// `Error` → `-32603`.
    #[test]
    fn prompt_response_for_maps_all_engine_reasons() {
        assert_eq!(
            prompt_response_for(CoreStop::EndTurn).unwrap().stop_reason,
            StopReason::EndTurn
        );
        assert_eq!(
            prompt_response_for(CoreStop::Verified).unwrap().stop_reason,
            StopReason::EndTurn
        );
        assert_eq!(
            prompt_response_for(CoreStop::Cancelled)
                .unwrap()
                .stop_reason,
            StopReason::Cancelled
        );
        let budget = prompt_response_for(CoreStop::Budget).unwrap_err();
        assert_eq!(budget.code, ErrorCode::new(codes::BUDGET_EXHAUSTED));
        let internal = prompt_response_for(CoreStop::Error).unwrap_err();
        assert_eq!(internal.code, ErrorCode::INTERNAL_ERROR);
    }
}

#[cfg(test)]
mod sweep_tests {
    use super::*;

    /// Test entry: `idle_ms` of inactivity, active turn or not.
    fn entry(idle_ms: u64, tour_actif: bool) -> SessionEntry {
        SessionEntry {
            cwd: PathBuf::from("."),
            cancel: Arc::new(Mutex::new(tour_actif.then(CancellationToken::new))),
            last_activity: Instant::now() - Duration::from_millis(idle_ms),
        }
    }

    /// C12: a session with an active turn is NEVER purged, even when very
    /// inactive (the turn protects the session).
    #[test]
    fn active_turn_is_never_purged() {
        let e = entry(60_000 * 60 * 24, true); // 24 h > threshold
        assert!(!should_purge(&e, Instant::now(), SESSION_IDLE_TIMEOUT));
    }

    /// C12: session without a turn, idle beyond the threshold → purged.
    #[test]
    fn idle_inactive_session_is_purged() {
        let e = entry(60_000 * 6, false); // 6 min > threshold (5 min)
        assert!(should_purge(&e, Instant::now(), SESSION_IDLE_TIMEOUT));
    }

    /// C12: session without a turn but recently active → kept.
    #[test]
    fn fresh_inactive_session_is_kept() {
        let e = entry(1_000, false);
        assert!(!should_purge(&e, Instant::now(), SESSION_IDLE_TIMEOUT));
    }

    /// C12: the comparison is strict (`>`), a session idle just one margin
    /// under the threshold is kept.
    #[test]
    fn just_under_threshold_is_kept() {
        let e = entry(300_000 - 1_000, false); // 1 s under the threshold
        assert!(!should_purge(&e, Instant::now(), SESSION_IDLE_TIMEOUT));
    }
}

#[cfg(test)]
mod lifecycle_tests {
    //! ACP-1: cancel-slot lifecycle — atomic pose under the `sessions`
    //! lock, sweep, prompt/sweep race, concurrency.
    //! Deterministic synchronization: barriers and channels, never
    //! calibrated sleeps.

    use super::*;
    use std::sync::Barrier;

    /// Test entry: `idle` of inactivity, active turn or not.
    fn entry(idle: Duration, tour_actif: bool) -> SessionEntry {
        SessionEntry {
            cwd: PathBuf::from("."),
            cancel: Arc::new(Mutex::new(tour_actif.then(CancellationToken::new))),
            last_activity: Instant::now() - idle,
        }
    }

    fn seed(sessions: &Mutex<HashMap<String, SessionEntry>>, id: &str, e: SessionEntry) {
        sessions_lock(sessions).insert(id.to_owned(), e);
    }

    /// ACP-1: pose then sweep — the session with an occupied slot is NEVER
    /// purged (active session protected), and the posed cwd/slot are those
    /// of the map entry.
    #[test]
    fn pose_then_sweep_keeps_active_session() {
        let sessions = Mutex::new(HashMap::new());
        seed(
            &sessions,
            "s1",
            entry(SESSION_IDLE_TIMEOUT + Duration::from_secs(3600), false),
        );
        let token = CancellationToken::new();
        let PoseSlot::Posed(cwd, slot) = pose_cancel_slot(&sessions, "s1", &token) else {
            panic!("la pose doit réussir sur une session connue et libre");
        };
        assert_eq!(cwd, PathBuf::from("."));
        // The posed slot is indeed that of the shared entry.
        assert_eq!(cancel_lock(&slot).as_ref(), Some(&token));
        // The sweep does not purge a session that just accepted a prompt.
        let purged = sweep_inactive(&sessions, Instant::now(), SESSION_IDLE_TIMEOUT);
        assert!(purged.is_empty(), "session active purgée : {purged:?}");
        assert!(sessions_lock(&sessions).contains_key("s1"));
    }

    /// ACP-1: sweep then pose — an idle session without a turn is purged,
    /// and a later prompt sees it as "unknown" (no more ghost slot posed on
    /// an orphaned entry removed from the map).
    #[test]
    fn sweep_purges_idle_session_then_pose_reports_unknown() {
        let sessions = Mutex::new(HashMap::new());
        seed(
            &sessions,
            "s1",
            entry(SESSION_IDLE_TIMEOUT + Duration::from_secs(3600), false),
        );
        let purged = sweep_inactive(&sessions, Instant::now(), SESSION_IDLE_TIMEOUT);
        assert_eq!(purged, vec!["s1".to_owned()]);
        let token = CancellationToken::new();
        assert!(matches!(
            pose_cancel_slot(&sessions, "s1", &token),
            PoseSlot::Unknown
        ));
    }

    /// ACP-1: idle session but with a turn in flight — never purged
    /// (the sweep consults the slot under the `sessions` lock).
    #[test]
    fn sweep_spares_session_with_active_turn() {
        let sessions = Mutex::new(HashMap::new());
        seed(
            &sessions,
            "s1",
            entry(SESSION_IDLE_TIMEOUT + Duration::from_secs(3600), true),
        );
        let purged = sweep_inactive(&sessions, Instant::now(), SESSION_IDLE_TIMEOUT);
        assert!(purged.is_empty(), "tour en cours purgé : {purged:?}");
    }

    /// ACP-1: two concurrent poses on the same session — exactly ONE
    /// accepted (the other gets `Busy`, the first turn's slot is never
    /// overwritten).
    #[test]
    fn concurrent_pose_only_one_wins() {
        let sessions = Arc::new(Mutex::new(HashMap::new()));
        seed(&sessions, "s1", entry(Duration::ZERO, false));
        let barrier = Arc::new(Barrier::new(2));
        let (tx, rx) = std::sync::mpsc::channel();
        for token in [CancellationToken::new(), CancellationToken::new()] {
            let sessions = Arc::clone(&sessions);
            let barrier = Arc::clone(&barrier);
            let tx = tx.clone();
            std::thread::spawn(move || {
                barrier.wait();
                tx.send(pose_cancel_slot(&sessions, "s1", &token)).unwrap();
            });
        }
        drop(tx);
        let mut posed = 0;
        let mut busy = 0;
        for _ in 0..2 {
            let remaining = Duration::from_secs(10);
            match rx
                .recv_timeout(remaining)
                .expect("worker bloqué (deadlock ?)")
            {
                PoseSlot::Posed(..) => posed += 1,
                PoseSlot::Busy => busy += 1,
                PoseSlot::Unknown => panic!("session connue : Unknown impossible"),
            }
        }
        assert_eq!((posed, busy), (1, 1), "un seul prompt accepté");
    }

    /// ACP-1: repeated pose/sweep race with synchronized start
    /// (barrier) — the invariant: an accepted pose implies a NON-purged
    /// session in the same round; a purge implies an "unknown" pose.
    /// No round should show both.
    #[test]
    fn concurrent_pose_and_sweep_never_orphan_a_posed_session() {
        let sessions = Arc::new(Mutex::new(HashMap::new()));
        for round in 0..200 {
            seed(
                &sessions,
                "s1",
                entry(SESSION_IDLE_TIMEOUT + Duration::from_secs(3600), false),
            );
            let barrier = Arc::new(Barrier::new(2));
            let posed_thread = {
                let sessions = Arc::clone(&sessions);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    let token = CancellationToken::new();
                    pose_cancel_slot(&sessions, "s1", &token)
                })
            };
            let sweep_thread = {
                let sessions = Arc::clone(&sessions);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    sweep_inactive(&sessions, Instant::now(), SESSION_IDLE_TIMEOUT)
                })
            };
            let posed = posed_thread.join().expect("thread pose paniqué");
            let purged = sweep_thread.join().expect("thread sweep paniqué");
            match posed {
                PoseSlot::Posed(..) => assert!(
                    !purged.contains(&"s1".to_owned()),
                    "round {round} : session posée ET purgée — course réouverte"
                ),
                PoseSlot::Unknown => assert!(
                    purged.contains(&"s1".to_owned()),
                    "round {round} : purge attendue"
                ),
                PoseSlot::Busy => panic!("round {round} : slot vide au départ"),
            }
        }
    }

    /// ACP-1: no deadlock under repeated concurrency — four workers chain
    /// re-seed → pose → sweep → conditional clear over eight sessions;
    /// join bounded by a channel + deadline (no sleep in the workers).
    /// Entries are seeded with FRESH activity (not purgeable: idle 0 <
    /// threshold) — the sweep still contends on the lock but does not purge,
    /// otherwise a purge in the seed → pose window would make the final
    /// assertion flaky (legitimate ACP-1 behavior, covered by the dedicated
    /// race test).
    #[test]
    fn no_deadlock_under_repeated_concurrency() {
        let sessions = Arc::new(Mutex::new(HashMap::new()));
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        for w in 0..4 {
            let sessions = Arc::clone(&sessions);
            let tx = tx.clone();
            std::thread::spawn(move || {
                for i in 0..200 {
                    let id = format!("s{}", (i + w) % 8);
                    // Re-seed: replaces the entry (new slot Arc) — a worker
                    // holding the old slot Arc then works on an orphan, a
                    // real case covered by the conditional clear.
                    seed(&sessions, &id, entry(Duration::ZERO, false));
                    let token = CancellationToken::new();
                    if let PoseSlot::Posed(_, slot) = pose_cancel_slot(&sessions, &id, &token) {
                        sweep_inactive(&sessions, Instant::now(), SESSION_IDLE_TIMEOUT);
                        clear_cancel_slot_if_owned(&slot, &token);
                    }
                }
                tx.send(()).unwrap();
            });
        }
        drop(tx);
        let deadline = Instant::now() + Duration::from_secs(30);
        for _ in 0..4 {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                rx.recv_timeout(remaining).is_ok(),
                "deadlock suspecté : worker non terminé dans le délai"
            );
        }
        // The map remains usable after the stress (no purge: fresh-activity
        // entries).
        assert_eq!(sessions_lock(&sessions).len(), 8);
    }
}

#[cfg(test)]
mod slot_cleanup_tests {
    //! ACP-2: conditional slot cleanup after `cx.spawn` failure —
    //! invariant: clear ONLY if the current slot is still THIS turn's
    //! token.

    use super::*;

    /// ACP-2: simulated spawn failure — the slot holds the failed turn's
    /// token → cleaned; and a new pose then succeeds (new prompt possible
    /// after the failure, no more ghost `-32906`).
    #[test]
    fn failed_spawn_cleans_owned_slot_and_allows_new_prompt() {
        let sessions = Mutex::new(HashMap::new());
        let cancel_slot = Arc::new(Mutex::new(None::<CancellationToken>));
        sessions_lock(&sessions).insert(
            "s1".to_owned(),
            SessionEntry {
                cwd: PathBuf::from("."),
                cancel: Arc::clone(&cancel_slot),
                last_activity: Instant::now(),
            },
        );
        let failed = CancellationToken::new();
        // State at spawn failure: slot posed (the failure happens AFTER the
        // pose), task never started.
        *cancel_lock(&cancel_slot) = Some(failed.clone());
        clear_cancel_slot_if_owned(&cancel_slot, &failed);
        assert!(
            cancel_lock(&cancel_slot).is_none(),
            "slot fantôme non nettoyé après échec de spawn"
        );
        // A new prompt re-poses its token without getting `-32906`.
        let next = CancellationToken::new();
        assert!(matches!(
            pose_cancel_slot(&sessions, "s1", &next),
            PoseSlot::Posed(..)
        ));
    }

    /// ACP-2: the slot was replaced in the meantime (a newer turn's token)
    /// → preserved, never removed.
    #[test]
    fn failed_spawn_preserves_replaced_slot() {
        let failed = CancellationToken::new();
        let newer = CancellationToken::new();
        let cancel_slot = Arc::new(Mutex::new(Some(newer.clone())));
        clear_cancel_slot_if_owned(&cancel_slot, &failed);
        assert_eq!(
            cancel_lock(&cancel_slot).as_ref(),
            Some(&newer),
            "le slot d'un autre tour ne doit jamais être supprimé"
        );
    }

    /// ACP-2: slot already empty (taken by a `session/cancel` in the
    /// meantime) → no-op, no panic.
    #[test]
    fn failed_spawn_is_noop_on_empty_slot() {
        let failed = CancellationToken::new();
        let cancel_slot = Arc::new(Mutex::new(None::<CancellationToken>));
        clear_cancel_slot_if_owned(&cancel_slot, &failed);
        assert!(cancel_lock(&cancel_slot).is_none());
    }

    /// ACP-2: a clone of the posed token stays ptr-equal to the original
    /// (`Clone` shares the inner `Arc`, `PartialEq` = `Arc::ptr_eq`) — the
    /// task's conditional clear (which receives a clone) identifies its own
    /// slot, and a token from another turn never matches.
    #[test]
    fn token_clone_matches_original_but_not_foreign_tokens() {
        let original = CancellationToken::new();
        let clone = original.clone();
        assert_eq!(original, clone, "clone doit matcher l'original");
        let autre = CancellationToken::new();
        assert_ne!(original, autre, "un autre token ne doit pas matcher");
        assert_ne!(clone, autre);
    }
}

#[cfg(test)]
mod poison_tests {
    use super::*;

    /// Panics in a thread while holding the lock (poisons the mutex), waits
    /// for the thread to end.
    fn poison_with<T: Send + 'static>(mutex: &Arc<Mutex<T>>) {
        let owned = Arc::clone(mutex);
        let handle = std::thread::spawn(move || {
            let _guard = owned.lock().unwrap();
            panic!("panic en détenant le verrou (empoisonnement simulé)");
        });
        assert!(handle.join().is_err(), "le thread doit avoir paniqué");
    }

    /// C38-acp: after poisoning, the guard is recovered — the map remains
    /// usable (insert + read), no more silent fail-closed.
    #[test]
    fn sessions_lock_recovers_after_poison() {
        let sessions = Arc::new(Mutex::new(HashMap::<String, SessionEntry>::new()));
        poison_with(&sessions);
        let mut guard = sessions_lock(&sessions);
        guard.insert(
            "s1".to_owned(),
            SessionEntry {
                cwd: PathBuf::from("."),
                cancel: Arc::new(Mutex::new(None)),
                last_activity: Instant::now(),
            },
        );
        // The read feeding `known` (session/load) is correct after poison:
        // no more destructive false negative.
        assert!(guard.contains_key("s1"));
        let ids: Vec<String> = guard.keys().cloned().collect();
        assert_eq!(ids, vec!["s1".to_owned()]);
    }

    /// C38-acp: after poisoning the cancel slot, the guard is recovered —
    /// set/take of the token work (cancel no longer ignored).
    #[test]
    fn cancel_lock_recovers_after_poison() {
        let cancel = Arc::new(Mutex::new(None::<CancellationToken>));
        poison_with(&cancel);
        let token = CancellationToken::new();
        *cancel_lock(&cancel) = Some(token.clone());
        assert_eq!(cancel_lock(&cancel).take(), Some(token));
        assert!(cancel_lock(&cancel).is_none());
    }

    /// C38-acp: the sessions mutex of a real state (built via `NexumAgent`)
    /// recovers the guard — `touch_session` and the `known` read work after
    /// poison on the production structure.
    #[tokio::test]
    async fn state_sessions_lock_recovers_after_poison() {
        let dir = std::env::temp_dir().join(format!("nexum-acp-poison-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let store = Store::open(dir.join("poison.sqlite"))
            .await
            .unwrap_or_else(|e| panic!("store de test : {e}"));
        let agent = NexumAgent::new(store, Arc::new(MockProviderStub), "mock");
        poison_with(&agent.state.sessions);
        // Insertion equivalent to `session/new` then `known` read
        // equivalent to `session/load` — both pass after poison.
        sessions_lock(&agent.state.sessions).insert(
            "s-poison".to_owned(),
            SessionEntry {
                cwd: dir.clone(),
                cancel: Arc::new(Mutex::new(None)),
                last_activity: Instant::now(),
            },
        );
        assert!(sessions_lock(&agent.state.sessions).contains_key("s-poison"));
        agent.state.touch_session("s-poison");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Minimal provider stub (no completion called in this test).
    struct MockProviderStub;
    impl ModelProvider for MockProviderStub {
        fn model_info(&self) -> nexum_model::ModelInfo {
            nexum_model::ModelInfo::assumed("stub")
        }
        fn complete<'a>(
            &'a self,
            _request: nexum_model::ModelRequest<'a>,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<nexum_model::ModelStream, nexum_model::ModelError>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async { Err(nexum_model::ModelError::Decode("stub".to_owned())) })
        }
    }
}
