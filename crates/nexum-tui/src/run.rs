//! TUI event loop (backlog NX-117): terminal, keyboard,
//! engine, store, permissions.
//!
//! Two queues converge on the reducer: key presses (a dedicated thread
//! reading crossterm in blocking mode) and the engine's actions (the
//! turn's event bridge, permissions).

use std::collections::HashMap;
use std::future::Future;
use std::io::stdout;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nexum_core::{
    Budgets, DEFAULT_PCT, EngineError, EngineEvent, LEASE_HEARTBEAT_MS, LeaseAcquisition,
    ModelProvider, PermissionAsk, PermissionDecision, PermissionGate, Registry, SYSTEM_PROMPT,
    StopReason, Store, ToolCall, TurnConfig, TurnEngine, context_block, lease_heartbeat,
    lease_ttl_ms, now_ms,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{self, Event, KeyEvent};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::keys::map_key;
use crate::render::draw;
use crate::state::{Action, AppState, Command, Overlay, TurnPhase, reduce};
use crate::theme::Theme;

/// Loop wake-up frequency when nothing happens.
const TICK: Duration = Duration::from_millis(250);
/// Display duration of a transient message.
const NOTICE_LIFETIME: Duration = Duration::from_secs(4);
/// Window in which a second Ctrl+C quits.
const DOUBLE_CTRL_C: Duration = Duration::from_millis(1500);
/// Maximum wait for the clean turn shutdown on exit.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// Outcome of a dispatch: continue, or quit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flow {
    Continue,
    Break,
}

/// TUI permission path: publishes the request on the action channel
/// (the `y`/`n` panel) and waits for the user's decision.
pub struct TuiAsk {
    tx: mpsc::UnboundedSender<Action>,
    seq: AtomicU64,
    pending: Mutex<HashMap<u64, oneshot::Sender<PermissionDecision>>>,
}

impl TuiAsk {
    /// Builds the path; `tx` is the loop's action channel.
    #[must_use]
    pub fn new(tx: mpsc::UnboundedSender<Action>) -> Self {
        Self {
            tx,
            seq: AtomicU64::new(0),
            pending: Mutex::new(HashMap::new()),
        }
    }

    /// Forwards `decision` to the request with sequence `seq`.
    pub fn resolve(&self, seq: u64, decision: PermissionDecision) {
        if let Some(sender) = self.lock().remove(&seq) {
            let _ = sender.send(decision);
        }
    }

    /// Resolves **all** live requests with a denial. The table is the
    /// source of truth for live requests: calling it on every exit path of
    /// the turn (end, cancel, drain, quit) guarantees that no oneshot
    /// remains pending forever (C1).
    pub fn deny_all_pending(&self) {
        for (_, sender) in self.lock().drain() {
            let _ = sender.send(PermissionDecision::Deny);
        }
    }

    /// Table of pending requests (guard recovered even if poisoned;
    /// the poison is traced by [`unpoison`]).
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<u64, oneshot::Sender<PermissionDecision>>> {
        self.pending.lock().unwrap_or_else(unpoison)
    }
}

impl PermissionAsk for TuiAsk {
    fn ask<'s>(
        &'s self,
        call: &'s ToolCall,
        scope: &'s str,
        target: &'s str,
    ) -> Pin<Box<dyn Future<Output = PermissionDecision> + Send + 's>> {
        let (sender, receiver) = oneshot::channel();
        // The guard is held across the insertion AND the publication: the
        // order of the seqs on the action channel is the order of the seqs
        // in the table (the display follows the table). Unbounded send
        // never blocks.
        let mut pending = self.lock();
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        pending.insert(seq, sender);
        let asked = Action::PermAsked {
            seq,
            tool: call.name.clone(),
            title: call.title.clone(),
            target: format!("{scope} · {target}"),
        };
        // Loop is gone: nobody will answer, so deny right away.
        if self.tx.send(asked).is_err() {
            pending.remove(&seq);
            return Box::pin(async move { PermissionDecision::Deny });
        }
        drop(pending);
        Box::pin(async move { receiver.await.unwrap_or(PermissionDecision::Deny) })
    }
}

/// Automatic answer to permissions (tests and evals `--allow` mode).
struct AlwaysAllow;

impl PermissionAsk for AlwaysAllow {
    fn ask<'s>(
        &'s self,
        _call: &'s ToolCall,
        _scope: &'s str,
        _target: &'s str,
    ) -> Pin<Box<dyn Future<Output = PermissionDecision> + Send + 's>> {
        Box::pin(async move { PermissionDecision::AllowOnce })
    }
}

/// Alternate screen and raw mode, restored to the terminal on exit.
struct TerminalGuard;

impl TerminalGuard {
    /// Puts the terminal in raw mode and on the alternate screen.
    fn enter() -> Result<Self, String> {
        enable_raw_mode()
            .map_err(|e| format!("la TUI requiert un terminal interactif (mode brut : {e})"))?;
        if let Err(e) = execute!(stdout(), EnterAlternateScreen) {
            let _ = disable_raw_mode();
            return Err(format!("terminal : écran alternatif impossible ({e})"));
        }
        Ok(Self)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(stdout(), LeaveAlternateScreen);
    }
}

/// TUI application ready to start.
pub struct Tui {
    store: Store,
    provider: Arc<dyn ModelProvider>,
    tools: Arc<Registry>,
    model: String,
    cwd: PathBuf,
    budgets: Budgets,
    theme: Theme,
    allow: bool,
    /// Identity of the process (session lease, NX-FU-01); `None` = no
    /// lease (tests, compat).
    owner: Option<String>,
}

impl Tui {
    /// Builds the application on top of an existing store, provider and
    /// tool registry.
    #[must_use]
    pub fn new(
        store: Store,
        provider: Arc<dyn ModelProvider>,
        tools: Arc<Registry>,
        model: String,
        cwd: PathBuf,
    ) -> Self {
        Self {
            store,
            provider,
            tools,
            model,
            cwd,
            budgets: Budgets::default(),
            theme: Theme::Dark,
            allow: false,
            owner: None,
        }
    }

    /// Initial theme (default: [`Theme::Dark`]).
    #[must_use]
    pub fn with_theme(mut self, theme: Theme) -> Self {
        self.theme = theme;
        self
    }

    /// Automatically allows permissions (`--allow` mode).
    #[must_use]
    pub fn with_allow(mut self, allow: bool) -> Self {
        self.allow = allow;
        self
    }

    /// Identity of the process holding the sessions (lease, NX-FU-01): the
    /// session is acquired before the switch to raw mode, renewed by a
    /// heartbeat and released on exit.
    #[must_use]
    pub fn with_owner(mut self, owner: String) -> Self {
        self.owner = Some(owner);
        self
    }

    /// Starts the TUI; returns control when the user quits.
    pub async fn run(self) -> Result<ExitCode, String> {
        let (tx, mut rx) = mpsc::unbounded_channel::<Action>();
        let (key_tx, mut keys) = mpsc::unbounded_channel::<KeyEvent>();

        let tui_ask = Arc::new(TuiAsk::new(tx.clone()));
        let ask: Arc<dyn PermissionAsk> = if self.allow {
            Arc::new(AlwaysAllow)
        } else {
            tui_ask.clone()
        };
        let session = new_session(&self.store, &self.model, &self.cwd).await?;
        // NX-FU-01: the session is held under lease BEFORE the switch to
        // raw mode (an acquisition failure must never leave the terminal
        // in raw mode).
        let (current_session, owner) = match self.owner.as_deref() {
            None => (Arc::new(Mutex::new(session.clone())), None),
            Some(owner) => {
                let ttl = lease_ttl_ms();
                let outcome = self
                    .store
                    .acquire_lease(&session, owner, ttl, now_ms())
                    .await
                    .map_err(|e| format!("acquisition du lease : {e}"))?;
                match outcome {
                    LeaseAcquisition::Acquired => (
                        Arc::new(Mutex::new(session.clone())),
                        Some(owner.to_owned()),
                    ),
                    LeaseAcquisition::HeldByOther => {
                        return Err("session détenue par un autre processus actif".to_owned());
                    }
                }
            }
        };
        let store = self.store.clone();
        let engine = Arc::new(TurnEngine::new(
            self.provider,
            self.tools,
            Arc::new(PermissionGate::new(store.clone())),
            store.clone(),
            ask,
        ));

        // NX-FU-01: on every post-acquisition exit path, the lease is
        // released (the terminal failures below included).
        let guard = match TerminalGuard::enter() {
            Ok(guard) => guard,
            Err(e) => {
                Tui::release_lease(&store, &owner, &session).await;
                return Err(e);
            }
        };
        let mut term = match Terminal::new(CrosstermBackend::new(stdout())) {
            Ok(term) => term,
            Err(e) => {
                drop(guard);
                Tui::release_lease(&store, &owner, &session).await;
                return Err(format!("terminal : {e}"));
            }
        };

        let state = AppState::new(self.model.clone(), self.theme);
        // Lease renewal heartbeat (NX-FU-01), before the loop.
        let hb = if let Some(owner) = owner.as_ref() {
            let current = Arc::clone(&current_session);
            // C38-tui: guard recovered even if poisoned; empty sid → empty
            // list (nothing gets renewed on this tick rather than a renew
            // on `""`).
            let collect = Arc::new(move || renew_target(&current).into_iter().collect::<Vec<_>>());
            let ttl = lease_ttl_ms();
            let interval = std::cmp::min(LEASE_HEARTBEAT_MS, ttl / 3);
            Some(
                lease_heartbeat(
                    self.store.clone(),
                    owner.clone(),
                    collect,
                    interval,
                    ttl,
                    // Real clock: the injection is only useful to the store's tests (C6).
                    Arc::new(now_ms as fn() -> i64),
                )
                .await,
            )
        } else {
            None
        };
        let mut app = App {
            store: self.store,
            engine,
            session,
            model: self.model,
            cwd: self.cwd,
            budgets: self.budgets,
            ask: tui_ask,
            tx,
            state,
            cancel: None,
            notice_at: None,
            last_ctrl_c: None,
            owner,
            current_session,
        };
        let stop = spawn_keys(key_tx);
        let code = app.event_loop(&mut term, &mut rx, &mut keys).await;
        stop.store(true, Ordering::Relaxed);
        // NX-FU-01: exit (the running turn was cancelled and drained in
        // `event_loop`) → stop the heartbeat + release the lease.
        if let Some(hb) = hb {
            hb.abort();
        }
        if let Some(owner) = &app.owner {
            // C38-tui: guard recovered even if poisoned; empty sid → skip
            // (invariant: never release with an empty identifier, which
            // would do nothing and let the lease leak until the TTL).
            if let Some(sid) = renew_target(&app.current_session) {
                let _ = app.store.release_lease(&sid, owner).await;
            }
        }
        let _ = term.show_cursor();
        drop(term);
        drop(guard);
        Ok(code)
    }

    /// NX-FU-01: releases the session lease (best effort, error paths
    /// before the loop).
    async fn release_lease(store: &Store, owner: &Option<String>, session: &str) {
        if let Some(owner) = owner {
            let _ = store.release_lease(session, owner).await;
        }
    }
}

/// Living state of the loop: the reducer, the engine and what ties them together.
struct App {
    store: Store,
    engine: Arc<TurnEngine>,
    session: String,
    model: String,
    cwd: PathBuf,
    budgets: Budgets,
    ask: Arc<TuiAsk>,
    tx: mpsc::UnboundedSender<Action>,
    state: AppState,
    cancel: Option<CancellationToken>,
    notice_at: Option<Instant>,
    last_ctrl_c: Option<Instant>,
    /// Identity of the process (lease, NX-FU-01); `None` = no lease.
    owner: Option<String>,
    /// Current session shared with the heartbeat (follows `/clear`).
    current_session: Arc<Mutex<String>>,
}

impl App {
    /// Main loop: draws when the state changes, handles keys and actions,
    /// expires transient messages.
    async fn event_loop(
        &mut self,
        term: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
        rx: &mut mpsc::UnboundedReceiver<Action>,
        keys: &mut mpsc::UnboundedReceiver<KeyEvent>,
    ) -> ExitCode {
        let mut dirty = true;
        let code = loop {
            if dirty {
                if term.draw(|f| draw(f, &self.state)).is_err() {
                    break ExitCode::FAILURE;
                }
                dirty = false;
            }
            tokio::select! {
                action = rx.recv() => {
                    let Some(action) = action else {
                        break ExitCode::FAILURE;
                    };
                    if let Flow::Break = self.dispatch(action).await {
                        break ExitCode::SUCCESS;
                    }
                    dirty = true;
                }
                key = keys.recv() => {
                    // Keyboard thread stopped (terminal input closed): like an
                    // EOF on the REPL, quit.
                    let Some(key) = key else {
                        break ExitCode::SUCCESS;
                    };
                    if let Flow::Break = self.on_key(key).await {
                        break ExitCode::SUCCESS;
                    }
                    dirty = true;
                }
                _ = tokio::time::sleep(TICK) => {
                    if self.expire_notice() {
                        dirty = true;
                    }
                }
            }
        };
        // A turn in progress (or requests in flight): everything is denied
        // and cancelled, then the engine is given time to write the final
        // statuses.
        if self.state.turn == TurnPhase::Running || !self.state.pending_perms.is_empty() {
            self.interrupt_turn();
            let drain = async {
                while let Some(action) = rx.recv().await {
                    if matches!(action, Action::TurnFinished { .. } | Action::LeaseLost) {
                        break;
                    }
                }
            };
            let _ = tokio::time::timeout(DRAIN_TIMEOUT, drain).await;
        }
        code
    }

    /// A key: handles the double Ctrl+C, then translates and applies.
    async fn on_key(&mut self, key: KeyEvent) -> Flow {
        let Some(action) = map_key(&self.state, key) else {
            return Flow::Continue;
        };
        if action == Action::CtrlCIdle {
            let now = Instant::now();
            let twice = self
                .last_ctrl_c
                .is_some_and(|at| now.duration_since(at) < DOUBLE_CTRL_C);
            self.last_ctrl_c = Some(now);
            if twice {
                self.last_ctrl_c = None;
                return self.dispatch(Action::Exit).await;
            }
        } else {
            self.last_ctrl_c = None;
        }
        self.dispatch(action).await
    }

    /// Applies an action to the reducer and runs the returned command.
    async fn dispatch(&mut self, action: Action) -> Flow {
        // Repair pass (C1): requests published "in flight" may arrive
        // after an initial deny-all (cancel, drain). Any turn-stop signal
        // re-runs a deny-all — the corresponding oneshots are resolved as
        // denials and no longer suspend the engine.
        if matches!(action, Action::TurnFinished { .. } | Action::LeaseLost) {
            self.ask.deny_all_pending();
        }
        let command = reduce(&mut self.state, action);
        // The arming is unconditional: actions without a command still post
        // a notice (Notice, ContextWarning, CtrlCIdle) which must expire
        // as well — otherwise it would remain displayed indefinitely.
        self.arm_notice();
        let Some(command) = command else {
            return Flow::Continue;
        };
        match command {
            Command::StartTurn(text) => self.start_turn(text),
            Command::CancelTurn => self.interrupt_turn(),
            Command::PermRespond { seq, decision } => self.ask.resolve(seq, decision),
            // Coming from the reducer (cancel with displayed requests):
            // deny all the requests AND interrupt the turn.
            Command::PermDenyAll => self.interrupt_turn(),
            Command::CreateSession => {
                let old = self.session.clone();
                match new_session(&self.store, &self.model, &self.cwd).await {
                    Ok(session) => match self.owner.as_deref() {
                        Some(owner) => {
                            // NX-FU-01: acquire the new one BEFORE releasing
                            // the old one; on failure, keep the old
                            // session (never a half-state without lease).
                            // State updates only happen on success.
                            let ttl = lease_ttl_ms();
                            match switch_session_lease(
                                &self.store,
                                &old,
                                &session,
                                owner,
                                ttl,
                                now_ms(),
                            )
                            .await
                            {
                                Ok(true) => {
                                    self.session = session;
                                    // C38-tui: guard recovered even if
                                    // poisoned — a silent failure here
                                    // would renew the WRONG lease.
                                    set_current(&self.current_session, self.session.clone());
                                    // Session re-created under lease: any
                                    // lost flag is purged (C26).
                                    reduce(&mut self.state, Action::ClearLeaseLost);
                                    self.note("nouvelle conversation");
                                }
                                Ok(false) => {
                                    self.note("session détenue par un autre processus : conversation conservée")
                                }
                                Err(e) => self.note(e),
                            }
                        }
                        None => {
                            self.session = session;
                            // Even without a lease, the session is re-created:
                            // the lost flag is purged (C26).
                            reduce(&mut self.state, Action::ClearLeaseLost);
                            self.note("nouvelle conversation");
                        }
                    },
                    Err(e) => self.note(e),
                }
            }
            Command::ShowContext => self.show_context().await,
            Command::ShowUsage => self.show_usage().await,
            Command::ExitApp => return Flow::Break,
        }
        // Commands also post notices during their execution
        // (e.g. `note("nouvelle conversation")` from session creation):
        // they are armed the same way.
        self.arm_notice();
        Flow::Continue
    }

    /// Arms or disarms the expiry timer of the current notice: any displayed
    /// notice restarts with its own delay, an already armed notice is not
    /// re-dated.
    fn arm_notice(&mut self) {
        if self.state.notice.is_none() {
            self.notice_at = None;
        } else if self.notice_at.is_none() {
            self.notice_at = Some(Instant::now());
        }
    }

    fn note(&mut self, text: impl Into<String>) {
        reduce(&mut self.state, Action::Notice(text.into()));
    }

    /// Clears the expired transient message; `true` if the screen changed.
    fn expire_notice(&mut self) -> bool {
        let expired = self
            .notice_at
            .is_some_and(|at| at.elapsed() >= NOTICE_LIFETIME);
        if expired {
            reduce(&mut self.state, Action::ClearNotice);
            self.notice_at = None;
        }
        expired
    }

    /// Turn exit path: denies every live permission request (no-op if the
    /// table is already empty) and cancels the turn token. The two
    /// operations commute (independent state); a request published in
    /// flight is covered by the repair pass in [`App::dispatch`].
    fn interrupt_turn(&mut self) {
        self.ask.deny_all_pending();
        if let Some(cancel) = &self.cancel {
            cancel.cancel();
        }
    }

    /// Starts a turn: the event bridge and the turn itself run as tasks;
    /// the turn's end comes back through the action channel.
    fn start_turn(&mut self, text: String) {
        reduce(&mut self.state, Action::TurnStarted);
        let cfg = TurnConfig {
            session_id: self.session.clone(),
            turn_id: format!("t-{}", uuid::Uuid::new_v4().simple()),
            system_prompt: SYSTEM_PROMPT.to_owned(),
            model: self.model.clone(),
            cwd: self.cwd.clone(),
            budgets: self.budgets,
            user_message: Some(text),
            compact_pct: DEFAULT_PCT,
            completion: None,
            lease_owner: self.owner.clone(),
        };
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        let (events_tx, mut events_rx) = mpsc::unbounded_channel::<EngineEvent>();
        let engine = Arc::clone(&self.engine);
        let mut turn = tokio::spawn(async move { engine.run_turn(&cfg, &token, events_tx).await });
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let mut result = None;
            loop {
                tokio::select! {
                    event = events_rx.recv() => match event {
                        Some(event) => {
                            if tx.send(to_action(event)).is_err() {
                                return;
                            }
                        }
                        None => break,
                    },
                    outcome = &mut turn => {
                        result = Some(outcome);
                        break;
                    }
                }
            }
            // Events already emitted at the time the turn finished.
            while let Ok(event) = events_rx.try_recv() {
                if tx.send(to_action(event)).is_err() {
                    return;
                }
            }
            let outcome = match result {
                Some(outcome) => outcome,
                None => turn.await,
            };
            let action = match outcome {
                // Task panic/stop: generic end (existing behavior), the
                // engine case is translated by `outcome_to_action`.
                Ok(inner) => outcome_to_action(inner),
                Err(e) => Action::TurnFinished {
                    detail: format!("[erreur interne : {e}]"),
                },
            };
            let _ = tx.send(action);
        });
        self.cancel = Some(cancel);
    }

    /// `/context` screen: block injected to the model, then budget.
    async fn show_context(&mut self) {
        let mut lines: Vec<String> = Vec::new();
        match context_block(&self.store, &self.cwd).await {
            Some(block) => lines.extend(block.lines().map(str::to_owned)),
            None => lines.push(
                "aucun contexte injecté (ni AGENTS.md racine, ni mémoire, ni repo map)".to_owned(),
            ),
        }
        lines.push(String::new());
        lines.push(self.budget_line().await);
        let overlay = Overlay::Context(lines);
        reduce(&mut self.state, Action::OpenOverlay(overlay));
    }

    /// `/usage` screen: model, budgets, consumption.
    async fn show_usage(&mut self) {
        let mut lines = vec![format!("modèle : {}", self.model)];
        lines.push(self.budget_line().await);
        lines.push(format!(
            "dernier appel modèle : {} tokens en entrée, {} en sortie",
            self.state.tokens_in, self.state.tokens_out
        ));
        lines.push(format!(
            "compaction automatique à {} % de la fenêtre",
            (DEFAULT_PCT * 100.0) as u64
        ));
        let overlay = Overlay::Usage(lines);
        reduce(&mut self.state, Action::OpenOverlay(overlay));
    }

    /// Budget line of the current session.
    async fn budget_line(&self) -> String {
        match self.store.load_budget(&self.session).await {
            Ok(Some(budget)) => format!(
                "budget : {} / {} tours · {} / {} tokens",
                budget.spent_turns, budget.max_turns, budget.spent_tokens, budget.max_tokens
            ),
            Ok(None) => "budget : aucun tour commencé".to_owned(),
            Err(e) => format!("budget : {e}"),
        }
    }
}

async fn new_session(store: &Store, model: &str, cwd: &Path) -> Result<String, String> {
    let id = format!("s-{}", uuid::Uuid::new_v4().simple());
    store
        .create_session(&id, cwd.to_str().unwrap_or("."), model)
        .await
        .map_err(|e| format!("création de session : {e}"))?;
    Ok(id)
}

/// NX-FU-01: lease switch for `/clear` — acquires the lease of the new
/// session **before** releasing the old one's, so that a failure never
/// leaves the process without a lease. Returns `Ok(true)` after a
/// successful switch (the old release is best-effort: never blocking —
/// the TTL purges any orphan row), `Ok(false)` if the new lease is held by
/// another process, `Err` if the acquisition fails. In both failure cases,
/// the old lease is untouched.
async fn switch_session_lease(
    store: &Store,
    old: &str,
    new: &str,
    owner: &str,
    ttl: u64,
    now: i64,
) -> Result<bool, String> {
    match store.acquire_lease(new, owner, ttl, now).await {
        Ok(LeaseAcquisition::Acquired) => {
            // Best-effort release: a refusal (0 rows: already retaken or
            // deleted) or a store error is logged on stderr (outside the
            // alternate screen, the TUI has no logging subsystem) but
            // never fails the switch.
            match store.release_lease(old, owner).await {
                Ok(true) => {}
                Ok(false) => eprintln!("lease : ancienne session déjà libérée ou reprise ({old})"),
                Err(e) => eprintln!("lease : libération de l'ancienne session {old} : {e}"),
            }
            Ok(true)
        }
        Ok(LeaseAcquisition::HeldByOther) => Ok(false),
        Err(e) => Err(format!("lease : {e}")),
    }
}

/// C38-tui: recovery of a poisoned lock (`PoisonError::into_inner`), with
/// a trace of the poison — which remains a signal of a bug.
///
/// A poison means that a holder panicked while holding the lock; the
/// protected data here (table of pending requests, current session
/// identifier) is structurally self-validating — a `String` or a
/// `seq → oneshot` table has no invariant to restore — so recovery is the
/// right choice: propagating an error or giving up would turn a thread's
/// panic into a persistent stall of the loop without gaining anything. An
/// explicit error is only justified for a state that can remain
/// inconsistent after the panic (crossed invariants, transaction in
/// progress) — not the case here.
fn unpoison<T>(
    poison: std::sync::PoisonError<std::sync::MutexGuard<'_, T>>,
) -> std::sync::MutexGuard<'_, T> {
    tracing::warn!("verrou empoisonné, garde récupérée");
    poison.into_inner()
}

/// Current session shared with the heartbeat, read under the lock (C38-tui):
/// guard recovered even if poisoned ([`unpoison`]).
fn lock_current(cur: &Mutex<String>) -> String {
    cur.lock().unwrap_or_else(unpoison).clone()
}

/// Target of the renew (heartbeat) or the release (exit), C38-tui: `None`
/// if the retrieved identifier is empty — invariant: NEVER send an empty
/// session identifier to the store (a renew/release on `""` is a silent
/// no-op: the heartbeat would renew nothing, the release would let the
/// lease leak until the TTL, and a `""` after an aborted `/clear` could
/// touch the wrong lease).
fn renew_target(cur: &Mutex<String>) -> Option<String> {
    let sid = lock_current(cur);
    if sid.is_empty() {
        tracing::warn!("session courante vide : renouvellement/libération sautés");
        None
    } else {
        Some(sid)
    }
}

/// Replaces the current session under the lock (C38-tui, after a `/clear`):
/// guard recovered even if poisoned ([`unpoison`]) — a silent failure here
/// would make the heartbeat renew the WRONG lease.
fn set_current(cur: &Mutex<String>, session: String) {
    let mut guard = cur.lock().unwrap_or_else(unpoison);
    *guard = session;
}

fn to_action(event: EngineEvent) -> Action {
    match event {
        EngineEvent::TextDelta(text) => Action::TextDelta(text),
        EngineEvent::ToolCallStarted {
            id,
            name,
            title,
            raw_input,
            ..
        } => Action::ToolStarted {
            id,
            name,
            title,
            raw_input: raw_input.to_string(),
        },
        EngineEvent::ToolCallFinished { id, status, output } => {
            Action::ToolFinished { id, status, output }
        }
        EngineEvent::Usage {
            input_tokens,
            output_tokens,
        } => Action::Usage {
            input: input_tokens,
            output: output_tokens,
        },
        EngineEvent::ContextWarning {
            estimated,
            warn_threshold,
        } => Action::ContextWarning {
            estimated,
            warn: warn_threshold,
        },
        EngineEvent::Compacted {
            trigger,
            input_tokens,
            retained,
            ..
        } => Action::Note(format!(
            "[compaction {trigger} : {input_tokens} tokens résumés, {retained} messages conservés]"
        )),
    }
}

/// Translates the engine outcome of a turn into an end action.
/// `EngineError::LeaseLost` is signalled as [`Action::LeaseLost`] (dedicated
/// note + blocking flag, NX-FU-01) and not as a generic note: the session
/// must be re-created (`/clear`) before any new turn. The `LeaseLost`
/// action resets the turn to `Idle` itself — never doubled with a
/// `TurnFinished`.
fn outcome_to_action(outcome: Result<StopReason, EngineError>) -> Action {
    match outcome {
        Ok(StopReason::EndTurn) => Action::TurnFinished {
            detail: String::new(),
        },
        Ok(reason) => Action::TurnFinished {
            detail: format!("[arrêt : {}]", reason.as_str()),
        },
        Err(EngineError::LeaseLost) => Action::LeaseLost,
        Err(e) => Action::TurnFinished {
            detail: format!("[erreur moteur : {e}]"),
        },
    }
}

/// Reads keys on a dedicated thread and publishes them on `tx`; stops when
/// the returned flag is raised or the channel is closed.
fn spawn_keys(tx: mpsc::UnboundedSender<KeyEvent>) -> Arc<AtomicBool> {
    let stop = Arc::new(AtomicBool::new(false));
    let running = Arc::clone(&stop);
    std::thread::spawn(move || {
        while !running.load(Ordering::Relaxed) {
            if event::poll(Duration::from_millis(50)).unwrap_or(false) {
                match event::read() {
                    Ok(Event::Key(key)) => {
                        if tx.send(key).is_err() {
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        }
    });
    stop
}

#[cfg(test)]
mod tests {
    use super::*;

    static DB_COUNTER: AtomicU64 = AtomicU64::new(0);

    /// SQLite base path in tmpdir, unique per call (nexum-store style).
    fn temp_db(name: &str) -> PathBuf {
        let n = DB_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("nexum-tui-{name}-{}-{n}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        path
    }

    /// C4: the lease switch never abandons the old lease before the new
    /// one is acquired — if the new one is held by another process, the
    /// old one remains alive (no half-state without lease).
    #[tokio::test]
    async fn a_failed_switch_keeps_the_old_lease_alive() {
        let store = Store::open(temp_db("switch-held")).await.unwrap();
        store.create_session("old", "/tmp", "mock").await.unwrap();
        store.create_session("new", "/tmp", "mock").await.unwrap();
        let now = 1_000_000i64;
        assert_eq!(
            store.acquire_lease("old", "A", 60_000, now).await.unwrap(),
            LeaseAcquisition::Acquired
        );
        // B already holds the new session: the switch must fail.
        assert_eq!(
            store.acquire_lease("new", "B", 60_000, now).await.unwrap(),
            LeaseAcquisition::Acquired
        );

        let outcome = switch_session_lease(&store, "old", "new", "A", 60_000, now + 1_000).await;
        assert_eq!(outcome, Ok(false));
        // The old lease was not touched.
        assert!(store.lease_live("old", "A", now + 1_000).await.unwrap());
        assert!(store.lease_live("new", "B", now + 1_000).await.unwrap());
    }

    /// C4: successful switch — the new lease is alive, the old one released.
    #[tokio::test]
    async fn a_successful_switch_releases_the_old_lease() {
        let store = Store::open(temp_db("switch-ok")).await.unwrap();
        store.create_session("old", "/tmp", "mock").await.unwrap();
        store.create_session("new", "/tmp", "mock").await.unwrap();
        let now = 1_000_000i64;
        assert_eq!(
            store.acquire_lease("old", "A", 60_000, now).await.unwrap(),
            LeaseAcquisition::Acquired
        );

        let outcome = switch_session_lease(&store, "old", "new", "A", 60_000, now + 1_000).await;
        assert_eq!(outcome, Ok(true));
        assert!(!store.lease_live("old", "A", now + 1_000).await.unwrap());
        assert!(store.lease_live("new", "A", now + 1_000).await.unwrap());
    }

    /// C4: the best-effort release of the old lease does not fail the
    /// switch — here the old lease has been retaken by B just before the
    /// release (0 rows deleted); the new lease remains alive and B's
    /// orphan row will wait for its TTL.
    ///
    /// Coverage limit: only the `Ok(false)` sub-case is injectable here;
    /// the `Err(e)` sub-case (store error on release) would require
    /// fault-injection on the store — it follows the same code (stderr log
    /// + `Ok(true)`, never a switch failure).
    #[tokio::test]
    async fn a_failed_release_does_not_fail_the_switch() {
        let store = Store::open(temp_db("switch-release")).await.unwrap();
        store.create_session("old", "/tmp", "mock").await.unwrap();
        store.create_session("new", "/tmp", "mock").await.unwrap();
        let now = 1_000_000i64;
        assert_eq!(
            store.acquire_lease("old", "A", 60_000, now).await.unwrap(),
            LeaseAcquisition::Acquired
        );
        // B retakes the old session (expired lease) after A's acquisition
        // of the new one but before its best-effort release.
        assert_eq!(
            store
                .acquire_lease("new", "A", 60_000, now + 1_000)
                .await
                .unwrap(),
            LeaseAcquisition::Acquired
        );
        assert_eq!(
            store
                .acquire_lease("old", "B", 60_000, now + 60_000 + 1)
                .await
                .unwrap(),
            LeaseAcquisition::Acquired
        );

        let outcome =
            switch_session_lease(&store, "old", "new", "A", 60_000, now + 60_000 + 1).await;
        assert_eq!(outcome, Ok(true));
        // The switch held despite the release failure (old lease held by B).
        assert!(
            store
                .lease_live("new", "A", now + 60_000 + 1)
                .await
                .unwrap()
        );
        assert!(
            store
                .lease_live("old", "B", now + 60_000 + 1)
                .await
                .unwrap()
        );
    }

    #[test]
    fn engine_events_are_translated_into_actions() {
        assert_eq!(
            to_action(EngineEvent::TextDelta("a".to_owned())),
            Action::TextDelta("a".to_owned())
        );
        assert_eq!(
            to_action(EngineEvent::Usage {
                input_tokens: 5,
                output_tokens: 6,
            }),
            Action::Usage {
                input: 5,
                output: 6
            }
        );
        assert_eq!(
            to_action(EngineEvent::ToolCallFinished {
                id: "c1".to_owned(),
                status: nexum_core::ToolStatus::Denied,
                output: "refusé".to_owned(),
            }),
            Action::ToolFinished {
                id: "c1".to_owned(),
                status: nexum_core::ToolStatus::Denied,
                output: "refusé".to_owned()
            }
        );
        assert!(matches!(
            to_action(EngineEvent::Compacted {
                trigger: "auto".to_owned(),
                input_tokens: 900,
                summary: String::new(),
                retained: 4,
            }),
            Action::Note(_)
        ));
    }

    /// C26: lease loss is signalled as a dedicated `Action::LeaseLost`
    /// (and not a generic note); the other outcomes keep the existing
    /// behavior.
    #[test]
    fn lease_loss_is_signalled_as_a_dedicated_action() {
        assert_eq!(
            outcome_to_action(Err(EngineError::LeaseLost)),
            Action::LeaseLost
        );
        // Another engine error remains a generic turn end.
        assert_eq!(
            outcome_to_action(Err(EngineError::Other("boom".to_owned()))),
            Action::TurnFinished {
                detail: "[erreur moteur : boom]".to_owned()
            }
        );
        // A normal end carries no note.
        assert_eq!(
            outcome_to_action(Ok(StopReason::EndTurn)),
            Action::TurnFinished {
                detail: String::new()
            }
        );
    }

    #[tokio::test]
    async fn a_permission_is_published_then_resolved_by_its_sequence() {
        let (tx, mut rx) = mpsc::unbounded_channel::<Action>();
        let ask = TuiAsk::new(tx);
        let shared = Arc::new(ask);
        let gate: Arc<dyn PermissionAsk> = shared.clone();
        let call = ToolCall {
            id: "c1".to_owned(),
            name: "shell".to_owned(),
            arguments: serde_json::Value::Null,
            kind: nexum_core::ToolKind::Execute,
            mutates: true,
            title: "cargo test".to_owned(),
        };

        let pending = gate.ask(&call, "shell", "cargo test");
        let published = rx.recv().await;
        assert_eq!(
            published,
            Some(Action::PermAsked {
                seq: 0,
                tool: "shell".to_owned(),
                title: "cargo test".to_owned(),
                target: "shell · cargo test".to_owned(),
            })
        );
        shared.resolve(0, PermissionDecision::AllowOnce);
        assert_eq!(pending.await, PermissionDecision::AllowOnce);
    }

    /// C1: two concurrent requests live side by side; resolving the first
    /// does not reach the second; `deny_all_pending` resolves the rest as
    /// Deny and a new `ask` works afterwards (table emptied).
    #[tokio::test]
    async fn concurrent_asks_resolve_independently_and_deny_all_covers_the_rest() {
        let (tx, mut rx) = mpsc::unbounded_channel::<Action>();
        let shared = Arc::new(TuiAsk::new(tx));
        let gate: Arc<dyn PermissionAsk> = shared.clone();
        let call = ToolCall {
            id: "c1".to_owned(),
            name: "shell".to_owned(),
            arguments: serde_json::Value::Null,
            kind: nexum_core::ToolKind::Execute,
            mutates: true,
            title: "cargo test".to_owned(),
        };

        let first = gate.ask(&call, "shell", "a");
        let mut second = gate.ask(&call, "shell", "b");
        // The publication order on the channel is the order of the seqs.
        assert_eq!(
            rx.recv().await,
            Some(Action::PermAsked {
                seq: 0,
                tool: "shell".to_owned(),
                title: "cargo test".to_owned(),
                target: "shell · a".to_owned(),
            })
        );
        assert_eq!(
            rx.recv().await,
            Some(Action::PermAsked {
                seq: 1,
                tool: "shell".to_owned(),
                title: "cargo test".to_owned(),
                target: "shell · b".to_owned(),
            })
        );

        shared.resolve(0, PermissionDecision::AllowOnce);
        assert_eq!(first.await, PermissionDecision::AllowOnce);

        // The second is not resolved by the first's answer: it is only
        // resolved on the deny-all (delayed to leave a race window).
        let denier = {
            let shared = Arc::clone(&shared);
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                shared.deny_all_pending();
            })
        };
        let raced = tokio::time::timeout(Duration::from_millis(20), &mut second).await;
        assert!(
            raced.is_err(),
            "le second ask ne doit pas être résolu par le premier : {raced:?}"
        );
        assert_eq!(second.await, PermissionDecision::Deny);
        let _ = denier.await;

        // Table emptied: a new ask is published and resolvable normally.
        let third = gate.ask(&call, "shell", "c");
        assert!(matches!(
            rx.recv().await,
            Some(Action::PermAsked { seq: 2, .. })
        ));
        shared.resolve(2, PermissionDecision::AllowOnce);
        assert_eq!(third.await, PermissionDecision::AllowOnce);
    }

    #[tokio::test]
    async fn a_dropped_loop_means_deny() {
        let (tx, rx) = mpsc::unbounded_channel::<Action>();
        let ask = TuiAsk::new(tx);
        drop(rx);
        let call = ToolCall {
            id: "c1".to_owned(),
            name: "shell".to_owned(),
            arguments: serde_json::Value::Null,
            kind: nexum_core::ToolKind::Execute,
            mutates: true,
            title: "ls".to_owned(),
        };
        let decision = PermissionAsk::ask(&ask, &call, "shell", "ls").await;
        assert_eq!(decision, PermissionDecision::Deny);
    }

    // -------------------------------------------------------------------
    // C38-tui: poisoned locks — recovery without unsafe.
    //
    // Simulated poisoning (without unsafe): a thread takes the lock of a
    // mutex held by an `Arc` then panics; the join waits for the end and
    // the lock remains held by the test's Arc.
    // -------------------------------------------------------------------

    /// C38-tui: the pending requests lock, poisoned then recovered —
    /// `ask()` publishes and `resolve()` resolves normally,
    /// `deny_all_pending` drains without error (guard recovered by
    /// [`unpoison`], warn traced).
    #[tokio::test]
    async fn tui_ask_survives_poisoned_pending_lock() {
        let (tx, mut rx) = mpsc::unbounded_channel::<Action>();
        let shared = Arc::new(TuiAsk::new(tx));
        let h = {
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || {
                let _guard = shared.pending.lock().unwrap();
                panic!("empoisonnement simulé");
            })
        };
        let _ = h.join();
        assert!(
            shared.pending.lock().is_err(),
            "le verrou des demandes doit être empoisonné"
        );

        let gate: Arc<dyn PermissionAsk> = shared.clone();
        let call = ToolCall {
            id: "c1".to_owned(),
            name: "shell".to_owned(),
            arguments: serde_json::Value::Null,
            kind: nexum_core::ToolKind::Execute,
            mutates: true,
            title: "tâche".to_owned(),
        };
        let pending = gate.ask(&call, "shell", "cible");
        assert!(matches!(
            rx.recv().await,
            Some(Action::PermAsked { seq: 0, .. })
        ));
        shared.resolve(0, PermissionDecision::AllowOnce);
        assert_eq!(pending.await, PermissionDecision::AllowOnce);
        // The drain on the recovered guard fails nothing (empty table).
        shared.deny_all_pending();
    }

    /// C38-tui: `lock_current` recovers the VALUE of a poisoned lock —
    /// never an empty string that would skip the renew/release.
    #[test]
    fn lock_current_recovers_poisoned_guard() {
        let m = Arc::new(Mutex::new("s-1".to_owned()));
        let h = {
            let m = Arc::clone(&m);
            std::thread::spawn(move || {
                let _guard = m.lock().unwrap();
                panic!("empoisonnement simulé");
            })
        };
        let _ = h.join();
        assert!(m.lock().is_err(), "le verrou doit être empoisonné");
        assert_eq!(lock_current(&m), "s-1");
    }

    /// C38-tui: renew/release invariant — an empty identifier yields
    /// `None` (skip, never a store call on `""`), a normal identifier
    /// passes through unchanged.
    #[test]
    fn renew_target_skips_empty_session_id() {
        assert_eq!(renew_target(&Mutex::new(String::new())), None);
        assert_eq!(
            renew_target(&Mutex::new("s-2".to_owned())),
            Some("s-2".to_owned())
        );
    }

    /// C38-tui: `set_current` writes through a poisoned lock (guard
    /// recovered) — the heartbeat then follows the right session.
    #[test]
    fn set_current_writes_through_poisoned_lock() {
        let m = Arc::new(Mutex::new("old".to_owned()));
        let h = {
            let m = Arc::clone(&m);
            std::thread::spawn(move || {
                let _guard = m.lock().unwrap();
                panic!("empoisonnement simulé");
            })
        };
        let _ = h.join();
        set_current(&m, "new".to_owned());
        assert_eq!(lock_current(&m), "new");
    }
}
