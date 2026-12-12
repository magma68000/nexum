//! Carte AGENTS.md hiérarchique (backlog NX-040).
//!
//! Un `AGENTS.md` d'un sous-répertoire s'applique aux fichiers sous ce
//! répertoire. La règle **la plus proche** (le plus près du fichier) prime :
//! la collecte remonte de l'annexe du fichier jusqu'à la racine du workspace,
//! et retourne les règles du plus proche au plus lointain.

use std::path::{Path, PathBuf};

/// Une règle AGENTS.md applicable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentsMdRule {
    /// Chemin du fichier `AGENTS.md`.
    pub path: PathBuf,
    /// Répertoire qui détermine la portée (les fichiers sous ce répertoire).
    pub dir: PathBuf,
    /// Contenu de la règle.
    pub content: String,
}

/// Nom du fichier de règle dans un répertoire.
pub const FILE_NAME: &str = "AGENTS.md";

/// Collecte les règles AGENTS.md applicables à `file`, du plus proche (le
/// répertoire du fichier) au plus lointain (la racine du workspace).
///
/// Si `file` n'est pas sous `workspace_root`, aucune règle ne s'applique.
#[must_use]
pub fn collect(file: &Path, workspace_root: &Path) -> Vec<AgentsMdRule> {
    let Ok(file) = file.canonicalize() else {
        return Vec::new();
    };
    let Ok(root) = workspace_root.canonicalize() else {
        return Vec::new();
    };
    let Some(mut dir) = file.parent() else {
        return Vec::new();
    };

    let mut rules: Vec<AgentsMdRule> = Vec::new();
    // Remonte du répertoire du fichier jusqu'à la racine (inclusive).
    loop {
        let candidate = dir.join(FILE_NAME);
        if let Ok(content) = std::fs::read_to_string(&candidate) {
            rules.push(AgentsMdRule {
                path: candidate,
                dir: dir.to_path_buf(),
                content,
            });
        }
        if dir == root {
            break;
        }
        match dir.parent() {
            Some(parent) => dir = parent,
            None => break, // sécurité : on ne remonte pas au-dessus de la racine
        }
    }
    rules
}

/// La règle la plus proche (la première de [`collect`]), s'il y en a une.
#[must_use]
pub fn nearest(file: &Path, workspace_root: &Path) -> Option<AgentsMdRule> {
    collect(file, workspace_root).into_iter().next()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let base =
            std::env::temp_dir().join(format!("nexum-agentsmd-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("repo");
        let sub = root.join("src").join("deep");
        std::fs::create_dir_all(&sub).unwrap();
        (base, root, sub)
    }

    /// NX-040 : la règle de sous-répertoire s'applique et prime (la plus
    /// proche d'abord).
    #[test]
    fn subdirectory_rule_applies_and_nearest_wins() {
        let (base, root, sub) = setup("nested");
        std::fs::write(root.join(FILE_NAME), "règle racine").unwrap();
        std::fs::write(root.join("src").join(FILE_NAME), "règle src").unwrap();
        std::fs::write(sub.join(FILE_NAME), "règle deep").unwrap();
        let file = sub.join("main.rs");
        std::fs::write(&file, "fn main() {}").unwrap();

        let rules = collect(&file, &root);
        let contents: Vec<&str> = rules.iter().map(|r| r.content.as_str()).collect();
        // Du plus proche (deep) au plus lointain (racine).
        assert_eq!(contents, vec!["règle deep", "règle src", "règle racine"]);
        assert!(nearest(&file, &root).is_some());
        assert_eq!(nearest(&file, &root).unwrap().content, "règle deep");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Un fichier hors workspace : aucune règle.
    #[test]
    fn file_outside_workspace_has_no_rule() {
        let (base, root, _sub) = setup("outside");
        std::fs::write(root.join(FILE_NAME), "règle racine").unwrap();
        let dir_out = base.join("ailleurs");
        std::fs::create_dir_all(&dir_out).unwrap();
        let outside = dir_out.join("f.rs");
        std::fs::write(&outside, "fn f() {}").unwrap();
        assert!(collect(&outside, &root).is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Pas de fichier AGENTS.md : liste vide (pas d'erreur).
    #[test]
    fn no_agents_md_is_empty() {
        let (_base, root, sub) = setup("empty");
        let file = sub.join("main.rs");
        std::fs::write(&file, "fn main() {}").unwrap();
        assert!(collect(&file, &root).is_empty());
        let _ = std::fs::remove_dir_all(_base);
    }
}
