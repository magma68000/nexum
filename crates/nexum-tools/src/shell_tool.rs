//! `shell` tool: command execution in a PTY (backlog NX-028).
//!
//! - PTY via `portable-pty` (ConPTY on Windows, ptmx on Unix)
//! - kill interrupts the **process group** (Unix) / the tree (Windows,
//!   known limitation for children of children)
//! - exit code captured (`exit_code`)
//! - timeout and turn cancellation: kill + final status (NX-010)
//! - bounded output (1 Mo) to avoid saturating memory

use serde_json::{Value, json};
use std::future::Future;
use std::io::Read;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use tokio::sync::mpsc;

use super::ToolCtx;
use super::registry::ToolHandler;
use super::registry::{SideEffect, Tool, ToolError, ToolKind, ToolResult};

const DEFAULT_TIMEOUT_SECS: u64 = 120;
const MAX_TIMEOUT_SECS: u64 = 600;
const MAX_OUTPUT_BYTES: usize = 1_000_000;
const DEFAULT_ROWS: u16 = 40;
const DEFAULT_COLS: u16 = 200;

/// `shell` tool.
pub struct ShellTool;

impl ShellTool {
    /// Tool ready for registration (schema + description).
    #[must_use]
    pub fn tool() -> Tool {
        let schema = json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "Commande à exécuter dans le shell du workspace."
                },
                "timeout_secs": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 600,
                    "description": "Délai maximal en secondes (défaut 120)."
                }
            },
            "required": ["command"]
        });
        Tool::new(
            "shell",
            "Exécute une commande dans un PTY (shell : `sh` sur Unix, `cmd` sur Windows). \
             La sortie est bornée ; les commandes longues sont tuées au timeout ou à \
             l'annulation du tour. Le code de sortie est renvoyé.",
            schema,
            Arc::new(ShellTool),
        )
    }
}

impl ToolHandler for ShellTool {
    fn run(
        &self,
        args: &Value,
        ctx: &ToolCtx,
    ) -> Pin<Box<dyn Future<Output = Result<ToolResult, ToolError>> + Send + '_>> {
        let Some(command) = args.get("command").and_then(Value::as_str) else {
            return Box::pin(async { Err(ToolError::InvalidArgs("command manquant".to_owned())) });
        };
        let timeout_secs = args
            .get("timeout_secs")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_TIMEOUT_SECS)
            .clamp(1, MAX_TIMEOUT_SECS);
        let cwd = ctx.cwd.clone();
        let cancel = ctx.cancel.clone();
        let command = command.to_owned();

        Box::pin(async move {
            let pair = native_pty_system()
                .openpty(PtySize {
                    rows: DEFAULT_ROWS,
                    cols: DEFAULT_COLS,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .map_err(|e| ToolError::Io(format!("ouverture du PTY : {e}")))?;

            let mut cmd = CommandBuilder::new(shell_binary());
            #[cfg(unix)]
            {
                cmd.arg("-c");
                cmd.arg(&command);
            }
            #[cfg(windows)]
            {
                cmd.arg("/C");
                cmd.arg(&command);
            }
            cmd.cwd(cwd);

            let mut child = pair
                .slave
                .spawn_command(cmd)
                .map_err(|e| ToolError::Io(format!("spawn : {e}")))?;
            let mut killer = child.clone_killer();
            let reader = pair
                .master
                .try_clone_reader()
                .map_err(|e| ToolError::Io(format!("lecteur PTY : {e}")))?;

            let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
            std::thread::spawn(move || {
                let mut reader = reader;
                let mut buf = [0u8; 8192];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            if tx.send(buf[..n].to_vec()).is_err() {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
            });

            // The `wait` runs in parallel: on some platforms (ConPTY) the
            // end of PTY reading is not reliable after the child's death;
            // process end is the source of truth.
            let mut wait_handle = tokio::task::spawn_blocking(move || child.wait());

            let mut out: Vec<u8> = Vec::new();
            let mut overflow = false;
            let mut timed_out = false;
            let mut killed = false;
            let mut final_status: Option<std::io::Result<portable_pty::ExitStatus>> = None;
            loop {
                tokio::select! {
                    _ = cancel.cancelled(), if !killed => {
                        killed = true;
                        let _ = killer.kill();
                    }
                    _ = tokio::time::sleep(Duration::from_secs(timeout_secs)), if !killed => {
                        killed = true;
                        timed_out = true;
                        let _ = killer.kill();
                    }
                    chunk = rx.recv() => match chunk {
                        Some(c) => {
                            if !overflow {
                                out.extend(c);
                                if out.len() >= MAX_OUTPUT_BYTES {
                                    overflow = true;
                                    let _ = killer.kill();
                                }
                            }
                        }
                        None => break,
                    },
                    res = &mut wait_handle => {
                        // Process finished: the reader may still drain the
                        // buffer (ConPTY) — wait a short while.
                        let deadline =
                            tokio::time::Instant::now() + Duration::from_millis(300);
                        loop {
                            tokio::select! {
                                c = rx.recv() => match c {
                                    Some(chunk) => {
                                        if !overflow {
                                            out.extend(chunk);
                                        }
                                    }
                                    None => break,
                                },
                                _ = tokio::time::sleep_until(deadline) => break,
                            }
                        }
                        final_status = Some(
                            res.map_err(|e| std::io::Error::other(e.to_string()))
                                .and_then(|r| r),
                        );
                        break;
                    }
                }
            }

            let status = match final_status {
                Some(s) => s.map_err(|e| ToolError::Io(format!("wait : {e}")))?,
                // Exited by reader EOF: the wait must complete immediately.
                None => wait_handle
                    .await
                    .map_err(|e| ToolError::Io(format!("wait : {e}")))?
                    .map_err(|e| ToolError::Io(format!("wait : {e}")))?,
            };

            let mut text = String::from_utf8_lossy(&out).to_string();
            let mut result = ToolResult {
                output: String::new(),
                is_error: !status.success(),
                exit_code: Some(status.exit_code() as i32),
                truncated: overflow,
                side_effect: SideEffect::Command,
            };
            if timed_out {
                text.push_str(&format!(
                    "\n… [timeout après {timeout_secs} s — processus tué]"
                ));
                result.is_error = true;
            }
            if overflow {
                text.push_str("\n… [sortie tronquée à 1 Mo — processus tué]");
                result.truncated = true;
            }
            result.output = text;
            Ok(result)
        })
    }

    fn side_effect(&self, _args: &Value) -> SideEffect {
        SideEffect::Command
    }

    fn kind(&self, _args: &Value) -> ToolKind {
        ToolKind::Execute
    }

    fn mutates(&self, _args: &Value) -> bool {
        true
    }

    fn title(&self, args: &Value) -> String {
        let command = args.get("command").and_then(Value::as_str).unwrap_or("");
        let first_line = command.lines().next().unwrap_or("");
        if first_line.chars().count() > 60 {
            let mut t: String = first_line.chars().take(60).collect();
            t.push('…');
            t
        } else {
            first_line.to_owned()
        }
    }
}

#[cfg(unix)]
fn shell_binary() -> &'static str {
    "sh"
}

#[cfg(windows)]
fn shell_binary() -> &'static str {
    "cmd"
}

/// Raw result of a PTY execution (exposed for the resize tests).
#[cfg(test)]
#[derive(Debug)]
pub struct PtyOutcome {
    /// Raw output.
    pub output: String,
    /// Exit status (0 = success).
    pub exit_code: u32,
    /// Success?
    pub success: bool,
}

/// Runs a simple command in a PTY of a given size (tests: resize).
#[cfg(test)]
pub async fn run_in_pty(command: &str, rows: u16, cols: u16) -> Result<PtyOutcome, ToolError> {
    let pair = native_pty_system()
        .openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|e| ToolError::Io(format!("ouverture du PTY : {e}")))?;
    let mut cmd = CommandBuilder::new(shell_binary());
    #[cfg(unix)]
    {
        cmd.arg("-c");
        cmd.arg(command);
    }
    #[cfg(windows)]
    {
        cmd.arg("/C");
        cmd.arg(command);
    }
    let mut child = pair
        .slave
        .spawn_command(cmd)
        .map_err(|e| ToolError::Io(format!("spawn : {e}")))?;
    let reader = pair
        .master
        .try_clone_reader()
        .map_err(|e| ToolError::Io(format!("lecteur PTY : {e}")))?;

    let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut reader = reader;
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    // Same precautions as `run`: process end is authoritative.
    let mut wait_handle = tokio::task::spawn_blocking(move || child.wait());
    let mut out: Vec<u8> = Vec::new();
    loop {
        tokio::select! {
            chunk = rx.recv() => {
                match chunk {
                    Some(c) => out.extend(c),
                    None => break,
                }
            }
            res = &mut wait_handle => {
                let deadline =
                    tokio::time::Instant::now() + Duration::from_millis(300);
                loop {
                    tokio::select! {
                        c = rx.recv() => match c {
                            Some(chunk) => out.extend(chunk),
                            None => break,
                        },
                        _ = tokio::time::sleep_until(deadline) => break,
                    }
                }
                let status = res
                    .map_err(|e| ToolError::Io(format!("wait : {e}")))?
                    .map_err(|e| ToolError::Io(format!("wait : {e}")))?;
                return Ok(PtyOutcome {
                    output: String::from_utf8_lossy(&out).to_string(),
                    exit_code: status.exit_code(),
                    success: status.success(),
                });
            }
        }
    }
    let status = wait_handle
        .await
        .map_err(|e| ToolError::Io(format!("wait : {e}")))?
        .map_err(|e| ToolError::Io(format!("wait : {e}")))?;
    Ok(PtyOutcome {
        output: String::from_utf8_lossy(&out).to_string(),
        exit_code: status.exit_code(),
        success: status.success(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Guard: a PTY test must never hang (CI).
    const GUARD: std::time::Duration = std::time::Duration::from_secs(30);

    /// Portable Unix/Windows "sleeps N seconds" command.
    fn long_sleep(secs: u64) -> String {
        #[cfg(unix)]
        {
            format!("sleep {secs}")
        }
        #[cfg(windows)]
        {
            format!("timeout /t {secs} /nobreak >nul")
        }
    }

    #[tokio::test]
    async fn shell_captures_output_and_exit_code() {
        let tool = ShellTool::tool();
        let result = tokio::time::timeout(
            GUARD,
            tool.run(
                &json!({"command": "echo bonjour && exit 3"}),
                &ToolCtx::for_test(std::env::temp_dir().to_path_buf()),
            ),
        )
        .await
        .expect("timeout du garde-fou PTY")
        .unwrap();
        assert!(
            result.output.contains("bonjour"),
            "sortie : {}",
            result.output
        );
        assert_eq!(result.exit_code, Some(3));
        assert!(result.is_error);
        assert_eq!(result.side_effect, SideEffect::Command);
    }

    #[tokio::test]
    async fn shell_kills_long_running_command_on_cancel() {
        let ctx = ToolCtx::for_test(std::env::temp_dir().to_path_buf());
        let cancel = ctx.cancel.clone();
        let tool = ShellTool::tool();
        let fut = tool.run(
            &json!({"command": long_sleep(30), "timeout_secs": 300}),
            &ctx,
        );
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            cancel.cancel();
        });
        let result = tokio::time::timeout(GUARD, fut)
            .await
            .expect("timeout du garde-fou PTY (annulation)")
            .unwrap();
        // The turn is cancelled: the tool signals the cancellation or a
        // failure.
        assert!(result.is_error);
    }

    #[tokio::test]
    async fn shell_timeout_kills_and_reports() {
        let ctx = ToolCtx::for_test(std::env::temp_dir().to_path_buf());
        let tool = ShellTool::tool();
        let result = tokio::time::timeout(
            GUARD,
            tool.run(&json!({"command": long_sleep(30), "timeout_secs": 1}), &ctx),
        )
        .await
        .expect("timeout du garde-fou PTY")
        .unwrap();
        assert!(result.is_error);
        assert!(
            result.output.contains("timeout"),
            "sortie : {}",
            result.output
        );
    }

    #[test]
    fn pty_resize_is_functional() {
        // The resize must be applied: the command reports the size.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let out = tokio::time::timeout(GUARD, async {
                #[cfg(unix)]
                {
                    run_in_pty("stty size", 31, 77).await.unwrap()
                }
                #[cfg(windows)]
                {
                    // `[Console]::WindowWidth`: locale-independent read of
                    // the console width (the `mode con` label is localized).
                    run_in_pty(
                        "powershell -NoProfile -Command [Console]::WindowWidth",
                        25,
                        99,
                    )
                    .await
                    .unwrap()
                }
            })
            .await
            .expect("timeout du garde-fou PTY (resize)");
            #[cfg(unix)]
            assert_eq!(out.output.trim(), "31 77");
            #[cfg(windows)]
            assert!(
                out.output.trim().contains("99"),
                "largeur attendue 99, sortie : {}",
                out.output
            );
        });
    }

    #[test]
    fn pty_process_group_is_killed() {
        // The process tree is killed with its root: a grandchild (background
        // sleep) does not survive the group kill.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            #[cfg(unix)]
            {
                let pid_file =
                    std::env::temp_dir().join(format!("nexum-pgid-{}", std::process::id()));
                let _ = std::fs::remove_file(&pid_file);
                let cleanup_file = pid_file.clone();
                let pid_file_str = pid_file.display().to_string();
                let command = format!("sleep 60 & echo $! > {pid_file_str}; sleep 60");
                let tool = ShellTool::tool();
                let result = tokio::time::timeout(
                    GUARD,
                    tool.run(
                        &json!({"command": command, "timeout_secs": 1}),
                        &ToolCtx::for_test(std::env::temp_dir().to_path_buf()),
                    ),
                )
                .await
                .expect("timeout du garde-fou PTY (groupe)")
                .unwrap();
                assert!(result.is_error);
                // The background child must be dead (no process at this PID).
                let pid_str = tokio::time::timeout(
                    Duration::from_secs(5),
                    tokio::task::spawn_blocking(move || {
                        let p = std::fs::read_to_string(pid_file).ok()?;
                        let pid: i32 = p.trim().parse().ok()?;
                        let status = std::process::Command::new("kill")
                            .args(["-0", &pid.to_string()])
                            .output()
                            .ok()?;
                        Some(status.status.success())
                    }),
                )
                .await
                .expect("délai de vérification de l'orphelin")
                .unwrap()
                .unwrap();
                assert!(
                    pid_str != Some(true),
                    "l'enfant du groupe a survécu au kill (PID encore vivant)"
                );
                let _ = std::fs::remove_file(cleanup_file);
            }
            #[cfg(windows)]
            {
                // On Windows, portable-pty kills the direct process; the
                // full-tree guarantee is limited (documented).
                let tool = ShellTool::tool();
                let result = tokio::time::timeout(
                    GUARD,
                    tool.run(
                        &json!({"command": "timeout /t 60", "timeout_secs": 1}),
                        &ToolCtx::for_test(std::env::temp_dir().to_path_buf()),
                    ),
                )
                .await
                .expect("timeout du garde-fou PTY (groupe, windows)")
                .unwrap();
                assert!(result.is_error);
            }
        });
    }
}
