//! Integration tests for the `nexum` binary (NX-080 headless, NX-081 `--acp`).
//!
//! The binary is invoked as a process; the headless output must be
//! machine-readable and the exit code must reflect the stop reason.

#![allow(unused_crate_dependencies)]

use serde_json::Value;
use std::io::{BufRead, Read, Write};
use std::path::PathBuf;

fn tmp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("nexum-cli-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn exe() -> &'static str {
    env!("CARGO_BIN_EXE_nexum")
}

/// NX-080: machine-readable output + exit code `end_turn` = 0.
#[test]
fn run_headless_emits_json_and_exit_code() {
    let dir = tmp("run");
    std::fs::write(dir.join("a.txt"), "contenu").unwrap();
    std::fs::write(
        dir.join("script.json"),
        r#"[
          { "calls": [ { "name": "fs", "args": { "op": "read", "path": "a.txt" } } ] },
          { "text": "lu" }
        ]"#,
    )
    .unwrap();
    let out = std::process::Command::new(exe())
        .args([
            "run",
            "lis a.txt",
            "--mock",
            dir.join("script.json").to_str().unwrap(),
            "--cwd",
            dir.to_str().unwrap(),
            "--store",
            dir.join("run.db").to_str().unwrap(),
            "--allow",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "exit: {:?}", out);
    let v: Value =
        serde_json::from_str(std::str::from_utf8(&out.stdout).unwrap()).expect("valid JSON");
    assert_eq!(v["stopReason"], "end_turn");
    assert_eq!(v["text"], "lu");
    assert!(v["sessionId"].is_string());
    assert!(v["turnId"].is_string());
    let _ = std::fs::remove_dir_all(&dir);
}

/// NX-080: budget exhausted → exit code 20 (stop_reason `budget`).
#[test]
fn run_headless_budget_exhausted_exit_20() {
    let dir = tmp("budget");
    std::fs::write(dir.join("a.txt"), "contenu").unwrap();
    let steps: Vec<String> = (0..26)
        .map(|_| {
            r#"{ "calls": [ { "name": "fs", "args": { "op": "read", "path": "a.txt" } } ] }"#
                .to_owned()
        })
        .collect();
    std::fs::write(dir.join("script.json"), format!("[{}]", steps.join(","))).unwrap();
    let out = std::process::Command::new(exe())
        .args([
            "run",
            "lis",
            "--mock",
            dir.join("script.json").to_str().unwrap(),
            "--cwd",
            dir.to_str().unwrap(),
            "--store",
            dir.join("budget.db").to_str().unwrap(),
            "--allow",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(20), "exit: {:?}", out);
    let v: Value =
        serde_json::from_str(std::str::from_utf8(&out.stdout).unwrap()).expect("valid JSON");
    assert_eq!(v["stopReason"], "budget");
    let _ = std::fs::remove_dir_all(&dir);
}

/// NX-081: `--acp` answers `initialize` over stdio (embedded server).
#[test]
fn acp_mode_answers_initialize() {
    let dir = tmp("acp");
    std::fs::write(dir.join("script.json"), r#"[ { "text": "ok" } ]"#).unwrap();
    let mut child = std::process::Command::new(exe())
        .args([
            "--acp",
            "--mock",
            dir.join("script.json").to_str().unwrap(),
            "--store",
            dir.join("acp.db").to_str().unwrap(),
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = std::io::BufReader::new(child.stdout.take().unwrap()).lines();
    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":1,"clientCapabilities":{{}}}}}}"#
    )
    .unwrap();
    let line = lines.next().expect("server response").expect("output line");
    let v: Value = serde_json::from_str(&line).expect("valid JSON-RPC");
    assert_eq!(v["result"]["protocolVersion"], 1);
    assert_eq!(v["result"]["agentInfo"]["name"], "nexum");
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&dir);
}

/// P0-A: two successive runs of the binary (two processes, two seeds)
/// on the **same** store both succeed. Before the fix, the second one
/// failed as early as the user message `m-1` (primary key `messages.id`
/// already inserted by the first) — and would have collided again on
/// `call-mock-1` (`tool_calls.id`): the turn ended in `error`,
/// exit code 1.
#[test]
fn run_mock_twice_same_store_both_succeed() {
    let dir = tmp("twice");
    std::fs::write(dir.join("a.txt"), "contenu").unwrap();
    std::fs::write(
        dir.join("script.json"),
        r#"[
          { "calls": [ { "name": "fs", "args": { "op": "read", "path": "a.txt" } } ] },
          { "text": "lu" }
        ]"#,
    )
    .unwrap();
    let mut session_ids = Vec::new();
    for i in 0..2 {
        let out = std::process::Command::new(exe())
            .args([
                "run",
                "lis a.txt",
                "--mock",
                dir.join("script.json").to_str().unwrap(),
                "--cwd",
                dir.to_str().unwrap(),
                "--store",
                dir.join("shared.db").to_str().unwrap(),
                "--allow",
            ])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0), "run {i}: {:?}", out);
        let v: Value =
            serde_json::from_str(std::str::from_utf8(&out.stdout).unwrap()).expect("valid JSON");
        assert_eq!(v["stopReason"], "end_turn", "run {i}: {v}");
        session_ids.push(v["sessionId"].as_str().unwrap().to_owned());
    }
    assert_ne!(
        session_ids[0], session_ids[1],
        "the two runs must open distinct sessions: {session_ids:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// NX-FU-01 (best effort): real multi-process smoke — A (`repl`) crashes
/// during a long turn; B (`run`) succeeds in parallel (A's lease still valid);
/// after the TTL expires, C (`run`) takes over A's orphaned session
/// (turn closed `cancelled`, tool call marked `failed`) and reports it on
/// stderr (stdout is reserved for headless JSON).
///
/// The critical direction (never resume under a valid lease) is covered
/// deterministically at the store level (`recover_skips_session_held_by_live_
/// other_owner`); this test verifies the end-to-end wiring (TTL `NEXUM_LEASE_
/// TTL_MS`, heartbeat, startup resume).
#[test]
fn run_repl_crash_recovery_smoke() {
    let dir = tmp("crash-recovery");
    let sleep = if cfg!(windows) {
        "ping -n 16 127.0.0.1 > nul"
    } else {
        "sleep 15"
    };
    std::fs::write(
        dir.join("script_a.json"),
        format!(
            r#"[
          {{ "calls": [ {{ "name": "shell", "args": {{ "command": "{sleep}" }} }} ] }},
          {{ "text": "fin" }}
        ]"#
        ),
    )
    .unwrap();
    std::fs::write(dir.join("script_b.json"), r#"[ { "text": "ok" } ]"#).unwrap();

    // A: mock repl, one long turn (shell ~15 s), 3 s lease TTL — the
    // heartbeat renews the lease as long as A is alive.
    let mut a = std::process::Command::new(exe())
        .args([
            "repl",
            "--mock",
            dir.join("script_a.json").to_str().unwrap(),
            "--store",
            dir.join("shared.db").to_str().unwrap(),
            "--cwd",
            dir.to_str().unwrap(),
            "--allow",
        ])
        .env("NEXUM_LEASE_TTL_MS", "3000")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut a_stdin = a.stdin.take().unwrap();
    writeln!(a_stdin, "go").unwrap();
    a_stdin.flush().unwrap();

    // Wait for the turn to start (the shell call is announced on stdout).
    let a_stdout = a.stdout.take().unwrap();
    let a_out = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    {
        let sink = std::sync::Arc::clone(&a_out);
        std::thread::spawn(move || {
            let mut reader = std::io::BufReader::new(a_stdout);
            let mut buf = [0u8; 4096];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => sink.lock().unwrap().extend_from_slice(&buf[..n]),
                }
            }
        });
    }
    let started = (0..150).any(|_| {
        let text = String::from_utf8_lossy(&a_out.lock().unwrap()).into_owned();
        if text.contains("[outil] shell") {
            true
        } else {
            std::thread::sleep(std::time::Duration::from_millis(100));
            false
        }
    });
    assert!(
        started,
        "A's turn did not start: {}",
        String::from_utf8_lossy(&a_out.lock().unwrap())
    );

    // B: a normal turn on the same store succeeds (A still holds its
    // lease — renewed by the heartbeat).
    let out_b = std::process::Command::new(exe())
        .args([
            "run",
            "ping",
            "--mock",
            dir.join("script_b.json").to_str().unwrap(),
            "--store",
            dir.join("shared.db").to_str().unwrap(),
            "--cwd",
            dir.to_str().unwrap(),
            "--allow",
        ])
        .env("NEXUM_LEASE_TTL_MS", "3000")
        .output()
        .unwrap();
    assert_eq!(out_b.status.code(), Some(0), "B: {:?}", out_b);
    let v_b: Value =
        serde_json::from_str(std::str::from_utf8(&out_b.stdout).unwrap()).expect("B's JSON");
    assert_eq!(v_b["stopReason"], "end_turn");

    // A crashes (kill): the lease is no longer renewed.
    a.kill().unwrap();
    a.wait().unwrap();

    // TTL expiry (3 s after the last renewal) + margin.
    std::thread::sleep(std::time::Duration::from_secs(4));

    // C: the startup resume closes A's orphaned turn — reported on
    // stderr (contains "reprise" and the number of closed turns).
    let out_c = std::process::Command::new(exe())
        .args([
            "run",
            "ping",
            "--mock",
            dir.join("script_b.json").to_str().unwrap(),
            "--store",
            dir.join("shared.db").to_str().unwrap(),
            "--cwd",
            dir.to_str().unwrap(),
            "--allow",
        ])
        .env("NEXUM_LEASE_TTL_MS", "3000")
        .output()
        .unwrap();
    assert_eq!(out_c.status.code(), Some(0), "C: {:?}", out_c);
    let v_c: Value =
        serde_json::from_str(std::str::from_utf8(&out_c.stdout).unwrap()).expect("C's JSON");
    assert_eq!(v_c["stopReason"], "end_turn");
    let stderr_c = std::str::from_utf8(&out_c.stderr).unwrap_or("");
    assert!(
        stderr_c.contains("reprise") && stderr_c.contains("1 tour(s) fermé(s)"),
        "resume expected on stderr: {stderr_c:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
