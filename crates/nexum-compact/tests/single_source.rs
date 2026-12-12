//! NX-046 (règle 7) : les constantes de seuils sont définies **uniquement**
//! dans `nexum-compact`. Le test balaie le reste du workspace et refuse
//! toute redéfinition (`const <NOM>`).

use std::path::Path;

use nexum_compact as _;

/// Les 7 constantes du §7.3 — noms canoniques.
const CONSTANT_NAMES: [&str; 7] = [
    "SUMMARY_RESERVE",
    "AUTOCOMPACT_BUF",
    "WARN_BUF",
    "HARD_BUF",
    "SAFETY_MARGIN",
    "MAX_CONSECUTIVE_FAILURES",
    "DEFAULT_PCT",
];

fn for_each_rust_file(dir: &Path, f: &mut impl FnMut(&Path)) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            for_each_rust_file(&path, f);
        } else if path.extension().is_some_and(|e| e == "rs") {
            f(&path);
        }
    }
}

#[test]
fn threshold_constants_are_defined_only_in_nexum_compact() {
    let compact = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace = compact
        .parent()
        .and_then(Path::parent)
        .expect("racine du workspace au-dessus de crates/nexum-compact");

    let mut offenders: Vec<String> = Vec::new();
    let mut scan = |path: &Path| {
        let rel = match path.strip_prefix(workspace).ok().and_then(Path::to_str) {
            Some(rel) => rel.replace('\\', "/"),
            None => return,
        };
        if rel.starts_with("crates/nexum-compact/") {
            return; // la source unique est exemptée
        }
        let Ok(text) = std::fs::read_to_string(path) else {
            return;
        };
        for name in CONSTANT_NAMES {
            // Redéfinition : « const NAME » (pas l'usage « use/::NAME »).
            if text.contains(&format!("const {name}")) {
                offenders.push(format!("{rel} : {name}"));
            }
        }
    };
    for sub in ["crates", "xtask"] {
        let root = workspace.join(sub);
        for_each_rust_file(&root, &mut scan);
    }
    assert!(
        offenders.is_empty(),
        "constantes de seuils redéfinies hors nexum-compact : {}",
        offenders.join(", ")
    );
}
