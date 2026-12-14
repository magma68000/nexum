# [NX-FU-02] Implémenter la classification Shell lecture / mutation (NX-033)

- **Type :** Sécurité / classification des commandes
- **Priorité proposée :** À qualifier
- **Statut :** Non implémenté selon l'audit
- **Référence :** NX-033

## Constat

L'audit a relevé que la classification Shell lecture / mutation prévue par NX-033 n'est pas implémentée. Le défaut de portée des règles de permission Shell (P0-E) est distinct et doit être corrigé sans attendre cette issue.

L'audit a également relevé que le SQL Tool était déclaré `side_effect='none'` alors qu'un bypass mutatif existait. Le bypass SQL P0-D a depuis été corrigé dans le lot 1 ; vérifier et réaligner la classification déclarée avec le contrat réel.

## Objectif

Définir une classification explicite des opérations Shell et des outils selon leurs effets, sans s'appuyer uniquement sur le premier mot de la commande.

## Travaux attendus

- [ ] Relire la définition de NX-033 et en extraire les invariants exacts.
- [ ] Définir les catégories d'effets et leurs conséquences sur les permissions / reprise.
- [ ] Déterminer comment traiter les opérateurs de composition Shell, sous-commandes, redirections et substitutions.
- [ ] Éviter qu'une commande composée soit classée uniquement selon son premier segment.
- [ ] Vérifier la classification `side_effect` des outils, dont SQL après la clôture de P0-D.
- [ ] Aligner tests, documentation et valeurs persistées.

## Critères d'acceptation

- [ ] La classification suit les règles formelles de NX-033.
- [ ] Les commandes composées ne sont pas sous-classées.
- [ ] Les outils déclarent un effet cohérent avec leurs opérations possibles.
- [ ] Les tests couvrent lecture, mutation et composition.
- [ ] La classification reste cohérente avec la reprise P0-C.

## Hors périmètre

Ne pas retarder P0-E en attendant un parseur Shell complet. P0-E traite immédiatement l'élargissement des règles persistées ; cette issue traite la classification plus générale.
