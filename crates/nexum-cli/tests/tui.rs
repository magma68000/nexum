//! Tests d'intégration de la TUI (NX-117) : le binaire tourne dans un
//! pseudo-terminal (harnais partagé `support/`), on lui envoie des touches
//! et on lit l'écran rendu.
//!
//! Ces tests complètent les tests sans terminal de `nexum-tui` (réducteur,
//! rendu) : ils prouvent le câblage complet — terminal brut, fil clavier,
//! pont d'événements du moteur, panneau de permission. Un test ignoré par
//! défaut (`real_model_*`) couvre un tour contre le vrai modèle configuré.

#![allow(unused_crate_dependencies)]

mod support;

use std::time::{Duration, Instant};

use support::{SCREEN_TIMEOUT, STORE_FILE, spawn, spawn_in, tmp};

/// NX-117 : un tour mock streame son texte, `/context`, `/usage` et `/clear`
/// fonctionnent, puis `/exit` quitte proprement (code 0).
#[test]
fn tui_streams_a_turn_and_exits_cleanly() {
    let (mut screen, dir) = spawn(
        "tui",
        "stream",
        r#"[ { "text": "bonjour depuis le mock" } ]"#,
        false,
    );
    // Écran initial : barre de statut (modèle `mock`).
    assert!(screen.wait_for("mode:default"), "{}", screen.report());

    screen.send("salut\r");
    assert!(
        screen.wait_for("bonjour depuis le mock"),
        "{}",
        screen.report()
    );

    // `/context` : le bloc injecté au modèle (ici l'AGENTS.md de racine).
    std::fs::write(dir.join("AGENTS.md"), "# Regles\n\nPas de push force.\n").unwrap();
    screen.send("/context\r");
    assert!(screen.wait_for("Pas de push force."), "{}", screen.report());
    screen.escape();

    // `/usage` : budgets et consommation.
    screen.send("/usage\r");
    assert!(
        screen.wait_for("compaction automatique"),
        "{}",
        screen.report()
    );
    screen.escape();

    // `/clear` : la conversation repart de zéro, sur une nouvelle session.
    screen.send("/clear\r");
    assert!(
        screen.wait_for("nouvelle conversation"),
        "{}",
        screen.report()
    );

    // Au repos, la sortie est immédiate (aucun tour à laisser se terminer).
    let quit = Instant::now();
    screen.send("/exit\r");
    assert_eq!(screen.exit_code(), Some(0), "{}", screen.report());
    assert!(
        quit.elapsed() < Duration::from_millis(1500),
        "sortie trop lente : {:?}",
        quit.elapsed()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// NX-117 : une écriture est gelée derrière le panneau de permission ; un
/// refus laisse le fichier intact et l'appel d'outil est marqué refusé.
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
    // Tant que la permission attend, rien n'est écrit.
    assert!(!dir.join("out.txt").exists());

    screen.send("n");
    assert!(screen.wait_for("[refus"), "{}", screen.report());
    assert!(screen.wait_for("termine"), "{}", screen.report());
    assert!(
        !dir.join("out.txt").exists(),
        "un refus ne doit pas écrire le fichier"
    );

    screen.send("/exit\r");
    assert_eq!(screen.exit_code(), Some(0), "{}", screen.report());
    let _ = std::fs::remove_dir_all(&dir);
}

/// NX-117 : une permission acceptée laisse l'écriture s'exécuter.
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

/// NX-117 : Échap interrompt le tour en cours (raison `cancelled`) et la TUI
/// reste utilisable.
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
    // L'appel d'outil dure 30 s : il est en cours quand Échap arrive.
    assert!(screen.wait_for("shell"), "{}", screen.report());
    screen.escape();
    assert!(screen.wait_for("cancelled"), "{}", screen.report());
    assert!(
        !screen.text().contains("apres"),
        "un tour annulé ne va pas jusqu'à la réponse finale : {}",
        screen.report()
    );

    screen.send("/exit\r");
    assert_eq!(screen.exit_code(), Some(0), "{}", screen.report());
    let _ = std::fs::remove_dir_all(&dir);
}

/// C1 : deux demandes de permission déclenchées dans le même tour se mettent
/// en file ; les réponses `y` successives débloquent chaque appel puis la fin
/// du tour. (Avant correctif, la deuxième demande écrasait la première : son
/// oneshot n'était jamais résolu, le tour restait suspendu et ce test
/// pendait.) Des appels `fs write` (mutatifs) sont utilisés car ils sont
/// sérialisés par le moteur : l'ordre des panneaux est déterministe — des
/// lectures s'exécuteraient en parallèle (NX-008) et l'ordre de publication
/// des demandes serait alors un détail de Course de tâches.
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
    // Premier panneau : la demande de tête (a.txt).
    assert!(screen.wait_for("a.txt"), "{}", screen.report());
    screen.send("y");
    // La file déroule : le panneau passe à b.txt au lieu de bloquer.
    assert!(screen.wait_for("b.txt"), "{}", screen.report());
    screen.send("y");
    // Les deux permissions résolues, le tour aboutit.
    assert!(screen.wait_for("fini"), "{}", screen.report());

    // Les deux écritures sont passées, dans l'ordre.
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

/// C26 : la perte du lease de session est signalée à l'utilisateur ; aucun
/// nouveau tour ne démarre tant que le drapeau n'est pas purgé ; `/clear`
/// (nouvelle session) rend la main et un tour repart normalement.
///
/// Approche : un « autre processus » (le test, via une seconde poignée de
/// store sur la même base SQLite en WAL) libère le lease de la session
/// courante. Le heartbeat ne fait que RENOUVELER (`renew_lease`, UPDATE-only :
/// il ne recrée jamais une ligne absente), le moteur constate donc la perte
/// au contrôle de lease suivant l'appel d'outil et abandonne le tour avec
/// `EngineError::LeaseLost`. Le sommeil de l'appel shell est court (3 s) car
/// la perte n'est détectée qu'à l'itération suivante de la boucle du moteur.
///
/// La réponse finale du mock est un marqueur unique (`retour-final-42`) :
/// le `/clear` fait émettre par la production une trace stderr contenant le
/// mot « reprise » (« ancienne session déjà libérée ou reprise »), qui
/// aboutit dans le buffer PTY — un texte de mock reprenant ce mot serait
/// satisfait par ce résidu avant tout rendu du tour (faux vert).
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
    // L'appel d'outil est en cours quand le lease disparaît.
    assert!(screen.wait_for("shell"), "{}", screen.report());

    // Le « voleur » libère le lease (requête lisible + libération par owner,
    // via l'API publique du store — pas d'écriture directe SQLite).
    {
        let store = nexum_store::Store::open(dir.join(STORE_FILE))
            .await
            .expect("base de session ouvrable par le second processus");
        let rows = store
            .query("SELECT session_id, owner FROM leases")
            .await
            .expect("lecture des leases");
        let rows = rows.as_array().cloned().unwrap_or_default();
        assert_eq!(rows.len(), 1, "une session sous lease : {rows:?}");
        let sid = rows[0]["session_id"]
            .as_str()
            .expect("session_id")
            .to_owned();
        let owner = rows[0]["owner"].as_str().expect("owner").to_owned();
        assert!(
            store.release_lease(&sid, &owner).await.expect("libération"),
            "le lease de la session doit être libéré"
        );
    }

    // Le moteur abandonne le tour : signal dédié, note « session perdue ».
    assert!(screen.wait_for("session perdue"), "{}", screen.report());

    // Un prompt ne démarre rien : la notice renvoie vers /clear.
    screen.send("encore\r");
    assert!(screen.wait_for("tour impossible"), "{}", screen.report());
    assert!(
        !screen.text().contains("retour-final-42"),
        "aucun tour ne doit partir tant que la session est perdue : {}",
        screen.report()
    );

    // /clear : nouvelle session (lease réacquis), le drapeau est purgé.
    screen.send("/clear\r");
    assert!(
        screen.wait_for("nouvelle conversation"),
        "{}",
        screen.report()
    );

    // Un tour repart et consomme l'étape de script restante (marqueur unique,
    // sans collision avec la trace stderr du `/clear`).
    screen.send("reprends\r");
    assert!(screen.wait_for("retour-final-42"), "{}", screen.report());

    screen.send("/exit\r");
    assert_eq!(screen.exit_code(), Some(0), "{}", screen.report());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Échap pendant un panneau de permission (D6) : le câblage bout-en-bout
/// `Échap → CancelTurn → PermDenyAll → deny_all_pending + cancel` refuse la
/// demande affichée, pose le token d'annulation et interrompt le tour —
/// une régression de ce câblage laisserait le tour suspendu à l'écran.
///
/// Les écritures `fs` sont sérialisées par le moteur : la demande de la
/// seconde est publiée APRÈS le deny-all du premier Échap (le moteur ne la
/// publie qu'à son tour d'exécution) — le panneau réapparaît pour `b.txt` et
/// un second Échap la refuse pareillement (même réducteur, même commande).
/// L'arrêt `cancelled` prouve que le token avait bien été posé dès le
/// premier Échap : sans lui, le tour continuerait après les refus (fin de
/// script mock sans annulation) ; sans le deny-all, le panneau resterait
/// affiché et aucune trace de refus n'apparaîtrait (tour suspendu).
///
/// Les attentes ne s'appuient que sur des émissions de rendu toujours
/// complètes (lignes nouvelles ou décalées par une ajout au journal) —
/// jamais sur un simple décompte : le buffer VT étant cumulatif, une ligne
/// peut y être réémise plusieurs fois lors des décalages. Libellés réels
/// vérifiés : statut d'outil `[refusé]`, sortie du chemin de refus du
/// moteur « refusé par politique », détail d'arrêt `[arrêt : cancelled]`.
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

    // Les fichiers existent déjà : le refus doit les laisser intacts.
    std::fs::write(dir.join("a.txt"), "").unwrap();
    std::fs::write(dir.join("b.txt"), "").unwrap();

    screen.send("ecris\r");
    // Panneau sur la demande de tête (a.txt) — la demande est publiée avant
    // son affichage (même verrou côté voie de permission).
    assert!(screen.wait_for("[y] accepter"), "{}", screen.report());

    // Échap : refuse la demande affichée ET pose le token d'annulation. La
    // ligne d'outil passe à `[refusé]` et est réémise en entier par le
    // décalage du démarrage de la seconde écriture (toujours subséquent).
    screen.escape();
    assert!(
        screen.wait_for("write a.txt [refusé]"),
        "{}",
        screen.report()
    );

    // La seconde écriture est publiée à son tour (sérialisation) : le
    // panneau réapparaît pour b.txt, second Échap pour la refuser.
    assert!(screen.wait_for("fs:write · b.txt"), "{}", screen.report());
    screen.escape();

    // Les deux demandes refusées, le tour s'arrête en `cancelled`.
    assert!(screen.wait_for("cancelled"), "{}", screen.report());

    // Trace de refus de la seconde demande : Ctrl+O déplie le dernier appel
    // d'outil (b.txt) ; les lignes ajoutées au journal sont toujours émises
    // en entier, et « refusé par politique » est la sortie du chemin de
    // refus du moteur — la preuve écran que la seconde demande a bien été
    // refusée (et pas seulement interrompue avec le tour).
    screen.send("\x0f");
    assert!(
        screen.wait_for("refusé par politique"),
        "{}",
        screen.report()
    );

    // Aucune écriture n'est passée : les fichiers restent vides.
    assert_eq!(
        std::fs::read_to_string(dir.join("a.txt")).unwrap_or_default(),
        "",
        "a.txt ne doit pas être écrit : {}",
        screen.report()
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("b.txt")).unwrap_or_default(),
        "",
        "b.txt ne doit pas être écrit : {}",
        screen.report()
    );

    screen.send("/exit\r");
    assert_eq!(screen.exit_code(), Some(0), "{}", screen.report());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Un tour complet contre le VRAI modèle configuré dans l'environnement
/// (`NEXUM_MODEL`, `NEXUM_OPENAI_BASE_URL`, `NEXUM_OPENAI_API_KEY`) : la
/// TUI affiche le nom du modèle et le texte produit, l'usage réel est
/// comptabilisé dans la base de session, puis `/exit` quitte proprement.
///
/// Ignoré par défaut (consomme l'API). Lancer avec :
/// `cargo test -p nexum-cli --test tui -- --ignored real_model`
#[tokio::test]
#[ignore = "appelle le vrai modèle configuré (coût API)"]
async fn real_model_turn_completes_in_the_tui() {
    let model = std::env::var("NEXUM_MODEL")
        .expect("NEXUM_MODEL doit être défini pour ce test (nexum-setup.ps1)");
    let dir = tmp("tui", "real-model");
    let (mut screen, dir) = spawn_in(&dir, vec![String::from("--model"), model.clone()]);
    let deadline = Duration::from_secs(180);

    // Barre de statut : le modèle configuré est bien celui servi.
    assert!(
        screen.wait_for_with("mode:default", deadline),
        "{}",
        screen.report()
    );
    assert!(screen.text().contains(&model), "{}", screen.report());

    // Un tour réel : le modèle produit un jeton absent de la question.
    screen.send("Réponds uniquement par le mot POMME suivi immédiatement du nombre 42, sans espace ni ponctuation.\r");
    assert!(
        screen.wait_for_with("POMME42", deadline),
        "{}",
        screen.report()
    );

    screen.send("/exit\r");
    assert_eq!(screen.exit_code(), Some(0), "{}", screen.report());

    // Base de session : usage réel compté, message assistant persisté avec
    // son modèle.
    let store = nexum_store::Store::open(dir.join(STORE_FILE))
        .await
        .expect("base de session");
    let rows = store
        .query(
            "SELECT spent_tokens, \
             (SELECT content FROM messages WHERE role = 'assistant' ORDER BY seq DESC LIMIT 1) AS assistant, \
             (SELECT model FROM messages WHERE role = 'assistant' ORDER BY seq DESC LIMIT 1) AS model \
             FROM budgets",
        )
        .await
        .expect("requête budget")
        .as_array()
        .cloned()
        .expect("tableau de lignes");
    let row = rows.first().expect("une ligne de budget");
    assert!(
        row["spent_tokens"].as_i64().unwrap_or(0) > 0,
        "usage réel attendu, obtenu {}",
        row["spent_tokens"]
    );
    assert!(
        row["assistant"].as_str().unwrap_or("").contains("POMME42"),
        "message assistant persisté : {:?}",
        row["assistant"]
    );
    assert_eq!(row["model"].as_str(), Some(model.as_str()));
    let _ = std::fs::remove_dir_all(&dir);
}
