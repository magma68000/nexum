# [P0-G] Appliquer la redaction des secrets à toutes les frontières de persistance

- **Type :** Sécurité / confidentialité
- **Priorité :** P0
- **Statut :** Ouvert
- **Composants :** `nexum-store`, `nexum-core`, providers, evals

## Problème

La redaction est appliquée à un seul endroit du chemin de production : la sortie d'outil `Ok`. Plusieurs autres données persistées ou exposées restent brutes :

- `tool_calls.args` ;
- messages utilisateur et assistant ;
- résumés de compaction ;
- erreurs d'outils ;
- `raw_input` affiché dans les interfaces.

De plus, `OpenAiProvider` dérive `Debug` et contient `api_key`, ce qui rend possible une fuite si sa représentation Debug est journalisée ou affichée.

La regex keyed-env ne reconnaît pas correctement certaines valeurs génériques entre guillemets, par exemple les valeurs JSON ou env citées.

## Reproductions et impact

L'audit a reproduit les cas suivants :

- `{"api_key": "secret123"}` n'est pas entièrement redigé ;
- `API_KEY="secret"` n'est pas redigé ;
- certains préfixes de secrets connus restent correctement redigés.

Le scénario le plus préoccupant combine les surfaces de persistance : un secret générique transmis dans les arguments d'un `fs write` peut être persisté en clair, puis relu via le SQL Tool dans une base partagée, sans isolation par session. P0-D a été corrigé dans le lot 1, ce qui ferme le bypass mutatif SQL, mais ne rend pas acceptable la persistance de secrets en clair.

L'audit n'a pas trouvé de `tracing_subscriber` initialisé dans le binaire. La promesse documentaire de logs redigés n'est donc pas actuellement soutenue par un pipeline de logs actif ; il faut clarifier ce contrat plutôt que prétendre qu'un filtre est déjà en place.

## Correction attendue

### 1. Redaction à la frontière Store

Centraliser la redaction aux points de persistance, notamment :

- `Store::append_message`
- `Store::record_tool_call`
- `Store::finish_tool_call`
- `Store::record_compaction`
- `Store::post_board`
- `Store::remember_lru`

Vérifier les signatures et responsabilités actuelles avant de modifier. L'objectif est qu'aucune donnée persistée concernée ne puisse contourner le filtre selon le chemin d'appel.

### 2. Debug du provider

Remplacer le `derive(Debug)` de `OpenAiProvider` par une implémentation manuelle qui ne révèle jamais `api_key` (valeur masquée telle que `[redacted]`).

### 3. Regex keyed-env

- Prendre en charge les valeurs génériques entre guillemets simples ou doubles.
- Ajouter des tests JSON et env.
- Incrémenter `CATALOG_VERSION` à 2 conformément à la règle NX-083 si le catalogue de patterns évolue.

### 4. Evals et traces

Inclure `tool_calls.args` dans `Trace::all_text()` afin que les évaluations puissent détecter la surface qui fuyait.

### 5. Logs

Soit mettre en place un subscriber explicitement filtré par la même politique, soit documenter clairement qu'aucun log applicatif n'est initialisé en v1. Ne pas ajouter un subscriber non filtré.

## Critères d'acceptation

- [ ] Les secrets génériques dans les messages utilisateur sont redigés avant persistance.
- [ ] Les secrets présents dans les arguments de tool calls sont redigés.
- [ ] Les sorties et erreurs d'outils sont redigées.
- [ ] Les résumés de compaction sont redigés.
- [ ] Les autres points de persistance concernés (`post_board`, `remember_lru`) sont couverts ou explicitement justifiés comme ne contenant aucune donnée sensible.
- [ ] `format!("{provider:?}")` ne contient jamais la clé API.
- [ ] Les valeurs JSON et env entre guillemets sont redigées.
- [ ] `Trace::all_text()` inclut les arguments des tool calls.
- [ ] La politique de logs est cohérente avec l'implémentation réelle.
- [ ] Les tests prouvent l'absence du secret dans les données persistées et dans les représentations Debug.

## Tests attendus

- Tests unitaires de `redact` sur JSON et env cités.
- Test de persistance d'un message utilisateur contenant un secret.
- Test de persistance d'arguments `fs write` contenant une clé.
- Test de compaction avec secret dans le résumé.
- Test `format!("{provider:?}")` sans la valeur de la clé.
- Test de `Trace::all_text()` incluant les arguments de tool calls.
- Vérifier que la redaction est idempotente si les données peuvent traverser plusieurs frontières.

## Périmètre indicatif à inspecter

- `crates/nexum-store/src/`
- `crates/nexum-core/src/lib.rs`
- Provider OpenAI (`openai.rs`)
- Module de redaction (`redact.rs`)
- Evals / `Trace::all_text()`

## Contraintes

- Préserver les données structurées et les contrats de sérialisation.
- Ne pas altérer les contenus non sensibles.
- Ne pas écrire de vrais secrets dans les fixtures : utiliser des marqueurs synthétiques.
- Ne pas introduire de logs non filtrés.
- Préserver les modifications locales et utiliser `cargo --locked`.
- Migration / version du catalogue uniquement si requise par NX-083.

## Définition of Done

Toutes les frontières de persistance identifiées appliquent une redaction cohérente, le provider ne révèle pas sa clé via Debug, les evals inspectent les args et les tests prouvent l'absence des secrets.
