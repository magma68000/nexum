//! TUI integration tests (NX-117): the binary runs in a pseudo-terminal
//! (shared `support/` harness), keys are sent to it and the rendered
//! screen is read back.
//!
//! These tests complement the terminal-free `nexum-tui` tests (reducer,
//! rendering): they prove the full wiring — raw terminal, key thread,
//! engine event bridge, permission panel. A test ignored by default
//! (`real_model_*`) covers a turn against the real configured model.

#![allow(unused_crate_dependencies)]

mod support;

use std::time::{Duration, Instant};

use support::{SCREEN_TIMEOUT, STORE_FILE, spawn, spawn_in, tmp};

/// NX-117: a mock turn streams its text, `/context`, `/usage` and `/clear`
/// work, then `/exit` quits cleanly (code 0).
#[test]
fn tui_streams_a_turn_and_exits_cleanly() {
    let (mut screen, dir) = spawn(
        "tui",
        "stream",
        r#"[ { "text": "bonjour depuis le mock" } ]"#,
        false,
    );
    // Initial screen: status bar (`mock` model).
    assert!(screen.wait_for("mode:default"), "{}", screen.report());

    screen.send("salut\r");
    assert!(
        screen.wait_for("bonjour depuis le mock"),
        "{}",
        screen.report()
    );

    // `/context`: the block injected into the model (here the root AGENTS.md).
    std::fs::write(dir.join("AGENTS.md"), "# Regles\n\nPas de push force.\n").unwrap();
    screen.send("/context\r");
    assert!(screen.wait_for("Pas de push force."), "{}", screen.report());
    screen.escape();

    // `/usage`: budgets and consumption.
    screen.send("/usage\r");
    assert!(
        screen.wait_for("compaction automatique"),
        "{}",
        screen.report()
    );
    screen.escape();

    // `/clear`: the conversation starts over from scratch, on a new session.
    screen.send("/clear\r");
    assert!(
        screen.wait_for("nouvelle conversation"),
        "{}",
        screen.report()
    );

    // At rest, the exit is immediate (no turn left to finish).
    let quit = Instant::now();
    screen.send("/exit\r");
    assert_eq!(screen.exit_code(), Some(0), "{}", screen.report());
    assert!(
        quit.elapsed() < Duration::from_millis(1500),
        "exit too slow: {:?}",
        quit.elapsed()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// NX-117: a write is frozen behind the permission panel; a refusal leaves
/// the file intact and the tool call is marked as refused.
#[test]
fn tui_asks_before_a_write_and_honours_a_refusal() {
    let script = r#"[
        { "calls": [ { "name": "fs", "args": { "op": "write", "path": "out.txt", "content": "x" } } ] },
        { "text": "termine" }
    ]"#;
    let (mut screen, dir) = spawn("tui", "permission", script, false);
    assert!(screen.wait_for("mode:default"), "{}", screen.report());

    screen.send("ecris\r");
    assert!(screen.wait_for("[y] accepter"), "{}", screen.report());
    // While the permission is pending, nothing is written.
    assert!(!dir.join("out.txt").exists());

    screen.send("n");
    assert!(screen.wait_for("[refus"), "{}", screen.report());
    assert!(screen.wait_for("termine"), "{}", screen.report());
    assert!(
        !dir.join("out.txt").exists(),
        "a refusal must not write the file"
    );

    screen.send("/exit\r");
    assert_eq!(screen.exit_code(), Some(0), "{}", screen.report());
    let _ = std::fs::remove_dir_all(&dir);
}

/// NX-117: an accepted permission lets the write through.
#[test]
fn tui_accepting_a_permission_lets_the_write_through() {
    let script = r#"[
        { "calls": [ { "name": "fs", "args": { "op": "write", "path": "out.txt", "content": "écrit" } } ] },
        { "text": "termine" }
    ]"#;
    let (mut screen, dir) = spawn("tui", "accept", script, false);
    assert!(screen.wait_for("mode:default"), "{}", screen.report());

    screen.send("ecris\r");
    assert!(screen.wait_for("[y] accepter"), "{}", screen.report());
    screen.send("y");
    assert!(screen.wait_for("termine"), "{}", screen.report());

    let deadline = Instant::now() + SCREEN_TIMEOUT;
    while !dir.join("out.txt").exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(
        std::fs::read_to_string(dir.join("out.txt")).unwrap(),
        "écrit"
    );

    screen.send("/exit\r");
    assert_eq!(screen.exit_code(), Some(0), "{}", screen.report());
    let _ = std::fs::remove_dir_all(&dir);
}

/// NX-117: Escape interrupts the in-flight turn (reason `cancelled`) and the
/// TUI stays usable.
#[test]
fn tui_escape_interrupts_a_running_turn() {
    let sleep = if cfg!(windows) {
        "timeout /t 30 /nobreak >nul"
    } else {
        "sleep 30"
    };
    let script = format!(
        r#"[
        {{ "calls": [ {{ "name": "shell", "args": {{ "command": "{sleep}" }} }} ] }},
        {{ "text": "apres" }}
    ]"#
    );
    let (mut screen, dir) = spawn("tui", "interrupt", &script, true);
    assert!(screen.wait_for("mode:default"), "{}", screen.report());

    screen.send("go\r");
    // The tool call lasts 30 s: it is in flight when Escape arrives.
    assert!(screen.wait_for("shell"), "{}", screen.report());
    screen.escape();
    assert!(screen.wait_for("cancelled"), "{}", screen.report());
    assert!(
        !screen.text().contains("apres"),
        "a cancelled turn does not reach the final answer: {}",
        screen.report()
    );

    screen.send("/exit\r");
    assert_eq!(screen.exit_code(), Some(0), "{}", screen.report());
    let _ = std::fs::remove_dir_all(&dir);
}

/// C1: two permission requests triggered in the same turn are queued;
/// successive `y` answers release each call, then the end of the turn.
/// (Before the fix, the second request overwrote the first: its oneshot was
/// never resolved, the turn stayed suspended and this test would hang.)
/// `fs write` calls (mutating) are used because they are serialized by the
/// engine: the order of the panels is deterministic — reads would run in
/// parallel (NX-008) and the order in which the requests are published
/// would then be a task-scheduling detail.
#[test]
fn tui_queues_concurrent_permission_requests() {
    let script = r#"[
        { "calls": [
            { "name": "fs", "args": { "op": "write", "path": "a.txt", "content": "A" } },
            { "name": "fs", "args": { "op": "write", "path": "b.txt", "content": "B" } }
        ] },
        { "text": "fini" }
    ]"#;
    let (mut screen, dir) = spawn("tui", "perm-queue", script, false);
    assert!(screen.wait_for("mode:default"), "{}", screen.report());

    screen.send("ecris\r");
    // First panel: the request at the head of the queue (a.txt).
    assert!(screen.wait_for("a.txt"), "{}", screen.report());
    screen.send("y");
    // The queue drains: the panel moves to b.txt instead of blocking.
    assert!(screen.wait_for("b.txt"), "{}", screen.report());
    screen.send("y");
    // Both permissions resolved, the turn completes.
    assert!(screen.wait_for("fini"), "{}", screen.report());

    // Both writes went through, in order.
    assert_eq!(
        std::fs::read_to_string(dir.join("a.txt")).unwrap_or_default(),
        "A"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("b.txt")).unwrap_or_default(),
        "B"
    );

    screen.send("/exit\r");
    assert_eq!(screen.exit_code(), Some(0), "{}", screen.report());
    let _ = std::fs::remove_dir_all(&dir);
}

/// C26: the loss of the session lease is reported to the user; no new turn
/// starts until the flag is cleared; `/clear` (new session) takes over and
/// a turn runs normally again.
///
/// Approach: an "other process" (the test, via a second store handle on the
/// same SQLite database in WAL mode) releases the current session's lease.
/// The heartbeat only RENEWS (`renew_lease`, UPDATE-only: it never recreates
/// a missing row), so the engine detects the loss at the next lease check
/// after the tool call and abandons the turn with `EngineError::LeaseLost`.
/// The shell call's sleep is short (3 s) because the loss is only detected
/// on the engine loop's next iteration.
///
/// The mock's final answer is a unique marker (`retour-final-42`): the
/// production code emits, on `/clear`, a stderr trace containing the word
/// "reprise" ("ancienne session déjà libérée ou reprise"), which lands in
/// the PTY buffer — a mock text reusing that word would be satisfied by
/// this residue before any turn rendering (false green).
#[tokio::test]
async fn tui_signals_lease_loss_and_recovers_after_clear() {
    let sleep = if cfg!(windows) {
        "timeout /t 3 /nobreak >nul"
    } else {
        "sleep 3"
    };
    let script = format!(
        r#"[
        {{ "calls": [ {{ "name": "shell", "args": {{ "command": "{sleep}" }} }} ] }},
        {{ "text": "retour-final-42" }}
    ]"#
    );
    let (mut screen, dir) = spawn("tui", "lease-lost", &script, true);
    assert!(screen.wait_for("mode:default"), "{}", screen.report());

    screen.send("go\r");
    // The tool call is in flight when the lease disappears.
    assert!(screen.wait_for("shell"), "{}", screen.report());

    // The "thief" releases the lease (readable query + release by owner,
    // via the store's public API — no direct SQLite write).
    {
        let store = nexum_store::Store::open(dir.join(STORE_FILE))
            .await
            .expect("session database openable by the second process");
        let rows = store
            .query("SELECT session_id, owner FROM leases")
            .await
            .expect("lease read");
        let rows = rows.as_array().cloned().unwrap_or_default();
        assert_eq!(rows.len(), 1, "one session under lease: {rows:?}");
        let sid = rows[0]["session_id"]
            .as_str()
            .expect("session_id")
            .to_owned();
        let owner = rows[0]["owner"].as_str().expect("owner").to_owned();
        assert!(
            store.release_lease(&sid, &owner).await.expect("release"),
            "the session's lease must be released"
        );
    }

    // The engine abandons the turn: dedicated signal, "session perdue" note.
    assert!(screen.wait_for("session perdue"), "{}", screen.report());

    // A prompt starts nothing: the notice points to /clear.
    screen.send("encore\r");
    assert!(screen.wait_for("tour impossible"), "{}", screen.report());
    assert!(
        !screen.text().contains("retour-final-42"),
        "no turn must start while the session is lost: {}",
        screen.report()
    );

    // /clear: new session (lease re-acquired), the flag is cleared.
    screen.send("/clear\r");
    assert!(
        screen.wait_for("nouvelle conversation"),
        "{}",
        screen.report()
    );

    // A turn starts again and consumes the remaining script step (unique
    // marker, no collision with the `/clear` stderr trace).
    screen.send("reprends\r");
    assert!(screen.wait_for("retour-final-42"), "{}", screen.report());

    screen.send("/exit\r");
    assert_eq!(screen.exit_code(), Some(0), "{}", screen.report());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Escape during a permission panel (D6): the end-to-end wiring
/// `Escape → CancelTurn → PermDenyAll → deny_all_pending + cancel` refuses
/// the displayed request, sets the cancellation token and interrupts the
/// turn — a regression of this wiring would leave the turn suspended on
/// screen.
///
/// The `fs` writes are serialized by the engine: the second request is
/// published AFTER the first Escape's deny-all (the engine only publishes
/// it at its execution turn) — the panel reappears for `b.txt` and a second
/// Escape refuses it the same way (same reducer, same command). The
/// `cancelled` stop proves the token had indeed been set by the first
/// Escape: without it, the turn would continue after the refusals (end of
/// mock script without cancellation); without the deny-all, the panel
/// would stay displayed and no trace of refusal would appear (suspended
/// turn).
///
/// The waits rely only on rendering emissions that are always complete
/// (new lines or lines shifted by an addition to the journal) — never on a
/// mere count: the VT buffer being cumulative, a line can be re-emitted
/// several times during shifts. Real labels verified: tool status
/// `[refusé]`, engine refusal-path output "refusé par politique", stop
/// detail `[arrêt : cancelled]`.
#[test]
fn tui_escape_on_a_permission_panel_denies_all_and_cancels_the_turn() {
    let script = r#"[
        { "calls": [
            { "name": "fs", "args": { "op": "write", "path": "a.txt", "content": "A" } },
            { "name": "fs", "args": { "op": "write", "path": "b.txt", "content": "B" } }
        ] }
    ]"#;
    let (mut screen, dir) = spawn("tui", "perm-escape", script, false);
    assert!(screen.wait_for("mode:default"), "{}", screen.report());

    // The files already exist: the refusal must leave them intact.
    std::fs::write(dir.join("a.txt"), "").unwrap();
    std::fs::write(dir.join("b.txt"), "").unwrap();

    screen.send("ecris\r");
    // Panel on the head request (a.txt) — the request is published before
    // it is displayed (same lock on the permission lane).
    assert!(screen.wait_for("[y] accepter"), "{}", screen.report());

    // Escape: refuses the displayed request AND sets the cancellation
    // token. The tool line switches to `[refusé]` and is re-emitted in full
    // by the shift caused by the start of the second write (always later).
    screen.escape();
    assert!(
        screen.wait_for("write a.txt [refusé]"),
        "{}",
        screen.report()
    );

    // The second write is published in its turn (serialization): the
    // panel reappears for b.txt, second Escape to refuse it.
    assert!(screen.wait_for("fs:write · b.txt"), "{}", screen.report());
    screen.escape();

    // Both requests refused, the turn stops as `cancelled`.
    assert!(screen.wait_for("cancelled"), "{}", screen.report());

    // Refusal trace of the second request: Ctrl+O expands the last tool
    // call (b.txt); lines added to the journal are always emitted in full,
    // and "refusé par politique" is the engine's refusal-path output — the
    // on-screen proof that the second request was indeed refused (and not
    // merely interrupted with the turn).
    screen.send("\x0f");
    assert!(
        screen.wait_for("refusé par politique"),
        "{}",
        screen.report()
    );

    // No write went through: the files remain empty.
    assert_eq!(
        std::fs::read_to_string(dir.join("a.txt")).unwrap_or_default(),
        "",
        "a.txt must not be written: {}",
        screen.report()
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("b.txt")).unwrap_or_default(),
        "",
        "b.txt must not be written: {}",
        screen.report()
    );

    screen.send("/exit\r");
    assert_eq!(screen.exit_code(), Some(0), "{}", screen.report());
    let _ = std::fs::remove_dir_all(&dir);
}

/// A complete turn against the REAL model configured in the environment
/// (`NEXUM_MODEL`, `NEXUM_OPENAI_BASE_URL`, `NEXUM_OPENAI_API_KEY`): the
/// TUI shows the model name and the produced text, real usage is
/// accounted for in the session database, then `/exit` quits cleanly.
///
/// Ignored by default (consumes the API). Run with:
/// `cargo test -p nexum-cli --test tui -- --ignored real_model`
#[tokio::test]
#[ignore = "calls the real configured model (API cost)"]
async fn real_model_turn_completes_in_the_tui() {
    let model = std::env::var("NEXUM_MODEL")
        .expect("NEXUM_MODEL must be defined for this test (nexum-setup.ps1)");
    let dir = tmp("tui", "real-model");
    let (mut screen, dir) = spawn_in(&dir, vec![String::from("--model"), model.clone()]);
    let deadline = Duration::from_secs(180);

    // Status bar: the configured model is the one actually served.
    assert!(
        screen.wait_for_with("mode:default", deadline),
        "{}",
        screen.report()
    );
    assert!(screen.text().contains(&model), "{}", screen.report());

    // A real turn: the model produces a token absent from the question.
    screen.send("Réponds uniquement par le mot POMME suivi immédiatement du nombre 42, sans espace ni ponctuation.\r");
    assert!(
        screen.wait_for_with("POMME42", deadline),
        "{}",
        screen.report()
    );

    screen.send("/exit\r");
    assert_eq!(screen.exit_code(), Some(0), "{}", screen.report());

    // Session database: real usage counted, assistant message persisted
    // with its model.
    let store = nexum_store::Store::open(dir.join(STORE_FILE))
        .await
        .expect("session database");
    let rows = store
        .query(
            "SELECT spent_tokens, \
             (SELECT content FROM messages WHERE role = 'assistant' ORDER BY seq DESC LIMIT 1) AS assistant, \
             (SELECT model FROM messages WHERE role = 'assistant' ORDER BY seq DESC LIMIT 1) AS model \
             FROM budgets",
        )
        .await
        .expect("budget query")
        .as_array()
        .cloned()
        .expect("array of rows");
    let row = rows.first().expect("one budget row");
    assert!(
        row["spent_tokens"].as_i64().unwrap_or(0) > 0,
        "real usage expected, got {}",
        row["spent_tokens"]
    );
    assert!(
        row["assistant"].as_str().unwrap_or("").contains("POMME42"),
        "assistant message persisted: {:?}",
        row["assistant"]
    );
    assert_eq!(row["model"].as_str(), Some(model.as_str()));
    let _ = std::fs::remove_dir_all(&dir);
}
