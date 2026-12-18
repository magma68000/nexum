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
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// The base tool set: `fs` + `shell` (the `search` tool joins here later,
/// NX-030). Used by contexts without a session store (REPL, eval).
#[must_use]
pub fn base_registry() -> Registry {
    Registry::new()
        .register(FsTool::tool())
        .register(ShellTool::tool())
}

/// The default tool set of a session: [`base_registry`] + `sql` (spec §1.3).
/// Single source of truth so every front end starts from the same registry
/// instead of re-typing the registrations.
#[must_use]
pub fn default_registry(store: Arc<nexum_store::Store>) -> Registry {
    base_registry().register(SqlTool::tool(store))
}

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

#[cfg(test)]
mod tests {
    use super::*;

    /// The default registry ships exactly the three general-purpose tools of
    /// the spec §1.3 (`search` joins later, NX-030), and is a superset of the
    /// base registry (`fs` + `shell`).
    #[tokio::test]
    async fn default_registry_has_fs_shell_sql() {
        let path =
            std::env::temp_dir().join(format!("nexum-tools-default-reg-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = Arc::new(nexum_store::Store::open(&path).await.unwrap());

        let base = base_registry();
        assert!(base.get("fs").is_some());
        assert!(base.get("shell").is_some());
        assert!(base.get("sql").is_none());
        assert_eq!(base.specs().len(), 2);

        let reg = default_registry(store);
        assert!(reg.get("fs").is_some());
        assert!(reg.get("shell").is_some());
        assert!(reg.get("sql").is_some());
        assert_eq!(reg.specs().len(), 3);
        let _ = std::fs::remove_file(&path);
    }
}
