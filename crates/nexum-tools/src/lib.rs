//! General-purpose tools of the harness (spec §8) — registries, permissions,
//! truncation.
//!
//! Rule 1: four tool families (shell, fs, search, sql); no narrow tool.
//! M1: `shell` (PTY) and `fs` (root set) are wired; `search` and
//! `sql` follow (backlog NX-030/NX-031).
//!
//! Rule 6: every tool output is redacted before being returned to the model
//! (the engine applies [`nexum_store::redact`]).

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

/// Execution context of a tool (provided by the engine).
#[derive(Debug, Clone)]
pub struct ToolCtx {
    /// Working directory of the session.
    pub cwd: PathBuf,
    /// Root set: `fs` paths must stay inside it.
    pub roots: Vec<PathBuf>,
    /// Artifacts directory of the session (`.nexum/artifacts/<session>/`).
    pub artifacts_dir: PathBuf,
    /// Cancellation of the current turn.
    pub cancel: CancellationToken,
}

impl ToolCtx {
    /// Minimal context for tests (one root, no cancellation).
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
