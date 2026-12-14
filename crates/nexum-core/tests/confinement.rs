//! NX-FU-04 : les artefacts ne peuvent pas être redirigés hors workspace
//! par une jonction/symlink `.nexum` — chemin complet.
//!
//! Deux tours complets (`TurnEngine`, provider mock) dont un outil `fs`
//! produit une sortie > 20 000 caractères (donc tronquée, donc un artefact) :
//! - avec `.nexum` créé **comme lien** vers un répertoire extérieur : le
//!   chemin d'artefact canonicalisé sort du workspace → refusé par le
//!   confinement ; le marqueur ne cite pas de « version complète » et rien
//!   n'est écrit hors workspace ;
//! - contre-épreuve sans lien : l'artefact est écrit sous
//!   `.nexum/artifacts/<session>/` et le marqueur cite la version complète.
//!
//! Limite TOCTOU : le test valide la vérification avant écriture ; il ne
//! prétend pas couvrir une substitution de lien entre vérification et
//! syscall (résiduel assumé, hors sandbox complète).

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

/// Crée une jonction Windows pointant vers `target`. L'API std
/// `std::os::windows::fs::junction` est encore nightly-only (feature
/// `junction`), donc création via `cmd /c mklink /J` (ne requiert pas
/// d'élévation, cmd.exe toujours présent) avec résultat déterministe :
/// `Ok(())` seulement si la commande réussit ET que le lien existe
/// réellement ensuite.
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
    // Double vérification : la jonction doit exister réellement (sans suivre
    // le lien) — un succès rapporté par cmd ne suffit pas.
    if link.symlink_metadata().is_err() {
        return Err(std::io::Error::other(format!(
            "mklink /J rapporte un succès mais {link:?} n'existe pas"
        )));
    }
    Ok(())
}

/// Politique de lien de répertoire (correctif C13 — plus de faux vert) :
/// jonction Windows (sans `cmd /c mklink` nu : voir `create_junction`,
/// résultat vérifié et déterministe) ou symlink POSIX.
///
/// - `true` : le lien existe, le scénario doit s'exécuter ;
/// - `false` : skip explicite demandé via `NEXUM_SKIP_JUNCTION_TESTS=1`
///   (seule échappatoire, toujours annoncée par un `SKIP …`) ;
/// - sinon PANIQUE : un échec de création sur une plateforme où le scénario
///   est requis fait échouer le test — jamais de PASS sans rien tester.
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

/// Tour complet mock : écrit un gros fichier puis le relit (sortie
/// > 20 000 caractères → tronquage → tentative d'artefact). Renvoie la
/// trace des appels d'outils.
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
    // Drainage pour libérer l'émetteur (fin de tour atteinte).
    while rx.recv().await.is_some() {}

    store.load_tool_calls(session).await.unwrap()
}

/// L'appel `fs read` (sortie tronquée) de la trace.
fn read_call<'a>(calls: &'a [ToolCallRow]) -> &'a ToolCallRow {
    calls
        .iter()
        .find(|c| c.args.contains("\"read\""))
        .expect("appel fs read présent dans la trace")
}

/// Critère d'acceptation : `.nexum` en jonction/symlink vers l'extérieur →
/// l'artefact est refusé, le marqueur ne cite pas de version complète, rien
/// n'est écrit hors workspace.
#[tokio::test]
async fn artifacts_cannot_escape_workspace_via_nexum_link() {
    let base = std::env::temp_dir().join(format!("nexum-fu04-link-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let ws = base.join("ws");
    let outside = base.join("outside");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&outside).unwrap();

    // Politique C13 : la jonction est requise ici — un échec de création
    // panique dans le helper (pas de PASS sans scénario) ; seul
    // `NEXUM_SKIP_JUNCTION_TESTS=1` produit un skip explicite.
    if !require_dir_link(&ws.join(".nexum"), &outside) {
        let _ = std::fs::remove_dir_all(&base);
        return;
    }

    let calls = run_big_output_turn(&ws, "s-link", &base.join("link.db")).await;
    let read = read_call(&calls);
    let result = read.result.clone().unwrap_or_default();

    // La sortie dépasse le seuil → tronquée, mais sans version complète
    // (artefact refusé par le confinement : le chemin canonicalisé sort du
    // workspace via le lien).
    assert!(
        result.contains("sortie tronquée"),
        "sortie attendue tronquée : {result:?}"
    );
    assert!(
        !result.contains("version complète"),
        "artefact écrit malgré le lien vers l'extérieur : {result:?}"
    );

    // Rien n'a fuité hors workspace via le lien.
    assert!(
        !outside.join("artifacts").exists(),
        "dossier artefacts créé hors workspace via le lien"
    );
    assert!(!outside.join("leak.txt").exists(), "fuite hors workspace");

    let _ = std::fs::remove_dir_all(&base);
}

/// Contre-épreuve : sans lien, l'artefact est écrit sous
/// `ws/.nexum/artifacts/<session>/` et le marqueur cite la version complète.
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
    // Le fichier artefact existe bien sous `.nexum/artifacts/<session>/`.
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
