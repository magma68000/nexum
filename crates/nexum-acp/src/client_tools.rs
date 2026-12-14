//! Tool delegation to the ACP client (backlog NX-016).
//!
//! If the client declares a capability at `initialize` (`fs.readTextFile`,
//! `fs.writeTextFile`, `terminal`), the corresponding operation is served by
//! an agent→client request (`fs/*`, `terminal/*`); otherwise the local backend
//! (disk / PTY) is used. The root-set boundary is applied **before** any
//! client request, whatever the backend.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use agent_client_protocol::v1::schema::{
    ClientCapabilities, CreateTerminalRequest, KillTerminalRequest, ReadTextFileRequest,
    ReleaseTerminalRequest, TerminalId, TerminalOutputRequest, WaitForTerminalExitRequest,
    WriteTextFileRequest,
};
use agent_client_protocol::{Client, v1::ConnectionTo};
use nexum_core::{
    Registry, SideEffect, ToolCtx, ToolError, ToolHandler, ToolKind, ToolResult, resolve_in_roots,
};
use serde_json::Value;

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Cap on the wait for a client terminal (the client manages its own process;
/// we bound the turn's wait here, aligned with the local PTY).
const CLIENT_TERMINAL_TIMEOUT_SECS: u64 = 300;

/// Shell binary + the "run the command" flag (same choice as the PTY).
fn shell_command() -> (&'static str, &'static str) {
    if cfg!(windows) {
        ("cmd", "/C")
    } else {
        ("sh", "-c")
    }
}

async fn kill_terminal(conn: &ConnectionTo<Client>, session_id: &str, terminal_id: &TerminalId) {
    let _ = conn
        .send_request(KillTerminalRequest::new(
            session_id.to_owned(),
            terminal_id.clone(),
        ))
        .block_task()
        .await;
}

async fn release_terminal(conn: &ConnectionTo<Client>, session_id: &str, terminal_id: &TerminalId) {
    let _ = conn
        .send_request(ReleaseTerminalRequest::new(
            session_id.to_owned(),
            terminal_id.clone(),
        ))
        .block_task()
        .await;
}

/// `fs` tool: `read`/`write` ops go through the client when the
/// corresponding capability is declared; the other ops (and the fallback)
/// stay on the local backend.
struct ClientFsHandler {
    inner: Arc<dyn ToolHandler>,
    conn: ConnectionTo<Client>,
    session_id: String,
    read_via_client: bool,
    write_via_client: bool,
}

impl ToolHandler for ClientFsHandler {
    fn run(&self, args: &Value, ctx: &ToolCtx) -> BoxFuture<'_, Result<ToolResult, ToolError>> {
        let op = args
            .get("op")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let delegate = match op.as_str() {
            "read" => self.read_via_client,
            "write" => self.write_via_client,
            // `edit` / `list`: no ACP equivalent → local backend.
            _ => false,
        };
        if !delegate {
            return self.inner.run(args, ctx);
        }

        let path = args
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let content = args
            .get("content")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let offset = args.get("offset").and_then(Value::as_u64);
        let limit = args.get("limit").and_then(Value::as_u64);
        let conn = self.conn.clone();
        let session_id = self.session_id.clone();
        let roots = ctx.roots.clone();
        let cwd = ctx.cwd.clone();
        let cancel = ctx.cancel.clone();

        Box::pin(async move {
            // Same boundary as the local backend, before any request.
            let target = resolve_in_roots(&roots, &cwd, &path)?;
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            match op.as_str() {
                "read" => {
                    let mut req = ReadTextFileRequest::new(session_id, target);
                    if let Some(offset) = offset {
                        req = req.line(offset as u32);
                    }
                    if let Some(limit) = limit {
                        req = req.limit(limit as u32);
                    }
                    let resp =
                        conn.send_request(req).block_task().await.map_err(|e| {
                            ToolError::Io(format!("client fs/read_text_file : {e}"))
                        })?;
                    Ok(ToolResult::text(resp.content))
                }
                "write" => {
                    let Some(content) = content else {
                        return Err(ToolError::InvalidArgs(
                            "write : champ `content` manquant".to_owned(),
                        ));
                    };
                    let display = target.display().to_string();
                    let req = WriteTextFileRequest::new(session_id, target, content.clone());
                    conn.send_request(req)
                        .block_task()
                        .await
                        .map_err(|e| ToolError::Io(format!("client fs/write_text_file : {e}")))?;
                    let size = content.len();
                    Ok(ToolResult::text(format!(
                        "écrit {size} octet(s) vers {display}"
                    )))
                }
                _ => Ok(ToolResult::text("")),
            }
        })
    }

    fn side_effect(&self, args: &Value) -> SideEffect {
        self.inner.side_effect(args)
    }

    fn kind(&self, args: &Value) -> ToolKind {
        self.inner.kind(args)
    }

    fn mutates(&self, args: &Value) -> bool {
        self.inner.mutates(args)
    }

    fn title(&self, args: &Value) -> String {
        self.inner.title(args)
    }
}

/// `shell` tool: execution in a **client** terminal
/// (`terminal/create` → `terminal/wait_for_exit` → `terminal/output` →
/// `terminal/release`), otherwise the local PTY backend.
struct ClientShellHandler {
    inner: Arc<dyn ToolHandler>,
    conn: ConnectionTo<Client>,
    session_id: String,
}

impl ToolHandler for ClientShellHandler {
    fn run(&self, args: &Value, ctx: &ToolCtx) -> BoxFuture<'_, Result<ToolResult, ToolError>> {
        let Some(command) = args.get("command").and_then(Value::as_str) else {
            return Box::pin(async { Err(ToolError::InvalidArgs("command manquant".to_owned())) });
        };
        let timeout_secs = args
            .get("timeout_secs")
            .and_then(Value::as_u64)
            .unwrap_or(120)
            .clamp(1, CLIENT_TERMINAL_TIMEOUT_SECS);
        let conn = self.conn.clone();
        let session_id = self.session_id.clone();
        let cwd = ctx.cwd.clone();
        let cancel = ctx.cancel.clone();
        let command = command.to_owned();

        Box::pin(async move {
            let (bin, flag) = shell_command();
            let create = CreateTerminalRequest::new(session_id.clone(), bin)
                .args(vec![flag.to_owned(), command])
                .cwd(cwd);
            let created = conn
                .send_request(create)
                .block_task()
                .await
                .map_err(|e| ToolError::Io(format!("client terminal/create : {e}")))?;
            let terminal_id = created.terminal_id;

            // Wait for exit: timeout or turn cancellation → the client
            // process is killed (no terminal leak).
            let wait = WaitForTerminalExitRequest::new(session_id.clone(), terminal_id.clone());
            let exit = tokio::select! {
                r = conn.send_request(wait).block_task() => match r {
                    Ok(exit) => exit,
                    Err(e) => {
                        let _ = release_terminal(&conn, &session_id, &terminal_id).await;
                        return Err(ToolError::Io(format!(
                            "client terminal/wait_for_exit : {e}"
                        )));
                    }
                },
                _ = tokio::time::sleep(Duration::from_secs(timeout_secs)) => {
                    let _ = kill_terminal(&conn, &session_id, &terminal_id).await;
                    let _ = release_terminal(&conn, &session_id, &terminal_id).await;
                    return Err(ToolError::Timeout(timeout_secs));
                }
                _ = cancel.cancelled() => {
                    let _ = kill_terminal(&conn, &session_id, &terminal_id).await;
                    let _ = release_terminal(&conn, &session_id, &terminal_id).await;
                    return Err(ToolError::Cancelled);
                }
            };

            let output_req = TerminalOutputRequest::new(session_id.clone(), terminal_id.clone());
            let output = conn
                .send_request(output_req)
                .block_task()
                .await
                .map_err(|e| ToolError::Io(format!("client terminal/output : {e}")))?;

            let _ = release_terminal(&conn, &session_id, &terminal_id).await;
            let exit_code = exit.exit_status.exit_code.map(|c| c as i32);
            let is_error = exit_code.is_none_or(|c| c != 0);
            Ok(ToolResult {
                output: output.output,
                is_error,
                exit_code,
                truncated: output.truncated,
                side_effect: SideEffect::Command,
            })
        })
    }

    fn side_effect(&self, args: &Value) -> SideEffect {
        self.inner.side_effect(args)
    }

    fn kind(&self, args: &Value) -> ToolKind {
        self.inner.kind(args)
    }

    fn mutates(&self, args: &Value) -> bool {
        self.inner.mutates(args)
    }

    fn title(&self, args: &Value) -> String {
        self.inner.title(args)
    }
}

/// Turn registry: the base tools, wrapped in client delegation when the
/// corresponding capability is declared (otherwise local backend).
#[must_use]
pub fn build_registry(
    base: &Registry,
    conn: &ConnectionTo<Client>,
    session_id: &str,
    caps: Option<&ClientCapabilities>,
) -> Registry {
    let mut registry = Registry::new();
    if let Some(fs) = base.get("fs") {
        let wrapped = match caps {
            Some(c) if c.fs.read_text_file || c.fs.write_text_file => {
                fs.with_handler(Arc::new(ClientFsHandler {
                    inner: fs.handler(),
                    conn: conn.clone(),
                    session_id: session_id.to_owned(),
                    read_via_client: c.fs.read_text_file,
                    write_via_client: c.fs.write_text_file,
                }))
            }
            _ => fs.as_ref().clone(),
        };
        registry = registry.register(wrapped);
    }
    if let Some(shell) = base.get("shell") {
        let wrapped = match caps {
            Some(c) if c.terminal => shell.with_handler(Arc::new(ClientShellHandler {
                inner: shell.handler(),
                conn: conn.clone(),
                session_id: session_id.to_owned(),
            })),
            _ => shell.as_ref().clone(),
        };
        registry = registry.register(wrapped);
    }
    // Other (future) tools stay local as-is.
    for (_, tool) in base.iter() {
        if tool.name != "fs" && tool.name != "shell" {
            registry = registry.register(tool.as_ref().clone());
        }
    }
    registry
}
