# [NX-FU-01] Définir la propriété des sessions et des opérations ACP

- **Type :** Fiabilité / concurrence / ACP
- **Priorité proposée :** À qualifier
- **Statut :** À investiguer
- **Dépendance :** Bloque le câblage sûr de P0-C

## Constat

L'audit a identifié plusieurs anomalies ACP complémentaires qui ne font pas partie du correctif minimal P0-C :

- `CoreStop::Verified` est converti en erreur `-32603` ;
- `session/load` ne réhydrate pas `state.sessions` ;
- des tools zombies `in_progress` peuvent être rejoués ;
- il n'existe pas de verrou par session clairement établi.

Le risque de concurrence est également central pour P0-C : deux processus peuvent utiliser la même base, et un démarrage ne doit pas récupérer les opérations encore actives d'un autre processus.

## Objectif

Définir un modèle explicite de propriété des sessions et des opérations, partagé par les entry points CLI, TUI, REPL et ACP.

## Travaux attendus

- [ ] Cartographier le cycle de vie d'une session ACP : création, load, reprise, arrêt, déconnexion.
- [ ] Définir la propriété d'une session par processus / client.
- [ ] Évaluer un verrou par session, lease avec heartbeat ou autre mécanisme.
- [ ] Définir les règles de timeout et d'expiration.
- [ ] Garantir qu'un processus ne récupère pas les opérations d'un autre processus encore actif.
- [ ] Corriger la conversion de `CoreStop::Verified` si le constat est toujours présent.
- [ ] Réhydrater `state.sessions` lors de `session/load` si requis par le contrat ACP.
- [ ] Définir le traitement des tools `in_progress` : ne pas rejouer automatiquement les effets non idempotents.
- [ ] Ajouter des tests multi-processus et de reprise.

## Critères d'acceptation

- [ ] Deux processus peuvent travailler sur des sessions distinctes sans se récupérer mutuellement.
- [ ] Une session chargée retrouve l'état attendu.
- [ ] Un arrêt normal et un crash ont des comportements distincts et documentés.
- [ ] Les tools incertains ne sont pas rejoués sans politique explicite.
- [ ] Les erreurs ACP respectent le contrat de protocole.
- [ ] La stratégie retenue est documentée et réutilisée par P0-C.

## Notes

Ne pas implémenter un mécanisme de verrouillage avant d'avoir cartographié les invariants de stockage et les usages multi-processus. Cette issue est une investigation d'architecture suivie d'un plan d'implémentation.
