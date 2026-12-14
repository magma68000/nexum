//! E2E de la TUI : le binaire `nexum` est piloté dans un pseudo-terminal via
//! le harnais partagé `support/` (portable-pty direct, paire PTY conservée
//! en vie — correctif C23 du piège ConPTY de l'ancien harnais testty).
//!
//! - `e2e_mock_full_session` : comportement entier sans API (provider mock) —
//!   tourne dans la suite normale.
//! - `e2e_real_model_full_session` : session complète (texte + outil +
//!   permission + compteurs) contre le vrai modèle configuré dans
//!   l'environnement — ignorée par défaut (coût API). Lancer avec :
//!   `cargo test -p nexum-cli --test e2e -- --ignored real`

#![allow(unused_crate_dependencies)]

mod support;

use std::time::{Duration, Instant};

use support::{SCREEN_TIMEOUT, STORE_FILE, spawn, spawn_in, tmp};

/// Délai d'un appel au vrai modèle (génération + outils).
const MODEL: Duration = Duration::from_secs(180);

/// Comportement entier de la TUI, sans API : streaming, appel d'outil avec
/// panneau de permission, multi-tours, `/context`, `/usage`, `/clear`,
/// `/exit` propre.
#[test]
fn e2e_mock_full_session() {
    let script = r#"[
        { "calls": [ { "name": "fs", "args": { "op": "write", "path": "out.txt", "content": "écrit" } } ] },
        { "text": "c'est fait" },
        { "text": "deuxième tour" }
    ]"#;
    let (mut screen, dir) = spawn("e2e", "mock", script, false);

    // 1. Démarrage : barre de statut.
    assert!(screen.wait_for("mode:default"), "{}", screen.report());
    assert!(
        !screen.text().trim().is_empty(),
        "écran initial non vide attendu"
    );

    // 2. Tour 1 : appel d'outil fs, permission demandée puis acceptée.
    screen.send("ecris out.txt\r");
    assert!(screen.wait_for("[y] accepter"), "{}", screen.report());
    screen.send("y");
    assert!(screen.wait_for("c'est fait"), "{}", screen.report());
    let deadline = Instant::now() + SCREEN_TIMEOUT;
    while !dir.join("out.txt").exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(
        std::fs::read_to_string(dir.join("out.txt")).unwrap(),
        "écrit"
    );

    // 3. Tour 2 : la conversation continue sur le même script.
    screen.send("continue\r");
    assert!(screen.wait_for("deuxième tour"), "{}", screen.report());

    // 4. /context : le bloc AGENTS.md est visible, Échap referme.
    std::fs::write(dir.join("AGENTS.md"), "# Regles\n\nMarque-e2e-CTX.\n").unwrap();
    screen.send("/context\r");
    assert!(screen.wait_for("Marque-e2e-CTX"), "{}", screen.report());
    screen.escape();

    // 5. /usage : budgets et seuils de compaction.
    screen.send("/usage\r");
    assert!(
        screen.wait_for("compaction automatique"),
        "{}",
        screen.report()
    );
    screen.escape();

    // 6. /clear : nouvelle conversation.
    screen.send("/clear\r");
    assert!(
        screen.wait_for("nouvelle conversation"),
        "{}",
        screen.report()
    );

    // 7. /exit : sortie propre (code 0).
    screen.send("/exit\r");
    assert_eq!(
        screen.exit_code(),
        Some(0),
        "sortie attendue avec code 0 : {}",
        screen.report()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Session complète contre le VRAI modèle configuré (`NEXUM_MODEL`,
/// `NEXUM_OPENAI_BASE_URL`, `NEXUM_OPENAI_API_KEY`) : tour texte, tour agent
/// (appel d'outil fs + permission + fichier écrit), compteurs d'usage, sortie
/// propre, et persistance dans la base de session.
#[tokio::test]
#[ignore = "appelle le vrai modèle configuré (coût API)"]
async fn e2e_real_model_full_session() {
    let model = std::env::var("NEXUM_MODEL")
        .expect("NEXUM_MODEL doit être défini pour ce test (nexum-setup.ps1)");
    let dir = tmp("e2e", "real");
    let (mut screen, dir) = spawn_in(&dir, vec![String::from("--model"), model.clone()]);

    // 1. Statut : le modèle configuré est bien celui servi.
    assert!(
        screen.wait_for_with("mode:default", MODEL),
        "{}",
        screen.report()
    );
    assert!(screen.text().contains(&model), "{}", screen.report());

    // 2. Tour texte : le modèle produit un jeton absent de la question.
    screen.send(
        "Réponds uniquement par le mot POMME suivi immédiatement du nombre 42, \
         sans espace ni ponctuation.\r",
    );
    assert!(
        screen.wait_for_with("POMME42", MODEL),
        "{}",
        screen.report()
    );

    // 3. Tour agent : l'outil fs écrit un fichier derrière le panneau de
    //    permission, puis le modèle conclut.
    screen.send(
        "Utilise l'outil fs avec l'opération write pour écrire exactement \
         BONJOUR dans le fichier proof.txt, puis réponds uniquement par le \
         mot VALISE suivi du chiffre 7.\r",
    );
    assert!(
        screen.wait_for_with("[y] accepter", MODEL),
        "{}",
        screen.report()
    );
    screen.send("y");
    // Le fichier prouve l'exécution de l'outil, indépendamment du texte
    // (la lecture PTY tourne en tâche de fond dans le harnais).
    let limit = Instant::now() + MODEL;
    while !dir.join("proof.txt").exists() && Instant::now() < limit {
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(
        dir.join("proof.txt").exists(),
        "proof.txt absent après acceptation de la permission"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("proof.txt")).unwrap(),
        "BONJOUR"
    );
    assert!(
        screen.wait_for_with("VALISE7", MODEL),
        "{}",
        screen.report()
    );

    // 4. /usage : les budgets de la session sont visibles.
    screen.send("/usage\r");
    assert!(
        screen.wait_for("compaction automatique"),
        "{}",
        screen.report()
    );
    screen.escape();

    // 5. Sortie propre (code 0).
    screen.send("/exit\r");
    assert_eq!(
        screen.exit_code(),
        Some(0),
        "sortie attendue avec code 0 : {}",
        screen.report()
    );

    // 6. Base de session : usage réel compté, dernier message assistant persisté.
    let store = nexum_store::Store::open(dir.join(STORE_FILE))
        .await
        .expect("base de session");
    let rows = store
        .query(
            "SELECT spent_tokens, \
             (SELECT content FROM messages WHERE role = 'assistant' ORDER BY seq DESC LIMIT 1) AS last \
             FROM budgets",
        )
        .await
        .expect("requête budget");
    let row = rows
        .as_array()
        .expect("tableau de lignes")
        .first()
        .expect("une ligne de budget");
    assert!(
        row["spent_tokens"].as_i64().unwrap_or(0) > 0,
        "usage réel attendu, obtenu {}",
        row["spent_tokens"]
    );
    assert!(
        row["last"].as_str().unwrap_or("").contains("VALISE7"),
        "dernier message assistant persisté : {:?}",
        row["last"]
    );
    let _ = std::fs::remove_dir_all(&dir);
}
