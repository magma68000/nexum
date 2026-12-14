# [P0-A] Éliminer les collisions d'identifiants SQLite entre sessions

- **Type :** Bug / intégrité des données
- **Priorité :** P0
- **Statut :** Ouvert
- **Lot recommandé :** Lot 2
- **Composants :** `nexum-store`, `nexum-core`, exécution mock

## Problème

Les identifiants des messages et des compactions sont construits à partir d'un compteur de séquence local à chaque session, alors que les colonnes `messages.id` et `compactions.id` sont des clés primaires globales.

Deux sessions utilisant le même Store peuvent donc générer le même identifiant (`m-1`, `c-1`). La deuxième insertion échoue sur une contrainte `UNIQUE`.

L'audit a reproduit l'erreur SQLite 1555 pour les messages et les compactions. Une inspection en lecture seule de la base de production a également montré une session sans `m-1`, un tour avec `ended_at NULL` et des tours en erreur. Le problème s'est donc déjà manifesté dans les données réelles.

## Scénario d'impact

- Deux sessions démarrent dans le même workspace / Store.
- Chaque session commence sa séquence à 1.
- La deuxième session tente d'insérer `m-1` ou `c-1`.
- L'insertion échoue ; le tour peut rester ouvert et la session devient inutilisable.
- Les tours orphelins peuvent ensuite maintenir `in_progress > 0` et faire échouer durablement le KPI de vérification (`nexum-verify`).

Le vecteur mock est également concerné : `call-mock-{n}` est généré par instance de processus et peut entrer en collision lors de deux exécutions `nexum run --mock` successives.

## Cause identifiée

- Schéma : clés primaires TEXT globales dans `messages` et `compactions`.
- `next_seq` est calculé par session.
- Plusieurs sites de `nexum-core` fabriquent les IDs `m-{seq}` et `c-{seq}`.
- `record_compaction` fabrique également un ID `c-{seq}` dans `nexum-store`.
- Les IDs de tool calls du mock reposent sur un compteur local au processus.

## Correction attendue

1. Préfixer les identifiants de message par l'identifiant de session, par exemple :
   - `{session_id}-m-{seq}`
2. Préfixer les identifiants de compaction de la même manière :
   - `{session_id}-c-{seq}`
3. Corriger **tous** les sites de génération, y compris le chemin `record_compaction` du Store.
4. Rendre les identifiants des tool calls mock uniques entre processus (par exemple via un seed propre à l'instance ou un identifiant d'instance robuste). Ne pas supposer que le compteur local suffit.
5. Vérifier si une migration est réellement nécessaire. L'audit considère les IDs comme opaques et n'a identifié aucun consommateur dépendant de leur forme ; ne pas ajouter de migration sans preuve.

Ne pas changer le sens de `seq`, qui reste une séquence propre à la session.

## Critères d'acceptation

- [ ] Deux sessions partageant le même Store peuvent chacune insérer plusieurs messages sans collision.
- [ ] `load_messages` retourne les bons messages pour chaque session, sans mélange.
- [ ] Deux sessions peuvent chacune enregistrer une compaction sans collision de `compactions.id`.
- [ ] Deux appels `run_turn` mock successifs sur le même Store terminent correctement et produisent chacun leur `EndTurn`.
- [ ] Deux processus / deux exécutions `nexum run --mock` successifs ne réutilisent pas les mêmes IDs de tool calls mock.
- [ ] Les tests couvrent les clés primaires `messages.id` **et** `compactions.id`.
- [ ] Aucun changement de prompt, protocole ACP ou contrat public n'est introduit sans nécessité démontrée.
- [ ] Les anciennes données restent lisibles.

## Tests attendus

### Store

- Créer deux sessions.
- Insérer N messages dans chacune.
- Vérifier l'absence de violation d'unicité.
- Charger les messages de chaque session et vérifier l'isolation.
- Enregistrer des compactions dans les deux sessions et vérifier l'absence de collision.

### Core / mock

- Exécuter deux `run_turn` successifs sur le même Store.
- Vérifier deux fins de tour et l'absence de tool-call ID dupliqué.
- Ajouter un test qui simule deux identités d'instance si le mécanisme de seed le permet.

## Périmètre indicatif à inspecter

- `crates/nexum-store/src/schema.rs`
- `crates/nexum-store/src/lib.rs`
- `crates/nexum-core/src/lib.rs`
- Les générateurs d'identifiants mock concernés.

Les lignes et emplacements exacts doivent être revérifiés dans le HEAD courant avant modification.

## Contraintes de réalisation

- Préserver les modifications préexistantes du workspace.
- Ne pas toucher à la base de production.
- Utiliser des bases temporaires pour les tests.
- Utiliser `cargo --locked`.
- Aucun changement de schéma / migration sans justification écrite.
- Diff limité aux fichiers nécessaires à cette issue.
- Fournir le `git status --short` initial et final, le HEAD, le diff stat et les commandes de tests exécutées.

## Définition of Done

Le scénario multi-session ne produit plus de collision, les données restent isolées par session, les tests de régression passent et le diff ne contient aucun changement hors périmètre.
