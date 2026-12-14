//! TUI keys (backlog NX-117): translates a keyboard event into
//! [`Action`], a pure function and therefore testable without a terminal.
//!
//! Key priority: pending permission (`y`/`n`) → overlay screen
//! (Esc closes) → global keys (Esc, Ctrl+C, Ctrl+D, scrolling) → typing.

use nexum_core::PermissionDecision;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use crate::state::{Action, AppState, TurnPhase};

/// Translates a key into an action according to the current state; `None`
/// if the key has no effect here.
#[must_use]
pub fn map_key(state: &AppState, key: KeyEvent) -> Option<Action> {
    // Some terminals also emit key releases: we keep only presses (and
    // repeats, for held-down scrolling).
    if key.kind == KeyEventKind::Release {
        return None;
    }
    let mods = key.modifiers;
    let ctrl = mods.contains(KeyModifiers::CONTROL);
    let running = state.turn == TurnPhase::Running;

    if let Some(perm) = state.pending_perms.front() {
        // Only the front is answerable: the queue is drained in request
        // order (C1).
        let decision = match key.code {
            KeyCode::Char('y') | KeyCode::Enter => Some(PermissionDecision::AllowOnce),
            KeyCode::Char('n') => Some(PermissionDecision::Deny),
            _ => None,
        };
        if let Some(decision) = decision {
            return Some(Action::PermAnswered {
                seq: perm.seq,
                decision,
            });
        }
        // Other keys follow global navigation: Esc and Ctrl+C interrupt the
        // turn (the reducer then empties the request queue).
    }

    if state.overlay.is_some() {
        return matches!(key.code, KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q'))
            .then_some(Action::CloseOverlay);
    }

    match key.code {
        KeyCode::Esc => Some(Action::CancelTurn),
        KeyCode::Enter
            if !mods
                .intersects(KeyModifiers::SHIFT | KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            Some(if state.input.ends_with('\\') {
                Action::BackslashNewline
            } else {
                Action::Submit
            })
        }
        KeyCode::Enter => Some(Action::Newline),
        KeyCode::Char('c') if ctrl => Some(if running {
            Action::CancelTurn
        } else if state.input.is_empty() {
            Action::CtrlCIdle
        } else {
            Action::ClearInput
        }),
        KeyCode::Char('d') if ctrl => Some(if running {
            Action::CancelTurn
        } else {
            Action::Exit
        }),
        KeyCode::Char('j') if ctrl => Some(Action::Newline),
        KeyCode::Char('o') if ctrl => Some(Action::ToggleTool),
        KeyCode::Char('l') if ctrl => Some(Action::ScrollBottom),
        KeyCode::PageUp | KeyCode::Up => Some(Action::ScrollUp),
        KeyCode::PageDown | KeyCode::Down => Some(Action::ScrollDown),
        KeyCode::Backspace => Some(Action::Backspace),
        KeyCode::Char(c)
            if !mods.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) && !c.is_control() =>
        {
            Some(Action::Char(c))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, mods)
    }

    fn idle() -> AppState {
        AppState::new("mock".to_owned(), crate::theme::Theme::Dark)
    }

    fn running() -> AppState {
        let mut s = idle();
        crate::state::reduce(&mut s, Action::TurnStarted);
        s
    }

    #[test]
    fn plain_enter_submits_and_modified_enter_breaks_the_line() {
        let s = idle();
        assert!(matches!(
            map_key(&s, press(KeyCode::Enter, KeyModifiers::NONE)),
            Some(Action::Submit)
        ));
        assert!(matches!(
            map_key(&s, press(KeyCode::Enter, KeyModifiers::SHIFT)),
            Some(Action::Newline)
        ));
        assert!(matches!(
            map_key(&s, press(KeyCode::Enter, KeyModifiers::ALT)),
            Some(Action::Newline)
        ));
        assert!(matches!(
            map_key(&s, press(KeyCode::Char('j'), KeyModifiers::CONTROL)),
            Some(Action::Newline)
        ));
    }

    #[test]
    fn a_trailing_backslash_turns_enter_into_a_newline() {
        let mut s = idle();
        crate::state::reduce(&mut s, Action::Char('\\'));
        assert!(matches!(
            map_key(&s, press(KeyCode::Enter, KeyModifiers::NONE)),
            Some(Action::BackslashNewline)
        ));
    }

    #[test]
    fn printable_keys_feed_the_input_but_control_combos_do_not() {
        let s = idle();
        assert_eq!(
            map_key(&s, press(KeyCode::Char('é'), KeyModifiers::NONE)),
            Some(Action::Char('é'))
        );
        assert_eq!(
            map_key(&s, press(KeyCode::Backspace, KeyModifiers::NONE)),
            Some(Action::Backspace)
        );
        assert_eq!(
            map_key(&s, press(KeyCode::Char('x'), KeyModifiers::CONTROL)),
            None
        );
        assert_eq!(
            map_key(&s, press(KeyCode::Char('x'), KeyModifiers::ALT)),
            None
        );
    }

    fn ask_perm(state: &mut AppState, seq: u64) {
        crate::state::reduce(
            state,
            Action::PermAsked {
                seq,
                tool: "fs".to_owned(),
                title: format!("read {seq}.txt"),
                target: format!("fs:read · {seq}.txt"),
            },
        );
    }

    #[test]
    fn a_pending_permission_is_answered_by_y_or_n() {
        let mut s = running();
        ask_perm(&mut s, 3);
        assert_eq!(
            map_key(&s, press(KeyCode::Char('y'), KeyModifiers::NONE)),
            Some(Action::PermAnswered {
                seq: 3,
                decision: PermissionDecision::AllowOnce
            })
        );
        assert_eq!(
            map_key(&s, press(KeyCode::Char('n'), KeyModifiers::SHIFT)),
            Some(Action::PermAnswered {
                seq: 3,
                decision: PermissionDecision::Deny
            })
        );
        assert_eq!(
            map_key(&s, press(KeyCode::Enter, KeyModifiers::NONE)),
            Some(Action::PermAnswered {
                seq: 3,
                decision: PermissionDecision::AllowOnce
            })
        );
        // Any other character does not answer (and input stays blocked on
        // the reducer side).
        assert_eq!(
            map_key(&s, press(KeyCode::Char('q'), KeyModifiers::NONE)),
            Some(Action::Char('q'))
        );
    }

    /// C1: Esc and Ctrl+C pass through the permission panel — global
    /// navigation is never captured.
    #[test]
    fn escape_and_ctrl_c_pass_through_while_a_permission_waits() {
        let mut s = running();
        ask_perm(&mut s, 3);
        assert!(matches!(
            map_key(&s, press(KeyCode::Esc, KeyModifiers::NONE)),
            Some(Action::CancelTurn)
        ));
        assert!(matches!(
            map_key(&s, press(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(Action::CancelTurn)
        ));
    }

    /// C1: with several queued requests, the keyboard only answers the
    /// front (seq order).
    #[test]
    fn only_the_front_permission_is_answered() {
        let mut s = running();
        ask_perm(&mut s, 3);
        ask_perm(&mut s, 5);
        assert_eq!(
            map_key(&s, press(KeyCode::Char('y'), KeyModifiers::NONE)),
            Some(Action::PermAnswered {
                seq: 3,
                decision: PermissionDecision::AllowOnce
            })
        );
        assert_eq!(
            map_key(&s, press(KeyCode::Char('n'), KeyModifiers::NONE)),
            Some(Action::PermAnswered {
                seq: 3,
                decision: PermissionDecision::Deny
            })
        );
    }

    #[test]
    fn escape_and_ctrl_c_interrupt_a_running_turn() {
        let s = running();
        assert!(matches!(
            map_key(&s, press(KeyCode::Esc, KeyModifiers::NONE)),
            Some(Action::CancelTurn)
        ));
        assert!(matches!(
            map_key(&s, press(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(Action::CancelTurn)
        ));
        // Same with input being typed: the turn stays top priority.
        let mut typed = running();
        crate::state::reduce(&mut typed, Action::Char('a'));
        assert!(matches!(
            map_key(&typed, press(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(Action::CancelTurn)
        ));
    }

    #[test]
    fn ctrl_c_clears_the_input_or_arms_the_exit_when_idle() {
        let mut s = idle();
        assert!(matches!(
            map_key(&s, press(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(Action::CtrlCIdle)
        ));
        crate::state::reduce(&mut s, Action::Char('a'));
        assert_eq!(
            map_key(&s, press(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(Action::ClearInput)
        );
    }

    #[test]
    fn ctrl_d_exits_when_idle_and_interrupts_otherwise() {
        assert_eq!(
            map_key(&idle(), press(KeyCode::Char('d'), KeyModifiers::CONTROL)),
            Some(Action::Exit)
        );
        assert!(matches!(
            map_key(&running(), press(KeyCode::Char('d'), KeyModifiers::CONTROL)),
            Some(Action::CancelTurn)
        ));
    }

    #[test]
    fn scrolling_and_tool_expansion_shortcuts() {
        let s = idle();
        assert_eq!(
            map_key(&s, press(KeyCode::PageUp, KeyModifiers::NONE)),
            Some(Action::ScrollUp)
        );
        assert_eq!(
            map_key(&s, press(KeyCode::Down, KeyModifiers::NONE)),
            Some(Action::ScrollDown)
        );
        assert_eq!(
            map_key(&s, press(KeyCode::Char('l'), KeyModifiers::CONTROL)),
            Some(Action::ScrollBottom)
        );
        assert_eq!(
            map_key(&s, press(KeyCode::Char('o'), KeyModifiers::CONTROL)),
            Some(Action::ToggleTool)
        );
    }

    #[test]
    fn an_open_overlay_closes_on_escape_and_swallows_typing() {
        let mut s = idle();
        crate::state::reduce(&mut s, Action::OpenOverlay(crate::state::Overlay::Help));
        assert_eq!(
            map_key(&s, press(KeyCode::Esc, KeyModifiers::NONE)),
            Some(Action::CloseOverlay)
        );
        assert_eq!(
            map_key(&s, press(KeyCode::Enter, KeyModifiers::NONE)),
            Some(Action::CloseOverlay)
        );
        assert_eq!(
            map_key(&s, press(KeyCode::Char('a'), KeyModifiers::NONE)),
            None
        );
        // Scrolling does not apply to the overlay screen.
        assert_eq!(
            map_key(&s, press(KeyCode::PageDown, KeyModifiers::NONE)),
            None
        );
    }

    #[test]
    fn key_releases_are_ignored() {
        let s = idle();
        let mut release = press(KeyCode::Enter, KeyModifiers::NONE);
        release.kind = KeyEventKind::Release;
        assert_eq!(map_key(&s, release), None);
    }
}
