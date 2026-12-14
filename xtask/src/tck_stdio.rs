//! TCK real stdio transport (NX-018) — complement to the in-memory harness.
//!
//! These scenarios spawn the **real** `nexum --acp` binary (scripted mock
//! provider, no network) and speak JSON-RPC over its stdin/stdout pipes,
//! like a real ACP client:
//! - JSON-Lines framing (one line per message);
//! - one binary spawn **per scenario** (never per message);
//! - reading with a bounded timeout (reader thread + channel, never an
//!   indefinite block, no busy-wait);
//! - systematic assertion of **stdout purity**: every line received must
//!   be a valid JSON-RPC message (no stray log); stderr is captured
//!   separately (diagnostics only, never protocol).
//!
//! The binary is resolved in `target/debug`; if it is missing, the
//! scenarios are reported as « non exécutés » (never « pass ») and the gate
//! fails with the required action (in CI, the `build` step always precedes
//! the TCK).

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::tck::{ScenResult, ScenarioResult, Status, check, fresh_dir, fresh_path, request};

/// Timeout per message received on stdout.
const RECV_TIMEOUT: Duration = Duration::from_secs(30);
/// Wait delay for the process exit after closing stdin.
const EXIT_WAIT: Duration = Duration::from_secs(15);
/// Exit polling step (no busy-wait: bounded sleep between polls).
const EXIT_POLL: Duration = Duration::from_millis(50);
/// Action message when the binary is not built.
const BINARY_ACTION: &str = "binaire `nexum` introuvable dans target/debug — \
lance `cargo build -p nexum-cli` d'abord (en CI, le step build précède le TCK)";

// --------------------------------------------------------------------------
// Binary resolution
// --------------------------------------------------------------------------

fn resolve_binary() -> Result<PathBuf, String> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .ok_or("racine du workspace introuvable")?;
    let exe = if cfg!(windows) { "nexum.exe" } else { "nexum" };
    let bin = root.join("target").join("debug").join(exe);
    if bin.is_file() {
        Ok(bin)
    } else {
        Err(BINARY_ACTION.to_owned() + &format!(" ({} absent)", bin.display()))
    }
}

// --------------------------------------------------------------------------
// Stdio harness (ACP client on the real binary's pipes)
// --------------------------------------------------------------------------

struct StdioHarness {
    child: Child,
    /// `None` after voluntary closure of stdin (EOF sent to the agent).
    stdin: Option<ChildStdin>,
    /// Stdout lines (reader thread → channel; EOF = Sender dropped).
    rx: Receiver<String>,
    /// Stderr captured separately (diagnostics, never protocol).
    stderr: Arc<Mutex<Vec<String>>>,
}

/// Writes the generic mock script (text reply, deterministic, offline).
fn write_mock_script(dir: &Path) -> Result<PathBuf, String> {
    let path = dir.join("script.json");
    std::fs::write(&path, r#"[ { "text": "réponse mock TCK stdio" } ]"#)
        .map_err(|e| format!("écrit le script mock : {e}"))?;
    Ok(path)
}

impl StdioHarness {
    /// Spawn per scenario: mock script + store in fresh temporary files
    /// (no network, no API).
    fn spawn_default(kind: &str) -> Result<Self, String> {
        let dir = fresh_dir(kind);
        let script = write_mock_script(&dir)?;
        let store = fresh_path(&format!("{kind}.sqlite"));
        Self::spawn(&store, &script)
    }

    fn spawn(store: &Path, script: &Path) -> Result<Self, String> {
        let bin = resolve_binary()?;
        let mut child = Command::new(&bin)
            .arg("--acp")
            .arg("--mock")
            .arg(script)
            .arg("--store")
            .arg(store)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("spawn de `{}` : {e}", bin.display()))?;
        let stdin = child.stdin.take().ok_or("stdin du binaire introuvable")?;
        let stdout = child.stdout.take().ok_or("stdout du binaire introuvable")?;
        let stderr = child.stderr.take().ok_or("stderr du binaire introuvable")?;
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        // Stdout reader thread: accumulation up to the `\n` (large messages
        // included); the end of the stream closes the channel (Sender
        // dropped) and the caller sees it via `recv_timeout` (never an
        // indefinite block).
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let trimmed = line.trim_end_matches(['\r', '\n']).to_owned();
                        if tx.send(trimmed).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        // Stderr reader thread: bounded diagnostics (200 lines).
        let log = Arc::new(Mutex::new(Vec::new()));
        let log_clone = Arc::clone(&log);
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let mut buf = log_clone.lock().expect("verrou stderr");
                        if buf.len() < 200 {
                            buf.push(line.trim_end().to_owned());
                        }
                    }
                }
            }
        });
        Ok(Self {
            child,
            stdin: Some(stdin),
            rx,
            stderr: log,
        })
    }

    /// Writes a JSON line (a JSON-RPC message) + flush.
    fn send(&self, msg: &Value) -> Result<(), String> {
        self.send_raw(&msg.to_string())
    }

    /// Writes a raw line (for the « non-JSON line » scenario).
    fn send_raw(&self, line: &str) -> Result<(), String> {
        let mut stdin = self.stdin.as_ref().ok_or("stdin déjà fermé")?;
        writeln!(stdin, "{line}")
            .and_then(|()| stdin.flush())
            .map_err(|e| format!("écriture stdin : {e}"))
    }

    fn stderr_dump(&self) -> String {
        self.stderr
            .lock()
            .map(|b| b.join(" | "))
            .unwrap_or_else(|_| "<stderr illisible>".to_owned())
    }

    /// Receives the next message with a bounded timeout. **Stdout purity**
    /// is asserted here, systematically: every line received must be a
    /// valid JSON-RPC message (no stray log tolerated).
    fn recv_before(&self, deadline: Instant) -> Result<Value, String> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("aucune ligne sur stdout en temps utile".to_owned());
        }
        let line = match self.rx.recv_timeout(remaining) {
            Ok(l) => l,
            Err(RecvTimeoutError::Timeout) => {
                return Err("aucune ligne sur stdout en temps utile".to_owned());
            }
            Err(RecvTimeoutError::Disconnected) => {
                return Err(format!(
                    "stdout fermé avant toute réponse (processus mort ?) — stderr : {}",
                    self.stderr_dump()
                ));
            }
        };
        let msg: Value = serde_json::from_str(&line).map_err(|e| {
            format!("STDOUT POLLUÉ (ligne non JSON — log parasite ?) : {e} — ligne : {line}")
        })?;
        if msg.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return Err(format!("message non JSON-RPC (jsonrpc absent) : {msg}"));
        }
        Ok(msg)
    }

    fn recv(&self) -> Result<Value, String> {
        self.recv_before(Instant::now() + RECV_TIMEOUT)
    }

    /// Response to request `id` (interleaved notifications are skipped).
    fn recv_response(&self, id: i64) -> Result<Value, String> {
        let deadline = Instant::now() + RECV_TIMEOUT;
        loop {
            let msg = self.recv_before(deadline)?;
            if msg.get("id").and_then(Value::as_i64) == Some(id) {
                return Ok(msg);
            }
        }
    }

    /// Closes stdin: the agent sees EOF on its input.
    fn close_stdin(&mut self) {
        self.stdin = None;
    }

    /// Waits for the process exit within a bounded delay (polling with sleep,
    /// no busy-wait) and returns its exit code.
    fn exit_code_within(&mut self, wait: Duration) -> Result<i32, String> {
        let deadline = Instant::now() + wait;
        loop {
            match self
                .child
                .try_wait()
                .map_err(|e| format!("try_wait : {e}"))?
            {
                Some(status) => {
                    return status.code().ok_or_else(|| {
                        "le processus a été tué par un signal (pas de code de sortie)".to_owned()
                    });
                }
                None if Instant::now() >= deadline => {
                    return Err(format!(
                        "le processus n'est pas sorti dans le délai ({wait:?}) — stderr : {}",
                        self.stderr_dump()
                    ));
                }
                None => std::thread::sleep(EXIT_POLL),
            }
        }
    }
}

impl Drop for StdioHarness {
    fn drop(&mut self) {
        // Best-effort cleanup: EOF then kill — never an orphaned process,
        // even if the scenario failed along the way.
        self.stdin = None;
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// --------------------------------------------------------------------------
// ACP client helpers (raw JSON — we speak the wire, not the SDK)
// --------------------------------------------------------------------------

fn initialize(h: &StdioHarness, id: i64, caps: Value) -> Result<Value, String> {
    h.send(&request(
        id,
        "initialize",
        json!({ "protocolVersion": 1, "clientCapabilities": caps }),
    ))?;
    let resp = h.recv_response(id)?;
    if let Some(e) = resp.get("error") {
        return Err(format!("initialize en erreur : {e}"));
    }
    Ok(resp)
}

fn session_new(h: &StdioHarness, id: i64, cwd: &Path) -> Result<String, String> {
    // `mcpServers` is required on the wire (the in-memory harness emitted
    // it via the typed struct) — empty array: no MCP server.
    h.send(&request(
        id,
        "session/new",
        json!({ "cwd": cwd, "mcpServers": [] }),
    ))?;
    let resp = h.recv_response(id)?;
    if let Some(e) = resp.get("error") {
        return Err(format!("session/new en erreur : {e}"));
    }
    resp["result"]["sessionId"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("pas de sessionId dans la réponse : {resp}"))
}

// --------------------------------------------------------------------------
// Stdio transport scenarios
// --------------------------------------------------------------------------

fn stdio_init_answers() -> ScenResult {
    let h = StdioHarness::spawn_default("stdio-init")?;
    let resp = initialize(&h, 1, json!({}))?;
    // The line read in full proves the server's flush.
    check(
        resp["result"]["protocolVersion"] == 1,
        format!("protocolVersion attendu 1, reçu : {resp}"),
    )?;
    check(
        resp["result"]["agentInfo"]["name"] == "nexum",
        format!("agentInfo.name != nexum : {resp}"),
    )
}

fn stdio_init_then_session_new() -> ScenResult {
    let dir = fresh_dir("stdio-seq");
    let h = StdioHarness::spawn_default("stdio-seq")?;
    initialize(&h, 1, json!({}))?;
    let sid = session_new(&h, 2, &dir)?;
    check(!sid.is_empty(), "sessionId vide")
}

fn stdio_non_json_line_is_parse_error() -> ScenResult {
    let h = StdioHarness::spawn_default("stdio-badjson")?;
    initialize(&h, 1, json!({}))?;
    h.send_raw("ceci n'est pas du JSON")?;
    let err = h.recv()?;
    check(
        err["id"].is_null() && err["error"]["code"] == -32700,
        format!("erreur de parse attendue (id null, -32700), reçu : {err}"),
    )?;
    // The connection survives: a valid request behind gets a response.
    let resp = initialize(&h, 2, json!({}))?;
    check(
        resp["result"]["protocolVersion"] == 1,
        format!("l'agent n'a pas survécu à la ligne non-JSON : {resp}"),
    )
}

fn stdio_unknown_method_32601() -> ScenResult {
    let h = StdioHarness::spawn_default("stdio-meth")?;
    initialize(&h, 1, json!({}))?;
    h.send(&request(9, "bogus/method", json!({})))?;
    let resp = h.recv_response(9)?;
    check(
        resp["error"]["code"] == -32601,
        format!("code attendu -32601, reçu : {resp}"),
    )
}

fn stdio_large_message_1mb() -> ScenResult {
    let h = StdioHarness::spawn_default("stdio-large")?;
    // ~1 MiB in ONE line (unknown clientCapabilities field, ignored by the
    // schema): framing and line-by-line reading must hold the load.
    let padding = "x".repeat(1024 * 1024);
    let resp = initialize(&h, 1, json!({ "tckPadding": padding }))?;
    check(
        resp["result"]["protocolVersion"] == 1,
        format!("réponse attendue à l'init ~1 Mo, reçu : {resp}"),
    )
}

fn stdio_eof_clean_exit() -> ScenResult {
    let mut h = StdioHarness::spawn_default("stdio-eof")?;
    initialize(&h, 1, json!({}))?;
    h.close_stdin(); // EOF during inactivity
    let code = h.exit_code_within(EXIT_WAIT)?;
    check(
        code == 0,
        format!("sortie propre attendue (0) sur EOF stdin, code : {code}"),
    )
}

fn stdio_close_during_prompt_clean_exit() -> ScenResult {
    let dir = fresh_dir("stdio-prompt");
    let mut h = StdioHarness::spawn_default("stdio-prompt")?;
    initialize(&h, 1, json!({}))?;
    let sid = session_new(&h, 2, &dir)?;
    h.send(&request(
        3,
        "session/prompt",
        json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "dis bonjour" }] }),
    ))?;
    h.close_stdin(); // closure during a request (mock turn)
    let code = h.exit_code_within(EXIT_WAIT)?;
    check(
        code == 0,
        format!("sortie propre attendue malgré la fermeture pendant le tour, code : {code}"),
    )
}

// --------------------------------------------------------------------------
// Launch
// --------------------------------------------------------------------------

struct StdioRunner {
    id: &'static str,
    description: &'static str,
    run: fn() -> ScenResult,
}

fn runner(id: &'static str, description: &'static str, f: fn() -> ScenResult) -> StdioRunner {
    StdioRunner {
        id,
        description,
        run: f,
    }
}

fn runners() -> Vec<StdioRunner> {
    vec![
        runner(
            "stdio-init-answers",
            "transport réel : initialize répond protocolVersion 1 sur stdout (flush vérifié)",
            stdio_init_answers,
        ),
        runner(
            "stdio-init-then-session-new",
            "transport réel : plusieurs requêtes successives sur la même connexion",
            stdio_init_then_session_new,
        ),
        runner(
            "stdio-non-json-line-is-parse-error",
            "ligne non-JSON sur stdin → -32700 (id null) sans crash, la connexion survit",
            stdio_non_json_line_is_parse_error,
        ),
        runner(
            "stdio-unknown-method-32601",
            "méthode inconnue sur stdio réel → -32601 (§7.5)",
            stdio_unknown_method_32601,
        ),
        runner(
            "stdio-large-message-1mb",
            "message ~1 Mo en une ligne → réponse correcte (framing JSON-Lines)",
            stdio_large_message_1mb,
        ),
        runner(
            "stdio-eof-clean-exit",
            "EOF stdin pendant l'inactivité → exit 0 dans le délai, sans panic",
            stdio_eof_clean_exit,
        ),
        runner(
            "stdio-close-during-prompt-clean-exit",
            "fermeture stdin pendant un session/prompt → exit 0 dans le délai, sans panic",
            stdio_close_during_prompt_clean_exit,
        ),
    ]
}

/// Runs the stdio transport scenarios.
///
/// If the binary is not built: the scenarios are reported as « non exécutés »
/// (never « pass ») and the required action is returned to the caller
/// (the gate fails cleanly).
pub(crate) fn run_transport_scenarios() -> (Vec<ScenarioResult>, Option<String>) {
    if resolve_binary().is_err() {
        let results = runners()
            .into_iter()
            .map(|r| ScenarioResult {
                id: r.id,
                description: r.description,
                status: Status::NotRun,
                detail: Some("non exécuté : binaire absent".to_owned()),
            })
            .collect();
        return (results, Some(BINARY_ACTION.to_owned()));
    }
    let mut out = Vec::new();
    for r in runners() {
        eprintln!("tck : {} (transport stdio) …", r.id);
        match (r.run)() {
            Ok(()) => out.push(ScenarioResult {
                id: r.id,
                description: r.description,
                status: Status::Pass,
                detail: None,
            }),
            Err(detail) => {
                eprintln!("    ÉCHEC : {detail}");
                out.push(ScenarioResult {
                    id: r.id,
                    description: r.description,
                    status: Status::Fail,
                    detail: Some(detail),
                });
            }
        }
    }
    (out, None)
}
