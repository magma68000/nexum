//! État de la TUI et réducteur pur (backlog NX-117).
//!
//! Boucle `Action → reduce → Command` : le réducteur est pur (aucune I/O),
//! donc testable sans terminal. L'exécution des commandes (moteur, store,
//! permissions) vit dans [`crate::run`].

use std::collections::VecDeque;

use nexum_core::{PermissionDecision, ToolKind, ToolStatus};

use crate::theme::Theme;

/// Défilement d'un pas (PgUp / PgDn, flèches), en lignes.
const SCROLL_STEP: u16 = 4;

/// Écran superposé (aide, contexte, usage).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Overlay {
    /// Aide : commandes et raccourcis.
    Help,
    /// Contexte injecté au modèle, suivi du budget.
    Context(Vec<String>),
    /// Budgets et consommation.
    Usage(Vec<String>),
}

/// Appel d'outil affiché dans la conversation.
#[derive(Debug, Clone)]
pub struct ToolEntry {
    /// Identifiant stable du moteur (NX-010).
    pub id: String,
    /// Outil invoqué.
    pub name: String,
    /// Titre lisible.
    pub title: String,
    /// Famille (lecture, édition, exécution, requête).
    pub kind: ToolKind,
    /// Arguments bruts (JSON).
    pub raw_input: String,
    /// Statut final ; `None` tant que l'appel est en cours.
    pub status: Option<ToolStatus>,
    /// Sortie (redactée et tronquée par le moteur).
    pub output: String,
    /// Déplié (`Ctrl+O`).
    pub expanded: bool,
}

/// Élément de la conversation, dans l'ordre d'affichage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransItem {
    /// Message utilisateur.
    User(String),
    /// Texte du modèle ; croît pendant le streaming.
    Assistant(String),
    /// Appel d'outil (index dans [`AppState::tools`]).
    Tool(usize),
    /// Note système (raison d'arrêt, erreur, compaction).
    Note(String),
}

/// Demande de permission en attente de réponse.
#[derive(Debug, Clone)]
pub struct PendingPerm {
    /// Séquence croissante : accorde la réponse à la demande.
    pub seq: u64,
    /// Outil invoqué.
    pub tool: String,
    /// Titre lisible.
    pub title: String,
    /// Portée et cible de la permission.
    pub target: String,
}

/// Phase du tour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnPhase {
    /// Aucun tour en cours.
    Idle,
    /// Un tour s'exécute.
    Running,
}

/// État complet de la TUI.
#[derive(Debug, Clone)]
pub struct AppState {
    /// Thème courant.
    pub theme: Theme,
    /// Conversation, dans l'ordre d'affichage.
    pub trans: Vec<TransItem>,
    /// Appels d'outil (référencés par [`TransItem::Tool`]).
    pub tools: Vec<ToolEntry>,
    /// Saisie en cours (multiligne).
    pub input: String,
    /// Lignes remontées depuis le bas de la conversation (0 = bas).
    pub scroll: u16,
    /// Écran superposé ouvert.
    pub overlay: Option<Overlay>,
    /// Permissions en attente de réponse, dans l'ordre de publication
    /// (= ordre des seq) ; le front est la demande affichée et répondue.
    /// Une file évite l'écrasement d'une demande par la suivante, qui
    /// orphelinait son oneshot et bloquait le tour (C1).
    pub pending_perms: VecDeque<PendingPerm>,
    /// Phase du tour.
    pub turn: TurnPhase,
    /// Session perdue (`EngineError::LeaseLost`, NX-FU-01) : aucun nouveau
    /// tour ne démarre tant que le drapeau n'est pas purgé (`/clear`).
    pub lease_lost: bool,
    /// Nom du modèle.
    pub model: String,
    /// Mode d'exécution (`default` ; les modes arrivent avec NX-120).
    pub mode: &'static str,
    /// Tokens d'entrée du dernier appel modèle.
    pub tokens_in: u64,
    /// Tokens de sortie du dernier appel modèle.
    pub tokens_out: u64,
    /// Contexte estimé quand le seuil `warn` est franchi (tokens).
    pub context_est: Option<u64>,
    /// Seuil `warn` franchi (tokens).
    pub context_warn: Option<u64>,
    /// Message éphémère (ligne au-dessus de la saisie).
    pub notice: Option<String>,
}

impl AppState {
    /// État initial : conversation vide, aucun tour.
    #[must_use]
    pub fn new(model: String, theme: Theme) -> Self {
        Self {
            theme,
            trans: Vec::new(),
            tools: Vec::new(),
            input: String::new(),
            scroll: 0,
            overlay: None,
            pending_perms: VecDeque::new(),
            turn: TurnPhase::Idle,
            lease_lost: false,
            model,
            mode: "default",
            tokens_in: 0,
            tokens_out: 0,
            context_est: None,
            context_warn: None,
            notice: None,
        }
    }

    /// `true` si la saisie au clavier modifie le champ de texte (aucun tour,
    /// aucune permission en attente, aucun écran superposé).
    fn can_edit(&self) -> bool {
        self.turn == TurnPhase::Idle && self.pending_perms.is_empty() && self.overlay.is_none()
    }

    /// Retire le bloc de texte du modèle s'il est encore vide : un appel
    /// d'outil ou une fin de tour prend sa place dans la conversation.
    fn drop_empty_assistant(&mut self) {
        if matches!(self.trans.last(), Some(TransItem::Assistant(t)) if t.is_empty()) {
            self.trans.pop();
        }
    }
}

/// Action de la boucle événementielle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Caractère ajouté à la saisie.
    Char(char),
    /// Retour arrière en fin de saisie.
    Backspace,
    /// Saut de ligne dans la saisie (Maj+Entrée, Ctrl+J).
    Newline,
    /// Saut de ligne dans la saisie : le `\` final est retiré.
    BackslashNewline,
    /// Vider la saisie (Échap, Ctrl+C).
    ClearInput,
    /// Envoyer la saisie (Entrée).
    Submit,
    /// Un tour démarre.
    TurnStarted,
    /// Fragment de texte du modèle.
    TextDelta(String),
    /// Début d'un appel d'outil.
    ToolStarted {
        /// Identifiant stable.
        id: String,
        /// Outil invoqué.
        name: String,
        /// Titre lisible.
        title: String,
        /// Famille.
        kind: ToolKind,
        /// Arguments bruts (JSON).
        raw_input: String,
    },
    /// Fin d'un appel d'outil.
    ToolFinished {
        /// Identifiant stable.
        id: String,
        /// Statut final.
        status: ToolStatus,
        /// Sortie (redactée et tronquée).
        output: String,
    },
    /// Compteur de tokens du dernier appel modèle.
    Usage {
        /// Tokens d'entrée.
        input: u64,
        /// Tokens de sortie.
        output: u64,
    },
    /// Le contexte a franchi le seuil `warn`.
    ContextWarning {
        /// Contexte estimé (tokens).
        estimated: u64,
        /// Seuil `warn` (tokens).
        warn: u64,
    },
    /// Un tour se termine ; `detail` est vide pour une fin normale.
    TurnFinished {
        /// Note affichée dans la conversation (raison d'arrêt, erreur).
        detail: String,
    },
    /// La propriété de la session est perdue (lease expiré ou repris,
    /// NX-FU-01) : le tour est abandonné, un nouveau tour échouerait pareil —
    /// `/clear` (nouvelle session) est la sortie.
    LeaseLost,
    /// Le drapeau [`AppState::lease_lost`] est purgé, émis après un
    /// `CreateSession` réussi.
    ClearLeaseLost,
    /// Note ajoutée à la conversation (compaction).
    Note(String),
    /// Le moteur demande une permission : panneau `y`/`n`.
    PermAsked {
        /// Séquence croissante.
        seq: u64,
        /// Outil invoqué.
        tool: String,
        /// Titre lisible.
        title: String,
        /// Portée et cible.
        target: String,
    },
    /// Réponse à la permission en attente.
    PermAnswered {
        /// Séquence de la permission répondue.
        seq: u64,
        /// Décision.
        decision: PermissionDecision,
    },
    /// Interrompre le tour (Échap, Ctrl+C) ; au repos, vide la saisie.
    CancelTurn,
    /// Ctrl+C au repos et saisie vide : la boucle décide de quitter ou non.
    CtrlCIdle,
    /// Déplier ou replier le dernier appel d'outil (Ctrl+O).
    ToggleTool,
    /// Ouvrir un écran superposé.
    OpenOverlay(Overlay),
    /// Fermer l'écran superposé.
    CloseOverlay,
    /// Remonter dans la conversation.
    ScrollUp,
    /// Descendre dans la conversation.
    ScrollDown,
    /// Revenir en bas de la conversation.
    ScrollBottom,
    /// Afficher un message éphémère.
    Notice(String),
    /// Effacer le message éphémère.
    ClearNotice,
    /// Quitter l'application.
    Exit,
}

/// Effet à exécuter par la boucle événementielle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Lancer un tour avec le texte donné.
    StartTurn(String),
    /// Annuler le tour en cours.
    CancelTurn,
    /// Créer une nouvelle session (`/clear`).
    CreateSession,
    /// Afficher le contexte injecté et le budget (`/context`).
    ShowContext,
    /// Afficher les budgets et la consommation (`/usage`).
    ShowUsage,
    /// Transmettre la décision à la demande de séquence `seq`.
    PermRespond {
        /// Séquence de la permission répondue.
        seq: u64,
        /// Décision.
        decision: PermissionDecision,
    },
    /// Refuser toutes les demandes vivantes (émis quand une annulation vide
    /// la file : chaque oneshot correspondant est résolu par la boucle).
    PermDenyAll,
    /// Quitter l'application.
    ExitApp,
}

/// Réducteur pur : applique `action` à `state` et renvoie l'effet à exécuter
/// (`None` quand l'action n'a que des effets d'état).
pub fn reduce(state: &mut AppState, action: Action) -> Option<Command> {
    let can_edit = state.can_edit();
    match action {
        Action::Char(c) if can_edit => {
            state.input.push(c);
            state.scroll = 0;
            None
        }
        Action::Backspace if can_edit => {
            state.input.pop();
            None
        }
        Action::Newline if can_edit => {
            state.input.push('\n');
            state.scroll = 0;
            None
        }
        Action::BackslashNewline if can_edit => {
            state.input.pop();
            state.input.push('\n');
            state.scroll = 0;
            None
        }
        Action::Char(_) | Action::Backspace | Action::Newline | Action::BackslashNewline => None,
        Action::ClearInput => {
            state.input.clear();
            None
        }
        Action::Submit => submit(state),
        Action::TurnStarted => {
            state.turn = TurnPhase::Running;
            // Défense en profondeur : un tour ne peut démarrer qu'après une
            // session re-créée, le drapeau de perte de lease est purgé.
            state.lease_lost = false;
            state.trans.push(TransItem::Assistant(String::new()));
            state.scroll = 0;
            state.notice = None;
            None
        }
        Action::TextDelta(delta) => {
            match state.trans.last_mut() {
                Some(TransItem::Assistant(text)) => text.push_str(&delta),
                _ => state.trans.push(TransItem::Assistant(delta)),
            }
            state.scroll = 0;
            None
        }
        Action::ToolStarted {
            id,
            name,
            title,
            kind,
            raw_input,
        } => {
            state.drop_empty_assistant();
            let index = state.tools.len();
            state.tools.push(ToolEntry {
                id,
                name,
                title,
                kind,
                raw_input,
                status: None,
                output: String::new(),
                expanded: false,
            });
            state.trans.push(TransItem::Tool(index));
            state.scroll = 0;
            None
        }
        Action::ToolFinished { id, status, output } => {
            if let Some(entry) = state.tools.iter_mut().find(|t| t.id == id) {
                entry.status = Some(status);
                entry.output = output;
            }
            None
        }
        Action::Usage { input, output } => {
            state.tokens_in = input;
            state.tokens_out = output;
            None
        }
        Action::ContextWarning { estimated, warn } => {
            state.context_est = Some(estimated);
            state.context_warn = Some(warn);
            state.notice = Some(format!("contexte : seuil warn franchi, {estimated} tokens"));
            None
        }
        Action::TurnFinished { detail } => {
            state.turn = TurnPhase::Idle;
            // Fin de tour : toute demande encore en file est morte (la
            // boucle résout ses oneshots en refus au même signal).
            state.pending_perms.clear();
            state.drop_empty_assistant();
            if !detail.is_empty() {
                state.trans.push(TransItem::Note(detail));
            }
            state.scroll = 0;
            None
        }
        Action::LeaseLost => {
            state.turn = TurnPhase::Idle;
            state.pending_perms.clear();
            state.drop_empty_assistant();
            state.lease_lost = true;
            state.trans.push(TransItem::Note(
                "session perdue : lease expiré ou repris par un autre processus — \
                 /clear pour une nouvelle conversation"
                    .to_owned(),
            ));
            state.scroll = 0;
            None
        }
        Action::ClearLeaseLost => {
            state.lease_lost = false;
            None
        }
        Action::Note(text) => {
            state.trans.push(TransItem::Note(text));
            state.scroll = 0;
            None
        }
        Action::PermAsked {
            seq,
            tool,
            title,
            target,
        } => {
            // File : une demande n'écrase jamais la précédente (l'oneshot de
            // la demande écrasée ne serait jamais résolu et bloquerait le
            // tour — C1).
            state.pending_perms.push_back(PendingPerm {
                seq,
                tool,
                title,
                target,
            });
            None
        }
        Action::PermAnswered { seq, decision } => {
            // Seul le front est répondable (ordre d'affichage = ordre des
            // seq) : une réponse périmée est ignorée.
            if state.pending_perms.front().is_some_and(|p| p.seq == seq) {
                state.pending_perms.pop_front();
                Some(Command::PermRespond { seq, decision })
            } else {
                None
            }
        }
        Action::CancelTurn => {
            if !state.pending_perms.is_empty() {
                // Des demandes affichées : elles sortent toutes de la file et
                // la boucle résoudra leurs oneshots en refus — la navigation
                // globale (Échap, Ctrl+C) n'est jamais capturée.
                state.pending_perms.clear();
                Some(Command::PermDenyAll)
            } else if state.turn == TurnPhase::Running {
                Some(Command::CancelTurn)
            } else {
                state.input.clear();
                None
            }
        }
        Action::CtrlCIdle => {
            state.notice = Some("Ctrl+C une deuxième fois pour quitter".to_owned());
            None
        }
        Action::ToggleTool => {
            if let Some(last) = state.tools.last_mut() {
                last.expanded = !last.expanded;
            }
            state.scroll = 0;
            None
        }
        Action::OpenOverlay(overlay) => {
            state.overlay = Some(overlay);
            state.notice = None;
            None
        }
        Action::CloseOverlay => {
            state.overlay = None;
            None
        }
        Action::ScrollUp => {
            state.scroll = state.scroll.saturating_add(SCROLL_STEP);
            None
        }
        Action::ScrollDown => {
            state.scroll = state.scroll.saturating_sub(SCROLL_STEP);
            None
        }
        Action::ScrollBottom => {
            state.scroll = 0;
            None
        }
        Action::Notice(text) => {
            state.notice = Some(text);
            None
        }
        Action::ClearNotice => {
            state.notice = None;
            None
        }
        Action::Exit => Some(Command::ExitApp),
    }
}

/// Applique `Submit` : commande `/` ou lancement d'un tour.
fn submit(state: &mut AppState) -> Option<Command> {
    if state.overlay.is_some() {
        state.overlay = None;
        return None;
    }
    if state.turn == TurnPhase::Running {
        state.notice = Some("tour en cours — Échap pour interrompre".to_owned());
        return None;
    }
    let text = state.input.trim().to_owned();
    if text.is_empty() {
        return None;
    }
    state.input.clear();
    state.scroll = 0;
    state.notice = None;
    if let Some(cmd) = text.strip_prefix('/') {
        return slash_command(state, cmd.trim());
    }
    if state.lease_lost {
        // Session perdue : tout tour échouerait au contrôle de lease (NX-FU-01).
        // Les commandes slash restent accessibles, un prompt ne démarre rien.
        state.notice = Some(
            "tour impossible : session perdue — /clear pour une nouvelle conversation".to_owned(),
        );
        return None;
    }
    state.trans.push(TransItem::User(text.clone()));
    Some(Command::StartTurn(text))
}

/// Applique une commande `/` (la saisie est déjà vidée).
fn slash_command(state: &mut AppState, cmd: &str) -> Option<Command> {
    match cmd {
        "help" | "?" => {
            state.overlay = Some(Overlay::Help);
            None
        }
        "context" => Some(Command::ShowContext),
        "usage" => Some(Command::ShowUsage),
        "theme" => {
            state.theme = state.theme.next();
            state.notice = Some(format!("thème : {}", state.theme.as_str()));
            None
        }
        "clear" => {
            state.trans.clear();
            state.tools.clear();
            state.tokens_in = 0;
            state.tokens_out = 0;
            state.context_est = None;
            state.context_warn = None;
            Some(Command::CreateSession)
        }
        "exit" | "quit" => Some(Command::ExitApp),
        other => {
            state.notice = Some(format!("commande inconnue : /{other} — /help les liste"));
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> AppState {
        AppState::new("mock".to_owned(), Theme::Dark)
    }

    fn type_text(state: &mut AppState, text: &str) {
        for c in text.chars() {
            reduce(state, Action::Char(c));
        }
    }

    fn start_tool(state: &mut AppState, id: &str) {
        reduce(
            state,
            Action::ToolStarted {
                id: id.to_owned(),
                name: "fs".to_owned(),
                title: "read a.txt".to_owned(),
                kind: ToolKind::Read,
                raw_input: "{\"op\":\"read\"}".to_owned(),
            },
        );
    }

    #[test]
    fn submit_starts_a_turn_and_shows_the_user_message() {
        let mut s = state();
        type_text(&mut s, "  bonjour  ");
        assert_eq!(
            reduce(&mut s, Action::Submit),
            Some(Command::StartTurn("bonjour".to_owned()))
        );
        assert!(s.input.is_empty());
        assert_eq!(s.trans, [TransItem::User("bonjour".to_owned())]);
    }

    #[test]
    fn an_empty_submit_does_nothing() {
        let mut s = state();
        type_text(&mut s, "   ");
        assert_eq!(reduce(&mut s, Action::Submit), None);
        assert!(s.trans.is_empty());
    }

    #[test]
    fn editing_is_blocked_while_a_turn_runs() {
        let mut s = state();
        reduce(&mut s, Action::TurnStarted);
        type_text(&mut s, "x");
        assert!(s.input.is_empty());
        assert_eq!(reduce(&mut s, Action::Submit), None);
        assert!(
            s.notice
                .as_deref()
                .is_some_and(|n| n.contains("tour en cours"))
        );
    }

    #[test]
    fn slash_commands_map_to_effects() {
        let mut s = state();
        type_text(&mut s, "/help");
        assert_eq!(reduce(&mut s, Action::Submit), None);
        assert_eq!(s.overlay, Some(Overlay::Help));

        // L'aide ouverte, Échap referme avant la commande suivante.
        reduce(&mut s, Action::CloseOverlay);
        type_text(&mut s, "/context");
        assert_eq!(reduce(&mut s, Action::Submit), Some(Command::ShowContext));
        assert!(s.overlay.is_none());

        type_text(&mut s, "/usage");
        assert_eq!(reduce(&mut s, Action::Submit), Some(Command::ShowUsage));

        type_text(&mut s, "/exit");
        assert_eq!(reduce(&mut s, Action::Submit), Some(Command::ExitApp));
    }

    #[test]
    fn an_unknown_command_is_reported_and_never_sent_to_the_model() {
        let mut s = state();
        type_text(&mut s, "/frobnicate");
        assert_eq!(reduce(&mut s, Action::Submit), None);
        assert!(s.trans.is_empty());
        assert!(
            s.notice
                .as_deref()
                .is_some_and(|n| n.contains("/frobnicate"))
        );
    }

    #[test]
    fn clear_empties_the_conversation_and_asks_for_a_new_session() {
        let mut s = state();
        reduce(&mut s, Action::TurnStarted);
        reduce(&mut s, Action::TextDelta("salut".to_owned()));
        start_tool(&mut s, "c1");
        reduce(
            &mut s,
            Action::Usage {
                input: 12,
                output: 3,
            },
        );
        reduce(
            &mut s,
            Action::TurnFinished {
                detail: String::new(),
            },
        );
        type_text(&mut s, "/clear");
        assert_eq!(reduce(&mut s, Action::Submit), Some(Command::CreateSession));
        assert!(s.trans.is_empty());
        assert!(s.tools.is_empty());
        assert_eq!((s.tokens_in, s.tokens_out), (0, 0));
    }

    #[test]
    fn theme_cycles_through_the_four_palettes() {
        let mut s = state();
        for expected in [
            Theme::SolarizedDark,
            Theme::SolarizedLight,
            Theme::Terminal,
            Theme::Dark,
        ] {
            type_text(&mut s, "/theme");
            reduce(&mut s, Action::Submit);
            assert_eq!(s.theme, expected);
        }
    }

    #[test]
    fn text_deltas_accumulate_in_one_assistant_block() {
        let mut s = state();
        reduce(&mut s, Action::TurnStarted);
        reduce(&mut s, Action::TextDelta("sa".to_owned()));
        reduce(&mut s, Action::TextDelta("lut".to_owned()));
        assert_eq!(s.trans, [TransItem::Assistant("salut".to_owned())]);
        assert_eq!(
            reduce(
                &mut s,
                Action::TurnFinished {
                    detail: String::new()
                }
            ),
            None
        );
        assert_eq!(s.turn, TurnPhase::Idle);
        assert_eq!(s.trans, [TransItem::Assistant("salut".to_owned())]);
    }

    #[test]
    fn a_tool_call_replaces_the_empty_assistant_block_and_follows_its_lifecycle() {
        let mut s = state();
        reduce(&mut s, Action::TurnStarted);
        start_tool(&mut s, "c1");
        assert_eq!(s.trans, [TransItem::Tool(0)]);
        assert_eq!(s.tools[0].status, None);

        reduce(
            &mut s,
            Action::ToolFinished {
                id: "c1".to_owned(),
                status: ToolStatus::Failed,
                output: "introuvable".to_owned(),
            },
        );
        assert_eq!(s.tools[0].status, Some(ToolStatus::Failed));
        assert_eq!(s.tools[0].output, "introuvable");

        // Un identifiant inconnu ne crée rien.
        reduce(
            &mut s,
            Action::ToolFinished {
                id: "inconnu".to_owned(),
                status: ToolStatus::Completed,
                output: String::new(),
            },
        );
        assert_eq!(s.tools.len(), 1);
    }

    #[test]
    fn a_turn_that_ends_without_output_leaves_no_empty_block() {
        let mut s = state();
        reduce(&mut s, Action::TurnStarted);
        reduce(
            &mut s,
            Action::TurnFinished {
                detail: "[arrêt : budget]".to_owned(),
            },
        );
        assert_eq!(s.trans, [TransItem::Note("[arrêt : budget]".to_owned())]);
    }

    #[test]
    fn ctrl_o_folds_and_unfolds_the_last_tool_only() {
        let mut s = state();
        start_tool(&mut s, "c1");
        start_tool(&mut s, "c2");
        reduce(&mut s, Action::ToggleTool);
        assert!(!s.tools[0].expanded);
        assert!(s.tools[1].expanded);
        reduce(&mut s, Action::ToggleTool);
        assert!(!s.tools[1].expanded);
    }

    /// C1 : les demandes se mettent en file (front = seq 7 puis 9) ; seules
    /// les réponses au front sont acceptées, dans l'ordre.
    #[test]
    fn concurrent_permissions_queue_up_and_answer_only_in_order() {
        let ask = |s: &mut AppState, seq: u64, title: &str| {
            reduce(
                s,
                Action::PermAsked {
                    seq,
                    tool: "fs".to_owned(),
                    title: title.to_owned(),
                    target: format!("fs:read · {title}"),
                },
            );
        };
        let mut s = state();
        ask(&mut s, 7, "read a.txt");
        ask(&mut s, 9, "read b.txt");
        assert_eq!(s.pending_perms.len(), 2);
        assert_eq!(s.pending_perms.front().map(|p| p.seq), Some(7));

        // Réponse hors-front (seq 9 alors que le front est 7) : ignorée.
        assert_eq!(
            reduce(
                &mut s,
                Action::PermAnswered {
                    seq: 9,
                    decision: PermissionDecision::Deny,
                }
            ),
            None
        );
        assert_eq!(s.pending_perms.front().map(|p| p.seq), Some(7));

        // Le front est répondu : il sort de la file, la suite reste en attente.
        assert_eq!(
            reduce(
                &mut s,
                Action::PermAnswered {
                    seq: 7,
                    decision: PermissionDecision::Deny,
                }
            ),
            Some(Command::PermRespond {
                seq: 7,
                decision: PermissionDecision::Deny,
            })
        );
        assert_eq!(
            s.pending_perms.iter().map(|p| p.seq).collect::<Vec<_>>(),
            [9]
        );

        // Dernière demande : la file se vide.
        assert_eq!(
            reduce(
                &mut s,
                Action::PermAnswered {
                    seq: 9,
                    decision: PermissionDecision::AllowOnce,
                }
            ),
            Some(Command::PermRespond {
                seq: 9,
                decision: PermissionDecision::AllowOnce,
            })
        );
        assert!(s.pending_perms.is_empty());
    }

    /// C1 : une annulation avec des demandes affichées vide la file et
    /// renvoie un refuse-all (la boucle résoudra les oneshots en Deny).
    #[test]
    fn cancelling_with_pending_permissions_denies_all_of_them() {
        let mut s = state();
        reduce(&mut s, Action::TurnStarted);
        for seq in [1, 2] {
            reduce(
                &mut s,
                Action::PermAsked {
                    seq,
                    tool: "fs".to_owned(),
                    title: format!("read {seq}.txt"),
                    target: format!("fs:read · {seq}.txt"),
                },
            );
        }
        assert_eq!(
            reduce(&mut s, Action::CancelTurn),
            Some(Command::PermDenyAll)
        );
        assert!(s.pending_perms.is_empty());
        // Le tour est toujours « en cours » : la boucle annule le token en
        // réponse à PermDenyAll.
        assert_eq!(s.turn, TurnPhase::Running);
    }

    #[test]
    fn input_is_locked_while_a_permission_is_pending() {
        let mut s = state();
        reduce(
            &mut s,
            Action::PermAsked {
                seq: 1,
                tool: "shell".to_owned(),
                title: "ls".to_owned(),
                target: "shell · ls".to_owned(),
            },
        );
        type_text(&mut s, "rm");
        assert!(s.input.is_empty());
    }

    #[test]
    fn lease_lost_blocks_new_turns_until_a_successful_clear() {
        let mut s = state();
        // Tour démarré, bloc assistant encore vide (rien n'a été streamé).
        reduce(&mut s, Action::TurnStarted);
        reduce(&mut s, Action::LeaseLost);
        // Le tour est remis à Idle, le bloc assistant vide est retiré, la
        // note dédiée est affichée et le drapeau est posé.
        assert_eq!(s.turn, TurnPhase::Idle);
        assert!(s.lease_lost);
        assert!(
            matches!(s.trans.last(), Some(TransItem::Note(n)) if n.contains("session perdue")),
            "{:?}",
            s.trans
        );
        assert!(
            s.trans
                .iter()
                .all(|t| !matches!(t, TransItem::Assistant(_)))
        );

        // Un prompt est bloqué : ni message utilisateur ni StartTurn, une
        // notice explicite renvoie vers /clear.
        type_text(&mut s, "encore");
        assert_eq!(reduce(&mut s, Action::Submit), None);
        assert!(s.trans.iter().all(|t| !matches!(t, TransItem::User(_))));
        assert!(
            s.notice.as_deref().is_some_and(|n| n.contains("/clear")),
            "{:?}",
            s.notice
        );

        // Les slash-commands restent accessibles : /clear demande une
        // nouvelle session (la boucle émettra ClearLeaseLost au succès).
        type_text(&mut s, "/clear");
        assert_eq!(reduce(&mut s, Action::Submit), Some(Command::CreateSession));

        // Session re-créée : un nouveau tour repart normalement.
        reduce(&mut s, Action::ClearLeaseLost);
        type_text(&mut s, "reprise");
        assert_eq!(
            reduce(&mut s, Action::Submit),
            Some(Command::StartTurn("reprise".to_owned()))
        );
        assert_eq!(s.turn, TurnPhase::Idle);
    }

    #[test]
    fn turn_started_purges_a_stale_lease_lost_flag() {
        let mut s = state();
        reduce(&mut s, Action::LeaseLost);
        assert!(s.lease_lost);
        // Défense en profondeur : un tour démarré purge le drapeau.
        reduce(&mut s, Action::TurnStarted);
        assert!(!s.lease_lost);
    }

    #[test]
    fn cancel_interrupts_a_running_turn_and_clears_the_input_otherwise() {
        let mut s = state();
        type_text(&mut s, "brouillon");
        assert_eq!(reduce(&mut s, Action::CancelTurn), None);
        assert!(s.input.is_empty());

        reduce(&mut s, Action::TurnStarted);
        assert_eq!(
            reduce(&mut s, Action::CancelTurn),
            Some(Command::CancelTurn)
        );
    }

    #[test]
    fn a_backslash_at_the_end_of_the_input_becomes_a_newline() {
        let mut s = state();
        type_text(&mut s, "ligne 1\\");
        reduce(&mut s, Action::BackslashNewline);
        type_text(&mut s, "ligne 2");
        assert_eq!(s.input, "ligne 1\nligne 2");
    }

    #[test]
    fn usage_and_context_warning_feed_the_status_bar() {
        let mut s = state();
        reduce(
            &mut s,
            Action::Usage {
                input: 120,
                output: 34,
            },
        );
        assert_eq!((s.tokens_in, s.tokens_out), (120, 34));
        reduce(
            &mut s,
            Action::ContextWarning {
                estimated: 90_000,
                warn: 80_000,
            },
        );
        assert_eq!(s.context_est, Some(90_000));
        assert_eq!(s.context_warn, Some(80_000));
        assert!(s.notice.is_some());
    }

    #[test]
    fn scrolling_moves_away_from_the_bottom_and_never_below_zero() {
        let mut s = state();
        reduce(&mut s, Action::ScrollDown);
        assert_eq!(s.scroll, 0);
        reduce(&mut s, Action::ScrollUp);
        reduce(&mut s, Action::ScrollUp);
        assert_eq!(s.scroll, 2 * SCROLL_STEP);
        reduce(&mut s, Action::ScrollBottom);
        assert_eq!(s.scroll, 0);
    }

    #[test]
    fn overlays_open_and_close_and_swallow_the_submit() {
        let mut s = state();
        reduce(
            &mut s,
            Action::OpenOverlay(Overlay::Usage(vec!["budget".to_owned()])),
        );
        type_text(&mut s, "suite");
        assert!(s.input.is_empty());
        assert_eq!(reduce(&mut s, Action::Submit), None);
        assert!(s.overlay.is_none());
        reduce(&mut s, Action::OpenOverlay(Overlay::Context(vec![])));
        reduce(&mut s, Action::CloseOverlay);
        assert!(s.overlay.is_none());
    }
}
