# Sécurité — Nexum

Notes de sécurité et **limites connues**, tracées par issue (`NX-085`).
La spécification (`docs/spec/nexum-harness-spec.md`) a été supprimée par le
commit `ec48a54` puis **restaurée depuis `f86e70f`** (dernière version connue).
Ce document décrit le comportement réel du code ; la spécification fait
autorité en cas de divergence.

## Modèle de permissions

Toute exécution d'effet passe par le **même gate**, quelle que soit la voie :
outil `fs`, outil `shell`, outil `sql`, terminal ACP côté client, outils MCP.

- Défaut : `ask`. Règles `allow` / `deny` / `ask` persistées
  (`permission_rules`), scopées par glob de chemin, préfixe de commande ou nom
  de tool. Une règle `deny` l'emporte sur `allow`.
- Une permission accordée est une **règle persistée** (pas un jeton à usage
  unique) ; le client peut la révoquer.
- Le root set d'écriture = `cwd` de la session + racines explicites de
  `sessions.config`. `.nexum/` (état, traces, artifacts) est **hors du root
  set** : un `fs` write direct sous `.nexum/` est `deny` (§10.2).

### Sémantique des règles `shell` (P0-E, M4)

- Les règles `shell` matchent en **préfixe avec frontière de mot** sur la
  **commande complète** normalisée (trim + collapse des blancs) : une règle
  `git` n'autorise ni `gitk` ni `gitlab` ; les chemins (`fs`) restent un
  préfixe simple.
- Une commande shell **composée** — opérateur de composition ou de
  redirection (`&&`, `||`, `|`, `;`, `&`, backtick, `$(`, `>`, `<`) ou
  retour à la ligne (le PTY exécute chaque ligne) — reçoit toujours `ask` :
  les règles `allow` ne s'y appliquent pas (les règles `deny` restent
  prioritaires) et elle ne peut jamais être persistée en « toujours »
  (option ACP absente + garde moteur : downgrade `allow_once`). Les faux
  positifs (opérateur cité dans une chaîne) provoquent un prompt : coût
  accepté, fail-closed.
- Les règles `shell` persistées avant ce correctif (cible = 1ᵉʳ mot)
  restent valides pour les commandes simples mais ne s'appliquent pas aux
  commandes composées (fail-closed).

## Redaction des secrets (spec §10.3, règle 6)

Passage de **redaction** avant toute persistance (trace, store, artifact) et
avant tout retour d'outil au modèle. En v1, aucun log applicatif n'est
initialisé : aucun subscriber `tracing` n'est installé — les événements sont
émus mais **non journalisés**. La garantie de redaction porte donc sur la
persistance (store), les artefacts et ce qui est retourné au modèle. Ne pas
ajouter de subscriber sans filtre de redaction partagé avec
`nexum-store/src/redact.rs`.

- Le catalogue de motifs est **versionné** (`nexum_store::CATALOG_VERSION`) et
  **testé par famille** : bearer, openai, github, aws-access-key, slack,
  google, keyed-env (`nexum-store/src/redact.rs`).
- Toute extension du catalogue (nouvelle famille) doit incrémente
  `CATALOG_VERSION` et ajouter un test de famille (`NX-083`).
- Un secret planté dans une sortie d'outil est absent de la trace (test
  `NX-005`).

## Limites connues

Ces limites sont **assumées et documentées** (pas des oublis) :

1. **Terminal ACP côté client**. Le terminal fourni par le client échappe au
   confinement local du harness (permissions et chemins) : une commande
   exécutée dans ce terminal n'est pas isolée par le harness.

2. **Pas de sandbox OS en v1**. Les mécanismes Landlock (Linux), Seatbelt
   (macOS) et restricted token (Windows) cités dans la spécification
   d'origine **ne sont pas implémentés**. Le confinement réel de la v1 est un
   contrôle de **permissions et de chemins** : gate unique avec règles
   `allow`/`deny`/`ask` persistées, root set d'écriture (`cwd` + racines
   explicites de `sessions.config`), refus des chemins hors workspace
   (canonicalisation, y compris liens/jonctions), `deny` sous `.nexum/`,
   commandes shell composées toujours en `ask`. Ce contrôle est fail-closed
   mais **n'est pas une isolation OS** : un process shell lancé via le PTY
   s'exécute avec les privilèges du harness. Toute annonce future d'isolation
   OS devra correspondre à du code effectif.

3. **TCK expérimental**. Le passage du kit de compatibilité ACP à 100 % est
   exigé, mais le TCK est **expérimental** : son passage ne constitue pas une
   preuve complète de conformité au protocole. La conformance réelle dépend
   aussi du comportement des clients ACP tiers.

4. **Budgets, non sécurité**. Les budgets (tours, tokens, durée) bornent le
   coût et la durée d'un tour ; ils ne sont pas un contrôle de sécurité.

## Signaler un problème

Ouvrir une issue dédiée dans le dépôt ; ne pas modifier la documentation de
sécurité silencieusement.
