# [NX-FU-04] Appliquer une politique de permission aux écritures d'artifacts du harness

- **Type :** Sécurité / filesystem / contrôle des effets
- **Priorité proposée :** À qualifier
- **Statut :** À investiguer
- **Dépendance :** P0-F

## Constat

L'audit a identifié que le harness écrit des artifacts sous `.nexum/artifacts/` sans passer par un gate de permission. Une junction ou un lien sur `.nexum` pourrait rediriger ces écritures vers un emplacement extérieur au workspace.

Ces artifacts peuvent contenir des versions complètes de sorties d'outils ; leur destination et leur politique d'accès doivent être contrôlées.

## Objectif

Faire respecter aux écritures internes du harness une politique de chemin et de permission cohérente avec les outils filesystem.

## Travaux attendus

- [ ] Cartographier tous les producteurs d'artifacts et leurs chemins.
- [ ] Déterminer si ces écritures sont des effets internes privilégiés ou des opérations soumises au même confinement.
- [ ] Empêcher la redirection par symlink / junction.
- [ ] Définir une permission explicite et un comportement en mode `--allow`.
- [ ] Garantir que les artifacts ne sont pas écrits hors de l'emplacement autorisé.
- [ ] Ajouter des tests avec un répertoire temporaire et un lien redirigé.

## Critères d'acceptation

- [ ] Les chemins d'artifacts sont résolus et validés avant écriture.
- [ ] Une junction vers l'extérieur ne redirige pas silencieusement les écritures.
- [ ] Le comportement de permission est documenté.
- [ ] Les tests couvrent les chemins normaux et les tentatives de redirection.

## Notes

Coordonner cette issue avec P0-F afin de ne pas créer deux implémentations concurrentes de résolution sécurisée des chemins. Il peut être préférable de fournir un composant de confinement partagé.
