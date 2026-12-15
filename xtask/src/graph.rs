//! Verification of the internal dependency graph (spec §5.2).
//!
//! Build test: any internal edge not on the list, or any internal
//! dependency of a leaf, fails the CI. The edge list being acyclic by
//! construction, the edge constraint alone guarantees acyclicity.

#[cfg(test)]
mod tests {
    use std::process::Command;

    /// Allowed internal edges (spec §5.2). The list mirrors the real
    /// production deps of the Cargo.toml files; the real test verifies for
    /// each listed package that the detected count is exactly the allowed
    /// one (anti-vacuity): an edge not declared in the manifest fails the
    /// gate, and a filter that would stop detecting would too.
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
        // nexum-verify: no real internal dep; any new edge would thus be
        // forbidden by the gate.
        ("nexum-verify", &[]),
        ("nexum-eval", &["nexum-core"]),
        // nexum-acp: also depends on the store since the stabilization
        // mission — `contains_secret` (C7: gating of the "always" option
        // on a secret target) and `StoreError::TurnAlreadyClosed`
        // (C35: best-effort close after a panic), rather than re-threading
        // these symbols through nexum-core.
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

    /// Leaves: no internal dependency.
    const LEAVES: &[&str] = &["nexum-store", "nexum-model", "nexum-compact"];

    fn is_internal(name: &str) -> bool {
        name.starts_with("nexum-") || name == "xtask"
    }

    /// Production internal dependencies of a package from `cargo metadata`.
    ///
    /// Contract: only production deps count (spec §5.2).
    /// `kind: null` (normal deps) or field absent → counted;
    /// `kind: "dev"`/`"build"` → excluded (test scaffolding, not coupling).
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

    /// Checks the package `name` against the leaves and ALLOWED_EDGES.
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
            // Anti-vacuity: for each allowed package, the detected count
            // must be exactly the one in the list — if the filter stops
            // detecting (len == 0), the equality fails and the gate does
            // not silently go back green.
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

    /// Meta-test (no cargo): the filter only counts production internal
    /// deps — `kind` null or absent counted, `"dev"`/`"build"` and
    /// external deps excluded.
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

    /// Meta-test (no cargo): a conforming package (internal deps in
    /// ALLOWED_EDGES) passes.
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

    /// Meta-test (no cargo): an internal dep outside ALLOWED_EDGES fails.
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

    /// Meta-test (no cargo): a leaf with an internal dep fails.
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
