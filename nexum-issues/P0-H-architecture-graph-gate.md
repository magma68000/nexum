# [P0-H] Réactiver la gate CI du graphe de dépendances d'architecture

- **Type :** Bug / architecture / CI
- **Priorité :** P0 (audit)
- **Statut :** Ouvert
- **Composant :** `xtask`

## Problème

Le filtre du graphe de dépendances teste actuellement `kind == Some("")`. Or `cargo metadata --format-version 1` émet `kind: null` pour les dépendances normales.

Le filtre élimine donc toutes les dépendances normales, et `internal_deps` reste vide. La gate ne peut pas détecter une violation du graphe d'architecture : son test passe même si la protection est inopérante.

## Preuves et nuance

Sur la sortie réelle de `cargo metadata --frozen`, l'audit a observé :

- filtre actuel : 0 arête détectée ;
- filtre corrigé : 21 arêtes détectées, dont 5 pour `nexum-core`.

Le graphe actuel a été jugé conforme à la spécification §5.2 : la correction ne devrait pas révéler de violation existante. Le défaut concerne la protection contre les régressions futures.

Le MSRV 1.92 permet l'utilisation de `Option::is_none_or`.

## Correction attendue

Corriger le filtre pour reconnaître les dépendances normales dont `kind` est `null`, tout en continuant à exclure les dépendances `dev` et `build` si c'est bien le contrat du graphe.

Forme de correction proposée par l'audit :

```rust
.filter(|d| d.get("kind").and_then(Value::as_str).is_none_or(str::is_empty))
```

Vérifier cette expression dans le contexte réel du type et de la version de Rust utilisés ; elle constitue une indication, pas une obligation de copier-coller aveugle.

## Critères d'acceptation

- [ ] Les dépendances normales internes sont détectées par la gate.
- [ ] Les dépendances `dev` et `build` restent traitées conformément à la règle d'architecture.
- [ ] Le graphe réel du workspace est correctement analysé.
- [ ] Un manifeste fictif comportant une arête interdite provoque réellement un échec.
- [ ] Un manifeste conforme passe.
- [ ] La gate CI reste active et ne peut pas repasser silencieusement au vert si le filtre cesse de détecter les arêtes.
- [ ] Aucun changement de graphe autorisé n'est introduit sans justification.

## Tests attendus

Ajouter un méta-test (« test du test ») avec un manifeste fictif ou une structure équivalente :

1. Un cas conforme doit passer.
2. Un cas avec une dépendance interne interdite doit échouer.
3. Un cas avec une dépendance `dev` ou `build` doit confirmer le comportement attendu.

## Périmètre indicatif à inspecter

- `xtask/src/graph.rs`
- Tests du graphe d'architecture
- Configuration CI qui appelle la gate

## Contraintes

- Ne pas modifier la topologie des dépendances du workspace dans cette issue.
- Ne pas ajouter de dépendance si les types déjà disponibles suffisent.
- Préserver les modifications locales et utiliser `cargo --locked`.
- Diff limité à `xtask` et aux tests associés.

## Définition of Done

La gate détecte les dépendances normales réelles et un test négatif démontre qu'une violation d'architecture fait effectivement échouer le contrôle.
