# Audit de performance — synthèse et hotspots

**Mission** : Performance Engineering V1 (fondation de mesure ; aucune optimisation de production)  
**Date** : 15/12/2026  
**Sources** : synthèse des audits existants (rust-architect, agent-engineer, context-engineer,
rust-developer, qa-engineer, security-engineer), vérifiée ponctuellement dans le code et
confrontée aux mesures de la baseline Windows V1 (`bench/baseline.json`).

> **Convention de lecture** : `[MESURÉ]` = chiffre issu de la baseline ou des runs de contrôle ;
> `[CODE]` = constat vérifié dans le code à la date de la mission ; `[HYPOTHÈSE]` = impact ou
> cause non isolé par une mesure dédiée. Les scénarios de bench sont des mesures de bout en bout
> (macro) : ils ne prouvent pas à eux seuls la part attribuable à un composant précis.

## 1. Repères mesurés de la baseline Windows V1

Baseline finale (`windows-x86_64-release`, 15/12/2026 17:00 UTC), médianes en ms :

| Scénario | Médiane | Lecture |
|---|---:|---|
| `turn_simple` | 4.883 | plancher d'un tour mock sans outil |
| `turn_tools1` | 5.990 | +1.107 ms pour 1 lecture fs |
| `turn_tools4` | 7.565 | +1.575 ms vs `turn_tools1` pour 4 lectures fs parallélisées |
| `turn_shell` | 327.455 | coût PTY/ConPTY dominant (classe `pty`) |
| `store_ops` | 7.087 | boucle `run_store_ops` : 2 sessions × 9 appels store séquentiels (`spawn_blocking` + mutex) |
| `next_seq` | 17.450 | lot de 200 allocations de `seq` ≈ 0,087 ms/op |
| `session_init` | 6.166 | création session + début/fin de tour |
| `history_1k` | 7.373 | tour simple avec 1 000 messages pré-remplis |
| `history_10k` | 18.292 | tour simple avec 10 000 messages pré-remplis (+10,919 ms vs 1k) |
| `compaction` | 7.403 | tour déclenchant la compaction auto (400 messages, fenêtre 10k) |
| `long_turn` | 17.699 | 12 itérations d'outils + réponse finale |
| `repo_map` | 14.644 | `context_block` sur 200 fichiers / ~16 k symboles (variable : ±10–22 %) |
| `redact_100kb` | 0.145 | une passe de redaction sur 100 Ko ; `cpu_pct = null` |
| `redact_1mb` | 1.658 | une passe sur 1 Mo ; `cpu_pct = null` ; variable (×1.35) |
| `acp_turn` | 7.461 | échange ACP complet en mémoire |
| `concurrency_1` | 5.039 | 1 tour mock |
| `concurrency_4` | 6.418 | 4 tours parallèles sur le même store (+27,4 %) |
| `swarm_board` | 5.501 | board swarm (données) |
| `recovery` | 4.382 | reprise d'orphelins |
| `cli_cold` | 39.313 | spawn `nexum run` + store neuf + reprise |
| `cli_warm` | 21.971 | spawn `nexum run` sur store déjà initialisé (−17,342 ms vs cold) |

## 2. Hotspots identifiés

### 2.1 SQLite sérialisé

- **Origine technique** `[CODE]` : `Store` détient une connexion unique
  `Arc<tokio::sync::Mutex<rusqlite::Connection>>` (`crates/nexum-store/src/lib.rs`, `Store` ~l.365).
  Chaque opération passe par `with_conn`, qui exécute un `tokio::task::spawn_blocking` et prend
  `blocking_lock()` (~l.377–388). Les opérations sont donc sérialisées sur une seule connexion et
  chaque aller-retour paie un saut de tâche bloquante. `next_seq` fait un upsert atomique avec
  sous-requêtes `MAX` sur `messages`, `tool_calls`, `compactions` (`NEXT_SEQ_SQL` ~l.346–358), et
  le moteur enchaîne `next_seq` puis `append_message` dans deux appels distincts (ex.
  `crates/nexum-core/src/lib.rs` ~l.555–566, ~l.645–650). Les lectures répétées
  (`load_messages`, `permission_rules`, `lease_live`, `compaction_failures`) repassent par le même
  chemin.
- **Composant** : `crates/nexum-store`, appelé par `nexum-core`, `nexum-tools`, `nexum-acp`,
  `nexum-swarm`.
- **Mesures disponibles** `[MESURÉ]` : `store_ops` 7.087 ms ; `next_seq` 17.450 ms pour 200
  allocations ; `session_init` 6.166 ms ; `recovery` 4.382 ms ; `concurrency_4` 6.418 ms vs
  `concurrency_1` 5.039 ms (+27,4 %).
- **Impact** : coût unitaire des round-trips **démontré** au niveau scénario. L'effet propre de la
  contention du mutex en concurrence est **hypothétique** : `concurrency_4` inclut aussi 4 tours
  complets (CPU/tokio) et aucune mesure isolée de contention n'a été faite.
- **Risques** : toute modification doit préserver l'ordre total des écritures et l'unicité de
  `seq` (spec §6), les transactions de compaction/reprise, et la compatibilité WAL/crash.
- **Opportunités** : regrouper `next_seq` + insertion en une transaction/opération ; réduire les
  allers-retours du tour ; requêtes préparées / cache de statements ; évaluer un pool de lectures
  ou une stratégie écrivain unique avec lectures séparées (à valider par bench et tests de
  concurrence/reprise).

### 2.2 Redaction répétée

- **Origine technique** `[CODE]` : `nexum_store::redact` applique séquentiellement 8 familles de
  regex sur toute la chaîne et réalloue une copie par famille (`crates/nexum-store/src/redact.rs`
  ~l.218–249 ; `patterns()` + `re.out = re.replace_all(&out, …).into_owned()`). La redaction est
  appelée à plusieurs frontières : sortie d'outil dans `run_tool`
  (`crates/nexum-core/src/lib.rs` ~l.1466), puis de nouveau à la persistance store
  (`append_message` ~l.562, `record_tool_call` ~l.641, `finish_tool_call` ~l.670), soit jusqu'à
  3 passages sur une même sortie d'outil ; d'autres écritures (mémoire, compaction, règles de
  permission) redactent aussi à leur frontière.
- **Composant** : `crates/nexum-store::redact`, appelé par `nexum-core`, `nexum-tools`,
  `nexum-acp`.
- **Mesures disponibles** `[MESURÉ]` : une passe coûte 0.145 ms sur 100 Ko et 1.658 ms sur 1 Mo
  (`redact_100kb`/`redact_1mb`). Le surcoût des passages multiples n'est **pas** mesuré isolément.
- **Impact** : coût d'une passe **mesuré** ; l'impact des 3 passages sur un gros résultat d'outil
  est **hypothétique** (dépend de la taille des sorties et du chemin). Toutefois la redaction est
  idempotente (testée) et les commentaires du store indiquent déjà « idempotent avec la redaction
  déjà faite côté moteur ».
- **Risques** : sécurité critique (règle 6 — aucun secret dans les logs/traces/contenu d'outils).
  Supprimer un passage sans garantir la frontière exposerait un secret persisté ou renvoyé.
- **Opportunités** : détecter l'absence de motif (pré-filtre rapide) avant les remplacements ;
  éviter les copies inutiles (mutation en place / buffer réutilisable) ; unifier la frontière de
  redaction (un seul passage garanti) sans affaiblir la défense en profondeur ; benchmark dédié
  d'un chemin « sortie d'outil → persistance → modèle ».

### 2.3 Repo map et context block

- **Origine technique** `[CODE]` : à chaque début de tour, `injected_system` appelle
  `nexum_context::context_block` (`crates/nexum-core/src/lib.rs` ~l.349–357), qui :
  1. interroge les mémoires du workspace (store),
  2. lit `AGENTS.md` en synchrone,
  3. reconstruit entièrement la repo map via `repo_map::build(root)`
     (`crates/nexum-context/src/repo_map.rs`) : parcours récursif `std::fs::read_dir` +
     `read_to_string` bloquants, scan ligne par ligne de tous les `.rs`, tri global, puis
     n'affiche que `REPO_MAP_CAP = 150` symboles.
  Aucun cache ni invalidation n'est présent ; le scan porte sur tout le dépôt (hors `target/` et
  `.git/`) même si seuls 150 symboles sont injectés. La compaction rappelle aussi
  `injected_system` (~l.934).
- **Composant** : `crates/nexum-context` (`context_block`, `repo_map`), appelé par `nexum-core`.
- **Mesures disponibles** `[MESURÉ]` : `repo_map` 14.644 ms sur le dépôt synthétique
  (200 fichiers, ~16 k symboles), avec une variabilité inter-run notable (déjà visible avant
  surcharge de seuil : +18,7 % / +7,5 % / +2,5 %). La fréquence « à chaque tour » est un constat
  `[CODE]`, non un chiffre mesuré dans un tour complet réel.
- **Impact** : coût du scan **mesuré** dans le scénario dédié. L'impact sur un tour complet avec
  un vrai dépôt dépend de la taille du dépôt et du nombre de tours (`[HYPOTHÈSE]` non chiffrée).
- **Risques** : données obsolètes si cache sans invalidation ; I/O bloquantes sur le runtime
  async ; comportement déterministe (tri stable) à préserver ; tests `context_block` existants.
- **Opportunités** : sortir le scan du thread async (`spawn_blocking`) ; cache indexé par
  métadonnées/fingerprint (mtime/taille) ou scan incrémental ; arrêter le scan au-delà d'un
  budget si le cap d'affichage est atteint (attention : `file_count` et le tri restent exposés) ;
  mesurer `context_block` avec/sans cache.

### 2.4 Historique : rechargement, reprojection et estimation O(N)

- **Origine technique** `[CODE]` :
  - `run_turn` recharge tout l'historique (`load_messages` ~l.416) puis le reprojette via
    `history_to_chat` (~l.418) à chaque tour ;
  - à chaque itération de la boucle de tour, `maybe_compact` calcule
    `estimate_context(messages)` (somme des estimations par message, ~l.741 et ~l.1507), donc un
    parcours O(N) du contexte ;
  - en cas de compaction, `do_compact` recharge l'historique (`load_messages` ~l.805), estime
    chaque message (~l.808–814), puis recharge encore après écriture (~l.933) et reprojette ;
  - les messages sont persistés un par un (`next_seq` + `append_message` séparés).
- **Composant** : `crates/nexum-core` (`TurnEngine`, `maybe_compact`, `do_compact`, `codec`),
  `nexum-store` (`load_messages`).
- **Mesures disponibles** `[MESURÉ]` : `history_1k` 7.373 ms vs `history_10k` 18.292 ms
  (+10,919 ms pour +9 000 messages pré-remplis, soit environ +1,2 µs/message en moyenne sur ce
  scénario) ; `long_turn` 17.699 ms (12 itérations) ; `compaction` 7.403 ms ; `turn_simple`
  4.883 ms.
- **Impact** : la croissance avec l'historique est **mesurée** au niveau scénario. La part exacte
  de `load_messages` vs reprojection vs `estimate_tokens` n'est pas isolée
  (`[HYPOTHÈSE]` de répartition).
- **Risques** : la compaction est un mécanisme de sûreté (seuils uniques dans `nexum-compact`,
  traces persistées, breaker) ; toute optimisation doit préserver les seuils, l'atomicité
  `apply_compaction`, la rétention et l'ordre `seq`.
- **Opportunités** : compteur de tokens incrémental plutôt que somme complète à chaque
  itération ; éviter le double rechargement post-compaction ; cache de l'historique en mémoire
  avec invalidation/version ; préparer une allocation groupée des réponses d'outils ; mesurer
  chaque levier avec `history_1k`/`history_10k`/`compaction`.

### 2.5 PermissionGate : interrogation du store répétée

- **Origine technique** `[CODE]` : `PermissionGate::evaluate`
  (`crates/nexum-tools/src/permission.rs` ~l.75–103) appelle
  `self.store.permission_rules(session_id)` à **chaque** évaluation. Cette méthode
  (`crates/nexum-store/src/lib.rs` ~l.794–813) repasse par `with_conn` (mutex +
  `spawn_blocking`), exécute un `SELECT scope, rule, decision FROM permission_rules WHERE
  session_id = ?1 OR session_id IS NULL` sans index dédié, puis parse/matche les règles en Rust à
  chaque appel. Aucun cache mémoire n'existe ; le fail-closed (`Err` → `Ask`) est volontaire.
- **Composant** : `crates/nexum-tools::permission` + `nexum-store::permission_rules`.
- **Mesures disponibles** : aucune mesure dédiée dans la baseline V1. Les scénarios `turn_tools1`
  et `turn_tools4` incluent des appels d'outils soumis au gate, mais ne l'isolent pas
  (`turn_tools4` 7.565 ms vs `turn_tools1` 5.990 ms).
- **Impact** : **hypothétique** et probablement faible tant que le nombre de règles est petit,
  mais susceptible de croître avec le nombre de règles et la fréquence des appels d'outils, et
  il ajoute un round-trip store sérialisé par évaluation. À mesurer avant optimisation.
- **Risques** : sécurité (fail-closed, priorité `deny > allow`, règles composées shell → `ask`).
  Un cache doit être invalidé à chaque ajout de règle (y compris règles globales) et ne jamais
  transformer une erreur store en `Allow`.
- **Opportunités** : cache en mémoire par session/version invalidé sur `add_permission_rule` ;
  requête préparée + index `permission_rules(session_id, scope)` ; éventuellement évaluer le
  matching sur des règles pré-parsées dans le cache. Ajouter d'abord un scénario ciblé
  (règles + N évaluations) pour rendre l'impact mesurable.

## 3. Risques de sécurité identifiés par l'audit (hors performance)

Ces deux points sont des **risques de sécurité distincts** des optimisations de performance. Ils
ne sont **pas corrigés** dans cette mission (aucune optimisation ni modification fonctionnelle
de production) et ne doivent pas être mélangés aux gains de performance.

### N1 — Erreur d'outil non redigée

- **Constat** `[CODE]` : dans `run_tool` (`crates/nexum-core/src/lib.rs` ~l.1496–1500), le chemin
  `Err(e)` renvoie `format!("erreur d'outil : {e}")` **sans** passer par `nexum_store::redact`,
  contrairement au chemin `Ok(result)` (~l.1466) où la sortie est redigée avant troncature.
  L'événement `ToolCallFinished` et le message renvoyé au modèle utilisent cette sortie. La
  persistance via `finish_tool_call`/`append_message` redacte à la frontière, mais ne protège pas
  les copies déjà émises vers le client/modèle.
- **Impact** : un message d'erreur contenant un secret (chemin, argument, URL, commande) peut
  être renvoyé au modèle ou émis sur le flux d'événements sans redaction.
- **Recommandation** : traiter dans une mission sécurité dédiée (redacter le message d'erreur à
  la source + test de non-régression sur erreurs d'outils contenant des secrets).
- **Risques si ignoré** : fuite de secret vers le provider modèle ou la trace.

### N2 — Environnement PTY hérité

- **Constat** `[CODE]` : dans `crates/nexum-tools/src/shell_tool.rs`, `CommandBuilder::new(shell_binary())`
  (~l.92 pour `run`, ~l.280 pour `run_in_pty`) n'utilise ni `env_clear` ni liste blanche
  d'environnement. Le shell enfant hérite donc de l'environnement complet du processus `nexum`
  (potentiellement `NEXUM_OPENAI_API_KEY`, `OPENAI_API_KEY`, jetons divers).
- **Impact** : toute commande shell (y compris via un prompt/outil compromis) peut lire ces
  variables et les exfiltrer dans sa sortie ; le secret peut aussi apparaître dans des messages
  d'erreur (cf. N1).
- **Recommandation** : mission sécurité dédiée (allowlist minimale d'environnement ou
  `env_clear` + variables nécessaire au shell/OS, avec tests Windows/Linux).
- **Risques si ignoré** : exposition de secrets d'API au processus enfant/à la sortie d'outil.
- **Périmètre** : ne pas corriger dans la mission Performance V1 sauf aggravation démontrée par
  les changements de cette mission (aucun changement de `shell_tool` n'a été fait ici).

## 4. Synthèse

- Les hotspots **mesurés** les plus nets sont : les round-trips store
  (`store_ops`/`next_seq`/`session_init`), la croissance linéaire de l'historique
  (`history_1k` vs `history_10k`), le coût de `context_block`/`repo_map`, le coût d'une passe de
  redaction, et la dégradation en concurrence (`concurrency_4` vs `concurrency_1`).
- La redaction multiple (3 passages), la part exacte des composants dans `history_10k`, et le
  coût de `PermissionGate` restent des **hypothèses appuyées par le code**, à confirmer par des
  mesures ciblées avant de promettre des gains.
- Les risques sécurité N1/N2 sont tracés séparément et ne font pas partie de cette roadmap
  d'optimisation.
