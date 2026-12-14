//! TCK transport stdio réel (NX-018) — complément du harnais en mémoire.
//!
//! Ces scénarios spawn le **vrai** binaire `nexum --acp` (provider mock
//! scripté, aucun réseau) et parlent JSON-RPC sur ses pipes stdin/stdout,
//! comme un vrai client ACP :
//! - framing JSON-Lines (une ligne par message) ;
//! - un spawn du binaire **par scénario** (jamais par message) ;
//! - lecture avec timeout borné (thread lecteur + canal, jamais un blocage
//!   indéfini, pas de busy-wait) ;
//! - assertion systématique de la **pureté de stdout** : chaque ligne reçue
//!   doit être un message JSON-RPC valide (aucun log parasite) ; stderr est
//!   capté séparément (diagnostics seulement, jamais du protocole).
//!
//! Le binaire est résolu dans `target/debug` ; s'il est absent, les scénarios
//! sont signalés « non exécutés » (jamais « pass ») et la gate échoue avec
//! l'action requise (en CI, le step `build` précède toujours le TCK).

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::tck::{ScenResult, ScenarioResult, Status, check, fresh_dir, fresh_path, request};

/// Timeout par message reçu sur stdout.
const RECV_TIMEOUT: Duration = Duration::from_secs(30);
/// Délai d'attente de la sortie du processus après fermeture de stdin.
const EXIT_WAIT: Duration = Duration::from_secs(15);
/// Pas du sondage de sortie (pas de busy-wait : sommeil borné entre sondes).
const EXIT_POLL: Duration = Duration::from_millis(50);
/// Message d'action quand le binaire n'est pas buildé.
const BINARY_ACTION: &str = "binaire `nexum` introuvable dans target/debug — \
lance `cargo build -p nexum-cli` d'abord (en CI, le step build précède le TCK)";

// --------------------------------------------------------------------------
// Résolution du binaire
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
// Harnais stdio (client ACP sur les pipes du vrai binaire)
// --------------------------------------------------------------------------

struct StdioHarness {
    child: Child,
    /// `None` après fermeture volontaire de stdin (EOF envoyé à l'agent).
    stdin: Option<ChildStdin>,
    /// Lignes stdout (thread lecteur → canal ; EOF = Sender droppé).
    rx: Receiver<String>,
    /// stderr capté séparément (diagnostics, jamais du protocole).
    stderr: Arc<Mutex<Vec<String>>>,
}

/// Écrit le script mock générique (réponse texte, déterministe, hors ligne).
fn write_mock_script(dir: &Path) -> Result<PathBuf, String> {
    let path = dir.join("script.json");
    std::fs::write(&path, r#"[ { "text": "réponse mock TCK stdio" } ]"#)
        .map_err(|e| format!("écrit le script mock : {e}"))?;
    Ok(path)
}

impl StdioHarness {
    /// Spawn par scénario : script mock + store dans des fichiers temporaires
    /// frais (aucun réseau, aucune API).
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
        // Thread lecteur stdout : accumulation jusqu'au `\n` (gros messages
        // inclus) ; la fin du flux ferme le canal (Sender droppé) et l'appelant
        // le voit via `recv_timeout` (jamais un blocage indéfini).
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
        // Thread lecteur stderr : diagnostics bornés (200 lignes).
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

    /// Écrit une ligne JSON (un message JSON-RPC) + flush.
    fn send(&self, msg: &Value) -> Result<(), String> {
        self.send_raw(&msg.to_string())
    }

    /// Écrit une ligne brute (pour le scénario « ligne non-JSON »).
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

    /// Reçoit le prochain message avec timeout borné. La **pureté de stdout**
    /// est assertée ici, systématiquement : chaque ligne reçue doit être un
    /// message JSON-RPC valide (aucun log parasite toléré).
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

    /// Réponse à la requête `id` (les notifications intercalées sont sautées).
    fn recv_response(&self, id: i64) -> Result<Value, String> {
        let deadline = Instant::now() + RECV_TIMEOUT;
        loop {
            let msg = self.recv_before(deadline)?;
            if msg.get("id").and_then(Value::as_i64) == Some(id) {
                return Ok(msg);
            }
        }
    }

    /// Ferme stdin : l'agent voit EOF sur son entrée.
    fn close_stdin(&mut self) {
        self.stdin = None;
    }

    /// Attend la sortie du processus dans un délai borné (sondage avec sommeil,
    /// pas de busy-wait) et renvoie son code de sortie.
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
        // Nettoyage best-effort : EOF puis kill — jamais de processus orphelin,
        // même si le scénario a échoué en cours de route.
        self.stdin = None;
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// --------------------------------------------------------------------------
// Aides client ACP (JSON brut — on parle le fil, pas le SDK)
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
    // `mcpServers` est requis sur le fil (le harnais en mémoire l'émettait
    // via le struct typé) — tableau vide : aucun serveur MCP.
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
// Scénarios de transport stdio
// --------------------------------------------------------------------------

fn stdio_init_answers() -> ScenResult {
    let h = StdioHarness::spawn_default("stdio-init")?;
    let resp = initialize(&h, 1, json!({}))?;
    // La ligne lue et complète prouve le flush du serveur.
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
    // La connexion survit : une requête valide derrière obtient une réponse.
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
    // ~1 Mo en UNE ligne (champ inconnu de clientCapabilities, ignoré par le
    // schéma) : framing et lecture ligne par ligne doivent tenir la charge.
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
    h.close_stdin(); // EOF pendant l'inactivité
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
    h.close_stdin(); // fermeture pendant une requête (tour mock)
    let code = h.exit_code_within(EXIT_WAIT)?;
    check(
        code == 0,
        format!("sortie propre attendue malgré la fermeture pendant le tour, code : {code}"),
    )
}

// --------------------------------------------------------------------------
// Lancement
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

/// Exécute les scénarios de transport stdio.
///
/// Si le binaire n'est pas buildé : les scénarios sont signalés « non
/// exécutés » (jamais « pass ») et l'action requise est renvoyée à
/// l'appelant (la gate échoue proprement).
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
