# [P0-D] Empêcher le SQL Tool d'exécuter des requêtes mutatives

- **Type :** Sécurité / contrôle d'accès aux données
- **Priorité initiale :** P0
- **Statut :** **Fermé — Lot 1 validé**
- **Fichier principal :** `crates/nexum-store/src/lib.rs`
- **Fichier de test Tool :** `crates/nexum-tools/src/sql_tool.rs`

## Problème initial

Le filtre lexical du premier mot (`select` / `with`) autorisait une instruction mutative précédée d'une CTE de lecture, car la requête était exécutée sur une connexion en lecture-écriture.

Vecteur réel validé par l'audit :

```sql
WITH d AS (SELECT 1) DELETE FROM permission_rules;
```

Le SQL Tool pouvait ainsi modifier l'état malgré son contrat de lecture seule.

## Correction livrée

Dans `Store::query`, immédiatement après `conn.prepare(trimmed)` et avant l'exécution :

```rust
if !stmt.readonly() {
    return Err(Error::InvalidQuery(
        "seules les requêtes de lecture (SELECT / WITH) sont autorisées".to_owned(),
    ));
}
```

Le filtre lexical initial est conservé comme première garde rapide. `Statement::readonly()` est le contrôle autoritatif fondé sur l'analyse SQLite.

Aucune nouvelle variante d'erreur ni modification de l'API publique n'a été introduite.

## Tests et vérifications rapportés

- `nexum-store --lib` : 17/17.
- `nexum-tools --lib` : 19/19.
- Matrice de sécurité sur le code réel corrigé : 26/26, incluant SELECT / WITH SELECT acceptés et les formes mutatives refusées.
- `cargo clippy --locked --workspace -- -D warnings` : succès.
- `cargo fmt -p nexum-store -p nexum-tools -- --check` : succès.
- `cargo test --locked --workspace --no-fail-fast` : un seul échec rapporté, `e2e_mock_full_session`, identifié comme préexistant et lié à ConPTY Windows ; son test portable-pty frère passe.
- Aucun changement de `Cargo.lock`.
- Seuls `crates/nexum-store/src/lib.rs` et `crates/nexum-tools/src/sql_tool.rs` ont été modifiés pour le lot.
- Les 19 entrées sales préexistantes ont été préservées ; HEAD `f86e70f` inchangé.
- Base de production inspectée en lecture seule, sans modification de données selon le rapport.

## Risques résiduels / suivi

1. Une connexion SQLite dédiée `SQLITE_OPEN_READ_ONLY` n'a pas été ajoutée. Le choix a été reporté pour préserver l'invariant documenté d'une seule connexion / un seul écrivain. À envisager comme durcissement de défense en profondeur.
2. `prepare` compile la première instruction ; une queue multi-instructions peut être ignorée silencieusement. Aucune mutation n'a été observée, mais le contrat pourrait être rendu plus explicite en rejetant les instructions multiples.
3. L'échec `e2e_mock_full_session` sous ConPTY Windows est suivi séparément et n'a pas été attribué à cette correction.

## Définition of Done

**Considérée satisfaite selon le rapport final du lot 1.** Ne pas réouvrir sauf régression démontrée ou décision explicite de durcissement.
