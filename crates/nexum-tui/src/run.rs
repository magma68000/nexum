//! Boucle événementielle de la TUI (backlog NX-117) : terminal, clavier,
//! moteur, store et permissions.
//!
//! Deux files convergent vers le réducteur : les touches (fil dédié qui lit
//! crossterm en bloquant) et les actions du moteur (pont d'événements du
//! tour, permissions).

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
    ModelProvider, PermissionAsk, PermissionDecision, PermissionGate, Registry, StopReason, Store,
    ToolCall, TurnConfig, TurnEngine, context_block, lease_heartbeat, lease_ttl_ms, now_ms,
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

/// Fréquence de réveil de la boucle quand rien ne se passe.
const TICK: Duration = Duration::from_millis(250);
/// Durée d'affichage d'un message éphémère.
const NOTICE_LIFETIME: Duration = Duration::from_secs(4);
/// Fenêtre pendant laquelle un deuxième Ctrl+C quitte.
const DOUBLE_CTRL_C: Duration = Duration::from_millis(1500);
/// Attente maximale de l'arrêt propre du tour à la sortie.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// Sortie d'un traitement : continuer, ou quitter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flow {
    /// Rester dans la boucle.
    Continue,
    /// Quitter l'application.
    Break,
}

/// Voie de permission de la TUI : publie la demande sur le canal d'actions
/// (panneau `y`/`n`) et attend la décision de l'utilisateur.
pub struct TuiAsk {
    tx: mpsc::UnboundedSender<Action>,
    seq: AtomicU64,
    pending: Mutex<HashMap<u64, oneshot::Sender<PermissionDecision>>>,
}

impl TuiAsk {
    /// Construit la voie ; `tx` est le canal d'actions de la boucle.
    #[must_use]
    pub fn new(tx: mpsc::UnboundedSender<Action>) -> Self {
        Self {
            tx,
            seq: AtomicU64::new(0),
            pending: Mutex::new(HashMap::new()),
        }
    }

    /// Transmet `decision` à la demande de séquence `seq`.
    pub fn resolve(&self, seq: u64, decision: PermissionDecision) {
        if let Some(sender) = self.lock().remove(&seq) {
            let _ = sender.send(decision);
        }
    }

    /// Résout **toutes** les demandes vivantes par un refus. La table est la
    /// source de vérité des demandes vivantes : l'appeler sur tout chemin de
    /// sortie du tour (fin, annulation, drain, quit) garantit qu'aucun
    /// oneshot ne reste suspendu à jamais (C1).
    pub fn deny_all_pending(&self) {
        for (_, sender) in self.lock().drain() {
            let _ = sender.send(PermissionDecision::Deny);
        }
    }

    /// Table des demandes en attente (verrou récupéré même si empoisonné ;
    /// le poison est tracé par [`unpoison`]).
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
        // Le verrou est tenu sur l'insertion ET la publication : l'ordre des
        // seq sur le canal d'actions est l'ordre des seq dans la table
        // (l'affichage suit la table). Unbounded send ne bloque jamais.
        let mut pending = self.lock();
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        pending.insert(seq, sender);
        let asked = Action::PermAsked {
            seq,
            tool: call.name.clone(),
            title: call.title.clone(),
            target: format!("{scope} · {target}"),
        };
        // Boucle disparue : personne ne répondra, on refuse tout de suite.
        if self.tx.send(asked).is_err() {
            pending.remove(&seq);
            return Box::pin(async move { PermissionDecision::Deny });
        }
        drop(pending);
        Box::pin(async move { receiver.await.unwrap_or(PermissionDecision::Deny) })
    }
}

/// Réponse automatique aux permissions (mode `--allow` des tests et evals).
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

/// Écran alternatif et mode brut, rendus au terminal à la sortie.
struct TerminalGuard;

impl TerminalGuard {
    /// Passe le terminal en mode brut et en écran alternatif.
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

/// Application TUI prête à démarrer.
pub struct Tui {
    store: Store,
    provider: Arc<dyn ModelProvider>,
    tools: Arc<Registry>,
    model: String,
    cwd: PathBuf,
    budgets: Budgets,
    theme: Theme,
    allow: bool,
    /// Identité du processus (lease de session, NX-FU-01) ; `None` = pas de
    /// lease (tests, compat).
    owner: Option<String>,
}

impl Tui {
    /// Construit l'application sur un store, un provider et un registre
    /// d'outils existants.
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

    /// Plafonds de chaque tour (défaut : [`Budgets::default`]).
    #[must_use]
    pub fn with_budgets(mut self, budgets: Budgets) -> Self {
        self.budgets = budgets;
        self
    }

    /// Thème initial (défaut : [`Theme::Dark`]).
    #[must_use]
    pub fn with_theme(mut self, theme: Theme) -> Self {
        self.theme = theme;
        self
    }

    /// Autorise automatiquement les permissions (mode `--allow`).
    #[must_use]
    pub fn with_allow(mut self, allow: bool) -> Self {
        self.allow = allow;
        self
    }

    /// Identité du processus qui détient les sessions (lease, NX-FU-01) : la
    /// session est acquise avant le passage en mode brut, renouvelée par un
    /// heartbeat et libérée à la sortie.
    #[must_use]
    pub fn with_owner(mut self, owner: String) -> Self {
        self.owner = Some(owner);
        self
    }

    /// Démarre la TUI ; rend la main quand l'utilisateur quitte.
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
        // NX-FU-01 : la session est détenue sous lease AVANT le passage en
        // mode brut (un échec d'acquisition ne doit jamais laisser le
        // terminal en raw mode).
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

        // NX-FU-01 : sur tout chemin de sortie post-acquisition, le lease est
        // libéré (les échecs terminal ci-dessous y compris).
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
        // Heartbeat de renouvellement du lease (NX-FU-01), avant la boucle.
        let hb = if let Some(owner) = owner.as_ref() {
            let current = Arc::clone(&current_session);
            // C38-tui : garde récupérée même empoisonnée ; sid vide → liste
            // vide (rien n'est renouvelé ce tick plutôt qu'un renew sur `""`).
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
                    // Horloge réelle : l'injection n'est utile qu'aux tests du store (C6).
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
        // NX-FU-01 : sortie (le tour en cours a été annulé et drainé dans
        // `event_loop`) → stop du heartbeat + libération du lease.
        if let Some(hb) = hb {
            hb.abort();
        }
        if let Some(owner) = &app.owner {
            // C38-tui : garde récupérée même empoisonnée ; sid vide → skip
            // (invariant : jamais de release avec un identifiant vide, qui
            // ne ferait rien et laisserait fuir le lease jusqu'au TTL).
            if let Some(sid) = renew_target(&app.current_session) {
                let _ = app.store.release_lease(&sid, owner).await;
            }
        }
        let _ = term.show_cursor();
        drop(term);
        drop(guard);
        Ok(code)
    }

    /// NX-FU-01 : libère le lease de la session (best effort, chemins
    /// d'erreur avant la boucle).
    async fn release_lease(store: &Store, owner: &Option<String>, session: &str) {
        if let Some(owner) = owner {
            let _ = store.release_lease(session, owner).await;
        }
    }
}

/// État vivant de la boucle : le réducteur, le moteur et ce qui les relie.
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
    /// Identité du processus (lease, NX-FU-01) ; `None` = pas de lease.
    owner: Option<String>,
    /// Session courante partagée avec le heartbeat (suit les `/clear`).
    current_session: Arc<Mutex<String>>,
}

impl App {
    /// Boucle principale : dessine quand l'état change, traite les touches et
    /// les actions, expire les messages éphémères.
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
                    // Fil clavier arrêté (entrée du terminal fermée) : comme un
                    // EOF sur le REPL, on quitte.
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
        // Un tour en cours (ou des demandes en vol) : tout est refusé et
        // annulé, puis le moteur a le temps d'écrire les statuts finaux.
        if self.state.turn == TurnPhase::Running || !self.state.pending_perms.is_empty() {
            self.ask.deny_all_pending();
            if let Some(cancel) = &self.cancel {
                cancel.cancel();
            }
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

    /// Une touche : gère le double Ctrl+C, puis traduit et applique.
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

    /// Applique une action au réducteur et exécute la commande renvoyée.
    async fn dispatch(&mut self, action: Action) -> Flow {
        // Pass de réparation (C1) : des demandes publiées « en vol » peuvent
        // arriver après un deny-all initial (annulation, drain). Tout signal
        // d'arrêt du tour repasse un deny-all — les oneshots correspondants
        // sont résolus en refus et ne suspendent plus le moteur.
        if matches!(action, Action::TurnFinished { .. } | Action::LeaseLost) {
            self.ask.deny_all_pending();
        }
        let command = reduce(&mut self.state, action);
        // L'armement est inconditionnel : des actions sans commande posent
        // une notice (Notice, ContextWarning, CtrlCIdle) qui doit expirer
        // elle aussi — sans cela, elle resterait affichée indéfiniment.
        self.arm_notice();
        let Some(command) = command else {
            return Flow::Continue;
        };
        match command {
            Command::StartTurn(text) => self.start_turn(text),
            Command::CancelTurn => {
                if let Some(cancel) = &self.cancel {
                    cancel.cancel();
                }
                // L'annulation est un chemin de sortie du tour : aucune
                // demande vivante ne doit y survivre (no-op si la file était
                // déjà vide dans le réducteur).
                self.ask.deny_all_pending();
            }
            Command::PermRespond { seq, decision } => self.ask.resolve(seq, decision),
            Command::PermDenyAll => {
                // Venu du réducteur (annulation avec demandes affichées) :
                // refuser toutes les demandes ET interrompre le tour.
                self.ask.deny_all_pending();
                if let Some(cancel) = &self.cancel {
                    cancel.cancel();
                }
            }
            Command::CreateSession => {
                let old = self.session.clone();
                match new_session(&self.store, &self.model, &self.cwd).await {
                    Ok(session) => match self.owner.as_deref() {
                        Some(owner) => {
                            // NX-FU-01 : acquérir le nouveau AVANT de libérer
                            // l'ancien ; à l'échec, conserver l'ancienne
                            // session (jamais de demi-état sans lease). Les
                            // mises à jour d'état ne se font qu'au succès.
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
                                    // C38-tui : garde récupérée même
                                    // empoisonnée — un échec silencieux ici
                                    // ferait renouveler le MAUVAIS lease.
                                    set_current(&self.current_session, self.session.clone());
                                    // Session re-créée sous lease : un éventuel
                                    // drapeau de perte est purgé (C26).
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
                            // Même sans lease, la session est re-créée : le
                            // drapeau de perte est purgé (C26).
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
        // Les commandes posent aussi des notices pendant leur exécution
        // (ex. `note("nouvelle conversation")` de la création de session) :
        // elles sont armées au même titre.
        self.arm_notice();
        Flow::Continue
    }

    /// Arme ou désarme le minuteur d'expiration de la notice courante : toute
    /// notice affichée repart avec son propre délai, une notice déjà armée
    /// n'est pas re-datée.
    fn arm_notice(&mut self) {
        if self.state.notice.is_none() {
            self.notice_at = None;
        } else if self.notice_at.is_none() {
            self.notice_at = Some(Instant::now());
        }
    }

    /// Affiche un message éphémère.
    fn note(&mut self, text: impl Into<String>) {
        reduce(&mut self.state, Action::Notice(text.into()));
    }

    /// Efface le message éphémère périmé ; `true` si l'écran a changé.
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

    /// Lance un tour : le pont d'événements et le tour lui-même tournent en
    /// tâches ; la fin de tour remonte par le canal d'actions.
    fn start_turn(&mut self, text: String) {
        reduce(&mut self.state, Action::TurnStarted);
        let cfg = TurnConfig {
            session_id: self.session.clone(),
            turn_id: format!("t-{}", uuid::Uuid::new_v4().simple()),
            system_prompt: crate::SYSTEM_PROMPT.to_owned(),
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
            // Événements déjà émis au moment où le tour s'est terminé.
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
                // Panique/arrêt de la tâche : fin générique (comportement
                // existant), le cas moteur est traduit par `outcome_to_action`.
                Ok(inner) => outcome_to_action(inner),
                Err(e) => Action::TurnFinished {
                    detail: format!("[erreur interne : {e}]"),
                },
            };
            let _ = tx.send(action);
        });
        self.cancel = Some(cancel);
    }

    /// Écran `/context` : bloc injecté au modèle, puis budget.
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

    /// Écran `/usage` : modèle, budgets, consommation.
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

    /// Ligne de budget de la session courante.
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

/// Crée une session dans le store et renvoie son identifiant.
async fn new_session(store: &Store, model: &str, cwd: &Path) -> Result<String, String> {
    let id = format!("s-{}", uuid::Uuid::new_v4().simple());
    store
        .create_session(&id, cwd.to_str().unwrap_or("."), model)
        .await
        .map_err(|e| format!("création de session : {e}"))?;
    Ok(id)
}

/// NX-FU-01 : bascule de lease pour `/clear` — acquiert le lease de la
/// nouvelle session **avant** de libérer celui de l'ancienne, pour qu'un
/// échec ne laisse jamais le processus sans lease. Renvoie `Ok(true)` après
/// une bascule réussie (libération de l'ancien best-effort : jamais
/// bloquante — le TTL purge toute ligne orpheline), `Ok(false)` si le nouveau
/// lease est détenu par un autre processus, `Err` si l'acquisition échoue.
/// Dans les deux cas d'échec, l'ancien lease n'est pas touché.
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
            // Libération best-effort : un refus (0 ligne : déjà repris ou
            // supprimé) ou une erreur store est journalisé sur stderr (hors
            // écran alternatif, la TUI n'a pas de sous-système de log) mais
            // ne fait jamais échouer la bascule.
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

/// C38-tui : récupération d'un verrou empoisonné (`PoisonError::into_inner`),
/// avec trace du poison — qui reste un signal de bug.
///
/// Un poison signifie qu'un détenteur a paniqué en tenant le verrou ; la
/// donnée protégée ici (table des demandes en attente, identifiant de session
/// courant) est structurellement auto-valide — un `String` ou une table
/// `seq → oneshot` n'a aucun invariant à rétablir — donc la récupération est
/// le choix correct : propager une erreur ou abandonner transformerait une
/// panique d'un fil en panne durable de la boucle sans rien gagner. Une
/// erreur explicite ne se justifie que pour un état qui peut rester
/// incohérent après la panique (invariants croisés, transaction en cours) —
/// pas le cas ici.
fn unpoison<T>(
    poison: std::sync::PoisonError<std::sync::MutexGuard<'_, T>>,
) -> std::sync::MutexGuard<'_, T> {
    tracing::warn!("verrou empoisonné, garde récupérée");
    poison.into_inner()
}

/// Session courante partagée avec le heartbeat, lue sous verrou (C38-tui) :
/// garde récupérée même empoisonnée ([`unpoison`]).
fn lock_current(cur: &Mutex<String>) -> String {
    cur.lock().unwrap_or_else(unpoison).clone()
}

/// Cible du renew (heartbeat) ou du release (sortie), C38-tui : `None` si
/// l'identifiant récupéré est vide — invariant : ne JAMAIS envoyer un
/// identifiant de session vide au store (un renew/release sur `""` est un
/// no-op silencieux : le heartbeat ne renouvellerait rien, le release
/// laisserait fuir le lease jusqu'au TTL, et un `""` après un `/clear`
/// avorté pourrait faire toucher le mauvais lease).
fn renew_target(cur: &Mutex<String>) -> Option<String> {
    let sid = lock_current(cur);
    if sid.is_empty() {
        tracing::warn!("session courante vide : renouvellement/libération sautés");
        None
    } else {
        Some(sid)
    }
}

/// Remplace la session courante sous verrou (C38-tui, suite à un `/clear`) :
/// garde récupérée même empoisonnée ([`unpoison`]) — un échec silencieux ici
/// ferait renouveler le MAUVAIS lease par le heartbeat.
fn set_current(cur: &Mutex<String>, session: String) {
    let mut guard = cur.lock().unwrap_or_else(unpoison);
    *guard = session;
}

/// Traduit un événement du moteur en action de la boucle.
fn to_action(event: EngineEvent) -> Action {
    match event {
        EngineEvent::TextDelta(text) => Action::TextDelta(text),
        EngineEvent::ToolCallStarted {
            id,
            name,
            title,
            kind,
            raw_input,
        } => Action::ToolStarted {
            id,
            name,
            title,
            kind,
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

/// Traduit l'issue moteur d'un tour en action de fin. `EngineError::LeaseLost`
/// est signalé comme [`Action::LeaseLost`] (note dédiée + drapeau bloquant,
/// NX-FU-01) et non comme une note générique : la session doit être re-créée
/// (`/clear`) avant tout nouveau tour. L'action `LeaseLost` remet le tour à
/// `Idle` elle-même — jamais doublée d'un `TurnFinished`.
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

/// Lit les touches sur un fil dédié et les publie sur `tx` ; s'arrête quand
/// le fanion renvoyé est levé ou le canal fermé.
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

    /// Chemin de base SQLite en tmpdir, unique par appel (style nexum-store).
    fn temp_db(name: &str) -> PathBuf {
        let n = DB_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("nexum-tui-{name}-{}-{n}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        path
    }

    /// C4 : la bascule de lease n'abandonne jamais l'ancien lease avant que
    /// le nouveau soit acquis — si le nouveau est détenu par un autre
    /// processus, l'ancien reste vivant (pas de demi-état sans lease).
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
        // B détient déjà la nouvelle session : la bascule doit échouer.
        assert_eq!(
            store.acquire_lease("new", "B", 60_000, now).await.unwrap(),
            LeaseAcquisition::Acquired
        );

        let outcome = switch_session_lease(&store, "old", "new", "A", 60_000, now + 1_000).await;
        assert_eq!(outcome, Ok(false));
        // L'ancien lease n'a pas été touché.
        assert!(store.lease_live("old", "A", now + 1_000).await.unwrap());
        assert!(store.lease_live("new", "B", now + 1_000).await.unwrap());
    }

    /// C4 : bascule réussie — le nouveau lease est vivant, l'ancien libéré.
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

    /// C4 : la libération best-effort de l'ancien lease ne fait pas échouer
    /// la bascule — ici l'ancien lease a été repris par B juste avant la
    /// libération (0 ligne supprimée) ; le nouveau lease reste vivant et la
    /// ligne orpheline de B attendra son TTL.
    ///
    /// Limite de couverture : seul le sous-cas `Ok(false)` est injectable
    /// ici ; le sous-cas `Err(e)` (erreur store à la libération) exigerait
    /// une fault-injection du store — il suit le même code (log stderr +
    /// `Ok(true)`, jamais d'échec de bascule).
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
        // B reprend l'ancienne session (lease périmé) après l'acquisition du
        // nouveau par A mais avant sa libération best-effort.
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
        // La bascule a tenu malgré l'échec de libération (lease old détenu par B).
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

    /// C26 : la perte de lease est signalée comme `Action::LeaseLost` dédié
    /// (et non une note générique) ; les autres issues gardent le
    /// comportement existant.
    #[test]
    fn lease_loss_is_signalled_as_a_dedicated_action() {
        assert_eq!(
            outcome_to_action(Err(EngineError::LeaseLost)),
            Action::LeaseLost
        );
        // Une autre erreur moteur reste une fin de tour générique.
        assert_eq!(
            outcome_to_action(Err(EngineError::Other("boom".to_owned()))),
            Action::TurnFinished {
                detail: "[erreur moteur : boom]".to_owned()
            }
        );
        // Une fin normale ne porte pas de note.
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

    /// C1 : deux demandes concurrentes vivent côte à côte ; la résolution du
    /// premier n'atteint pas le second ; `deny_all_pending` résout le reste
    /// en Deny et un nouvel `ask` fonctionne ensuite (table vidée).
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
        // L'ordre de publication sur le canal est l'ordre des seq.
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

        // Le second n'est pas résolu par la réponse du premier : il ne l'est
        // qu'au deny-all (retardé pour laisser une fenêtre de course).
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

        // Table vidée : un nouvel ask est publié et résolvable normalement.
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
    // C38-tui : verrous empoisonnés — récupération sans unsafe.
    //
    // Empoisonnement simulé (sans unsafe) : un thread prend le verrou d'un
    // mutex possédé par un `Arc` puis panique ; le join attend la fin et le
    // verrou reste possédé par l'Arc du test.
    // -------------------------------------------------------------------

    /// C38-tui : le verrou des demandes en attente, empoisonné puis récupéré
    /// — `ask()` publie et `resolve()` résout normalement, `deny_all_pending`
    /// draine sans erreur (garde récupérée par [`unpoison`], warn tracé).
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
        // Le drain sur la garde récupérée ne fait rien échouer (table vide).
        shared.deny_all_pending();
    }

    /// C38-tui : `lock_current` récupère la VALEUR d'un verrou empoisonné —
    /// jamais une chaîne vide qui ferait sauter le renew/release.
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

    /// C38-tui : invariant du renew/release — un identifiant vide donne
    /// `None` (skip, jamais de store call sur `""`), un identifiant normal
    /// passe tel quel.
    #[test]
    fn renew_target_skips_empty_session_id() {
        assert_eq!(renew_target(&Mutex::new(String::new())), None);
        assert_eq!(
            renew_target(&Mutex::new("s-2".to_owned())),
            Some("s-2".to_owned())
        );
    }

    /// C38-tui : `set_current` écrit à travers un verrou empoisonné (garde
    /// récupérée) — le heartbeat suit ensuite la bonne session.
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
