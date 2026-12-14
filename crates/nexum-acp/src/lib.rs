//! Serveur ACP v1 de Nexum (backlog NX-011→014, NX-019).
//!
//! Sur la crate officielle `agent-client-protocol` : `initialize`,
//! `session/new`, `session/load` (rejeu en ordre `seq`), `session/prompt`
//! (un tour, streaming, usage), `session/cancel` (pas une erreur),
//! `session/request_permission` (voie de vote du gate NX-032).
//!
//! Codes d'erreur Nexum (§7.5) : `-32002` session inconnue,
//! `-32901` budget épuisé, `-32905` session détenue par un autre processus
//! (lease valide, NX-FU-01), `-32906` session occupée (tour déjà en cours,
//! C10). `-32800` est produit par le SDK quand une requête est annulée au
//! niveau JSON-RPC.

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
    Budgets, Elicit, EngineError, EngineEvent, FsTool, LEASE_HEARTBEAT_MS, LeaseAcquisition,
    ModelProvider, OrphanRecovery, PermissionAsk, PermissionDecision, PermissionGate, Registry,
    ShellTool, SqlTool, StopReason as CoreStop, Store, StoredMessage, ToolCall, ToolKind,
    ToolStatus, TurnConfig, TurnEngine, is_compound_shell, lease_heartbeat, lease_ttl_ms, now_ms,
    process_owner,
};
use nexum_store::{Error as StoreError, contains_secret};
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
    /// Session détenue par un autre processus actif (lease valide) — le
    /// client peut réessayer après expiration du TTL (NX-FU-01).
    pub const SESSION_HELD: i32 = -32905;
    /// Session occupée : un tour est déjà en cours (C10) — le client peut
    /// l'annuler (`session/cancel`) ou attendre la fin du tour.
    pub const SESSION_BUSY: i32 = -32906;
}

/// Fenêtre de grâce d'un `session/close` (C12) : après annulation du tour
/// actif, on attend (borné) que le tour finalise ses statuts en store avant
/// de libérer le lease — sans jamais bloquer la fermeture au-delà de ce délai.
const CLOSE_TURN_GRACE: Duration = Duration::from_secs(2);

/// Seuil d'inactivité du sweep (C12) : **généreux volontairement** (5 min).
/// Une purge n'est pas destructive : les données persistent en store (un
/// `session/load` réhydraté la session) et le lease est TTL-borné (il expire
/// de lui-même si le processus meurt). Le sweep ne sert qu'à borner la
/// mémoire du processus et les renouvellements de lease des sessions
/// vraiment abandonnées — 5 min est largement au-dessus de toute latence
/// humaine entre deux prompts, tout en évitant l'accumulation indéfinie.
const SESSION_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

// --------------------------------------------------------------------------
// C38-acp : récupération de garde des mutex (poison)
//
// L'état gardé est structurellement auto-valide : la `HashMap` des sessions et
// l'`Option<CancellationToken>` d'une entrée ne peuvent pas être corrompus par
// le panic d'un détenteur du verrou. Un mutex empoisonné est donc récupéré
// (`PoisonError::into_inner`) avec un `tracing::warn!` qui garde la trace du
// bug — plutôt qu'un échec silencieux (collect du heartbeat vide, shutdown
// sans ids, cancel ignoré) ou qu'un faux négatif destructif (`known` faux
// dans `session/load` → `recover_session` sur une session vivante en
// mémoire). Les verrouillages qui répondaient « état de session corrompu »
// disparaissent : le cas n'existe plus par construction.
// --------------------------------------------------------------------------

/// Verrouille la map des sessions en récupérant la garde si empoisonnée.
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

/// Verrouille le slot d'annulation d'une session (récupération de garde).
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

/// Décision pure du sweep d'inactivité (C12, testable sans transport) : une
/// session est purgée si elle n'a **aucun tour actif** (on ne purge JAMAIS un
/// tour en cours) et si son inactivité dépasse le seuil.
fn should_purge(entry: &SessionEntry, now: Instant, threshold: Duration) -> bool {
    let sans_tour = cancel_lock(&entry.cancel).is_none();
    sans_tour && now.duration_since(entry.last_activity) > threshold
}

// --------------------------------------------------------------------------
// ACP-1/ACP-2 : cycle de vie du slot d'annulation
//
// Invariant de concurrence : TOUT chemin qui prend les deux verrous les
// prend dans l'ordre `sessions → cancel` (pose d'un prompt, sweep,
// session/cancel). Aucun chemin ne prend `cancel` puis `sessions` — pas de
// cycle, pas de deadlock. La pose du slot est ATOMIQUE sous le verrou
// `sessions` : entre la lecture de l'entrée et la pose du slot, le sweep
// ne peut ni observer un slot vide ni retirer la session (il bloque sur
// `sessions`) — l'ancienne séquence (clone de l'entrée sous `sessions`,
// puis pose sous le seul verrou `cancel`) laissait au sweep la fenêtre
// pour purger la session : tour orphelin sur une entrée retirée de la
// carte et dont le lease venait d'être libéré.
// --------------------------------------------------------------------------

/// Issue de la pose atomique du slot d'annulation ([`pose_cancel_slot`]).
enum PoseSlot {
    /// Slot posé — le tour est réservé ; renvoie le cwd de la session et le
    /// slot partagé (le nettoyage de fin de tour ou d'échec de spawn
    /// s'appuie sur ce même `Arc`, même si l'entrée est purgée entre-temps).
    Posed(PathBuf, Arc<Mutex<Option<CancellationToken>>>),
    /// Session inconnue de la carte (jamais créée, purgée ou close).
    Unknown,
    /// Tour déjà en cours (slot occupé) → `-32906` sans écraser le token.
    Busy,
}

/// Pose ATOMIQUE du slot d'annulation SOUS le verrou `sessions` (ordre de
/// verrouillage `sessions → cancel`, identique au sweep C12). L'activité de
/// la session (`last_activity`) est marquée sous le même verrou.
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

/// Sweep d'inactivité (partie décision + retrait mémoire du tick du
/// heartbeat, C12) — extraite pour être testable de façon déterministe
/// (barrières et joints, pas de sleeps arbitraires). Verrouillage
/// `sessions → cancel` via [`should_purge`]. Retourne les ids purgés ; le
/// release du lease (owner-scoped) reste dans la closure de production
/// ([`NexumAgent::run_stdio`]).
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

/// ACP-2 : nettoyage conditionnel du slot d'annulation — le slot n'est
/// rendu que s'il contient TOUJOURS le token de CE tour (`PartialEq` sur
/// `CancellationToken` = `Arc::ptr_eq`). Utilisé en fin de tour ET après
/// l'échec d'un `cx.spawn` (aucune tâche ne pourra terminer le tour : sans
/// nettoyage, la session resterait définitivement `-32906`, slot fantôme).
/// Un slot vide (pris par un `session/cancel`) ou re-rempli par un tour
/// plus récent n'est jamais touché.
fn clear_cancel_slot_if_owned(slot: &Mutex<Option<CancellationToken>>, cancel: &CancellationToken) {
    let mut guard = cancel_lock(slot);
    if guard.as_ref() == Some(cancel) {
        *guard = None;
    }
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
    /// Identité du processus (lease des sessions, NX-FU-01) : stable pour la
    /// vie du processus.
    owner: String,
    sessions: Arc<Mutex<HashMap<String, SessionEntry>>>,
    /// Capacités client déclarées à `initialize` (NX-016) — une fois fixées.
    client_caps: Arc<OnceLock<ClientCapabilities>>,
}

/// Session active (annulation du tour en cours).
#[derive(Clone)]
struct SessionEntry {
    cwd: PathBuf,
    cancel: Arc<Mutex<Option<CancellationToken>>>,
    /// Dernière activité (prompt accepté ou `session/cancel`) — sweep
    /// d'inactivité (C12), purgé par le tick du heartbeat existant.
    last_activity: Instant,
}

impl NexumState {
    fn unknown_session(&self, id: &str) -> Error {
        Error::new(ErrorCode::RESOURCE_NOT_FOUND, "session inconnue")
            .data(json!({ "sessionId": id }))
    }

    /// Marque l'activité de la session (sweep d'inactivité, C12).
    fn touch_session(&self, id: &str) {
        if let Some(entry) = sessions_lock(&self.sessions).get_mut(id) {
            entry.last_activity = Instant::now();
        }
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
                owner: process_owner(),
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
    ///
    /// Cycle de vie du lease (NX-FU-01, production seule — le harness de
    /// test passe par [`Self::serve`]) : reprise des orphelins au démarrage
    /// du processus, heartbeat de renouvellement pendant la vie du serveur,
    /// libération des leases à l'arrêt propre.
    pub async fn run_stdio(self) -> Result<()> {
        // Reprise au démarrage du processus.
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
            // C12 : le sweep d'inactivité vit dans le tick du heartbeat
            // EXISTANT (aucune nouvelle tâche périodique) : chaque tick purge
            // les sessions sans tour actif et inactives au-delà du seuil
            // (retrait mémoire par [`sweep_inactive`] — verrouillage
            // `sessions → cancel`, le même ordre que la pose d'un prompt,
            // ACP-1), puis les leases des purgées sont libérés owner-scoped.
            let purged = sweep_inactive(
                &collect_state.sessions,
                Instant::now(),
                SESSION_IDLE_TIMEOUT,
            );
            // Le guard est relâché (fin de `sweep_inactive`) avant tout
            // `await` (ici : avant les spawns).
            for id in &purged {
                tracing::info!(session = %id, "sweep : session inactive purgée");
                // Release owner-scoped (`release_lease(id, owner)` ne touche
                // JAMAIS le lease d'un autre processus) ; spawn car la closure
                // du heartbeat est synchrone (elle tourne dans le runtime).
                let store = collect_state.store.clone();
                let owner = collect_state.owner.clone();
                let id = id.clone();
                tokio::spawn(async move {
                    let _ = store.release_lease(&id, &owner).await;
                });
            }
            // Survivantes : seules elles sont renouvelées.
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
            // Horloge réelle : l'injection n'est utile qu'aux tests du store (C6).
            Arc::new(now_ms as fn() -> i64),
        )
        .await;
        let r = self.serve(Stdio::new()).await;
        hb.abort();
        // C38-acp : garde récupérée si empoisonnée — plus de liste vide qui
        // laissait des leases non libérés à l'arrêt. Le guard est relâché
        // avant les `await` (pas de lock tenu à travers un point d'attente).
        let ids: Vec<String> = sessions_lock(&state.sessions).keys().cloned().collect();
        for id in ids {
            let _ = state.store.release_lease(&id, &state.owner).await;
        }
        r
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
                                    )
                                    // C12 : `session/close` supporté — annulation
                                    // du tour actif, release du lease owner-scoped,
                                    // retrait de la mémoire du processus.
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
                        // NX-FU-01 : le serveur détient le lease de la session
                        // qu'il a créée, acquis AVANT l'insert en mémoire —
                        // sur échec d'acquisition, aucune entrée sans lease ne
                        // persiste. `HeldByOther` est théoriquement impossible
                        // (id neuf) — un conflit reste une erreur interne
                        // inattendue.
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
                        // C38-acp / ACP-4a : le lock ne peut plus échouer
                        // (garde récupérée) — il n'existe plus aucun chemin
                        // d'erreur entre l'acquisition du lease et l'insertion
                        // (l'insertion dans la `HashMap` est infaillible), le
                        // lease ne peut plus « pendre ».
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
                        // C38-acp (fail-open destructif) : la garde est
                        // récupérée si le mutex est empoisonné — `known` ne
                        // peut plus être un faux négatif qui déclencherait
                        // `recover_session` sur une session vivante en mémoire
                        // (fermeture de son tour en cours dans le store).
                        let known = sessions_lock(&state.sessions).contains_key(&session_id);
                        let messages =
                            state.store.load_messages(&session_id).await.map_err(|e| {
                                Error::internal_error().data(format!("store : {e}"))
                            })?;
                        if !known && messages.is_empty() {
                            return responder
                                .respond_with_error(state.unknown_session(&session_id));
                        }
                        // NX-FU-01 : la session est détenue par un autre
                        // processus actif (lease valide) → `-32905`, ni
                        // insert ni rejeu.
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
                        // Reprise scopée (architecte M1) : seulement si la
                        // session n'est PAS déjà en mémoire de CE processus —
                        // la reprise à chaud ne s'applique qu'à la
                        // réhydratation inter-processus réelle (le serveur est
                        // longuement vivant, un processus tiers peut avoir
                        // crashé depuis le démarrage). Si la session est connue
                        // ici, son tour éventuel est VIVANT dans ce processus :
                        // le fermer dans le store (tours `cancelled`, tools
                        // `failed`) priverait le tour en cours de sa trace et
                        // casserait son `end_turn`.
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
                        // Réhydratation : le store fait foi du cwd de la
                        // session (un cwd fourni différent n'est qu'un
                        // avertissement, pas une erreur de protocole).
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
                    async move |req: CloseSessionRequest,
                                responder: agent_client_protocol::Responder<
                        CloseSessionResponse,
                        agent_client_protocol::V1,
                    >,
                                _cx: agent_client_protocol::v1::ConnectionTo<
                        agent_client_protocol::Client,
                    >| {
                        // C12 — sémantique close : annuler le travail en cours
                        // puis libérer les ressources (« MUST cancel any
                        // ongoing work then free resources » du SDK), répondre
                        // OK. Idempotent : une session inconnue du processus
                        // n'a rien à annuler ni libérer — le release est
                        // owner-scoped (il ne touche JAMAIS le lease d'un
                        // autre processus), répondre OK est sans effet de
                        // bord.
                        let session_id = req.session_id.to_string();
                        // C38-acp : le guard est relâché avant les awaits
                        // (l'entrée est clonée hors du lock).
                        let entry = sessions_lock(&state.sessions).get(&session_id).cloned();
                        if let Some(entry) = entry {
                            // 1. Annulation du tour actif : take() du slot
                            // (un cancel/close ultérieur devient un no-op),
                            // puis cancel du token.
                            let token = cancel_lock(&entry.cancel).take();
                            if let Some(token) = token {
                                token.cancel();
                                // 2. Grâce courte et BORNÉE : le tour annulé
                                // finalise ses statuts en store (l'engine
                                // écrit les tool_calls et `end_turn` pendant
                                // l'arrêt) — on évite de retirer le lease
                                // sous ses pieds. Un tour qui ne meurt pas
                                // dans ce délai n'empêche pas la fermeture :
                                // la finalisation en cours reste owner-scoped
                                // et sans effet pour le client. Aucun lock
                                // n'est tenu à travers ces `await`.
                                let deadline = tokio::time::Instant::now() + CLOSE_TURN_GRACE;
                                while tokio::time::Instant::now() < deadline {
                                    match state.store.in_progress_turns(&session_id).await {
                                        Ok(turns) if turns.is_empty() => break,
                                        _ => tokio::time::sleep(Duration::from_millis(10)).await,
                                    }
                                }
                            }
                        }
                        // 3. Release du lease (owner-scoped) + retrait de la
                        // mémoire du processus. La finalisation éventuelle du
                        // tour annulé se poursuit en tâche de fond sans cette
                        // entrée (elle ne dépend que de ses clones Arc).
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

                        // C10 + ACP-1 : pose ATOMIQUE du token sous le verrou
                        // `sessions` (ordre de verrouillage `sessions → cancel`,
                        // identique au sweep) — si un tour est déjà en cours
                        // (slot occupé), refus explicite `-32906` SANS écraser
                        // le token du tour en cours (l'ancien code écrasait le
                        // slot : deux tours concurrents, `session/cancel`
                        // ambigu, réponses entrelacées) ; et le sweep ne peut
                        // plus purger la session entre la lecture de l'entrée
                        // et la pose du slot (fenêtre de course fermée —
                        // l'ancienne séquence clonait l'entrée sous `sessions`
                        // puis posait le slot sous le seul verrou `cancel`).
                        // L'activité est marquée sous le même verrou (le sweep
                        // ne purgera pas une session qui vient d'accepter un
                        // prompt ; elle est de toute façon protégée : slot
                        // occupé).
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
                            system_prompt: "Tu es Nexum, un agent de code. Sois concis.".to_owned(),
                            model: state.model.clone(),
                            cwd,
                            budgets: Budgets::default(),
                            user_message: Some(user_message),
                            compact_pct: 0.85,
                            completion: None,
                            lease_owner: Some(state.owner.clone()),
                        };

                        // Un seul canal d'événements : la pompe lit, le tour écrit.
                        let (tx, rx) = mpsc::unbounded_channel::<EngineEvent>();
                        // La pompe signale son vidage : la réponse au prompt n'est
                        // émise qu'après le dernier `session/update` (NX-010/014).
                        let (flush_tx, flush_rx) = tokio::sync::oneshot::channel::<()>();

                        // Pompe d'événements : EngineEvent → session/update.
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
                            // ACP-2 : le slot est déjà posé — si le spawn
                            // échoue, aucune tâche ne pourra le terminer ;
                            // sans nettoyage la session resterait
                            // définitivement `-32906` (slot fantôme, plus
                            // aucun prompt possible). Nettoyage conditionnel
                            // (jamais le slot d'un autre tour), puis
                            // propagation de l'erreur initiale sans la
                            // masquer. `rx` est droppé en sortant : aucun
                            // canal ne fuit.
                            clear_cancel_slot_if_owned(&cancel_slot, &cancel);
                            return Err(e);
                        }

                        // Le tour : le responder est consigné ici, une réponse
                        // (succès ou erreur) est toujours émise.
                        if let Err(e) = cx.spawn({
                            let state = state.clone();
                            let conn = cx.clone();
                            let cancel_slot = cancel_slot.clone();
                            // Clone pour la tâche : même `Arc` interne que le
                            // token posé (le `PartialEq` = `Arc::ptr_eq` du
                            // clear conditionnel reste valide), tandis que
                            // l'original reste disponible dans le handler
                            // pour le nettoyage ACP-2 après un échec de
                            // spawn.
                            let cancel = cancel.clone();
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
                                    // C35 : le FUTURE du tour est enveloppé
                                    // dans `catch_unwind` — un panic du
                                    // moteur/provider ne tue pas la tâche :
                                    // le client reçoit TOUJOURS une réponse
                                    // explicite (jamais un succès, jamais le
                                    // payload). Le select avec la cancellation
                                    // du responder n'est PAS enveloppé.
                                    // Profil unwind vérifié (aucun
                                    // `panic = "abort"` dans le workspace) :
                                    // la garantie disparaîtrait si
                                    // `panic = "abort"` était introduit.
                                    // `AssertUnwindSafe` : promesse — aucun
                                    // état mémoire du tour n'est réutilisé
                                    // après panic ; on ne fait que répondre au
                                    // client et clore le tour dans le store.
                                    // NOTE périmètre : le CLI `run` headless
                                    // n'a pas de contrat de réponse — un panic
                                    // y reste un crash franche, acceptable.
                                    let outcome: Result<PromptResponse, Error> =
                                        match AssertUnwindSafe(engine.run_turn(&cfg, &cancel, tx))
                                            .catch_unwind()
                                            .await
                                        {
                                            Ok(Ok(r)) => prompt_response_for(r),
                                            // NX-FU-01 : la propriété de la
                                            // session a été perdue (reprise par
                                            // un autre processus) → `-32905`,
                                            // pas une erreur interne.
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
                                                // Journalisation du payload en
                                                // Debug seulement : il ne
                                                // traverse JAMAIS le fil vers
                                                // le client (règle 6 — aucun
                                                // secret dans ce qui est
                                                // renvoyé au modèle/client).
                                                tracing::error!(
                                                    session = %session_id,
                                                    turn = %turn_id,
                                                    "panic pendant le tour : {payload:?}"
                                                );
                                                // Best-effort : clore le tour
                                                // en store (`error`) —
                                                // `TurnAlreadyClosed` toléré
                                                // (le moteur a pu le clore
                                                // avant le panic).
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
                                                // ACP-3 : réparation de
                                                // l'historique (C2) après le
                                                // panic — un assistant portant
                                                // des tool calls sans réponses
                                                // (panic entre la persistance
                                                // de l'assistant et l'append
                                                // des réponses, chemin mutatif
                                                // d'outil) rendrait
                                                // l'historique rejeté par un
                                                // provider strict. Même
                                                // réparation que la reprise
                                                // après crash
                                                // (`Store::repair_history` —
                                                // réutilisation stricte :
                                                // résultats terminés
                                                // préservés, seules les
                                                // réponses manquantes sont
                                                // synthétisées, redaction et
                                                // idempotence), best-effort :
                                                // un échec est journalisé sans
                                                // masquer le panic initial ni
                                                // la réponse d'erreur ACP.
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
                                    // C10 : fin de tour — le clear conditionnel
                                    // (ACP-2, invariant unique
                                    // `clear_cancel_slot_if_owned`) ne rend que
                                    // SON token (`PartialEq` sur
                                    // `CancellationToken` = `Arc::ptr_eq`),
                                    // jamais celui d'un tour plus récent.
                                    // Fenêtre résiduelle documentée : entre le
                                    // `slot.take()` d'un `session/cancel` (ou
                                    // d'un close) et la fin réelle du tour, un
                                    // nouveau prompt peut reposer un token
                                    // pendant la finalisation de l'ancien tour ;
                                    // le clear conditionnel réduit cette
                                    // fenêtre (l'ancien code clearait
                                    // inconditionnellement) — acceptable.
                                    clear_cancel_slot_if_owned(&cancel_slot, &cancel);
                                    outcome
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
                        }) {
                            // ACP-2 : même nettoyage que la pompe — le slot
                            // est rendu seulement s'il contient toujours le
                            // token de CE tour, puis l'erreur initiale est
                            // propagée sans la masquer. La pompe déjà spawnée
                            // se termine d'elle-même : `tx` est droppé en
                            // sortant du handler, `rx.recv()` rend `None`.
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
                        // C12 : activité marquée (une session qu'on annule
                        // vient d'être utilisée).
                        state.touch_session(&session_id);
                        // C38-acp : gardes récupérées si empoisonnées —
                        // l'annulation n'est plus ignorée silencieusement.
                        // L'absence d'entrée reste un no-op légitime (tour
                        // déjà terminé, session inconnue ou déjà close).
                        //
                        // ACP-1 : le nesting `sessions → cancel` ci-dessous
                        // est PORTEUR — la garde `sessions_lock` est un
                        // temporaire du scrutinee de la let-chain, elle vit
                        // jusqu'à la fin de l'instruction (donc pendant le
                        // `cancel_lock(...).take()`). Ce nesting sérialise
                        // le take du token contre `pose_cancel_slot` : sans
                        // lui (ex. garde liée à une variable puis relâchée
                        // avant le take), un take pourrait récupérer le
                        // token d'un tour PLUS RÉCENT que celui visé. Ne pas
                        // scinder cette expression en deux instructions.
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

/// Mappe la raison d'arrêt du moteur en réponse `session/prompt` (NX-FU-01).
///
/// `Verified` est un **succès** → `end_turn` (plus de `-32603`). C'est le
/// chemin défensif : `completion` n'est `Some` nulle part en production
/// (tests core uniquement) — aucune voie (ACP, CLI, TUI) ne configure
/// aujourd'hui de vérificateur.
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
        scope: &'s str,
        target: &'s str,
    ) -> Pin<Box<dyn Future<Output = PermissionDecision> + Send + 's>> {
        let conn = self.conn.clone();
        let session_id = self.session_id.clone();
        let timeout = self.timeout;
        // P0-E / C7-ACP : le vote annonce la portée exacte de la règle qui
        // serait persistée (préfixe = cible de production). Aucune option
        // « toujours » pour une commande shell composée (`&&`, `||`, `|`,
        // `;`, `&`, backtick, `$(`, redirections, retour à la ligne), pour
        // une cible **vide** (M3 : une cible vide donnerait une règle `{}`
        // = tout le scope en auto-allow), ni pour une cible **contenant un
        // secret** (règle 6 : on ne persiste jamais une règle d'auto-allow
        // construite sur une chaîne portant un secret) — forcer Ask ou
        // AllowOnce ; si un client non conforme répondait quand même
        // `allow_always`, la garde moteur en nexum-core downgrade en
        // AllowOnce pour composée/cible vide (défense en profondeur,
        // vérifiée — non dupliquée ici).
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

#[cfg(test)]
mod prompt_tests {
    use super::*;

    /// NX-FU-01 : les cinq raisons moteur → réponse prompt ; `Verified` est
    /// un succès (`end_turn`, plus de `-32603`), `Budget` → `-32901`,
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

    /// Entrée de test : `idle_ms` d'inactivité, tour actif ou non.
    fn entry(idle_ms: u64, tour_actif: bool) -> SessionEntry {
        SessionEntry {
            cwd: PathBuf::from("."),
            cancel: Arc::new(Mutex::new(tour_actif.then(CancellationToken::new))),
            last_activity: Instant::now() - Duration::from_millis(idle_ms),
        }
    }

    /// C12 : une session avec un tour actif n'est JAMAIS purgée, même très
    /// inactive (le tour protège la session).
    #[test]
    fn active_turn_is_never_purged() {
        let e = entry(60_000 * 60 * 24, true); // 24 h > seuil
        assert!(!should_purge(&e, Instant::now(), SESSION_IDLE_TIMEOUT));
    }

    /// C12 : session sans tour, inactive au-delà du seuil → purgée.
    #[test]
    fn idle_inactive_session_is_purged() {
        let e = entry(60_000 * 6, false); // 6 min > seuil (5 min)
        assert!(should_purge(&e, Instant::now(), SESSION_IDLE_TIMEOUT));
    }

    /// C12 : session sans tour mais récemment active → conservée.
    #[test]
    fn fresh_inactive_session_is_kept() {
        let e = entry(1_000, false);
        assert!(!should_purge(&e, Instant::now(), SESSION_IDLE_TIMEOUT));
    }

    /// C12 : la comparaison est stricte (`>`), une session inactive à une
    /// marge près sous le seuil est conservée.
    #[test]
    fn just_under_threshold_is_kept() {
        let e = entry(300_000 - 1_000, false); // 1 s sous le seuil
        assert!(!should_purge(&e, Instant::now(), SESSION_IDLE_TIMEOUT));
    }
}

#[cfg(test)]
mod lifecycle_tests {
    //! ACP-1 : cycle de vie du slot d'annulation — pose atomique sous le
    //! verrou `sessions`, sweep, course prompt/sweep, concurrence.
    //! Synchronisation déterministe : barrières et canaux, jamais des
    //! sleeps calés.

    use super::*;
    use std::sync::Barrier;

    /// Entrée de test : `idle` d'inactivité, tour actif ou non.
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

    /// ACP-1 : pose puis sweep — la session avec slot occupé n'est JAMAIS
    /// purgée (session active protégée), et le cwd/le slot posés sont ceux
    /// de l'entrée de la carte.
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
        // Le slot posé est bien celui de l'entrée partagée.
        assert_eq!(cancel_lock(&slot).as_ref(), Some(&token));
        // Le sweep ne purge pas une session qui vient d'accepter un prompt.
        let purged = sweep_inactive(&sessions, Instant::now(), SESSION_IDLE_TIMEOUT);
        assert!(purged.is_empty(), "session active purgée : {purged:?}");
        assert!(sessions_lock(&sessions).contains_key("s1"));
    }

    /// ACP-1 : sweep puis pose — une session inactive sans tour est purgée,
    /// et un prompt ultérieur la voit « inconnue » (plus jamais de slot
    /// fantôme posé sur une entrée orpheline sortie de la carte).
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

    /// ACP-1 : session inactive mais avec un tour en cours — jamais purgée
    /// (le sweep consulte le slot sous le verrou `sessions`).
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

    /// ACP-1 : deux poses concurrentes sur la même session — exactement UNE
    /// acceptée (l'autre reçoit `Busy`, le slot du premier tour n'est jamais
    /// écrasé).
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

    /// ACP-1 : course pose/sweep répétée avec démarrage synchronisé
    /// (barrière) — l'invariant : une pose acceptée implique une session
    /// NON purgée dans le même round ; une purge implique une pose
    /// « inconnue ». Aucun round ne doit montrer les deux.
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

    /// ACP-1 : absence de deadlock sous concurrence répétée — quatre
    /// workers enchaînent re-seed → pose → sweep → clear conditionnel sur
    /// huit sessions ; jointure bornée par un canal + deadline (aucun sleep
    /// dans les workers). Les entrées sont seedées avec une activité
    /// FRAÎCHE (non purgeables : idle 0 < seuil) — le sweep reste en
    /// contention sur le verrou mais ne purgue pas, sinon une purge dans la
    /// fenêtre seed → pose rendrait l'assertion finale instable (comportement
    /// légitime d'ACP-1, couvert par le test de course dédié).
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
                    // Re-seed : remplace l'entrée (nouveau slot Arc) — un
                    // worker détenant l'ancien slot Arc travaille alors sur
                    // un orphelin, cas réel couvert par le clear conditionnel.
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
        // La carte reste utilisable après le stress (aucune purge : entrées
        // à activité fraîche).
        assert_eq!(sessions_lock(&sessions).len(), 8);
    }
}

#[cfg(test)]
mod slot_cleanup_tests {
    //! ACP-2 : nettoyage conditionnel du slot après échec de `cx.spawn` —
    //! invariant : clear UNIQUEMENT si le slot courant est toujours le
    //! token de CE tour.

    use super::*;

    /// ACP-2 : échec de spawn simulé — le slot contient le token du tour
    /// qui a échoué → nettoyé ; et une nouvelle pose réussit ensuite
    /// (nouveau prompt possible après l'échec, plus de `-32906` fantôme).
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
        // État à l'échec du spawn : slot posé (l'échec survient APRÈS la
        // pose), tâche jamais démarrée.
        *cancel_lock(&cancel_slot) = Some(failed.clone());
        clear_cancel_slot_if_owned(&cancel_slot, &failed);
        assert!(
            cancel_lock(&cancel_slot).is_none(),
            "slot fantôme non nettoyé après échec de spawn"
        );
        // Un nouveau prompt repose son token sans recevoir `-32906`.
        let next = CancellationToken::new();
        assert!(matches!(
            pose_cancel_slot(&sessions, "s1", &next),
            PoseSlot::Posed(..)
        ));
    }

    /// ACP-2 : le slot a été remplacé entre-temps (token d'un tour plus
    /// récent) → préservé, jamais supprimé.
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

    /// ACP-2 : slot déjà vide (pris par un `session/cancel` entre-temps) →
    /// no-op, sans panic.
    #[test]
    fn failed_spawn_is_noop_on_empty_slot() {
        let failed = CancellationToken::new();
        let cancel_slot = Arc::new(Mutex::new(None::<CancellationToken>));
        clear_cancel_slot_if_owned(&cancel_slot, &failed);
        assert!(cancel_lock(&cancel_slot).is_none());
    }

    /// ACP-2 : un clone du token posé reste ptr-égal à l'original (`Clone`
    /// partage l'`Arc` interne, `PartialEq` = `Arc::ptr_eq`) — le clear
    /// conditionnel de la tâche (qui reçoit un clone) identifie bien SON
    /// slot, et un token d'un autre tour ne matche jamais.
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

    /// Panique dans un thread en détenant le verrou (empoisonne le mutex),
    /// attend la fin du thread.
    fn poison_with<T: Send + 'static>(mutex: &Arc<Mutex<T>>) {
        let owned = Arc::clone(mutex);
        let handle = std::thread::spawn(move || {
            let _guard = owned.lock().unwrap();
            panic!("panic en détenant le verrou (empoisonnement simulé)");
        });
        assert!(handle.join().is_err(), "le thread doit avoir paniqué");
    }

    /// C38-acp : après empoisonnement, la garde est récupérée — la map reste
    /// utilisable (insert + lecture), plus de fail-closed silencieux.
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
        // La lecture qui alimente `known` (session/load) est correcte après
        // poison : plus de faux négatif destructif.
        assert!(guard.contains_key("s1"));
        let ids: Vec<String> = guard.keys().cloned().collect();
        assert_eq!(ids, vec!["s1".to_owned()]);
    }

    /// C38-acp : après empoisonnement du slot d'annulation, la garde est
    /// récupérée — set/take du token fonctionnent (cancel plus ignoré).
    #[test]
    fn cancel_lock_recovers_after_poison() {
        let cancel = Arc::new(Mutex::new(None::<CancellationToken>));
        poison_with(&cancel);
        let token = CancellationToken::new();
        *cancel_lock(&cancel) = Some(token.clone());
        assert_eq!(cancel_lock(&cancel).take(), Some(token));
        assert!(cancel_lock(&cancel).is_none());
    }

    /// C38-acp : le mutex des sessions d'un état réel (construit via
    /// `NexumAgent`) récupère la garde — `touch_session` et la lecture
    /// `known` fonctionnent après poison sur la structure de production.
    #[tokio::test]
    async fn state_sessions_lock_recovers_after_poison() {
        let dir = std::env::temp_dir().join(format!("nexum-acp-poison-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let store = Store::open(dir.join("poison.sqlite"))
            .await
            .unwrap_or_else(|e| panic!("store de test : {e}"));
        let agent = NexumAgent::new(store, Arc::new(MockProviderStub), "mock");
        poison_with(&agent.state.sessions);
        // Insertion équivalente à `session/new` puis lecture `known`
        // équivalente à `session/load` — les deux passent après poison.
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

    /// Stub de provider minimal (aucune complétion appelée dans ce test).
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
