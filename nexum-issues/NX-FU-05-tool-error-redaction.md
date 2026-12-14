# [NX-FU-05] Rediger le chemin d'erreur des outils avant renvoi au modèle

- **Type :** Sécurité / confidentialité (règle 6)
- **Priorité :** P0
- **Statut :** Ouvert — créé le 2026-12-14 (audit Performance & Product Evolution)
- **Composants :** `nexum-core`
- **Lot roadmap :** R-02

## Problème

La règle 6 du projet (« aucun secret dans les logs, traces, artifacts ou contenu d'outils renvoyé au modèle ») n'est pas respectée sur la branche d'erreur du dispatch d'outils.

- Le chemin `Ok` de `run_tool` est redigé à la source avant renvoi au modèle : `crates/nexum-core/src/lib.rs:1466` (`let redacted = nexum_store::redact(&result.output);`).
- Le chemin `Err` ne l'est pas : `crates/nexum-core/src/lib.rs:1500` —

  ```rust
  Err(e) => (ToolStatus::Failed, format!("erreur d'outil : {e}")),
  ```

La chaîne d'erreur part telle quelle dans `ToolExecution.output`, puis dans `messages.push(ChatMessage::tool(...))` → requête provider suivante. La persistance, elle, est couverte (`append_message` redige à la frontière) : l'écart est spécifiquement la visibilité **par le modèle**.

## Surface d'exposition

Les erreurs d'outils échoient des données de l'appel : chemins et arguments apparaissent dans les variantes de `ToolError` (`OutsideRoot { path }`, `InvalidArgs("... : {path}")` — `registry.rs:144-166`, `confinement.rs:109,163`). Un appel d'outil dont le chemin ou un argument contient une valeur secrète est visible du modèle alors que le store le masque — incohérence entre les deux consommateurs du même flux.

## Correction attendue

Appliquer `nexum_store::redact` à la chaîne d'erreur de la branche `Err` de `run_tool` avant construction du couple `(ToolStatus::Failed, ...)` :

```rust
Err(e) => {
    let msg = nexum_store::redact(&format!("erreur d'outil : {e}"));
    (ToolStatus::Failed, msg)
}
```

Même traitement à appliquer aux autres chemins d'erreur d'outil qui aboutissent à un message modèle, s'il en existe d'autres (à vérifier lors de l'implémentation : erreurs de timeout, d'annulation — la chaîne d'annulation est statique et déjà sûre).

## Critères d'acceptation

- [ ] Test de régression : une erreur d'outil dont le message contient un marqueur de secret (`sk-…` synthétique, `API_KEY=…`) aboutit à une chaîne redigée dans le message tool renvoyé au modèle.
- [ ] Le test échoue avant le correctif et passe après.
- [ ] Les gates restent verts : `cargo fmt --all -- --check`, `cargo clippy --locked --workspace -- -D warnings`, `cargo test --locked --workspace`, `cargo run --locked -p xtask -- lint-prompt`, `tck`, `eval`.
- [ ] Aucune autre modification : lot borné à `crates/nexum-core/src/lib.rs` (+ test).

## Contraintes

- Ne pas modifier le catalogue de redaction (`nexum-store/src/redact.rs`) : le problème est l'application du filtre, pas son contenu.
- Ne pas doubler la redaction sur le flux `Ok` (elle y est déjà ; une seule passe par flux, voir roadmap R-14).
- Marqueurs synthétiques uniquement dans les fixtures, jamais de vrai secret.

## Définition of Done

La règle 6 est respectée sur les deux branches du dispatch d'outil (Ok et Err) ; le résidu de P0-G identifié par l'audit de décembre 2026 est fermé avec test de régression.
