//! `nexum-tui` : TUI first-party de Nexum (M7, backlog NX-117).
//!
//! Interface inspirée du CLI Antigravity `agy` (prior-art §2.1) : plein écran,
//! conversation en streaming, entrée repliable par appel d'outil, approbations
//! `y`/`n`, commandes `/`. L'état ([`AppState`]) et son réducteur ([`reduce`])
//! sont purs — testables sans terminal ; la boucle événementielle
//! ([`Tui::run`]) branche `TurnEngine` et le store.

pub mod keys;
pub mod render;
pub mod run;
pub mod state;
pub mod theme;

pub use run::{Tui, TuiAsk};
pub use state::{
    Action, AppState, Command, Overlay, PendingPerm, ToolEntry, TransItem, TurnPhase, reduce,
};
pub use theme::{Palette, Theme};

/// Message système des tours lancés depuis la TUI (même valeur que le REPL).
pub const SYSTEM_PROMPT: &str = "Tu es Nexum, un agent de code. Sois concis.";
