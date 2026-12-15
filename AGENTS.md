# AGENTS.md — Nexum

Harness d'agent de code en Rust, pilotable via le protocole ACP (Agent Client Protocol v1).
Document de référence pour les agents (et humains) travaillant dans ce dépôt.

## Ce qui existe en référence
- **Spécification technique** : `docs/spec/nexum-harness-spec.md` — **absente de l'arbre de travail actuel** (supprimée, non commitée ; dernière version dans l'historique Git). La spec fait foi en cas d'écart.
- **Backlog d'issues** : `docs/spec/backlog.md` — issues `NX-nnn`, priorités Must/Should/Could, dépendances, jalons M0→M7 (M7 en cours) — **absent de l'arbre de travail actuel**, même statut.
- **Prior art** : `docs/spec/prior-art.md` — sources de conception (Google, Anthropic, Antigravity, Qwen Code, Codex) et traçabilité source → décision → issue — **absent de l'arbre de travail actuel**, même statut.

## Structure du workspace
| Crate | Rôle |
|---|---|
| `crates/nexum-core` | `TurnEngine`, budgets, horloge |
| `crates/nexum-acp` | serveur ACP v1 (`agent-client-protocol` 5.8) |
| `crates/nexum-model` | trait `ModelProvider` + backends openai/mock |
| `crates/nexum-tools` | shell/PTY, fs, sql, permissions, confinement filesystem |
| `crates/nexum-context` | carte AGENTS.md, mémoire, skills, repo map (scan conservatif) |
| `crates/nexum-compact` | échelle de seuils warn/auto/hard, estimation, rétention |
| `crates/nexum-swarm` | board SQL, membres, worktrees, sleep/wake |
| `crates/nexum-verify` | critères de complétion, vérification unique, KPI |
| `crates/nexum-store` | SQLite (WAL), migrations, redaction |
| `crates/nexum-eval` | evals macro + assertions sur la trace |
| `crates/nexum-cli` | binaire `nexum` : TUI (défaut sans sous-commande), `repl`, `run` (headless JSON), `--acp`, `doctor`, `audit` |
| `crates/nexum-tui` | TUI first-party (M7) : conversation, approbations, reprise au démarrage |
| `xtask/` | bench, TCK, eval, lint de prompt, A/B |

## Commandes
Gates CI (`.github/workflows/ci.yml`, ubuntu) : `build` → `clippy` → `fmt` → `test` → `bench`.
- `cargo build --workspace`
- `cargo clippy --workspace -- -D warnings`
- `cargo fmt --all --check`
- `cargo test --workspace` — ciblé : `cargo test -p nexum-tui`, `cargo test -p nexum-cli --test tui`
- `cargo run -p xtask -- bench` (gate de non-régression ±5 %, baseline `bench/baseline.json` **commitée**)
- `cargo run -p xtask -- tck` (ACP Test Compatibility Kit, 100 % exigé ; rapport `target/tck/tck-report.md`)
- `cargo run -p xtask -- eval` (evals macro + trace)
- `cargo run -p xtask -- lint-prompt` (anti-patterns, 0 exigé)
- `cargo run -p xtask -- ab guard` (eval A/B ; rapport archivé dans `.nexum/ab/`)
- `cargo run -p nexum-cli -- audit [--fast]` (KPI + TCK + bench + poids mort) / `doctor --session <id>`
- Client ACP minimal testé : `cargo test -p nexum-acp --example acp_client`

## Tester sans API
- `nexum --mock <fichier.json>` : provider mock scripté (JSON : `[{"text": "..."}, {"calls": [{"name": "fs", "args": {...}}]}]`) ; `--allow` auto-accepte les permissions. Aucun réseau — c'est le mode des tests TUI/e2e.
- Les tests contre le **vrai modèle** sont ignorés par défaut (coût API) ; ils exigent `NEXUM_MODEL`, `NEXUM_OPENAI_BASE_URL` (défaut `https://api.openai.com/v1`), `NEXUM_OPENAI_API_KEY` (ou `OPENAI_API_KEY`). Lancer avec `cargo test -p nexum-cli --test tui -- --ignored` (idem `--test e2e`).

## Pièges connus
- **Windows : `tests/e2e.rs` et `tests/tui.rs` partagent le harnais `tests/support/`** (portable-pty direct, paire PTY conservée en vie dans `Screen`). Historique : l'ancien harnais testty dropait la paire en sortie de fonction → ConPTY fermait la console du child (frames vides, timeout de `e2e_mock_full_session` sur « mode:default ») ; ce piège est corrigé depuis le portage sur le harnais partagé. Un échec « no PTY output » (dump brut dans `%TEMP%\nexum-pty-silence-*.txt`) signale une console morte, pas un bug de la TUI.
- CI sur **ubuntu**, dev local sur **Windows** : les tests shell/PTY gèrent les deux (`cfg!(windows)`), ne pas durcir un seul OS.
- `.nexum/` est gitignored (store local, archive A/B régénérable) ; **ne pas régénérer `bench/baseline.json` sans motif** (le gate ±5 % la valide).
- Lints workspace : `unsafe_code` interdit ; `unwrap`/`expect` en warning (tolérés en tests et dans `xtask`).

## Conventions
- Docs, messages utilisateur et messages de commit en français ; **les commentaires et la documentation dans le code source sont en anglais** (mission de simplification — ne pas « re-franciser ») — garder ce style.

## Règles non négociables (détail : spec §1.3)
1. **Outils généraux** (shell, fs, search, sql). Ne pas ajouter d'outils étroits qui se recouvrent.
2. **Pas de rituels de vérification**, pas de reviewer par tool-call. Une seule vérification de fin contre des critères explicites.
3. **Délégation proposée, jamais imposée.** Pas de rôles de sous-agents figés.
4. **Pas de boosters** (IMPORTANT/MUST/CRITICAL) ni de consigne à écrire le raisonnement ; l'effort se pilote par paramètre.
5. Toute structure ajoutée (règle, consigne, étape, outil, sous-agent) **exige un eval A/B score+coût** joint (NX-100).
6. **Aucun secret** dans les logs, traces, artifacts ou contenu d'outils renvoyé au modèle.
7. Les seuils de compaction ont une **source unique** : `nexum-compact` (constantes §7.3 de la spec).
8. Le chemin critique et la numérotation des issues vivent dans `docs/spec/backlog.md` — ne pas renuméroter.

## En cas de doute
1. Lire la section de la spec correspondante.
2. Lire l'issue concernée du backlog (critères « Fait quand »).
3. Si la décision contredit la spec : ouvrir une issue, ne pas modifier la spec silencieusement.
