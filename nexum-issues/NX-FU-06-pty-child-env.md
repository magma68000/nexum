# [NX-FU-06] Allowlist d'environnement pour les processus enfants du PTY

- **Type :** Sécurité / confinement
- **Priorité :** P0
- **Statut :** Ouvert — créé le 2026-12-14 (audit Performance & Product Evolution)
- **Composants :** `nexum-tools`, `SECURITY.md`
- **Lot roadmap :** R-05

## Problème

Le tool `shell` lance les commandes via `portable_pty::CommandBuilder` sans filtrage d'environnement (`crates/nexum-tools/src/shell_tool.rs:92-103`) : seuls `args` et `cwd` sont positionnés, et `CommandBuilder` hérite par défaut de l'environnement complet du processus parent.

Or le processus nexum porte les clés du provider en variables d'environnement (`NEXUM_OPENAI_API_KEY` ou `OPENAI_API_KEY`, lues par `crates/nexum-model/src/openai.rs:79`).

Conséquence : toute commande shell approuvée — ou tout code exécuté indirectement par une commande autorisée (ex. un `build.rs` malveillant lors d'un `cargo build` ayant reçu un `AllowAlways`) — peut lire la clé (`printenv`, `echo %OPENAI_API_KEY%`) ou exfiltrer directement par le réseau (le PTY n'impose aucune restriction réseau). Cela contourne la règle 6 par un canal hors catalogue : la redaction ne reconnaît pas une valeur encodée (base64) ni les noms de variables génériques absents du catalogue.

## Correction attendue

1. Construire l'environnement de l'enfant à partir d'une **allowlist** (et non d'une denylist) :
   - conservées : `PATH`, `HOME`/`USERPROFILE`, `TEMP`/`TMP`, langues (`LANG`, `LC_ALL`), variables usuelles des outils de build ;
   - retirées : toute variable correspondant à `*_API_KEY`, `*_TOKEN`, `*_SECRET`, et plus généralement tout ce qui n'est pas dans l'allowlist ;
   - Windows et Unix traités tous les deux (ne pas durcir un seul OS).
2. Documenter dans `SECURITY.md` : le shell lancé par le tool dispose d'un environnement filtré ; l'équivalence « shell ≡ privilèges du harness » reste assumée pour le reste (réseau, fichiers confinés) — voir la limite TOCTOU documentée.
3. Ne pas rendre l'allowlist configurable par le modèle : une extension éventuelle (variables supplémentaires) relève d'un choix explicite de l'utilisateur côté CLI/ACP, jamais d'un appel outil.

## Tests attendus

- Test shell : commande qui affiche l'environnement (`printenv` sous Unix, boucle `set` sous Windows) → aucune variable `*_API_KEY`/`*_TOKEN`/`*_SECRET` ne doit apparaître dans la sortie.
- Test fonctionnel : `cargo --version` / `git --version` exécutés via le tool restent fonctionnels sur les deux OS (allowlist suffisante pour les outils usuels).
- Les tests existants du tool shell (kill au cancel/timeout, resize PTY) restent verts.

## Critères d'acceptation

- [ ] Aucune variable `*_API_KEY`, `*_TOKEN`, `*_SECRET` dans l'environnement des enfants PTY, prouvé par test sur Windows et Linux.
- [ ] Les outils de build usuels restent fonctionnels.
- [ ] `SECURITY.md` mis à jour (comportement + limites restantes).
- [ ] Gates verts (`clippy`, `test`, `tck`, `eval`, `lint-prompt`).

## Contraintes

- Ne pas ajouter de dépendance nouvelle ; `CommandBuilder` expose déjà les méthodes d'environnement nécessaires (à vérifier dans portable-pty 0.8 : `env_clear` / `env`).
- Ne pas modifier le confinement filesystem ni les permissions (périmètre strictement environnement).
- Préserver `Cargo.lock` et `--locked`.

## Définition of Done

Un processus lancé par le tool shell ne peut plus lire les secrets du harness par l'environnement ; la limite documentée est explicite dans SECURITY.md ; le comportement est identique sur les deux OS.
