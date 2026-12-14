# [P0-C] Rendre la reprise après crash effective et cohérente

- **Type :** Bug / intégrité et cycle de vie
- **Priorité :** P0
- **Statut :** Ouvert — conception préalable obligatoire
- **Composants :** `nexum-swarm`, `nexum-store`, `nexum-core`, TUI, ACP, CLI, REPL

## Problème

La reprise après crash est inopérante pour deux raisons indépendantes :

1. Le vocabulaire `side_effect` émis par le Registry ne correspond pas à celui attendu par la requête de récupération.
2. `recover_on_startup()` existe, mais aucun point d'entrée de production ne l'appelle.

Le Registry émet actuellement des valeurs telles que `none`, `file` et `command`, tandis que le Store filtre notamment `shell` et `external`. La récupération ne ferme donc pas les opérations persistées sous les valeurs divergentes.

## Impact

Après un arrêt brutal (`kill -9`, crash ou interruption), les tours ouverts et les tools `in_progress` peuvent rester dans la base :

- tours orphelins et KPI de vérification durablement rouges ;
- tools zombies susceptibles d'être rejoués par ACP `session/load` ;
- critère « 0 tool pending » non respecté ;
- interaction aggravante avec P0-A.

L'audit a confirmé que `recover_on_startup()` n'est appelé que par un test.

## Cause identifiée

- `registry.rs` émet `none` / `file` / `command`.
- La requête de reprise du Store filtre un autre vocabulaire (`shell` / `external`).
- La spécification utilise le vocabulaire `none` / `fs` / `shell` / `external`.
- Les quatre entry points de production ne câblent pas la reprise.

L'affirmation initiale selon laquelle `FsTool` persisterait `SideEffect::None` est incorrecte : la valeur persistée sur ce chemin vient de `Registry::describe()` et de `FsTool::side_effect(args)`, qui renvoie `File`.

## Risque de concurrence — bloqueur de conception

**Ne pas simplement appeler une récupération globale au démarrage.**

Deux processus peuvent partager la même base. Une récupération globale lancée par un nouveau processus pourrait fermer un tour encore actif appartenant à l'autre processus.

Avant de câbler la reprise, concevoir et documenter un mécanisme permettant d'identifier les opérations abandonnées, par exemple une propriété de session/processus, un lease avec heartbeat ou un verrou adapté. Le mécanisme choisi doit résister aux arrêts brutaux et ne pas déclarer mort un processus simplement lent.

Aucune stratégie précise n'est imposée par cette issue : l'architecte doit comparer les options et justifier le choix avant implémentation.

## Correction attendue

### 1. Aligner le vocabulaire

- Fournir une représentation canonique `SideEffect::as_str()`.
- Aligner les valeurs persistées sur le vocabulaire de la spécification : `none`, `fs`, `shell` et `external` selon les variantes réellement présentes.
- Prévoir une migration v3 pour convertir les anciennes valeurs `file` vers `fs` et `command` vers `shell`.
- Vérifier tous les producteurs et consommateurs, pas uniquement le Registry et la requête SQL.

### 2. Définir la propriété des opérations

- Concevoir un mécanisme de propriété / lease / verrou qui distingue un travail actif d'un travail abandonné.
- Garantir qu'un processus ne récupère pas les tours actifs d'un autre processus.
- Définir le comportement en cas de crash, d'expiration du lease et de redémarrage.
- Rendre la récupération idempotente.

### 3. Câbler les points d'entrée

Après validation du mécanisme de propriété, intégrer la reprise dans les quatre entry points :

- `tui_main`
- `acp_main`
- `run_main`
- `repl::run`

## Critères d'acceptation

- [ ] Les valeurs produites par tous les handlers sont compatibles avec le vocabulaire canonique.
- [ ] La migration v3 convertit les anciennes valeurs sans perte de données.
- [ ] Une opération shell réellement `in_progress` avant crash est marquée comme échouée / état incertain selon la politique définie.
- [ ] Une opération idempotente suit la politique de reprise documentée.
- [ ] La reprise est idempotente : un deuxième passage ne modifie pas à nouveau les éléments déjà récupérés.
- [ ] Un processus au démarrage ne ferme jamais une opération appartenant à un autre processus encore actif.
- [ ] Les quatre points d'entrée exécutent la reprise au bon moment.
- [ ] Aucun tool non idempotent n'est réexécuté automatiquement après un état incertain.
- [ ] Les tests couvrent le crash, le redémarrage, la concurrence entre deux processus et l'idempotence.

## Tests attendus

- Intégration moteur → persistance → simulation de crash → reprise.
- Vérifier qu'un shell `in_progress` est classé « état incertain » / `failed` selon le contrat, sans réexécution.
- Vérifier le vocabulaire de chaque handler.
- Vérifier qu'un second passage de récupération est sans effet supplémentaire.
- Test multi-processus : le processus B démarre alors que le processus A détient une opération active ; B ne doit pas la récupérer.
- Smoke tests des quatre entry points.

## Périmètre indicatif à inspecter

- `crates/nexum-swarm/src/lib.rs`
- `crates/nexum-store/src/lib.rs`
- `crates/nexum-tools/src/registry.rs`
- `crates/nexum-core/src/lib.rs`
- Entrées TUI / ACP / CLI / REPL
- Migration et tests de schéma

## Contraintes

- Découper la conception et l'implémentation si nécessaire.
- Pas de récupération globale tant que la propriété des opérations n'est pas démontrée.
- Ne jamais tester sur la base de production.
- Préserver les changements locaux ; pas de commandes Git destructives.
- `cargo --locked` ; toute évolution de migration doit être testée sur bases temporaires issues de versions précédentes.
- Ne pas traiter cette issue comme un simple changement de chaînes.

## Définition of Done

La reprise est appelée dans tous les entry points, respecte le vocabulaire canonique, récupère uniquement les opérations réellement abandonnées, ne rejoue pas les effets non idempotents et passe les tests multi-processus.
