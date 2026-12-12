//! Tests d'intégration du binaire `nexum` (NX-080 headless, NX-081 `--acp`).
//!
//! Le binaire est invoqué en processus ; la sortie headless doit être
//! machine-readable et le code de sortie refléter la raison d'arrêt.

#![allow(unused_crate_dependencies)]

use serde_json::Value;
use std::io::{BufRead, Write};
use std::path::PathBuf;

fn tmp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("nexum-cli-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn exe() -> &'static str {
    env!("CARGO_BIN_EXE_nexum-cli")
}

/// NX-080 : sortie machine-readable + code de sortie `end_turn` = 0.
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
    assert_eq!(out.status.code(), Some(0), "sortie : {:?}", out);
    let v: Value =
        serde_json::from_str(std::str::from_utf8(&out.stdout).unwrap()).expect("JSON valide");
    assert_eq!(v["stopReason"], "end_turn");
    assert_eq!(v["text"], "lu");
    assert!(v["sessionId"].is_string());
    assert!(v["turnId"].is_string());
    let _ = std::fs::remove_dir_all(&dir);
}

/// NX-080 : budget épuisé → code de sortie 20 (stop_reason `budget`).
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
    assert_eq!(out.status.code(), Some(20), "sortie : {:?}", out);
    let v: Value =
        serde_json::from_str(std::str::from_utf8(&out.stdout).unwrap()).expect("JSON valide");
    assert_eq!(v["stopReason"], "budget");
    let _ = std::fs::remove_dir_all(&dir);
}

/// NX-081 : `--acp` répond à `initialize` sur stdio (serveur embarqué).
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
    let line = lines
        .next()
        .expect("réponse du serveur")
        .expect("ligne de sortie");
    let v: Value = serde_json::from_str(&line).expect("JSON-RPC valide");
    assert_eq!(v["result"]["protocolVersion"], 1);
    assert_eq!(v["result"]["agentInfo"]["name"], "nexum");
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&dir);
}
