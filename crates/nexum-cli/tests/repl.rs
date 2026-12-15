//! REPL integration tests (NX-079): single session, `/context`,
//! clean cancellation of the in-flight turn (EOF on stdin — same
//! cancellation path as Ctrl-C).

#![allow(unused_crate_dependencies)]

use std::io::Write;
use std::path::PathBuf;

fn tmp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("nexum-repl-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn exe() -> &'static str {
    env!("CARGO_BIN_EXE_nexum")
}

fn sleep_cmd() -> &'static str {
    if cfg!(windows) {
        "timeout /t 30 /nobreak >nul"
    } else {
        "sleep 30"
    }
}

/// NX-079: a turn is executed, then `/context` shows the ceilings + spend.
#[test]
fn repl_turn_streams_and_context_shows_budgets() {
    let dir = tmp("ctx");
    std::fs::write(dir.join("script.json"), r#"[ { "text": "bonjour" } ]"#).unwrap();
    let mut child = std::process::Command::new(exe())
        .args([
            "repl",
            "--mock",
            dir.join("script.json").to_str().unwrap(),
            "--cwd",
            dir.to_str().unwrap(),
            "--store",
            dir.join("repl.db").to_str().unwrap(),
            "--allow",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    // Interactive write (not pre-buffered): the EOF must not arrive
    // during the turn, otherwise it would cancel it by design.
    let mut stdin = child.stdin.take().unwrap();
    writeln!(stdin, "salut").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(500));
    writeln!(stdin, "/context").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(200));
    writeln!(stdin, "/exit").unwrap();
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0), "exit: {:?}", out);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("bonjour"), "output: {stdout}");
    assert!(
        stdout.contains("[context] plafonds : 25 tours, 160000 tokens, 600 s"),
        "output: {stdout}"
    );
    assert!(stdout.contains("dépensé : 1 tours"), "output: {stdout}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// NX-079: EOF on stdin during a turn → clean cancellation, exit 0.
#[test]
fn repl_eof_cancels_running_turn() {
    let dir = tmp("cancel");
    let script = format!(
        r#"[ {{ "calls": [ {{ "name": "shell", "args": {{ "command": "{cmd}" }} }} ] }} ]"#,
        cmd = sleep_cmd()
    );
    std::fs::write(dir.join("script.json"), script).unwrap();
    let mut child = std::process::Command::new(exe())
        .args([
            "repl",
            "--mock",
            dir.join("script.json").to_str().unwrap(),
            "--cwd",
            dir.to_str().unwrap(),
            "--store",
            dir.join("repl.db").to_str().unwrap(),
            "--allow",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    writeln!(stdin, "go").unwrap();
    drop(stdin); // Immediate EOF: the turn (sleep 30) must be cancelled.
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0), "exit: {:?}", out);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("cancelled"), "output: {stdout}");
    let _ = std::fs::remove_dir_all(&dir);
}
