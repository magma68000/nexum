//! Tests d'intégration du REPL (NX-079) : session unique, `/context`,
//! annulation propre du tour en cours (EOF sur stdin — même chemin
//! d'annulation que Ctrl-C).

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
    env!("CARGO_BIN_EXE_nexum-cli")
}

fn sleep_cmd() -> &'static str {
    if cfg!(windows) {
        "timeout /t 30 /nobreak >nul"
    } else {
        "sleep 30"
    }
}

/// NX-079 : un tour est exécuté puis `/context` affiche plafonds + dépensé.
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
    // Écriture interactive (pas pré-bufférisée) : l'EOF ne doit pas arriver
    // pendant le tour, sinon il l'annulerait par conception.
    let mut stdin = child.stdin.take().unwrap();
    writeln!(stdin, "salut").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(500));
    writeln!(stdin, "/context").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(200));
    writeln!(stdin, "/exit").unwrap();
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0), "sortie : {:?}", out);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("bonjour"), "sortie : {stdout}");
    assert!(
        stdout.contains("[context] plafonds : 25 tours, 160000 tokens, 600 s"),
        "sortie : {stdout}"
    );
    assert!(stdout.contains("dépensé : 1 tours"), "sortie : {stdout}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// NX-079 : EOF sur stdin pendant un tour → annulation propre, exit 0.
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
    drop(stdin); // EOF immédiat : le tour (sleep 30) doit être annulé.
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0), "sortie : {:?}", out);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("cancelled"), "sortie : {stdout}");
    let _ = std::fs::remove_dir_all(&dir);
}
