# Nexum — Issues issues de l'audit technique

Ce dossier transforme l'audit contradictoire du 13 décembre 2026 et le rapport de clôture du lot 1 en issues Markdown intégrables dans le dépôt.

## Statut

*Mise à jour le 14/12/2026 (audit Performance & Product Evolution) : les statuts ci-dessous reflètent le HEAD `ec48a54`, avec preuves code détaillées dans `docs/roadmap/NX_ISSUES_INVENTORY.md`. Les issues P0-A/B/C/E/F/G/H sont corrigées au HEAD avec tests de régression ; le résidu P0-G (erreurs d'outils non redigées vers le modèle) est tracé dans [NX-FU-05](NX-FU-05-tool-error-redaction.md), la fuite d'environnement PTY dans [NX-FU-06](NX-FU-06-pty-child-env.md).*

- **P0-D — SQL read-only bypass** : corrigé et validé dans le lot 1. Conservé ici comme issue clôturée / référence de traçabilité.
- **P0-A, P0-B, P0-C, P0-E, P0-F, P0-G, P0-H** : **corrigés au HEAD** (résidus : P0-G ~95 % → NX-FU-05 ; P0-F conserve le TOCTOU assumé, documenté).
- **NX-FU-01 à NX-FU-04** : traités au HEAD (01 corrigé, 02 partiel assumé, 03 tranché, 04 corrigé) — voir l'inventaire pour les preuves.

## Ordre de traitement recommandé (historique — conservé pour traçabilité)

| Ordre | Issue | Sujet | État |
|---:|---|---|---|
| 1 | [P0-A](P0-A-sqlite-multi-session-ids.md) | Identifiants SQLite globaux en collision entre sessions | Corrigé au HEAD |
| 2 | [P0-C](P0-C-crash-recovery.md) | Reprise après crash non câblée et vocabulaire incohérent | Corrigé au HEAD |
| 3 | [P0-G](P0-G-secret-redaction.md) | Secrets persistés sans redaction complète | Corrigé ~95 % au HEAD — résidu → [NX-FU-05](NX-FU-05-tool-error-redaction.md) |
| 4 | [P0-F](P0-F-filesystem-confinement.md) | Évasion filesystem par symlink/junction et accès à `.nexum/` | Corrigé au HEAD (TOCTOU assumé restant) |
| 5 | [P0-E](P0-E-shell-permission-scope.md) | Portée des règles de permission Shell trop large | Corrigé au HEAD |
| 6 | [P0-H](P0-H-architecture-graph-gate.md) | Gate de graphe d'architecture inactive | Corrigé au HEAD |
| 7 | [P0-B](P0-B-token-accounting.md) | Sur-comptage quadratique de `spent_tokens` | Corrigé au HEAD (tests verrouillant le fix) |
| — | [P0-D](P0-D-sql-readonly.md) | Bypass SQL read-only | **Fermé — lot 1** |

Les dépendances et précautions spécifiques sont décrites dans chaque issue. En particulier, **ne pas implémenter P0-C en se contentant d'appeler une récupération globale au démarrage** : il faut d'abord définir comment distinguer les tours abandonnés de ceux appartenant à un autre processus encore actif.

## Sujets complémentaires

- [NX-FU-01 — Verrouillage / propriété des sessions ACP](NX-FU-01-acp-session-ownership.md)
- [NX-FU-02 — Classification des commandes Shell (NX-033)](NX-FU-02-shell-command-classification.md)
- [NX-FU-03 — Politique de logs et redaction](NX-FU-03-logging-redaction-policy.md)
- [NX-FU-04 — Permission des artifacts du harness](NX-FU-04-artifact-write-permissions.md)
- [NX-FU-05 — Redaction du chemin d'erreur des outils](NX-FU-05-tool-error-redaction.md)
- [NX-FU-06 — Allowlist d'environnement pour les enfants PTY](NX-FU-06-pty-child-env.md)

## Règles de travail pour les correctifs

1. Lire l'état Git initial et préserver toutes les modifications préexistantes.
2. Travailler sur une issue à la fois, sauf regroupement explicitement approuvé.
3. Ne jamais utiliser `git reset`, `git checkout`, `git clean` ou toute commande destructive pour « nettoyer » le workspace.
4. Ne pas modifier de base de production ; utiliser des bases temporaires.
5. Conserver `Cargo.lock` et utiliser `--locked`, sauf justification et accord explicites.
6. Ajouter des tests de régression qui échouent avant le correctif et passent après.
7. Vérifier le diff final et prouver qu'aucun fichier hors périmètre n'a été modifié.
8. Ne pas passer à l'issue suivante sans validation explicite du résultat du lot courant.

## Source

Issues dérivées de l'audit contradictoire P0 Nexum (4 spécialistes, reproductions non destructives et inspection de la base en lecture seule), puis mises à jour pour refléter la clôture de P0-D dans le lot 1. Les observations sont celles de l'audit ; les critères d'acceptation formalisent le résultat attendu.
