//! Outils généraux du harness (spec §8) — registres, permissions, tronquage.
//!
//! Règle 1 : quatre familles d'outils (shell, fs, search, sql) ; aucun outil
//! étroit. M1 : `shell` (PTY) et `fs` (root set) sont câblés ; `search` et
//! `sql` suivent (backlog NX-030/NX-031).
//!
//! Règle 6 : toute sortie d'outil est redactée avant retour au modèle
//! (le moteur applique [`nexum_store::redact`]).

pub mod confinement;
pub mod fs_tool;
pub mod permission;
pub mod registry;
pub mod shell_tool;
pub mod sql_tool;
pub mod truncation;

pub use fs_tool::FsTool;
pub use permission::{PermissionAction, PermissionDecision, PermissionGate};
pub use registry::{
    Registry, SideEffect, Tool, ToolCall, ToolError, ToolHandler, ToolKind, ToolResult, ToolSpec,
};
pub use shell_tool::ShellTool;
pub use sql_tool::SqlTool;
pub use truncation::TruncationPolicy;

use std::path::PathBuf;
use tokio_util::sync::CancellationToken;

/// Contexte d'exécution d'un outil (fourni par le moteur).
#[derive(Debug, Clone)]
pub struct ToolCtx {
    /// Répertoire de travail de la session.
    pub cwd: PathBuf,
    /// Root set : les chemins de `fs` doivent rester dedans.
    pub roots: Vec<PathBuf>,
    /// Dossier des artefacts de la session (`.nexum/artifacts/<session>/`).
    pub artifacts_dir: PathBuf,
    /// Annulation du tour en cours.
    pub cancel: CancellationToken,
}

impl ToolCtx {
    /// Contexte minimal pour les tests (un root, pas d'annulation).
    #[must_use]
    pub fn for_test(cwd: PathBuf) -> Self {
        Self {
            cancel: CancellationToken::new(),
            cwd: cwd.clone(),
            roots: vec![cwd],
            artifacts_dir: std::env::temp_dir().join("nexum-tools-artifacts"),
        }
    }
}
