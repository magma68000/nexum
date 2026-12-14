# [NX-FU-03] Clarifier et garantir la politique de redaction des logs

- **Type :** Sécurité / observabilité
- **Priorité proposée :** À qualifier
- **Statut :** À investiguer
- **Dépendance :** Coordination avec P0-G

## Constat

L'audit n'a trouvé aucun `tracing_subscriber` initialisé dans le binaire. La documentation évoquant des logs redigés ne correspond donc pas à un pipeline de logs applicatif actuellement initialisé.

Il ne faut pas ajouter un subscriber sans garantir qu'il applique une politique de redaction cohérente.

## Objectif

Faire correspondre la documentation, l'initialisation réelle des logs et les garanties de confidentialité.

## Options à arbitrer

1. Ne pas initialiser de logs applicatifs en v1 et documenter explicitement cette limite.
2. Initialiser un subscriber avec un filtre de redaction éprouvé, partagé avec la politique P0-G.

## Travaux attendus

- [ ] Inventorier les appels `tracing`, `log`, `dbg!` et formats Debug potentiellement sensibles.
- [ ] Déterminer les points d'initialisation par entry point.
- [ ] Choisir et documenter la politique de redaction.
- [ ] Vérifier que les clés API et secrets génériques ne sont jamais émis.
- [ ] Ajouter des tests sur les événements / champs sensibles.
- [ ] Mettre à jour la documentation pour ne pas promettre une protection non active.

## Critères d'acceptation

- [ ] Le comportement réel des logs est documenté.
- [ ] Aucun subscriber non filtré n'est ajouté.
- [ ] Les secrets ne sont pas exposés dans les événements de log.
- [ ] Les différents entry points appliquent la même politique.
