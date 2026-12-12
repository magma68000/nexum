# Nexum — Spécification technique

- **Statut** : v1.1 (réécrite le 2026-12-11). Ce fichier est la référence de conception unique. La v1.0-draft précédente a disparu du dépôt (non commitée) et n'est pas récupérable ; cette version intègre son analyse complète, les corrections de contrats et les imports prior-art validés.
- **Traçabilité des sources** : `docs/spec/prior-art.md`.
- **Backlog** : `docs/spec/backlog.md` (issues `NX-nnn`, jalons M0→M6).
- Langue : français. Identifiants de code en anglais.

## 1. Positionnement

### 1.1 Ce qu'est Nexum

Nexum est un harness d'agent de code en Rust. Il s'exécute comme **agent ACP v1** (Agent Client Protocol), piloté par un client externe (éditeur, CLI, daemon à venir). Il manipule un dépôt par des **outils généraux**, délègue du travail à des **membres de swarm** (sessions enfants) et **vérifie la complétion contre des critères explicites** — rien d'autre.

Ancrage de conception : la boucle en 4 couches **Learn / Guard / Review / Score** :

| Couche | Rôle | Où dans Nexum |
|---|---|---|
| Learn | Le modèle sait ce qu'il doit faire | §7.2 (contexte), §8.3 (plan), compaction §7.3 |
| Guard | Le harness borne ce qui peut être fait | §7.1 (ACP), §10 (permissions, sandbox, budgets) |
| Review | Une seule vérification de fin contre critères | §8.2 (turn), §7.5, issues NX-102/103 |
| Score | On mesure le harness lui-même | §11 (evals, bench, KPI, audit) |

### 1.2 Principes (issus des articles de référence)

- **L'effort se pilote par paramètre** (modèle, budgets, `effort`), jamais par formulation injonctive.
- **Le coût se mesure, ne se présuppose pas** : toute structure ajoutée doit montrer un gain score+coût mesuré (§11, règle 5).
- **Outils généraux, comportements étroits** : le modèle compose, le harness borne.
- **Les ressources sont des signaux** : budgets, usage, seuils de compaction, états de membres sont exposés au client et au modèle comme données, non comme injonctions.

### 1.3 Règles non négociables

1. **Outils généraux** (`shell`, `fs`, `search`, `sql`). Aucun outil étroit qui se recouvre.
2. **Pas de rituels de vérification**, pas de reviewer par tool-call. Une seule vérification de fin de tour contre des critères explicites.
3. **Délégation proposée, jamais imposée.** Aucun rôle de sous-agent figé.
4. **Pas de boosters** (`IMPORTANT`/`MUST`/`CRITICAL`), pas de consigne à « raisonner à voix haute ». L'effort se pilote par paramètre.
5. **Toute structure ajoutée** (règle, consigne, étape, outil, sous-agent) **exige un eval A/B score+coût joint** — règle de process `NX-100`.
6. **Aucun secret** dans les logs, traces, artifacts ou contenu d'outils renvoyé au modèle (§10.3).
7. **Source unique des seuils de compaction** : `nexum-compact` (§7.3). Aucune autre crate ne définit de seuil.
8. **Le chemin critique et la numérotation des issues vivent dans le backlog** — aucune renumérotation.

### 1.4 Contraintes techniques

- Rust, edition 2024, MSRV 1.92 ; `tokio` (runtime unique), async/await.
- Aucune opération bloquante dans un chemin async sans `spawn_blocking` (rusqlite, PTY). Vérifié par test (§13).
- Canaux bornés pour tool-calls et événements ACP (backpressure) ; aucune file non bornée.
- L'annulation est vérifiée à chaque itération de la boucle de tour et à chaque frontière d'outil.
- Protocole : `agent-client-protocol` 5.8 (ACP v1). Le TCK officiel est **expérimental** : le passage à 100 % est exigé mais ne constitue pas une preuve complète de conformité (§13).
- Persistance : SQLite en WAL (`rusqlite`), traces JSONL.

### 1.5 Licence

Apache-2.0 (`LICENSE`).

## 2. Périmètre

### 2.1 Dans le périmètre v1

- Serveur ACP v1 (stdio) : `initialize`, `session/new`, `session/load`, `session/prompt`, `session/cancel`, capacités client `fs` et `terminal`, mises à jour `agent_message`/`agent_thought`/`tool_call(_update)`/`plan`.
- Moteur de tour, budgets (tours, tokens, durée), annulation.
- 4 outils généraux : `shell` (PTY), `fs` (read/write/edit/list), `search` (glob+grep), `sql` (base de session).
- Permissions par défaut `ask`, règles persistées, médiation sur toutes les voies d'exécution.
- Contexte : carte AGENTS.md, mémoire, skills, repo map (tree-sitter).
- Compaction échelle warn/auto/hard (source unique), invariant budgétaire.
- Swarm v1 : membres = sessions ACP enfants, board SQL, worktrees à la demande, sleep/wake, `@monitor`, quota → pause.
- Vérification unique de fin de tour : critères structurés + vérificateur sur trace bornée, mode objectif.
- Artifacts : plan/request, diff, walkthrough.
- Store SQLite, traces JSONL, evals, bench, TCK, audit, CLI (interactif, headless, `--acp`).

### 2.2 Hors périmètre v1 (reportés, tracés dans le backlog)

- Client ACP (Nexum en tant que client d'un autre agent).
- Daemon multi-clients HTTP+SSE (`NX-110`).
- Workflows dynamiques scriptés (`NX-107`), arena multi-modèles (`NX-108`), successor-swap par jalon (`NX-109`).
- Extension ACP `_nexum/*` (board natif) — l'espace de noms est réservé, non implémenté.
- Isolation OS complète multi-plateforme (sandbox Should, `NX-035`, best-effort).

## 3. Scénarios utilisateurs

| UC | Scénario |
|---|---|
| UC-1 | Un client ACP ouvre une session, envoie un prompt ; le tour s'exécute, les tools sont médiés, le tour se termine sur critères vérifiés. |
| UC-2 | Le processus meurt en plein tour ; au redémarrage, `session/load` rejeu l'historique, les états incertains sont signalés, rien n'est ré-exécuté silencieusement. |
| UC-3 | Une tâche large est décomposée : N membres (sessions enfants) travaillent sur le board ; un stall est détecté par `@monitor` ; un membre à quota est mis en pause sans retry. |
| UC-4 | Une session longue compacte son contexte sans déborder la fenêtre modèle, sans boucle de re-compaction. |
| UC-5 | En CI, `xtask eval`/`tck`/`bench`/`audit` produisent des signaux mesurés (score, coût, non-régression). |

## 4. Exigences fonctionnelles

| FR | Exigence | Critère d'acceptation |
|---|---|---|
| FR-1 | Serveur ACP v1 | `initialize` répond la dernière version supportée (jamais une erreur) ; `session/new`/`load`/`prompt`/`cancel` conformes §7.1 ; TCK 100 % (`NX-018`). |
| FR-2 | Tour | Boucle modèle→tools→modèle bornée par budgets ; stop `end_turn`/`budget`/`cancelled`/`error`/`verified` ; annulation sans erreur (§7.5). |
| FR-3 | Outils | Les 4 outils généraux couvrent shell, fs, recherche, SQL de session ; aucun outil étroit ; sorties tronquées et redigées. |
| FR-4 | Permissions | Défaut `ask` ; règles `allow`/`deny`/`ask` persistées ; médiation sur **toutes** les voies : `fs`, `shell`, terminal ACP client, MCP (§10.1). |
| FR-5 | Compaction | Échelle warn/auto/hard, source unique `nexum-compact` ; invariant §7.3 vérifié pour 10 K/32 K/64 K/128 K/200 K/256 K/1 M ; NOOP sur `max_tokens`. |
| FR-6 | Contexte | Carte AGENTS.md hiérarchique, mémoire, skills, repo map injectés en début de tour ; coût nul si inactif. |
| FR-7 | Swarm | Membres = sessions ACP enfants ; board SQL ; lock de fichier ; worktree à la demande (défaut : workspace partagé) ; quota → `quota_paused` sans retry. |
| FR-8 | Vérification | Critères structurés ; vérificateur sur fenêtre de trace bornée ; « pas d'évidence ⇒ pas fini » ; une seule vérification par tour de fin. |

## 5. Architecture

### 5.1 Crates

| Crate | Rôle |
|---|---|
| `nexum-core` | `TurnEngine`, budgets, horloge, boucle de tour |
| `nexum-acp` | Serveur ACP v1 (`agent-client-protocol` 5.8) |
| `nexum-model` | Trait `ModelProvider` + backends openai/anthropic/gemini + mock |
| `nexum-tools` | shell/PTY, fs, search, sql, permissions, sandbox |
| `nexum-context` | Carte AGENTS.md, mémoire, skills, repo map (tree-sitter) |
| `nexum-compact` | Échelle de seuils warn/auto/hard, estimation, rétention (**source unique**) |
| `nexum-swarm` | Board SQL, membres, worktrees, sleep/wake, monitor |
| `nexum-verify` | Critères de complétion, vérificateur sur trace |
| `nexum-store` | SQLite (WAL), migrations, facade async |
| `nexum-eval` | Evals macro + assertions sur la trace |
| `nexum-cli` | Binaire : interactif, headless, `--acp` |
| `xtask` | bench, TCK, eval, lint de prompt |

### 5.2 Graphe de dépendances (acyclique)

```
store  model  compact          (feuilles — aucune dépendance interne)
  ↑      ↑       ↑
tools  context                (→ store)
  ↑      ↑
  core  (→ store, model, tools, context, compact)
   ↑  ↑  ↑
swarm verify eval acp          (→ core)
    ↑      ↑
    cli   (→ acp, core, swarm, verify, eval)
xtask → tout (dev uniquement)
```

Contraintes :
- `compact` est **pur** : aucune I/O, aucun état partagé ; il reçoit des nombres et renvoie des seuils.
- `core` est l'unique hub moteur : seul crate autorisé à orchestrer model+tools+context+compact.
- `swarm` ne parle au modèle que via `core` (membres = tours enfants), jamais via un backend direct.
- Aucune dépendance circulaire, aucune dépendance d'une feuille vers un hub.

### 5.3 Concurrency et backpressure

- Un `tokio` runtime unique (CLI/serveur). Toutes les API du store (rusqlite, synchrone) passent par `spawn_blocking` derrière une facade async ; **un appel rusqlite synchrone en dehors de `spawn_blocking` est un échec de test** (§13).
- Les tool-calls d'une session sont **sérialisés** (un seul tool mutatif ou shell actif à la fois par session) ; les lectures parallèles sont autorisées via `JoinSet` borné.
- L'événementiel ACP est un canal borné (taille 256) ; à saturation, l'émetteur attend (backpressure), jamais de drop silencieux d'un `tool_call_update`.
- Annulation : jeton d'annulation par session ; vérifié à chaque itération de la boucle et à chaque frontière d'outil ; le HTTP modèle est abortable ; le PTY est tué par groupe de processus.

## 6. Modèle de données

SQLite, WAL. `seq` est une **séquence globale par session**, partagée entre `messages`, `tool_calls` et `compactions` (ordre total du rejeu). Un tour est `in_progress` tant que `turns.ended_at` est NULL.

```sql
CREATE TABLE migrations (version INTEGER PRIMARY KEY, applied_at INTEGER NOT NULL);

CREATE TABLE sessions (
  id TEXT PRIMARY KEY,
  cwd TEXT NOT NULL,
  model TEXT NOT NULL,
  config TEXT NOT NULL DEFAULT '{}',      -- JSON : pct, budgets, modes
  created_at INTEGER NOT NULL,
  ended_at INTEGER
);

CREATE TABLE turns (
  id TEXT PRIMARY KEY,
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  started_at INTEGER NOT NULL,
  ended_at INTEGER,                        -- NULL = in_progress
  stop_reason TEXT,                        -- end_turn|budget|cancelled|error|verified
  tokens_in INTEGER NOT NULL DEFAULT 0,
  tokens_out INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE messages (
  id TEXT PRIMARY KEY,
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  turn_id TEXT NOT NULL REFERENCES turns(id) ON DELETE CASCADE,
  seq INTEGER NOT NULL,
  role TEXT NOT NULL,                      -- system|user|assistant|tool
  content TEXT NOT NULL,
  model TEXT,
  created_at INTEGER NOT NULL,
  UNIQUE (session_id, seq)
);

CREATE TABLE tool_calls (
  id TEXT PRIMARY KEY,                     -- tool_call_id stable (ACP)
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  turn_id TEXT NOT NULL REFERENCES turns(id) ON DELETE CASCADE,
  seq INTEGER NOT NULL,
  kind TEXT NOT NULL,                      -- shell|fs|search|sql|memory|skill|mcp
  status TEXT NOT NULL,                    -- pending|in_progress|completed|failed|cancelled
  args TEXT NOT NULL,                      -- JSON
  result TEXT,                             -- JSON
  side_effect TEXT NOT NULL DEFAULT 'none',-- none|fs|shell|external
  created_at INTEGER NOT NULL,
  UNIQUE (session_id, seq)
);

CREATE TABLE compactions (
  id TEXT PRIMARY KEY,
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  seq INTEGER NOT NULL,
  trigger TEXT NOT NULL,                   -- warn|auto|hard|manual
  input_tokens INTEGER NOT NULL,
  summary TEXT NOT NULL,
  retained INTEGER NOT NULL,               -- nb de messages de queue conservés
  created_at INTEGER NOT NULL,
  UNIQUE (session_id, seq)
);

CREATE TABLE budgets (
  session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
  max_turns INTEGER NOT NULL,
  max_tokens INTEGER NOT NULL,
  max_duration_ms INTEGER NOT NULL,
  spent_turns INTEGER NOT NULL DEFAULT 0,
  spent_tokens INTEGER NOT NULL DEFAULT 0,
  started_at INTEGER NOT NULL
);

CREATE TABLE permission_rules (
  id TEXT PRIMARY KEY,
  session_id TEXT,                         -- NULL = règle globale (workspace)
  scope TEXT NOT NULL,                     -- path_glob|command_prefix|tool_name
  rule TEXT NOT NULL,
  decision TEXT NOT NULL,                  -- allow|deny|ask
  created_at INTEGER NOT NULL
);

CREATE TABLE compaction_state (
  session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
  consecutive_failures INTEGER NOT NULL DEFAULT 0,
  last_failure_at INTEGER
);

CREATE TABLE artifacts (
  id TEXT PRIMARY KEY,
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  kind TEXT NOT NULL,                      -- plan|request|diff|walkthrough
  path TEXT NOT NULL,                      -- sous .nexum/artifacts/<session>/
  status TEXT NOT NULL DEFAULT 'draft',    -- draft|pending_approval|approved|rejected
  created_at INTEGER NOT NULL
);

CREATE TABLE members (
  id TEXT PRIMARY KEY,
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  name TEXT NOT NULL,
  role TEXT NOT NULL,                      -- coordinator|worker|verifier|monitor
  model TEXT,
  status TEXT NOT NULL DEFAULT 'active',   -- active|waiting|sleeping|killed|quota_paused
  worktree TEXT,                           -- NULL = workspace partagé (défaut)
  created_at INTEGER NOT NULL
);

CREATE TABLE board_posts (
  id TEXT PRIMARY KEY,
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  author TEXT NOT NULL,
  target TEXT NOT NULL,                    -- @all|@<membre>
  kind TEXT NOT NULL DEFAULT 'msg',        -- msg|brief|progress|question|notice
  body TEXT NOT NULL,
  created_at INTEGER NOT NULL
);

CREATE TABLE file_locks (
  path TEXT PRIMARY KEY,                   -- relatif au workspace
  owner TEXT NOT NULL,
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  acquired_at INTEGER NOT NULL,
  expires_at INTEGER NOT NULL              -- TTL (défaut 30 min)
);

CREATE TABLE worktrees (
  path TEXT PRIMARY KEY,
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  member_id TEXT REFERENCES members(id) ON DELETE SET NULL,
  created_at INTEGER NOT NULL
);
```

Relations clés :
- Une session possède tours, messages, tool_calls, compactions, artifacts, membres ; cascade à la suppression.
- `board_posts`, `file_locks`, `worktrees` sont scoping par `session_id` (la session racine du swarm).
- La suppression d'une ligne `artifacts` supprime le fichier associé s'il existe.

## 7. Contrats

### 7.1 ACP v1

Matrice des méthodes (conforme ACP v1, `agent-client-protocol` 5.8) :

| Direction | Méthode | Note |
|---|---|---|
| client→agent | `initialize` | Répond la **dernière version supportée** si celle demandée ne l'est pas (le client se déconnecte alors) ; **jamais** une erreur de version. |
| client→agent | `session/new` | Crée session + budgets ; `_meta.parent_id` pour les sessions enfants (swarm). |
| client→agent | `session/load` | Rejeu en ordre de `seq` global ; états incertains signalés (§9). |
| client→agent | `session/prompt` | Un tour ; streaming `agent_message_chunk`/`agent_thought_chunk`. |
| client→agent | `session/cancel` | Notification, **pas une erreur** (§7.5). |
| agent→client | `session/update` | `agent_message_chunk`, `agent_thought_chunk`, `tool_call`, `tool_call_update`, `plan`. |
| agent→client | `session/request_permission` | Options + timeout ; vote unique ; double vote → déjà résolu. |
| client→agent | `fs/read_text_file`, `fs/write_text_file` | Uniquement si la capacité client est déclarée. |
| client→agent | `terminal/create`, `terminal/output`, `terminal/wait`, `terminal/kill`, `terminal/release` | Si capacité `terminal` déclarée. |

- **Mises à jour Nexum-spécifiques** : rien en v1. L'espace de noms `_nexum/*` est réservé pour l'extension board (post-v1, `Could`). Les membres du swarm sont de **pleines sessions ACP** (UC-3) : le client les voit comme des sessions, sans méthode custom.
- **Usage** : les comptes de tokens sont rapportés via `session/update` (usage) ; non conditionné à une capacité client dédiée (l'agent peut l'émettre, le client peut l'ignorer).
- **Plan** : `session/update` avec `plan` quand l'artifact plan/request change d'état ; un client non-supportant l'ignore (sémantique ACP).
- **Capacités** : agent : `loadSession: true`, `promptCapabilities.embeddedContext: true`. Client attendues : `fs.readTextFile`, `fs.writeFile`, `terminal` (optionnel).
- **TCK** : passage 100 % exigé via `xtask tck` ; le TCK étant officiellement expérimental, les écarts connus sont listés dans le rapport (`NX-018`).

### 7.2 `ModelProvider`

```rust
#[async_trait]
pub trait ModelProvider: Send + Sync {
    fn name(&self) -> &'static str;
    fn context_window(&self) -> u32;
    fn max_output_tokens(&self) -> u32;
    fn supports_thinking_off(&self) -> bool;
    async fn complete(&self, req: CompletionRequest, cancel: CancellationToken)
        -> Result<CompletionStream>;
}
```

- Backends : `openai` (compatible), `anthropic`, `gemini`, `mock` (scripté, déterministe — evals/TCK).
- `max_output_tokens` et `context_window` sont **par provider, par modèle** : la table de mapping est unit-testée (`NX-023`). Le thinking/reasoning a un budget qui compte dans `max_output` selon le provider ; la compaction (§7.3) calcule l'invariant sur le `max_output` **effectif** du call de résumé.
- `complete` est abordable via `cancel` (HTTP aborté, stream fermé).

### 7.3 Compaction — source unique (`nexum-compact`)

Constantes (seules dans tout le workspace, règle 7) :

```rust
pub const SUMMARY_RESERVE: u32 = 20_000;  // plafond de max_output du call de résumé
pub const AUTOCOMPACT_BUF: u32 = 13_000;  // distance auto → effective
pub const WARN_BUF: u32 = 20_000;         // distance warn → auto
pub const HARD_BUF: u32 = 3_000;          // distance auto → hard (minimum)
pub const SAFETY_MARGIN: u32 = 1_000;     // marge du call de résumé
pub const MAX_CONSECUTIVE_FAILURES: u32 = 3;
pub const DEFAULT_PCT: f32 = 0.85;        // configurable par session, 0.0..=1.0
```

Fonction pure (seuil par fenêtre ; le terme absolu est un **plafond**, combiné par `min`) :

```rust
pub fn compute_thresholds(window: u32, pct: f32) -> Thresholds {
    let p = pct.clamp(0.0, 1.0);
    let effective = window.saturating_sub(SUMMARY_RESERVE);
    let proportional = (p * window as f32).round() as u32;
    let ceiling = effective.saturating_sub(AUTOCOMPACT_BUF);
    let auto = if ceiling > 0 { proportional.min(ceiling) } else { proportional };
    let warn = auto.saturating_sub(WARN_BUF);
    let hard = window.min(effective.saturating_sub(HARD_BUF).max(auto.saturating_add(HARD_BUF)));
    Thresholds { warn, auto, hard, effective }
}
```

**Invariant budgétaire** : au déclenchement auto/hard, le call de résumé reçoit
`max_output_tokens = min(SUMMARY_RESERVE, max(1, window − estimated_input − SAFETY_MARGIN))`,
donc `estimated_input + max_output_tokens ≤ window` à tout instant. `SUMMARY_RESERVE` est un **plafond** sur `max_output`, pas un budget fixe au trigger : c'est ce qui rend les petites fenêtres sûres (le résumé se rétrécit au lieu de déborder).

Table de référence (pct = 0.85) :

| Fenêtre | effective | warn | auto | hard |
|---|---|---|---|---|
| 10 K | 0 | 0 | 8 500 | 10 000 |
| 32 K | 12 000 | 7 200 | 27 200 | 30 200 |
| 64 K | 44 000 | 11 000 | 31 000 | 41 000 |
| 128 K | 108 000 | 75 000 | 95 000 | 105 000 |
| 200 K | 180 000 | 147 000 | 167 000 | 177 000 |
| 256 K | 236 000 | 197 600 | 217 600 | 233 000 |
| 1 M | 980 000 | 830 000 | 850 000 | 977 000 |

Comportements :
- **Petites fenêtres** (`window ≤ SUMMARY_RESERVE + AUTOCOMPACT_BUF`) : le plafond est non positif, le terme proportionnel fait office de plancher ; `hard` est clampé à la fenêtre ; le `max_output` dynamique se rétrécit (jusqu'à 1). Si le call de résumé termine sur `finish_reason = max_tokens` → **NOOP** (aucune compaction appliquée), compté comme échec pour le breaker.
- **Échelle** : `warn` → notification client + signal au modèle (donnée, pas injonction) ; `auto` → compaction ; `hard` → compaction forcée (bypasse le breaker) ; invariants `warn ≤ auto ≤ hard ≤ window`.
- **Estimation** : chars/4 en base, **×1.5 pour les caractères CJK**, tokens images par meta ; précision cible ±30 %. L'estimation sert à **déclencher tôt**, jamais à se déclarer « sous le seuil » pour éviter la compaction.
- **Rétention** : le suffixe conservé contient au minimum le dernier message utilisateur et les derniers messages assistant ; le préfixe résumé est stable (compatible cache KV).
- **Call de résumé** : provider dédié (peut être moins cher que le modèle principal), thinking désactivé si le provider le permet, `max_output` dynamique (invariant ci-dessus), format structuré : bloc d'analyse puis **snapshot d'état structuré** (fichiers touchés, décisions, tâches ouvertes, état du swarm). Plafond des instructions additionnelles (hooks) : 4 000 caractères.
- **Breaker** : `MAX_CONSECUTIVE_FAILURES` échecs auto consécutifs → l'auto NOOP (le hard et le manuel restent actifs) ; compteur réinitialisé par une compaction forcée ou manuelle réussie ; état persisté (`compaction_state`).
- **Modèle dédié à la compaction** : requis (un échec du modèle principal ne doit pas bloquer la compaction).

### 7.4 Swarm (v1 : sessions ACP enfants + board SQL)

- **Membre** : session ACP enfant (`_meta.parent_id`), nom unique, rôle `coordinator|worker|verifier|monitor`, modèle propre facultatif. États : `active|waiting|sleeping|killed|quota_paused`.
- **Board** : `board_posts` (kind `msg|brief|progress|question|notice`, target `@all|@<membre>`). Le board est la **seule** source de coordination ; consulté par le tool `sql` et injecté en début de tour de chaque membre.
- **Briefs publics** : la coordination passe par des briefs persistés (pas de mémoire implicite entre membres).
- **Séparation du travail** : ownership exclusive par fichier (lock §7.4.1) ; par défaut workspace partagé, **worktree à la demande** (décision Q3).
- **Sleep/wake** : un membre sans work actif dort (0 call modèle) ; réveillé par mention `@` ou brief.
- **`@monitor`** (rôle `monitor`) : silieux tant que tout avance ; s'il n'y a **aucun tool in_progress** et aucun tour terminé sur la fenêtre T, il poste `@all` (0 token de modèle : règle de silence).
- **Quota** : budget par membre ; à épuisement → `quota_paused` + notice au board, **jamais de retry automatique** (même après réappro) — la reprise est explicite (humain ou coordinateur).
- **Vérification par les pairs** : un worker peut soumettre à un membre `verifier` ; la vérification finale de session reste unique (règle 2).

#### 7.4.1 Locks de fichier

- `file_locks` : un chemin relatif, un propriétaire, TTL 30 min.
- Acquisition atomique (transaction) ; un second writer sur le même chemin reçoit `-32903` (§7.5) et doit attendre ou déléguer.
- Au démarrage : les locks périmés (`expires_at < now`) sont libérés.

### 7.5 Erreurs et annulation

Codes JSON-RPC (conformité ACP) :

| Code | Signification | Usage Nexum |
|---|---|---|
| `-32700` | Parse error | — |
| `-32600` | Invalid Request | — |
| `-32601` | Method not found | méthode ACP/Nexum inconnue |
| `-32602` | Invalid Params | paramètres invalides |
| `-32603` | Internal error | bug |
| `-32800` | Request cancelled | annulation (pas une faute) |
| `-32000` | Authentication required (ACP) | — |
| `-32002` | Resource not found (ACP) | session inconnue (`data.sessionId`) |
| `-32901` | Budget épuisé (Nexum) | budgets tour/session |
| `-32902` | Refus par politique (Nexum) | permission `deny` |
| `-32903` | Conflit d'ownership (Nexum) | lock de fichier |
| `-32904` | Provider indisponible (Nexum) | échec backend modèle |

- Les codes custom Nexum sont choisis **hors des plages réservées** (`-32768..-32000` et `-32899..-32800`).
- **Statuts de tool call** : à la volée ACP, uniquement `pending|in_progress|completed|failed`. L'état interne `cancelled` (annulation) est mappé sur `failed` **avec contenu explicite** « annulé avant achèvement » ; un tool déjà terminé garde `completed`.
- **Annulation** : `session/cancel` (notification) → le moteur arrête le tour ; **tous** les tool-calls non terminés reçoivent un `tool_call_update` final avant la réponse de la demande annulée ; la demande annulée répond avec le stop reason d'annulation, **sans erreur** ; en JSON-RPC, l'annulation d'une demande en attente répond `-32800`.
- `session/request_permission` : timeout → `deny` + notice ; double vote → `already_resolved` ; le cancel d'une demande de permission suit la même sémantique (pas d'erreur).

## 8. Turn et outils

### 8.1 Outils (les 4 généraux)

| Tool | Fonctions | `side_effect` |
|---|---|---|
| `shell` | PTY, groupes de processus, kill, timeout, codes de sortie | `shell` |
| `fs` | read, write (contenu complet), edit (remplacement exact contextuel), list — dans le root set | `fs` |
| `search` | glob + grep de contenu (lecture seule) | `none` |
| `sql` | requêtes sur la base de session (board, messages, locks) ; écriture des tables d'état **via API interne uniquement** | `none`/`fs` |

- Sorties d'outils : **tronquées** à un budget de tokens (marqueur explicite + version complète dans `.nexum/artifacts/<session>/`), **redigées** (secrets) avant retour au modèle (§10.3).
- Classification des commandes `shell` (lecture seule vs mutation) pour les règles de permission (`NX-033`).
- Interne (pas des « outils » exposés comme étroits) : écriture mémoire, chargement skill — appelés par le moteur, pas par le modèle.

### 8.2 Turn

Boucle (pseudo-code) :

```
boucle :
  vérifier annulation → stop cancelled
  vérifier budgets (tours/tokens/durée) → stop budget (-32901)
  resp = modèle.complete(historique compacté + tools)   // streaming vers le client
  pour chaque tool_call de resp :                        // sérialisé si mutatif
    gate permission (§10.1) → deny: résultat d'erreur au modèle
    exécuter → résultat tronqué/redigé
  si pas de tool_call :
    si critères présents : vérificateur (unique) → pass: stop verified
                                             → fail: mode objectif (§8.2.1)
    sinon stop end_turn
```

- **Fin de tour ≠ succès** : `end_turn` = le modèle n'a plus d'appel d'outil ; `verified` = critères satisfaits par le vérificateur. Les deux sont distincts dans `turns.stop_reason`.
- **Mode objectif** (NX-103) : si les critères existent et ne sont pas prouvés, la fin de tour est interceptée ; le modèle reçoit un rappel (critères manquants, temps écoulé, compte de reprises) ; **3 reprises max**, puis fin de tour `budget` avec rapport explicite. Le turn attend les workers dont il dépend (pas de complétion déclarée avec un sous-agent en cours).

### 8.3 Artifacts et plan

- **Artifact** : fichier sous `.nexum/artifacts/<session>/` (hors du root set d'écriture du modèle — écrit par le harness), ligne `artifacts` avec état `draft|pending_approval|approved|rejected`.
- **Plan/request** : pour une tâche large, le coordinateur (ou le tour principal) produit un artifact `request`/`plan` : périmètre, livrables, **vérification attendue par exigence**, critères d'acceptation, répertoire de travail. Les écritures larges sont **gates sur l'approbation** de cet artifact (`NX-071`) ; l'option de cadrage (interview) est `NX-105`.
- **Diff** : généré par le harness après un lot d'écritures (pas par le modèle).
- **Walkthrough** : résumé de la vérification pour le client, émis sur verdict pass.
- La suppression d'une session supprime ses artifacts (fichiers + lignes).

## 9. Reprise et idempotence

- **Au démarrage** : tout tour avec `ended_at IS NULL` est fermé `cancelled` ; les locks périmés sont libérés ; les worktrees sans membre vivant sont **listés** (`nexum doctor`), jamais supprimés automatiquement.
- **Rejeu** : `session/load` reconstruit l'historique en ordre de `seq` global par session (unique écrivain : le moteur — les tours d'une session sont sérialisés).
- **Idempotence par voie d'effet** (`tool_calls.side_effect`) :
  - `none` (search, sql lecture) : ré-exécutable sans risque.
  - `fs` (write/edit) : adressé par contenu complet → une réapplication est sûre ; signalée comme réappliquée.
  - `shell` / `external` : **non idempotents**. Un crash entre lancements et résultat laisse l'état `in_progress` sans résultat : au rejeu, le tool-call est marqué `failed` avec contenu **« état incertain (lancé, résultat inconnu) »** — **jamais de ré-exécution silencieuse** ; c'est au modèle/au client de trancher.
- **Échecs de compaction** : état persisté (`compaction_state`) ; reprise sans perte (le breaker survit au crash).
- **Swarm** : la mort d'un membre → ses locks périment (TTL), son état passe `killed`, un notice est posté au board ; le coordinateur (ou l'humain) réalloue — pas de résurrection automatique.

## 10. Sécurité

### 10.1 Médiation de permissions — toutes les voies

Toute exécution d'effet passe par le même gate, quelle que soit la voie :

1. Outil `fs` (write/edit) : root set de la session.
2. Outil `shell` : root set + classification (lecture seule vs mutation) ; une mutation hors root set → `ask`/`deny`.
3. **Terminal ACP côté client** : le terminal client échappe à la sandbox locale. Un mode d'exécution exigeant un confinement indisponible **est refusé**, y compris via le terminal client (l'honesteté du confinement prime sur la commodité).
4. Outils MCP : budget par serveur (`NX-034`) + défaut `ask` par serveur inconnu.

- Défaut : `ask`. Règles `allow|deny|ask` persistées (`permission_rules`), scope par glob de chemin, préfixe de commande ou nom de tool ; une règle `deny` l'emporte sur `allow`.
- Une permission accordée est une **règle persistée** (pas un jeton à usage unique) ; le client peut la révoquer.

### 10.2 Root set et store

- Root set d'écriture = `cwd` de la session + racines explicites de `sessions.config`.
- `.nexum/` (base d'état, traces, artifacts) est **hors du root set d'écriture du modèle** : le tool `sql` écrit l'état via l'API interne, jamais via `fs` ; un `fs` write direct sous `.nexum/` est `deny`.

### 10.3 Secrets

- Passage de **redaction** avant toute persistance (trace, store, artifact) et avant tout retour d'outil au modèle : motifs structurés (clés, tokens, secrets d'env) ; un secret planté dans une sortie d'outil est absent de la trace (test, `NX-005`).
- Les logs (tracing) passent par le même filtre ; aucun span ne contient de contenu d'outil non redigé.

### 10.4 Sandbox (Should, best-effort)

- `NX-035` : isolation OS optionnelle — Linux (Landlock), macOS (Seatbelt), Windows (restricted token). Si l'isolation demandée est indisponible sur la plateforme, le mode correspondant est **refusé**, pas dégradé silencieusement. Référence d'implémentation : codex-rs (`sandboxing`, par-OS, policy fs+réseau, enregistrement des violations) — voir prior-art.

## 11. Eval et KPI (couche Score)

- **Evals** (`nexum-eval` + `xtask eval`) : scénarios headless sur modèle mock avec plantages (fausses complétions, stalls, quotas, crashs) ; assertions sur la trace (tool-calls, ordre `seq`, absence de secrets, seuils de compaction, verdicts).
- **A/B (règle 5 / `NX-100`)** : toute structure ajoutée est mesurée avec et sans sur le même corpus ; le rapport (score + coût) est archivé ; une structure sans gain mesuré est retirée.
- **Bench** (`xtask bench`) : gate de **non-régression relative** (±5 % vs baseline), pas de cible absolue en v1.
- **TCK** (`xtask tck`) : 100 % exigé ; écarts connus listés (TCK expérimental).
- **`xtask lint-prompt`** : anti-patterns dans les prompts du harness (boosters, rituels, injonctions à raisonner à voix haute) — 0 toléré.
- **KPI** (`NX-075`) : taux de succès de tour, taux de pass du vérificateur, coût/tour, nombre de compactions, taux d'annulations — rapportés par `nexum audit`.
- **`nexum audit`** (`NX-078`) : KPI + audit de poids mort (structures sans gain mesuré) + TCK + bench en un seul appel.
- **`report_harness_problem`** (`NX-068`) : le modèle peut signaler un problème de harness (tool, prompt) ; le rapport est stocké, **hors de la boucle de trace** ; aucune modification de prompt sans eval `NX-100`.

## 12. Performance

- Gate de non-régression : bench relatif (premier token, tour mock complet, search sur arbre 10k fichiers, repo map < 5k symboles).
- Latence d'événementiel : aucune file non bornée ; à saturation du canal ACP, l'émetteur attend (mesuré par test).
- Le store ne bloque jamais le runtime (test §13).
- Pas d'objectif absolu en v1 ; la baseline est figée par `xtask bench` au premier commit.

## 13. Tests

| Zone | Type | Exemples |
|---|---|---|
| Compaction | Unit | `compute_thresholds` = table §7.3 exacte (10 K→1 M) ; invariants `warn ≤ auto ≤ hard ≤ window` ; `max_output` dynamique ≥ 1 ; NOOP sur `max_tokens` ; breaker 3 ; zéro constante de seuil hors `nexum-compact` (grep test). |
| Store | Intégration | migration depuis 0 ; 2 sessions concurrentes sans corruption ; `seq` strictement croissant et unique (propriété) ; aucun tour sans `ended_at`. |
| ACP | Intégration | TCK 100 % ; `initialize` négocie la version (jamais d'erreur) ; `session/cancel` sans erreur + tous les `tool_call_update` finaux ; codes §7.5 émis et assertés. |
| Permissions | Intégration | chaque voie (fs, shell, terminal client, MCP) passe par le gate ; `.nexum/` hors root ; règle `deny` > `allow` ; lock → `-32903`. |
| Reprise | Intégration | kill -9 en plein tour → démarrage propre (tours `cancelled`, locks périmés libérés, 0 tool pending) ; crash shell entre lancement et résultat → `état incertain`, 0 ré-exécution. |
| Vérification | Eval | « fausse complétion » (claim sans tool décisif) rejetée ; fenêtre ≤ 256 Ko respectée ; 1 seul call vérificateur sur un tour de 10 tools ; mode objectif ≤ 3 reprises. |
| Swarm | Intégration | 8 membres, 0 corruption ; stall planté → post `@monitor` ; quota → `quota_paused`, 0 retry après réappro. |
| Concurrency | Test | aucun appel rusqlite hors `spawn_blocking` ; canal ACP saturé → backpressure (pas de drop). |
| Secrets | Eval | secret planté dans une sortie d'outil absent de trace, store, artifacts, logs. |

## 14. Décisions tranchées (v1.1) et questions ouvertes

| # | Question | Décision | Source |
|---|---|---|---|
| Q1 | `DEFAULT_PCT` et combinatoire des seuils | **0.85, configurable (0.0..=1.0)** ; terme absolu = **plafond** (`min`), pas plancher ; `hard` toujours ≥ `auto + HARD_BUF` et ≤ fenêtre ; `max_output` du résumé **dynamique** | Qwen Code (code livré, `computeThresholds`) — prior-art §3 |
| Q2 | Exposition du board | v1 : membres = **sessions ACP enfants** uniquement ; extension `_nexum/board` reportée (Could, post-v1) | Antigravity `/swarm` (board natif) reporté pour rester dans le contrat ACP |
| Q3 | Isolation des membres | **Workspace partagé par défaut**, worktree à la demande (opt-in par membre) | Antigravity `/swarm` (défaut partagé) |
| Q4 | Client ACP | **Hors v1** (agent uniquement) ; reporté au backlog | Périmètre v1 (§2.2) |
| Q5 | Store | **Par workspace** (`.nexum/`), hors du root set d'écriture du modèle ; `sql` via API interne | Cohérence §10.2, règle 6 |

Questions ouvertes (non bloquantes) :
- Q6 : politique exacte de rétention mémoire (N max, LRU vs pertinence) — trancher à `NX-042`.
- Q7 : seuil T du `@monitor` (défaut proposé : 10 min sans tool in_progress ni tour terminé) — à calibrer par eval au M4.
- Q8 : effacement sélectif de tool-outputs (pré-passe à `auto`/`hard`, inspiré du context editing Anthropic — prior-art §1.3) — **non importé en v1** ; post-v1, gated par l'eval `NX-111` avant toute intégration (`NX-112`→`NX-115`). La table §7.3 reste inchangée tant que l'eval n'a pas montré un gain score+coût mesuré (règle 5).

## 15. Références

- `docs/spec/prior-art.md` — traçabilité source → idée → décision → issue → eval (Google Cloud, Anthropic, Antigravity, Qwen Code, Codex-rs, Goose). Anthropic couvre à la fois les principes de harness (§1.2) et le context editing / memory tool (§1.3, Q8).
- `docs/spec/backlog.md` — issues, dépendances, jalons M0→M6, chemin critique.
- ACP v1 : documentation officielle `agentclientprotocol.com` ; crate `agent-client-protocol` 5.8.
