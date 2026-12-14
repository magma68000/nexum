# Nexum

Harness d'agent de code en **Rust**, qui s'exécute comme **agent ACP v1**
(Agent Client Protocol, `agent-client-protocol` 5.8), piloté par un client
externe (éditeur, CLI, daemon à venir).

Nexum manipule un dépôt par des **outils généraux**, délègue du travail à des
**membres de swarm** (sessions enfants) et **vérifie la complétion contre des
critères explicites** — rien d'autre.

> Référence de conception : `docs/spec/nexum-harness-spec.md`. **Ce fichier est
> absent de l'arbre de travail actuel** (supprimé, non commité) ; la dernière
> version reste dans l'historique Git (`git show HEAD:docs/spec/...`). Ce
> README décrit le comportement réel du code, qui fait foi.

## Boucle en 4 couches

| Couche | Rôle | Où |
|---|---|---|
| **Learn** | Le modèle sait ce qu'il doit faire | contexte §7.2, plan §8.3, compaction §7.3 |
| **Guard** | Le harness borne ce qui peut être fait | ACP §7.1, permissions/sandbox/budgets §10 |
| **Review** | Une seule vérification de fin contre critères | turn §8.2, `nexum-verification` |
| **Score** | On mesure le harness lui-même | evals/bench/KPI/audit §11 |

## Principes

- L'effort se pilote **par paramètre** (modèle, budgets, `effort`), jamais par
  formulation injonctive.
- Le coût se **mesure**, ne se présuppose pas : toute structure ajoutée exige
  un eval A/B score+coût (`NX-100`).
- **Outils généraux, comportements étroits** : le modèle compose, le harness borne.
- Les ressources sont des **signaux** (budgets, usage, seuils, états), exposés
  comme données.
- **Aucun secret** dans les logs, traces, artifacts ou sorties d'outils (règle 6, §10.3).

## Architecture (crates)

| Crate | Rôle |
|---|---|
| `nexum-core` | `TurnEngine`, budgets, horloge, **Guard** (`verification`) |
| `nexum-acp` | serveur ACP v1 |
| `nexum-model` | trait `ModelProvider` + backends (openai, mock) |
| `nexum-tools` | shell/PTY, fs, sql, permissions, confinement filesystem |
| `nexum-context` | carte AGENTS.md, mémoire, skills, repo map (scan conservatif) |
| `nexum-compact` | échelle de seuils warn/auto/hard (source unique) |
| `nexum-swarm` | board SQL, membres, worktrees (registre), sleep/wake |
| `nexum-verify` | couche **Score** hors-ligne : KPI, eval A/B |
| `nexum-store` | SQLite (WAL), migrations, `redact` (catalogue versionné) |
| `nexum-eval` | evals macro + assertions sur la trace |
| `nexum-cli` | binaire : interactif, headless, `--acp`, `doctor`, `audit` |
| `nexum-tui` | TUI first-party : conversation, approbations, reprise au démarrage |
| `xtask` | bench, TCK, eval, lint-prompt, graphe, A/B |

## Construire et tester

```bash
cargo build --workspace
cargo clippy --workspace -- -D warnings
cargo test --workspace
cargo run -p xtask -- bench        # gate de non-régression perf (±5 %)
cargo run -p xtask -- tck          # ACP Test Compatibility Kit (100 % exigé) — rapport target/tck/
cargo run -p xtask -- eval         # evals macro + trace
cargo run -p xtask -- lint-prompt  # anti-patterns (boosters/rituels) — 0 exigé
cargo run -p xtask -- ab guard     # eval A/B de la structure « guard »
cargo run -p nexum-cli --                 # TUI plein écran (défaut sans sous-commande)
cargo run -p nexum-cli -- doctor   # santé du workspace
cargo run -p nexum-cli -- audit    # KPI + TCK + bench + poids mort
```

Le client ACP minimal (connecte + pilote un tour) est testé :
`cargo test -p nexum-acp --example acp_client`.

## Jalons

| Jalon | Contenu | État |
|---|---|---|
| M0 | Socle (store, xtask, CI) | ✅ |
| M1 | Tour local (moteur, outils, permissions, CLI) | ✅ |
| M2 | ACP v1 complet + evals en CI (TCK 100 %) | ✅ |
| M3 | Compaction fiable (seuils, invariant) | ✅ |
| M4 | Swarm socle + reprise + tool `sql` | ✅ |
| M5 | Guard & Score (vérification, lint-prompt, KPI/audit, A/B) | ✅ |
| M6 | Finition (redaction, docs, audit vert) | ✅ |
| M7 | TUI first-party (conversation, approbations, revue, modes) | en cours |

Le détail issue par issue vivait dans `docs/spec/backlog.md` — **absent de
l'arbre de travail actuel** (supprimé, non commité ; récupérable via
l'historique Git). La numérotation `NX-nnn` reste celle du dépôt.

## Sécurité — limites connues

Documentées et tracées (NX-085) :

- **Terminal ACP côté client** : le terminal fourni par le client échappe au
  confinement local du harness (aucune isolation OS ne s'y applique).
- **Pas de sandbox OS en v1** : aucun mécanisme Landlock / Seatbelt /
  restricted token n'est implémenté. Le confinement réel v1 est un contrôle
  **de permissions et de chemins** : gate unique (fs/shell/sql/ACP), root set
  d'écriture (`cwd` + racines explicites), refus de sortie du workspace par
  canonicalisation, `deny` sous `.nexum/`, règles `deny` prioritaires. Ce
  n'est **pas** une isolation OS et ne doit pas être présenté comme tel.
- **TCK expérimental** : le passage du TCK officiel ACP à 100 % est exigé mais
  ne constitue pas une preuve complète de conformité.
- **Redaction** : le catalogue de motifs est versionné (`CATALOG_VERSION`) et
  testé par famille ; un nouveau motif doit être ajouté et testé (NX-083).

Notes de sécurité détaillées : [`SECURITY.md`](SECURITY.md).

## Licence

Apache-2.0 ([`LICENSE`](LICENSE)).
