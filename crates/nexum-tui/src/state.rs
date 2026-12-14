//! TUI state and pure reducer (backlog NX-117).
//!
//! `Action → reduce → Command` loop: the reducer is pure (no I/O), so it is
//! testable without a terminal. Command execution (engine, store,
//! permissions) lives in [`crate::run`].

use std::collections::VecDeque;

use nexum_core::{PermissionDecision, ToolStatus};

use crate::theme::Theme;

/// One-step scroll (PgUp / PgDn, arrows), in lines.
const SCROLL_STEP: u16 = 4;

/// Overlay screen (help, context, usage).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Overlay {
    /// Help: commands and shortcuts.
    Help,
    /// Context injected into the model, followed by the budget.
    Context(Vec<String>),
    /// Budgets and consumption.
    Usage(Vec<String>),
}

/// Tool call displayed in the conversation.
#[derive(Debug, Clone)]
pub struct ToolEntry {
    /// Stable engine identifier (NX-010).
    pub id: String,
    /// Invoked tool.
    pub name: String,
    /// Human-readable title.
    pub title: String,
    /// Raw arguments (JSON).
    pub raw_input: String,
    /// Final status; `None` while the call is in flight.
    pub status: Option<ToolStatus>,
    /// Output (redacted and truncated by the engine).
    pub output: String,
    /// Expanded (`Ctrl+O`).
    pub expanded: bool,
}

/// Conversation item, in display order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransItem {
    /// User message.
    User(String),
    /// Model text; grows during streaming.
    Assistant(String),
    /// Tool call (index into [`AppState::tools`]).
    Tool(usize),
    /// System note (stop reason, error, compaction).
    Note(String),
}

/// Permission request awaiting a response.
#[derive(Debug, Clone)]
pub struct PendingPerm {
    /// Increasing sequence number: matches the response to the request.
    pub seq: u64,
    /// Invoked tool.
    pub tool: String,
    /// Human-readable title.
    pub title: String,
    /// Scope and target of the permission.
    pub target: String,
}

/// Turn phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnPhase {
    /// No turn in progress.
    Idle,
    /// A turn is running.
    Running,
}

/// Full TUI state.
#[derive(Debug, Clone)]
pub struct AppState {
    /// Current theme.
    pub theme: Theme,
    /// Conversation, in display order.
    pub trans: Vec<TransItem>,
    /// Tool calls (referenced by [`TransItem::Tool`]).
    pub tools: Vec<ToolEntry>,
    /// Input in progress (multiline).
    pub input: String,
    /// Lines scrolled up from the bottom of the conversation (0 = bottom).
    pub scroll: u16,
    /// Overlay screen open.
    pub overlay: Option<Overlay>,
    /// Permission requests awaiting a response, in order of publication
    /// (= order of the seqs); the front is the displayed and answered
    /// request. A queue prevents one request from overwriting the next,
    /// which would orphan its oneshot and block the turn (C1).
    pub pending_perms: VecDeque<PendingPerm>,
    /// Turn phase.
    pub turn: TurnPhase,
    /// Lost session (`EngineError::LeaseLost`, NX-FU-01): no new turn
    /// starts until the flag is purged (`/clear`).
    pub lease_lost: bool,
    /// Model name.
    pub model: String,
    /// Execution mode (`default`; modes arrive with NX-120).
    pub mode: &'static str,
    /// Input tokens of the last model call.
    pub tokens_in: u64,
    /// Output tokens of the last model call.
    pub tokens_out: u64,
    /// Estimated context when the `warn` threshold is crossed (tokens).
    pub context_est: Option<u64>,
    /// Crossed `warn` threshold (tokens).
    pub context_warn: Option<u64>,
    /// Ephemeral message (line above the input).
    pub notice: Option<String>,
}

impl AppState {
    /// Initial state: empty conversation, no turn.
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

    fn can_edit(&self) -> bool {
        self.turn == TurnPhase::Idle && self.pending_perms.is_empty() && self.overlay.is_none()
    }

    /// Removes the model text block if it is still empty: a tool call or a
    /// turn end takes its place in the conversation.
    fn drop_empty_assistant(&mut self) {
        if matches!(self.trans.last(), Some(TransItem::Assistant(t)) if t.is_empty()) {
            self.trans.pop();
        }
    }
}

/// Event loop action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Character added to the input.
    Char(char),
    /// Backspace at the end of the input.
    Backspace,
    /// Newline in the input (Shift+Enter, Ctrl+J).
    Newline,
    /// Newline in the input: the trailing `\` is removed.
    BackslashNewline,
    /// Clear the input (Escape, Ctrl+C).
    ClearInput,
    /// Submit the input (Enter).
    Submit,
    /// A turn starts.
    TurnStarted,
    /// Fragment of model text.
    TextDelta(String),
    /// Start of a tool call.
    ToolStarted {
        /// Stable identifier.
        id: String,
        /// Invoked tool.
        name: String,
        /// Human-readable title.
        title: String,
        /// Raw arguments (JSON).
        raw_input: String,
    },
    /// End of a tool call.
    ToolFinished {
        /// Stable identifier.
        id: String,
        /// Final status.
        status: ToolStatus,
        /// Output (redacted and truncated).
        output: String,
    },
    /// Token counters of the last model call.
    Usage {
        /// Input tokens.
        input: u64,
        /// Output tokens.
        output: u64,
    },
    /// The context crossed the `warn` threshold.
    ContextWarning {
        /// Estimated context (tokens).
        estimated: u64,
        /// `warn` threshold (tokens).
        warn: u64,
    },
    /// A turn ends; `detail` is empty for a normal end.
    TurnFinished {
        /// Note displayed in the conversation (stop reason, error).
        detail: String,
    },
    /// Ownership of the session is lost (lease expired or taken over,
    /// NX-FU-01): the turn is abandoned, a new turn would fail the same way
    /// — `/clear` (new session) is the way out.
    LeaseLost,
    /// The [`AppState::lease_lost`] flag is purged, emitted after a
    /// successful `CreateSession`.
    ClearLeaseLost,
    /// Note added to the conversation (compaction).
    Note(String),
    /// The engine asks for a permission: `y`/`n` panel.
    PermAsked {
        /// Increasing sequence number.
        seq: u64,
        /// Invoked tool.
        tool: String,
        /// Human-readable title.
        title: String,
        /// Scope and target.
        target: String,
    },
    /// Response to the pending permission.
    PermAnswered {
        /// Sequence of the answered permission.
        seq: u64,
        /// Decision.
        decision: PermissionDecision,
    },
    /// Interrupt the turn (Escape, Ctrl+C); at idle, clears the input.
    CancelTurn,
    /// Ctrl+C at idle with empty input: the loop decides whether to quit.
    CtrlCIdle,
    /// Expand or collapse the last tool call (Ctrl+O).
    ToggleTool,
    /// Open an overlay screen.
    OpenOverlay(Overlay),
    /// Close the overlay screen.
    CloseOverlay,
    /// Scroll up in the conversation.
    ScrollUp,
    /// Scroll down in the conversation.
    ScrollDown,
    /// Go back to the bottom of the conversation.
    ScrollBottom,
    /// Show an ephemeral message.
    Notice(String),
    /// Clear the ephemeral message.
    ClearNotice,
    /// Quit the application.
    Exit,
}

/// Effect to be executed by the event loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Start a turn with the given text.
    StartTurn(String),
    /// Cancel the current turn.
    CancelTurn,
    /// Create a new session (`/clear`).
    CreateSession,
    /// Show the injected context and the budget (`/context`).
    ShowContext,
    /// Show the budgets and the consumption (`/usage`).
    ShowUsage,
    /// Transmit the decision to the request of sequence `seq`.
    PermRespond {
        /// Sequence of the answered permission.
        seq: u64,
        /// Decision.
        decision: PermissionDecision,
    },
    /// Deny all living requests (emitted when a cancellation empties the
    /// queue: each corresponding oneshot is resolved by the loop).
    PermDenyAll,
    /// Quit the application.
    ExitApp,
}

/// Pure reducer: applies `action` to `state` and returns the effect to
/// execute (`None` when the action only has state effects).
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
            // Defense in depth: a turn can only start after a session is
            // re-created; the lease-lost flag is purged.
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
            raw_input,
        } => {
            state.drop_empty_assistant();
            let index = state.tools.len();
            state.tools.push(ToolEntry {
                id,
                name,
                title,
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
            // Turn end: any request still in the queue is dead (the loop
            // resolves its oneshots as deny on the same signal).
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
            // Queue: one request never overwrites the previous one (the
            // oneshot of an overwritten request would never be resolved and
            // would block the turn — C1).
            state.pending_perms.push_back(PendingPerm {
                seq,
                tool,
                title,
                target,
            });
            None
        }
        Action::PermAnswered { seq, decision } => {
            // Only the front is answerable (display order = order of the
            // seqs): a stale response is ignored.
            if state.pending_perms.front().is_some_and(|p| p.seq == seq) {
                state.pending_perms.pop_front();
                Some(Command::PermRespond { seq, decision })
            } else {
                None
            }
        }
        Action::CancelTurn => {
            if !state.pending_perms.is_empty() {
                // Displayed requests: they all leave the queue and the loop
                // will resolve their oneshots as deny — global navigation
                // (Escape, Ctrl+C) is never captured.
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

/// Applies `Submit`: a `/` command or starting a turn.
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
        // Lost session: any turn would fail the lease check (NX-FU-01).
        // Slash commands stay accessible, a prompt starts nothing.
        state.notice = Some(
            "tour impossible : session perdue — /clear pour une nouvelle conversation".to_owned(),
        );
        return None;
    }
    state.trans.push(TransItem::User(text.clone()));
    Some(Command::StartTurn(text))
}

/// Applies a `/` command (the input has already been cleared).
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

        // Help open, Escape closes it before the next command.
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

        // An unknown identifier creates nothing.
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

    /// C1: requests queue up (front = seq 7 then 9); only responses to the
    /// front are accepted, in order.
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

        // Off-front response (seq 9 while the front is 7): ignored.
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

        // The front is answered: it leaves the queue, the rest stays pending.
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

        // Last request: the queue empties.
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

    /// C1: a cancellation with displayed requests empties the queue and
    /// returns a deny-all (the loop will resolve the oneshots as Deny).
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
        // The turn is still "running": the loop cancels the token in
        // response to PermDenyAll.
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
        // Turn started, assistant block still empty (nothing has been streamed).
        reduce(&mut s, Action::TurnStarted);
        reduce(&mut s, Action::LeaseLost);
        // The turn is reset to Idle, the empty assistant block is removed,
        // the dedicated note is shown and the flag is set.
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

        // A prompt is blocked: no user message, no StartTurn; an explicit
        // notice points to /clear.
        type_text(&mut s, "encore");
        assert_eq!(reduce(&mut s, Action::Submit), None);
        assert!(s.trans.iter().all(|t| !matches!(t, TransItem::User(_))));
        assert!(
            s.notice.as_deref().is_some_and(|n| n.contains("/clear")),
            "{:?}",
            s.notice
        );

        // Slash commands stay accessible: /clear asks for a new session
        // (the loop will emit ClearLeaseLost on success).
        type_text(&mut s, "/clear");
        assert_eq!(reduce(&mut s, Action::Submit), Some(Command::CreateSession));

        // Session re-created: a new turn resumes normally.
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
        // Defense in depth: a started turn purges the flag.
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
