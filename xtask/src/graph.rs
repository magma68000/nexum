//! Vérification du graphe de dépendances internes (spec §5.2).
//!
//! Test de build : toute arête interne hors liste, ou toute dépendance
//! interne d'une feuille, fait échouer la CI. La liste d'arêtes étant
//! acyclique par construction, la contrainte d'arêtes suffit à garantir
//! l'acyclicité.

#[cfg(test)]
mod tests {
    use std::process::Command;

    /// Arêtes internes autorisées (spec §5.2).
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
        ("nexum-swarm", &["nexum-core", "nexum-store"]),
        ("nexum-verify", &["nexum-core"]),
        ("nexum-eval", &["nexum-core"]),
        ("nexum-acp", &["nexum-core"]),
        (
            "nexum-cli",
            &[
                "nexum-acp",
                "nexum-core",
                "nexum-swarm",
                "nexum-verify",
                "nexum-eval",
            ],
        ),
        (
            "xtask",
            &[
                "nexum-core",
                "nexum-acp",
                "nexum-model",
                "nexum-tools",
                "nexum-context",
                "nexum-compact",
                "nexum-swarm",
                "nexum-verify",
                "nexum-store",
                "nexum-eval",
                "nexum-cli",
            ],
        ),
    ];

    /// Feuilles : aucune dépendance interne.
    const LEAVES: &[&str] = &["nexum-store", "nexum-model", "nexum-compact"];

    fn is_internal(name: &str) -> bool {
        name.starts_with("nexum-") || name == "xtask"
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
            let deps = pkg
                .get("dependencies")
                .and_then(serde_json::Value::as_array)
                .cloned()
                .unwrap_or_default();
            // Seules les dépendances de production comptent (spec §5.2) :
            // les `dev`/`build` sont du squelette de test, pas du couplage.
            let internal_deps: Vec<&str> = deps
                .iter()
                .filter(|d| d.get("kind").and_then(serde_json::Value::as_str) == Some(""))
                .filter_map(|d| d.get("name").and_then(serde_json::Value::as_str))
                .filter(|d| is_internal(d))
                .collect();

            if LEAVES.contains(&name) {
                assert!(
                    internal_deps.is_empty(),
                    "la feuille {name} a des dépendances internes : {internal_deps:?} (spec §5.2)"
                );
            }

            let allowed = ALLOWED_EDGES
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, e)| *e)
                .unwrap_or(&[]);
            for dep in internal_deps {
                assert!(
                    allowed.contains(&dep),
                    "arête interne interdite : {name} -> {dep} (spec §5.2)"
                );
            }
        }
    }
}
