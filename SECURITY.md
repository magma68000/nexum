# Sécurité — Nexum

Notes de sécurité et **limites connues**, tracées par issue (spec §10, `NX-085`).
En cas d'écart entre ce document et la spec, la spec fait foi.

## Modèle de permissions (spec §10.1)

Toute exécution d'effet passe par le **même gate**, quelle que soit la voie :
outil `fs`, outil `shell`, terminal ACP côté client, outils MCP.

- Défaut : `ask`. Règles `allow` / `deny` / `ask` persistées
  (`permission_rules`), scopées par glob de chemin, préfixe de commande ou nom
  de tool. Une règle `deny` l'emporte sur `allow`.
- Une permission accordée est une **règle persistée** (pas un jeton à usage
  unique) ; le client peut la révoquer.
- Le root set d'écriture = `cwd` de la session + racines explicites de
  `sessions.config`. `.nexum/` (état, traces, artifacts) est **hors du root
  set** : un `fs` write direct sous `.nexum/` est `deny` (§10.2).

## Redaction des secrets (spec §10.3, règle 6)

Passage de **redaction** avant toute persistance (trace, store, artifact) et
avant tout retour d'outil au modèle. Les logs (tracing) passent par le même
filtre.

- Le catalogue de motifs est **versionné** (`nexum_store::CATALOG_VERSION`) et
  **testé par famille** : bearer, openai, github, aws-access-key, slack,
  google, keyed-env (`nexum-store/src/redact.rs`).
- Toute extension du catalogue (nouvelle famille) doit incrémente
  `CATALOG_VERSION` et ajouter un test de famille (`NX-083`).
- Un secret planté dans une sortie d'outil est absent de la trace (test
  `NX-005`).

## Limites connues

Ces limites sont **assumées et documentées** (pas des oublis) :

1. **Terminal ACP côté client** (§10.1). Le terminal fourni par le client
   échappe à la sandbox locale du harness. Un mode d'exécution exigeant un
   confinement indisponible **est refusé** — l'honnêteté du confinement prime
   sur la commodité. Conséquence : un client ACP qui expose un terminal non
   confiné peut exécuter des commandes hors sandbox ; le harness le signale par
   refus plutôt que par dégradation silencieuse.

2. **Sandbox best-effort** (§10.4, `NX-035`, niveau Should). L'isolation OS est
   **optionnelle** : Linux (Landlock), macOS (Seatbelt), Windows (restricted
   token). Si l'isolation demandée est indisponible sur la plateforme, le mode
   correspondant est **refusé**, pas dégradé silencieusement. Ce n'est **pas**
   une isolation complète multi-plateforme : le confinement de la v1 est
   best-effort et la vraie isolation OS reste reportée.

3. **TCK expérimental** (§13, `NX-018`). Le passage du kit de compatibilité
   ACP officiel à 100 % est exigé en CI, mais le TCK est **expérimental** : son
   passage ne constitue pas une preuve complète de conformité au protocole.
   La conformance réelle dépend aussi du comportement des clients ACP tiers.

4. **Budgets, non sécurité**. Les budgets (tours, tokens, durée) bornent le
   coût et la durée d'un tour ; ils ne sont pas un contrôle de sécurité.

## Signaler un problème

Voir les issues de sécurité dans le backlog (`docs/spec/backlog.md`) et ouvrir
une issue dédiée ; ne pas modifier la spec silencieusement (règle du repo).
