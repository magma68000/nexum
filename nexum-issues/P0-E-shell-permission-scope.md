# [P0-E] Borner correctement la portée des règles de permission Shell

- **Type :** Sécurité / autorisation
- **Priorité :** P0
- **Statut :** Ouvert
- **Composants :** `nexum-core`, moteur de permissions, ACP, TUI

## Problème

La portée d'une règle Shell est tronquée au premier mot de la commande et les correspondances utilisent `starts_with` sans frontière de mot.

Cela peut élargir une autorisation persistée et neutraliser une règle de refus plus précise.

## Reproductions de l'audit

- Une règle deny `git push` est ramenée à la cible `git` ; `git push --force` ne correspond plus au deny attendu et retombe sur Ask.
- Un `AllowAlways` accordé à `echo foo` est ramené au préfixe `echo`, ce qui peut autoriser des commandes composées telles que `echo ok && ...` ou `echo | ...`.
- Le préfixe `git` peut également correspondre à `gitk` ou `gitlab`.

## Nuances de gravité à conserver

- Aucun chemin de production identifié ne crée actuellement de règles deny : le défaut du deny est latent côté API / tests.
- La TUI ne propose pas `AllowAlways` : elle propose `AllowOnce` et Deny. Le risque de persistance élargie concerne principalement ACP.
- L'utilisateur voit la commande complète au moment du vote. Le défaut porte sur la portée réellement persistée, qui n'est pas suffisamment explicite.
- La classification complète Shell lecture / mutation de NX-033 n'est pas implémentée ; elle doit rester une issue séparée.

## Correction attendue

1. Ajouter une frontière de mot à la correspondance des préfixes.
2. Persister les préfixes avec une frontière explicite (par exemple un espace final si cette représentation est retenue et cohérente).
3. Refuser `AllowAlways` pour les commandes composées comportant notamment `&&`, `||`, `|`, `;`, `&`, backticks ou `$(` ; forcer Ask ou AllowOnce.
4. Afficher clairement la portée exacte de la règle qui sera persistée au moment du vote.
5. Refaire les tests en utilisant les targets réellement produites par le chemin de production (`scope_and_target`), et non des cibles artificiellement complètes.

Ne pas prétendre résoudre l'analyse syntaxique complète des commandes Shell dans cette issue : cela relève de NX-033.

## Critères d'acceptation

- [ ] Une règle `git` ne correspond pas à `gitk` ni `gitlab`.
- [ ] Une règle `git push` conserve la capacité de refuser `git push --force` selon la politique définie.
- [ ] `AllowAlways` sur une commande composée ne crée pas une règle générique persistante.
- [ ] Une commande composée reçoit Ask / AllowOnce selon le contrat retenu.
- [ ] L'interface de vote montre la portée exacte de la règle persistée.
- [ ] Les tests utilisent les mêmes transformations de cible que la production.
- [ ] La priorité deny / allow est couverte par des tests réalistes.

## Tests attendus

- `remember(shell, "git", true)` puis évaluer `gitk` : doit demander confirmation.
- Règle deny `git push` puis commande `git push --force` : doit être refusée.
- `AllowAlways` sur `echo x && ...` : aucune règle persistante élargie.
- Cas de frontières (`git`, `git push`, `gitlab`, `gitk`) et de commandes composées.

## Périmètre indicatif à inspecter

- `crates/nexum-core/src/lib.rs`
- `crates/nexum-store/src/permission.rs` ou module de permissions courant
- ACP permission flow
- Affichage des prompts TUI / ACP

## Contraintes

- Ne pas inclure l'implémentation complète d'un parseur Shell.
- Ne pas modifier NX-033 dans ce lot.
- Préserver les changements locaux ; utiliser `cargo --locked`.
- Diff limité à l'autorisation et à ses tests.

## Définition of Done

Les règles persistées ont une portée explicite et bornée, les commandes composées ne peuvent pas élargir silencieusement une autorisation permanente et les tests reproduisent le chemin de production.
