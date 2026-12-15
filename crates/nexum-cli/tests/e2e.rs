//! TUI E2E: the `nexum` binary is driven in a pseudo-terminal via the
//! shared `support/` harness (direct portable-pty, PTY pair kept alive —
//! C23 fix for the ConPTY pitfall of the old testty harness).
//!
//! - `e2e_mock_full_session`: full behavior with no API (mock provider) —
//!   runs in the normal suite.
//! - `e2e_real_model_full_session`: complete session (text + tool +
//!   permission + counters) against the real model configured in the
//!   environment — ignored by default (API cost). Run with:
//!   `cargo test -p nexum-cli --test e2e -- --ignored real`

#![allow(unused_crate_dependencies)]

mod support;

use std::time::{Duration, Instant};

use support::{SCREEN_TIMEOUT, STORE_FILE, spawn, spawn_in, tmp};

/// Delay for one call to the real model (generation + tools).
const MODEL: Duration = Duration::from_secs(180);

/// Full TUI behavior, no API: streaming, tool call with the permission
/// panel, multi-turn, `/context`, `/usage`, `/clear`, clean `/exit`.
#[test]
fn e2e_mock_full_session() {
    let script = r#"[
        { "calls": [ { "name": "fs", "args": { "op": "write", "path": "out.txt", "content": "written" } } ] },
        { "text": "it's done" },
        { "text": "second turn" }
    ]"#;
    let (mut screen, dir) = spawn("e2e", "mock", script, false);

    // 1. Startup: status bar.
    assert!(screen.wait_for("mode:default"), "{}", screen.report());
    assert!(
        !screen.text().trim().is_empty(),
        "expected a non-empty initial screen"
    );

    // 2. Turn 1: fs tool call, permission requested then accepted.
    screen.send("ecris out.txt\r");
    assert!(screen.wait_for("[y] accept"), "{}", screen.report());
    screen.send("y");
    assert!(screen.wait_for("it's done"), "{}", screen.report());
    let deadline = Instant::now() + SCREEN_TIMEOUT;
    while !dir.join("out.txt").exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(
        std::fs::read_to_string(dir.join("out.txt")).unwrap(),
        "written"
    );

    // 3. Turn 2: the conversation continues on the same script.
    screen.send("continue\r");
    assert!(screen.wait_for("second turn"), "{}", screen.report());

    // 4. /context: the AGENTS.md block is visible, Escape closes it.
    std::fs::write(dir.join("AGENTS.md"), "# Rules\n\nMark-e2e-CTX.\n").unwrap();
    screen.send("/context\r");
    assert!(screen.wait_for("Mark-e2e-CTX"), "{}", screen.report());
    screen.escape();

    // 5. /usage: budgets and compaction thresholds.
    screen.send("/usage\r");
    assert!(
        screen.wait_for("automatic compaction"),
        "{}",
        screen.report()
    );
    screen.escape();

    // 6. /clear: new conversation.
    screen.send("/clear\r");
    assert!(screen.wait_for("new conversation"), "{}", screen.report());

    // 7. /exit: clean exit (code 0).
    screen.send("/exit\r");
    assert_eq!(
        screen.exit_code(),
        Some(0),
        "exit expected with code 0: {}",
        screen.report()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Complete session against the REAL configured model (`NEXUM_MODEL`,
/// `NEXUM_OPENAI_BASE_URL`, `NEXUM_OPENAI_API_KEY`): text turn, agent turn
/// (fs tool call + permission + file written), usage counters, clean exit,
/// and persistence in the session database.
#[tokio::test]
#[ignore = "calls the real configured model (API cost)"]
async fn e2e_real_model_full_session() {
    let model = std::env::var("NEXUM_MODEL")
        .expect("NEXUM_MODEL must be defined for this test (nexum-setup.ps1)");
    let dir = tmp("e2e", "real");
    let (mut screen, dir) = spawn_in(&dir, vec![String::from("--model"), model.clone()]);

    // 1. Status: the configured model is the one actually served.
    assert!(
        screen.wait_for_with("mode:default", MODEL),
        "{}",
        screen.report()
    );
    assert!(screen.text().contains(&model), "{}", screen.report());

    // 2. Text turn: the model produces a token absent from the question.
    screen.send(
        "Answer only with the word APPLE immediately followed by the number 42, \
         with no space or punctuation.\r",
    );
    assert!(
        screen.wait_for_with("APPLE42", MODEL),
        "{}",
        screen.report()
    );

    // 3. Agent turn: the fs tool writes a file behind the permission
    //    panel, then the model concludes.
    screen.send(
        "Use the fs tool with the write operation to write exactly \
         HELLO in the file proof.txt, then answer only with the \
         word SUITCASE followed by the digit 7.\r",
    );
    assert!(
        screen.wait_for_with("[y] accept", MODEL),
        "{}",
        screen.report()
    );
    screen.send("y");
    // The file proves the tool ran, independently of the text
    // (the PTY read runs in the background inside the harness).
    let limit = Instant::now() + MODEL;
    while !dir.join("proof.txt").exists() && Instant::now() < limit {
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(
        dir.join("proof.txt").exists(),
        "proof.txt missing after the permission was accepted"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("proof.txt")).unwrap(),
        "HELLO"
    );
    assert!(
        screen.wait_for_with("SUITCASE7", MODEL),
        "{}",
        screen.report()
    );

    // 4. /usage: the session's budgets are visible.
    screen.send("/usage\r");
    assert!(
        screen.wait_for("automatic compaction"),
        "{}",
        screen.report()
    );
    screen.escape();

    // 5. Clean exit (code 0).
    screen.send("/exit\r");
    assert_eq!(
        screen.exit_code(),
        Some(0),
        "exit expected with code 0: {}",
        screen.report()
    );

    // 6. Session database: real usage counted, last assistant message persisted.
    let store = nexum_store::Store::open(dir.join(STORE_FILE))
        .await
        .expect("session database");
    let rows = store
        .query(
            "SELECT spent_tokens, \
             (SELECT content FROM messages WHERE role = 'assistant' ORDER BY seq DESC LIMIT 1) AS last \
             FROM budgets",
        )
        .await
        .expect("budget query");
    let row = rows
        .as_array()
        .expect("array of rows")
        .first()
        .expect("one budget row");
    assert!(
        row["spent_tokens"].as_i64().unwrap_or(0) > 0,
        "real usage expected, got {}",
        row["spent_tokens"]
    );
    assert!(
        row["last"].as_str().unwrap_or("").contains("SUITCASE7"),
        "last assistant message persisted: {:?}",
        row["last"]
    );
    let _ = std::fs::remove_dir_all(&dir);
}
