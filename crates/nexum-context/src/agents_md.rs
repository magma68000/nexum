//! Hierarchical AGENTS.md map (backlog NX-040).
//!
//! An `AGENTS.md` of a sub-directory applies to the files under that
//! directory. The **nearest** rule (the closest to the file) wins: the
//! collection walks up from the file's directory to the workspace root,
//! and returns the rules from the nearest to the farthest.

use std::path::{Path, PathBuf};

/// An applicable AGENTS.md rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentsMdRule {
    /// Path of the `AGENTS.md` file.
    pub path: PathBuf,
    /// Directory that determines the scope (the files under that directory).
    pub dir: PathBuf,
    /// Content of the rule.
    pub content: String,
}

/// Name of the rule file in a directory.
pub const FILE_NAME: &str = "AGENTS.md";

/// Collects the AGENTS.md rules applicable to `file`, from the nearest
/// (the file's directory) to the farthest (the workspace root).
///
/// If `file` is not under `workspace_root`, no rule applies.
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
    // Walks up from the file's directory to the root (inclusive).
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
            None => break, // safety: do not walk up above the root
        }
    }
    rules
}

/// The nearest rule (the first of [`collect`]), if any.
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

    /// NX-040: the sub-directory rule applies and wins (the nearest first).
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
        // From the nearest (deep) to the farthest (root).
        assert_eq!(contents, vec!["règle deep", "règle src", "règle racine"]);
        assert!(nearest(&file, &root).is_some());
        assert_eq!(nearest(&file, &root).unwrap().content, "règle deep");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A file outside the workspace: no rule.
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

    /// No AGENTS.md file: empty list (no error).
    #[test]
    fn no_agents_md_is_empty() {
        let (_base, root, sub) = setup("empty");
        let file = sub.join("main.rs");
        std::fs::write(&file, "fn main() {}").unwrap();
        assert!(collect(&file, &root).is_empty());
        let _ = std::fs::remove_dir_all(_base);
    }
}
