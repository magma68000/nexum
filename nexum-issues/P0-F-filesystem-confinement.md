# [P0-F] Renforcer le confinement filesystem et protéger `.nexum/`

- **Type :** Sécurité / confinement filesystem
- **Priorité :** P0
- **Statut :** Ouvert
- **Composants :** `nexum-tools` filesystem, harness artifacts

## Problème

La résolution des chemins est actuellement lexicale. Les opérations système suivent ensuite les symlinks et junctions, ce qui permet à un chemin apparemment situé dans le workspace de pointer vers un fichier extérieur.

Par ailleurs, `.nexum/` est inclus dans le root autorisé alors que la spécification et `SECURITY.md` exigent qu'il soit protégé.

## Reproductions de l'audit

- Une junction Windows `workspace\\link` pointant vers le parent permet à `fs read "link/secrets.txt"` de lire un fichier extérieur au root.
- Les opérations d'écriture suivent également les liens.
- `fs write ".nexum/nexum.db"` est accepté par le contrôle de chemin ; seul le gate Ask l'arrête. En mode `--allow`, l'écriture peut être silencieuse.
- Le harness écrit des artifacts sous `.nexum/artifacts/` sans gate. Si `.nexum` est une junction, ces écritures peuvent être redirigées hors du workspace.

## Éléments déjà correctement bloqués

L'audit a confirmé que les chemins absolus, UNC et les remontées `..` au-dessus du root sont bloqués. Le problème de casse Windows concerne la casse des noms de répertoires, pas la lettre du lecteur.

## Correction attendue

1. Refuser explicitement tout chemin normalisé contenant un composant `.nexum`, conformément à la politique de sécurité.
2. Résoudre le plus long préfixe existant avec `canonicalize`, puis revérifier que le chemin résolu reste sous le root autorisé.
3. Comparer les composants de chemin sans sensibilité à la casse sous Windows, tout en conservant une comparaison adaptée aux plateformes POSIX.
4. Documenter explicitement la limite TOCTOU résiduelle : canonicaliser avant le syscall ne fournit pas un confinement atomique complet si un lien peut être remplacé entre les deux.
5. Vérifier les chemins d'écriture d'artifacts du harness. La protection de `.nexum` ne doit pas être contournée par un chemin interne privilégié.

Le confinement complet / durci doit rester identifié comme NX-035 si cette capacité existe dans la roadmap ; le correctif demandé ici est une amélioration best-effort et l'application de la règle de deny sur `.nexum`.

## Critères d'acceptation

- [ ] `fs read` et `fs write` sur `.nexum/` sont refusés.
- [ ] Les variantes `.nexum/nexum.db`, `.nexum/skills/x/SKILL.md` et chemins avec segments normalisés équivalents sont refusées.
- [ ] Une symlink ou junction vers un répertoire extérieur est détectée et renvoie `OutsideRoot`.
- [ ] Les tests Windows couvrent une junction (`mklink /J`) lorsqu'elle est disponible.
- [ ] Les tests POSIX couvrent les symlinks.
- [ ] Une différence de casse sur le nom d'un répertoire Windows ne produit pas de faux refus.
- [ ] Les chemins absolus, UNC et `..` restent refusés.
- [ ] Les artifacts ne peuvent pas être redirigés hors workspace par une junction `.nexum`.
- [ ] La limite TOCTOU est documentée et non présentée comme une garantie de sandbox complète.

## Tests attendus

- Refus d'accès à `.nexum/nexum.db`.
- Refus d'accès à `.nexum/skills/x/SKILL.md`.
- Symlink / junction dans un répertoire temporaire pointant vers l'extérieur.
- Cas de casse du nom de répertoire sous Windows.
- Test de non-régression des protections absolues / UNC / `..`.
- Test du chemin d'écriture d'artifacts.

## Périmètre indicatif à inspecter

- `crates/nexum-tools/src/fs_tool.rs`
- `crates/nexum-core/src/lib.rs` (roots)
- `crates/nexum-core/src/truncation.rs` ou module d'artifacts actuel
- Tests filesystem spécifiques aux plateformes

## Contraintes

- Ne pas affirmer que `canonicalize` supprime le TOCTOU.
- Ne pas utiliser de vrais fichiers sensibles ou chemins utilisateur.
- Utiliser des répertoires temporaires dédiés.
- Préserver les modifications locales et utiliser `cargo --locked`.
- Diff limité au confinement et aux chemins d'artifacts nécessaires.

## Définition of Done

Les chemins `.nexum` sont refusés, les liens vers l'extérieur sont détectés dans les scénarios testés, les artifacts respectent la politique et les limites TOCTOU sont clairement documentées.
