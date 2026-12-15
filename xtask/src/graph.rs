//! Vérification du graphe de dépendances internes (spec §5.2).
//!
//! Test de build : toute arête interne hors liste, ou toute dépendance
//! interne d'une feuille, fait échouer la CI. La liste d'arêtes étant
//! acyclique par construction, la contrainte d'arêtes suffit à garantir
//! l'acyclicité.

#[cfg(test)]
mod tests {
    use std::process::Command;

    /// Arêtes internes autorisées (spec §5.2). La liste reflète les deps de
    /// production réelles des Cargo.toml ; le test réel vérifie pour chaque
    /// paquet listé que le décompte détecté est exactement celui autorisé
    /// (anti-vacuité) : une arête non déclarée côté manifest fait échouer
    /// la gate, et un filtre qui cesserait de détecter aussi.
    const ALLOWED_EDGES: &[(&str, &[&str])] = &[
        ("nexum-tools", &["nexum-store"]),
        ("nexum-context", &["nexum-store"]),
        (
            "nexum-core",
            &[
                "nexum-store",
                "nexum-model",
                "nexum-tools",
                "nexum-context",
                "nexum-compact",
            ],
        ),
        ("nexum-swarm", &["nexum-store"]),
        // nexum-verify : aucune dep interne réelle ; toute nouvelle arête
        // serait donc interdite par la gate.
        ("nexum-verify", &[]),
        ("nexum-eval", &["nexum-core"]),
        // nexum-acp : dépend aussi du store depuis la mission de
        // stabilisation — `contains_secret` (C7 : gating de l'option
        // « toujours » sur cible à secret) et `StoreError::TurnAlreadyClosed`
        // (C35 : clôture best-effort après panic), plutôt que de re-threader
        // ces symboles via nexum-core.
        ("nexum-acp", &["nexum-core", "nexum-store"]),
        ("nexum-tui", &["nexum-core"]),
        (
            "nexum-cli",
            &[
                "nexum-acp",
                "nexum-core",
                "nexum-swarm",
                "nexum-verify",
                "nexum-tui",
            ],
        ),
        // nexum-store : les scénarios de bench mesurent les round-trips
        // store directement (store_ops, next_seq, préremplissage
        // d'historique) et la redaction (`nexum_store::redact`) — mission
        // Performance V1. nexum-swarm : scénario `swarm_board` (couche
        // données du board multi-agents).
        (
            "xtask",
            &[
                "nexum-core",
                "nexum-acp",
                "nexum-model",
                "nexum-verify",
                "nexum-eval",
                "nexum-store",
                "nexum-swarm",
            ],
        ),
    ];

    /// Feuilles : aucune dépendance interne.
    const LEAVES: &[&str] = &["nexum-store", "nexum-model", "nexum-compact"];

    fn is_internal(name: &str) -> bool {
        name.starts_with("nexum-") || name == "xtask"
    }

    /// Dépendances internes de production d'un paquet `cargo metadata`.
    ///
    /// Contrat : seules les deps de production comptent (spec §5.2).
    /// `kind: null` (deps normales) ou champ absent → comptée ;
    /// `kind: "dev"`/`"build"` → exclues (squelette de test, pas du couplage).
    fn internal_deps_of(pkg: &serde_json::Value) -> Vec<String> {
        let deps = pkg
            .get("dependencies")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default();
        deps.iter()
            .filter(|d| {
                d.get("kind")
                    .and_then(serde_json::Value::as_str)
                    .is_none_or(str::is_empty)
            })
            .filter_map(|d| d.get("name").and_then(serde_json::Value::as_str))
            .filter(|d| is_internal(d))
            .map(str::to_owned)
            .collect()
    }

    /// Vérifie le paquet `name` contre les feuilles et ALLOWED_EDGES.
    fn check_edges(name: &str, internal_deps: &[String]) -> Result<(), String> {
        if LEAVES.contains(&name) && !internal_deps.is_empty() {
            return Err(format!(
                "la feuille {name} a des dépendances internes : {internal_deps:?} (spec §5.2)"
            ));
        }
        let allowed = ALLOWED_EDGES
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, e)| *e)
            .unwrap_or(&[]);
        for dep in internal_deps {
            if !allowed.contains(&dep.as_str()) {
                return Err(format!(
                    "arête interne interdite : {name} -> {dep} (spec §5.2)"
                ));
            }
        }
        Ok(())
    }

    #[test]
    fn internal_dependency_graph_matches_spec() {
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("Cargo.toml");
        let out = Command::new("cargo")
            .args([
                "metadata",
                "--format-version",
                "1",
                "--no-deps",
                "--manifest-path",
            ])
            .arg(&manifest)
            .output()
            .expect("cargo metadata");
        assert!(out.status.success(), "cargo metadata a échoué");
        let meta: serde_json::Value =
            serde_json::from_slice(&out.stdout).expect("json cargo metadata valide");
        let Some(packages) = meta.get("packages").and_then(serde_json::Value::as_array) else {
            panic!("packages absent du cargo metadata");
        };

        for pkg in packages {
            let Some(name) = pkg.get("name").and_then(serde_json::Value::as_str) else {
                continue;
            };
            if !is_internal(name) {
                continue;
            }
            let internal_deps = internal_deps_of(pkg);
            // Anti-vacuité : pour chaque paquet autorisé, le décompte détecté
            // doit être exactement celui de la liste — si le filtre cesse de
            // détecter (len == 0), l'égalité échoue et la gate ne repasse pas
            // silencieusement au vert.
            if let Some((_, allowed)) = ALLOWED_EDGES.iter().find(|(n, _)| *n == name) {
                assert_eq!(
                    internal_deps.len(),
                    allowed.len(),
                    "{name} : la gate détecte {internal_deps:?} mais la liste autorise {allowed:?}"
                );
                for dep in &internal_deps {
                    assert!(
                        allowed.contains(&dep.as_str()),
                        "{name} : arête détectée hors liste autorisée : {dep} (spec §5.2)"
                    );
                }
            }
            if let Err(err) = check_edges(name, &internal_deps) {
                panic!("{err}");
            }
        }
    }

    /// Méta-test (sans cargo) : le filtre ne compte que les deps internes de
    /// production — `kind` null ou absent comptées, `"dev"`/`"build"` et
    /// externes exclues.
    #[test]
    fn meta_filter_counts_normal_deps_only() {
        let pkg = serde_json::json!({
            "name": "nexum-faux",
            "dependencies": [
                { "name": "nexum-store" },
                { "name": "serde_json" },
                { "name": "nexum-model", "kind": null },
                { "name": "nexum-compact", "kind": "dev" },
                { "name": "nexum-tools", "kind": "build" },
            ]
        });
        assert_eq!(
            internal_deps_of(&pkg),
            vec!["nexum-store".to_owned(), "nexum-model".to_owned()]
        );
    }

    /// Méta-test (sans cargo) : un paquet conforme (deps internes dans
    /// ALLOWED_EDGES) passe.
    #[test]
    fn meta_conforming_package_passes() {
        let pkg = serde_json::json!({
            "name": "nexum-acp",
            "dependencies": [
                { "name": "nexum-core" },
                { "name": "serde_json", "kind": null },
            ]
        });
        let deps = internal_deps_of(&pkg);
        assert_eq!(deps, vec!["nexum-core".to_owned()]);
        assert_eq!(check_edges("nexum-acp", &deps), Ok(()));
    }

    /// Méta-test (sans cargo) : une dep interne hors ALLOWED_EDGES échoue.
    #[test]
    fn meta_forbidden_edge_fails() {
        let pkg = serde_json::json!({
            "name": "nexum-acp",
            "dependencies": [
                { "name": "nexum-core" },
                { "name": "nexum-tui" },
            ]
        });
        let deps = internal_deps_of(&pkg);
        let err = check_edges("nexum-acp", &deps).expect_err("l'arête interdite doit échouer");
        assert!(err.contains("arête interne interdite"), "message : {err}");
        assert!(err.contains("nexum-acp -> nexum-tui"), "message : {err}");
    }

    /// Méta-test (sans cargo) : une feuille avec dep interne échoue.
    #[test]
    fn meta_leaf_with_internal_dep_fails() {
        let pkg = serde_json::json!({
            "name": "nexum-store",
            "dependencies": [{ "name": "nexum-model" }]
        });
        let deps = internal_deps_of(&pkg);
        let err = check_edges("nexum-store", &deps).expect_err("la feuille doit échouer");
        assert!(err.contains("la feuille nexum-store"), "message : {err}");
    }
}
