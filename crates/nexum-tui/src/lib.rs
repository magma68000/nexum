//! `nexum-tui`: Nexum's first-party TUI (M7, backlog NX-117).
//!
//! An interface inspired by the Antigravity CLI `agy` (prior-art §2.1):
//! full screen, streaming conversation, input that folds on tool calls,
//! `y`/`n` approvals, `/` commands. The state ([`state::AppState`]) and its
//! reducer ([`state::reduce`]) are pure — testable without a terminal; the
//! event loop ([`Tui::run`]) wires up `TurnEngine` and the store.

pub mod keys;
pub mod render;
pub mod run;
pub mod state;
pub mod theme;

pub use run::{Tui, TuiAsk};
pub use theme::{Palette, Theme};
