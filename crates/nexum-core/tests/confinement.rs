//! NX-FU-04: artifacts cannot be redirected out of the workspace by a
//! `.nexum` junction/symlink — full path.
//!
//! Two full turns (`TurnEngine`, mock provider) in which an `fs` tool
//! produces an output > 20 000 characters (hence truncated, hence an
//! artifact):
//! - with `.nexum` created **as a link** to an outside directory: the
//!   canonicalized artifact path leaves the workspace → refused by the
//!   confinement; the marker cites no "complete version" and nothing is
//!   written out of the workspace;
//! - counter-proof without the link: the artifact is written under
//!   `.nexum/artifacts/<session>/` and the marker cites the complete
//!   version.
//!
//! TOCTOU limit: the test validates the check before the write; it does not
//! claim to cover a link substitution between the check and the syscall
//! (assumed residual, outside a full sandbox).

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use nexum_core::{
    Budgets, MockProvider, PermissionAsk, PermissionDecision, PermissionGate, Registry, ScriptStep,
    StopReason, Store, ToolCall, ToolCallRow, TurnConfig, TurnEngine,
};
use serde_json::json;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

struct AllowAllAsk;

impl PermissionAsk for AllowAllAsk {
    fn ask<'s>(
        &'s self,
        _call: &'s ToolCall,
        _scope: &'s str,
        _target: &'s str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = PermissionDecision> + Send + 's>> {
        Box::pin(async move { PermissionDecision::AllowOnce })
    }
}

/// Creates a Windows junction pointing to `target`. The std API
/// `std::os::windows::fs::junction` is still nightly-only (feature
/// `junction`), so creation via `cmd /c mklink /J` (no elevation required,
/// cmd.exe always present) with a deterministic result: `Ok(())` only if the
/// command succeeds AND the link actually exists afterwards.
#[cfg(windows)]
fn create_junction(link: &Path, target: &Path) -> std::io::Result<()> {
    let output = std::process::Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output()
        .map_err(|e| std::io::Error::other(format!("mklink injoignable : {e}")))?;
    if !output.status.success() {
        return Err(std::io::Error::other(format!(
            "mklink /J a échoué ({}) : {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    // Double check: the junction must actually exist (without following the
    // link) — a success reported by cmd is not enough.
    if link.symlink_metadata().is_err() {
        return Err(std::io::Error::other(format!(
            "mklink /J rapporte un succès mais {link:?} n'existe pas"
        )));
    }
    Ok(())
}

/// Directory-link policy (C13 fix — no more false green): Windows junction
/// (no bare `cmd /c mklink`: see `create_junction`, verified and
/// deterministic result) or POSIX symlink.
///
/// - `true`: the link exists, the scenario must run;
/// - `false`: explicit skip requested via `NEXUM_SKIP_JUNCTION_TESTS=1`
///   (only escape hatch, always announced by a `SKIP …`);
/// - otherwise PANIC: a creation failure on a platform where the scenario
///   is required fails the test — never a PASS with nothing tested.
fn require_dir_link(link: &Path, target: &Path) -> bool {
    #[cfg(windows)]
    {
        if std::env::var("NEXUM_SKIP_JUNCTION_TESTS").as_deref() == Ok("1") {
            eprintln!(
                "SKIP jonction demandée via NEXUM_SKIP_JUNCTION_TESTS=1 : {link:?} → {target:?}"
            );
            return false;
        }
        if let Err(e) = create_junction(link, target) {
            panic!(
                "environnement incapable de créer une jonction {link:?} → {target:?} : {e} — \
                 scénario non évaluable (échappatoire documentée : NEXUM_SKIP_JUNCTION_TESTS=1)"
            );
        }
        true
    }
    #[cfg(not(windows))]
    {
        if std::env::var("NEXUM_SKIP_JUNCTION_TESTS").as_deref() == Ok("1") {
            eprintln!(
                "SKIP symlink demandé via NEXUM_SKIP_JUNCTION_TESTS=1 : {link:?} → {target:?}"
            );
            return false;
        }
        if let Err(e) = std::os::unix::fs::symlink(target, link) {
            panic!(
                "environnement incapable de créer un symlink {link:?} → {target:?} : {e} — \
                 scénario non évaluable (échappatoire documentée : NEXUM_SKIP_JUNCTION_TESTS=1)"
            );
        }
        true
    }
}

/// Full mock turn: writes a large file then reads it back (output
/// > 20 000 characters → truncation → artifact attempt). Returns the
/// tool call trace.
async fn run_big_output_turn(ws: &Path, session: &str, db: &Path) -> Vec<ToolCallRow> {
    let store = Store::open(db).await.unwrap();
    store
        .create_session(session, ws.to_str().unwrap(), "mock")
        .await
        .unwrap();

    let big = "x".repeat(25_000);
    let provider = Arc::new(MockProvider::new(vec![
        ScriptStep::ToolCalls(vec![
            (
                "fs".to_owned(),
                json!({"op": "write", "path": "big.txt", "content": big}),
            ),
            ("fs".to_owned(), json!({"op": "read", "path": "big.txt"})),
        ]),
        ScriptStep::Text("fin du tour".to_owned()),
    ]));
    let registry = Arc::new(Registry::new().register(nexum_core::FsTool::tool()));
    let engine = TurnEngine::new(
        provider,
        registry,
        Arc::new(PermissionGate::new(store.clone())),
        store.clone(),
        Arc::new(AllowAllAsk),
    );

    let cfg = TurnConfig {
        session_id: session.into(),
        turn_id: "t1".into(),
        system_prompt: "tu es utile".into(),
        model: "mock".into(),
        cwd: ws.to_path_buf(),
        budgets: Budgets::default(),
        user_message: Some("produis une grosse sortie".into()),
        compact_pct: 0.85,
        completion: None,
        lease_owner: None,
    };
    let (tx, mut rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let reason = tokio::time::timeout(Duration::from_secs(60), engine.run_turn(&cfg, &cancel, tx))
        .await
        .expect("le tour doit se terminer")
        .expect("le tour doit réussir");
    assert_eq!(reason, StopReason::EndTurn);
    // Drain to free the sender (turn end reached).
    while rx.recv().await.is_some() {}

    store.load_tool_calls(session).await.unwrap()
}

/// The `fs read` call (truncated output) of the trace.
fn read_call<'a>(calls: &'a [ToolCallRow]) -> &'a ToolCallRow {
    calls
        .iter()
        .find(|c| c.args.contains("\"read\""))
        .expect("appel fs read présent dans la trace")
}

/// Acceptance criterion: `.nexum` as a junction/symlink to the outside →
/// the artifact is refused, the marker cites no complete version, nothing
/// is written out of the workspace.
#[tokio::test]
async fn artifacts_cannot_escape_workspace_via_nexum_link() {
    let base = std::env::temp_dir().join(format!("nexum-fu04-link-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let ws = base.join("ws");
    let outside = base.join("outside");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&outside).unwrap();

    // C13 policy: the junction is required here — a creation failure panics
    // in the helper (no PASS without the scenario); only
    // `NEXUM_SKIP_JUNCTION_TESTS=1` produces an explicit skip.
    if !require_dir_link(&ws.join(".nexum"), &outside) {
        let _ = std::fs::remove_dir_all(&base);
        return;
    }

    let calls = run_big_output_turn(&ws, "s-link", &base.join("link.db")).await;
    let read = read_call(&calls);
    let result = read.result.clone().unwrap_or_default();

    // The output exceeds the threshold → truncated, but without a complete
    // version (artifact refused by the confinement: the canonicalized path
    // leaves the workspace via the link).
    assert!(
        result.contains("sortie tronquée"),
        "sortie attendue tronquée : {result:?}"
    );
    assert!(
        !result.contains("version complète"),
        "artefact écrit malgré le lien vers l'extérieur : {result:?}"
    );

    // Nothing leaked out of the workspace via the link.
    assert!(
        !outside.join("artifacts").exists(),
        "dossier artefacts créé hors workspace via le lien"
    );
    assert!(!outside.join("leak.txt").exists(), "fuite hors workspace");

    let _ = std::fs::remove_dir_all(&base);
}

/// Counter-proof: without the link, the artifact is written under
/// `ws/.nexum/artifacts/<session>/` and the marker cites the complete
/// version.
#[tokio::test]
async fn artifacts_written_under_nexum_without_link() {
    let base = std::env::temp_dir().join(format!("nexum-fu04-ctrl-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let ws = base.join("ws");
    std::fs::create_dir_all(&ws).unwrap();

    let calls = run_big_output_turn(&ws, "s-ctrl", &base.join("ctrl.db")).await;
    let read = read_call(&calls);
    let result = read.result.clone().unwrap_or_default();

    assert!(
        result.contains("version complète"),
        "artefact attendu, marqueur sans version complète : {result:?}"
    );
    // The artifact file properly exists under `.nexum/artifacts/<session>/`.
    let artifact = ws
        .join(".nexum")
        .join("artifacts")
        .join("s-ctrl")
        .join(format!("fs-{}.txt", read.id));
    assert!(
        artifact.exists(),
        "artefact absent : {}",
        artifact.display()
    );

    let _ = std::fs::remove_dir_all(&base);
}
