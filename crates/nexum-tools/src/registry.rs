//! Tool registry and dispatch (backlog NX-025).
//!
//! An unknown call produces a structured error (never a panic); each tool
//! returns a structured result (content, `truncated`, `side_effect`, exit
//! code).

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::ToolCtx;

/// Tool family (hint for the client interface, spec §8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    /// Read (fs read/list, search).
    Read,
    /// File modification (fs write/edit).
    Edit,
    /// Execution (shell).
    Execute,
    /// Query (sql).
    Query,
    /// Other.
    Other,
}

impl ToolKind {
    /// Short name for the `kind` column of the store.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Edit => "edit",
            Self::Execute => "execute",
            Self::Query => "query",
            Self::Other => "other",
        }
    }
}

/// Side effect declared by a tool (`side_effect` column).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SideEffect {
    /// No observable effect.
    None,
    /// Workspace files modified.
    File,
    /// Command executed.
    Command,
}

impl SideEffect {
    /// Short name for the store — canonical vocabulary spec §9, aligned
    /// with the `nexum_swarm::side_effect` constants.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::File => "fs",
            Self::Command => "shell",
        }
    }
}

/// Tool call to execute (the `id` is stable, NX-010).
#[derive(Debug, Clone)]
pub struct ToolCall {
    /// Stable identifier of the call.
    pub id: String,
    /// Tool name (registry key).
    pub name: String,
    /// Arguments JSON validated by the schema.
    pub arguments: Value,
    /// Family (chosen by the tool at dispatch).
    pub kind: ToolKind,
    /// Does it modify the environment? (per-session serialization, NX-008).
    pub mutates: bool,
    /// Readable title for the client interface.
    pub title: String,
}

/// Structured result of a tool.
#[derive(Debug, Clone)]
pub struct ToolResult {
    /// Output (already truncated and redacted by the engine).
    pub output: String,
    /// Did the call fail?
    pub is_error: bool,
    /// Exit code (`execute`-type tools).
    pub exit_code: Option<i32>,
    /// Was the output truncated?
    pub truncated: bool,
    /// Declared side effect.
    pub side_effect: SideEffect,
}

impl ToolResult {
    /// Simple text result.
    #[must_use]
    pub fn text(output: impl Into<String>) -> Self {
        Self {
            output: output.into(),
            is_error: false,
            exit_code: None,
            truncated: false,
            side_effect: SideEffect::None,
        }
    }

    /// Error result (returned to the model as a failure).
    #[must_use]
    pub fn error(output: impl Into<String>) -> Self {
        Self {
            output: output.into(),
            is_error: true,
            exit_code: None,
            truncated: false,
            side_effect: SideEffect::None,
        }
    }
}

/// Tool specification exposed to the model (the engine converts it to
/// `nexum_model::ToolSpec`; `tools` does not depend on `model`, graph §5.2).
#[derive(Debug, Clone, PartialEq)]
pub struct ToolSpec {
    /// Tool name.
    pub name: String,
    /// Description for the model.
    pub description: String,
    /// JSON schema of the arguments.
    pub input_schema: Value,
}

/// Structured tool error (never a panic, NX-025).
#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    /// Tool unknown to the registry.
    #[error("outil inconnu : {0}")]
    UnknownTool(String),
    /// Invalid arguments (missing or inconsistent schema).
    #[error("arguments invalides : {0}")]
    InvalidArgs(String),
    /// Path outside the root set.
    #[error("chemin hors du root set : {path}")]
    OutsideRoot {
        /// Refused path.
        path: String,
    },
    /// I/O error.
    #[error("erreur d'E/S : {0}")]
    Io(String),
    /// The operation was cancelled (turn cancellation).
    #[error("opération annulée")]
    Cancelled,
    /// Timeout exceeded (`execute` tools).
    #[error("délai dépassé après {0} s")]
    Timeout(u64),
}

pub(crate) type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Execution body of a tool.
pub trait ToolHandler: Send + Sync {
    /// Executes the tool with the validated arguments.
    fn run(&self, args: &Value, ctx: &ToolCtx) -> BoxFuture<'_, Result<ToolResult, ToolError>>;

    /// Side effect of the operation (declarative, for the store).
    fn side_effect(&self, args: &Value) -> SideEffect {
        let _ = args;
        SideEffect::None
    }

    /// Family of the operation (declarative, for the store and ACP).
    fn kind(&self, args: &Value) -> ToolKind {
        let _ = args;
        ToolKind::Other
    }

    /// Does the operation modify the environment?
    fn mutates(&self, args: &Value) -> bool {
        let _ = args;
        false
    }

    /// Short title for the client interface (e.g. `read src/lib.rs`).
    fn title(&self, args: &Value) -> String {
        let _ = args;
        String::new()
    }
}

/// Registered tool.
#[derive(Clone)]
pub struct Tool {
    /// Name (registry key).
    pub name: &'static str,
    /// Execution body.
    handler: Arc<dyn ToolHandler>,
    /// Specification for the model.
    pub spec: ToolSpec,
}

impl Tool {
    /// Builds a tool from its name, spec and handler.
    #[must_use]
    pub fn new(
        name: &'static str,
        description: &str,
        input_schema: Value,
        handler: Arc<dyn ToolHandler>,
    ) -> Self {
        Self {
            name,
            handler,
            spec: ToolSpec {
                name: name.to_owned(),
                description: description.to_owned(),
                input_schema,
            },
        }
    }

    /// Executes the tool.
    pub fn run(&self, args: &Value, ctx: &ToolCtx) -> BoxFuture<'_, Result<ToolResult, ToolError>> {
        self.handler.run(args, ctx)
    }

    /// The current handler (to wrap it, e.g. client delegation NX-016).
    #[must_use]
    pub fn handler(&self) -> Arc<dyn ToolHandler> {
        Arc::clone(&self.handler)
    }

    /// Clone with another handler (same name and same spec) — e.g.
    /// delegation envelope to the ACP client (NX-016).
    #[must_use]
    pub fn with_handler(&self, handler: Arc<dyn ToolHandler>) -> Tool {
        Tool::new(
            self.name,
            &self.spec.description,
            self.spec.input_schema.clone(),
            handler,
        )
    }
}

/// Registry of a session's tools.
#[derive(Default)]
pub struct Registry {
    tools: BTreeMap<String, Arc<Tool>>,
}

impl Registry {
    /// Empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a tool (replaces it if it already exists).
    #[must_use]
    pub fn register(mut self, tool: Tool) -> Self {
        self.tools.insert(tool.name.to_owned(), Arc::new(tool));
        self
    }

    /// Tool by name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<Arc<Tool>> {
        self.tools.get(name).cloned()
    }

    /// Iterates the tools (name, tool).
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Arc<Tool>)> + '_ {
        self.tools.iter().map(|(name, tool)| (name.as_str(), tool))
    }

    /// Specifications for the model.
    #[must_use]
    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools.values().map(|t| t.spec.clone()).collect()
    }

    /// Unrolls the metadata of a call (family, mutation, title, effect).
    pub fn describe(
        &self,
        name: &str,
        args: &Value,
    ) -> Option<(ToolKind, bool, String, SideEffect)> {
        let tool = self.tools.get(name)?;
        Some((
            tool.handler.kind(args),
            tool.handler.mutates(args),
            tool.handler.title(args),
            tool.handler.side_effect(args),
        ))
    }

    /// Dispatches a call (NX-025: unknown → structured error).
    pub async fn dispatch(&self, call: &ToolCall, ctx: &ToolCtx) -> Result<ToolResult, ToolError> {
        let Some(tool) = self.tools.get(&call.name) else {
            return Err(ToolError::UnknownTool(call.name.clone()));
        };
        tool.run(&call.arguments, ctx).await
    }
}

#[cfg(test)]
mod tests {
    use super::SideEffect;

    /// P0-C: the persisted `side_effect` vocabulary is canonical (spec §9,
    /// aligned with `nexum_swarm::side_effect`).
    #[test]
    fn side_effect_as_str_canonical_vocabulary() {
        assert_eq!(SideEffect::None.as_str(), "none");
        assert_eq!(SideEffect::File.as_str(), "fs");
        assert_eq!(SideEffect::Command.as_str(), "shell");
    }

    /// NX-FU-02 (achievable part, post P0-D): the `side_effect` declared
    /// per tool/op exactly match the canonical vocabulary — `fs`:
    /// read/list → `none`, write/edit → `fs`; `shell` → `shell`; `sql` →
    /// `none` (P0-D: `Store::query` only executes guaranteed readonly
    /// queries, `stmt.readonly()` — the tool mutates nothing).
    #[tokio::test]
    async fn side_effect_per_tool_matches_contract() {
        let path = std::env::temp_dir().join(format!("nexum-tools-se-{}-0", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = std::sync::Arc::new(nexum_store::Store::open(&path).await.unwrap());
        let reg = super::Registry::new()
            .register(crate::FsTool::tool())
            .register(crate::ShellTool::tool())
            .register(crate::SqlTool::tool(store));
        let side_effect = |name: &str, args: serde_json::Value| {
            let (_, _, _, side) = reg.describe(name, &args).expect("outil enregistré");
            side.as_str().to_owned()
        };
        // fs: read/list without effect, write/edit = file effect.
        assert_eq!(
            side_effect("fs", serde_json::json!({"op": "read", "path": "a"})),
            "none"
        );
        assert_eq!(
            side_effect("fs", serde_json::json!({"op": "list", "path": "a"})),
            "none"
        );
        assert_eq!(
            side_effect("fs", serde_json::json!({"op": "write", "path": "a"})),
            "fs"
        );
        assert_eq!(
            side_effect("fs", serde_json::json!({"op": "edit", "path": "a"})),
            "fs"
        );
        // shell: command execution.
        assert_eq!(
            side_effect("shell", serde_json::json!({"command": "echo x"})),
            "shell"
        );
        // sql: guaranteed readonly (P0-D).
        assert_eq!(
            side_effect("sql", serde_json::json!({"sql": "SELECT 1"})),
            "none"
        );
        let _ = std::fs::remove_file(&path);
    }
}
