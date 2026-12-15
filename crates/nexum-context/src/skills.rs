//! Skills — on-demand loading (backlog NX-043).
//!
//! A skill lives in `<root>/.nexum/skills/<name>/SKILL.md` with a
//! frontmatter (name + description). The loading is **lazy**: the list is
//! built on demand, and the absence of the skills directory costs nothing
//! (no read, no error).

use std::path::{Path, PathBuf};

/// A loaded skill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    /// Name (identifier of the sub-directory).
    pub name: String,
    /// Description (frontmatter) — used for relevance matching.
    pub description: String,
    /// Body of the skill (after the frontmatter).
    pub body: String,
    /// Path of the `SKILL.md` file.
    pub path: PathBuf,
}

/// Path of the skills directory relative to the root.
pub fn skills_dir(root: &Path) -> PathBuf {
    root.join(".nexum").join("skills")
}

/// Lists the skills under `<root>/.nexum/skills` (sorted by name).
///
/// Zero cost if the directory does not exist: returns an empty list without
/// reading.
#[must_use]
pub fn list(root: &Path) -> Vec<Skill> {
    let dir = skills_dir(root);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new(); // no skills: zero cost
    };
    let mut skills = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if let Some(skill) = load_from(&path.join("SKILL.md"), &name) {
            skills.push(skill);
        }
    }
    skills.sort_by(|a, b| a.name.cmp(&b.name));
    skills
}

/// Loads a skill by name (on demand). `None` if absent.
#[must_use]
pub fn load(root: &Path, name: &str) -> Option<Skill> {
    let path = skills_dir(root).join(name).join("SKILL.md");
    load_from(&path, name)
}

fn load_from(path: &Path, name: &str) -> Option<Skill> {
    let raw = std::fs::read_to_string(path).ok()?;
    let (description, body) = split_frontmatter(&raw);
    Some(Skill {
        name: name.to_owned(),
        description,
        body,
        path: path.to_path_buf(),
    })
}

/// Separates the frontmatter (`--- ... ---`) from the body. Returns
/// `(description, body)`; without frontmatter, the description is empty.
fn split_frontmatter(raw: &str) -> (String, String) {
    let trimmed = raw.trim_start();
    if let Some(rest) = trimmed.strip_prefix("---") {
        // Frontmatter between the first `---` and the next one.
        if let Some(end) = rest.find("\n---") {
            let fm = &rest[..end];
            let body = rest[end + 4..].trim_start_matches('\n').to_owned();
            let description = fm
                .lines()
                .find_map(|l| l.trim().strip_prefix("description:"))
                .map(|d| d.trim().trim_matches('"').to_owned())
                .unwrap_or_default();
            return (description, body);
        }
    }
    (String::new(), raw.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(tag: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!("nexum-skills-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        base
    }

    /// NX-043: a skill is readable (frontmatter + body).
    #[test]
    fn skill_is_loaded_with_frontmatter() {
        let root = setup("with");
        let dir = skills_dir(&root).join("rust-review");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            "---\nname: rust-review\ndescription: revues Rust\n---\nCorps de la skill.",
        )
        .unwrap();

        let skills = list(&root);
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].name, "rust-review");
        assert_eq!(skills[0].description, "revues Rust");
        assert!(skills[0].body.contains("Corps de la skill"));

        let one = load(&root, "rust-review").unwrap();
        assert_eq!(one.name, "rust-review");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// NX-043: no skill = zero cost (empty list, no error).
    #[test]
    fn no_skills_is_empty_and_free() {
        let root = setup("none");
        std::fs::create_dir_all(&root).unwrap();
        assert!(list(&root).is_empty());
        assert!(load(&root, "n'importe").is_none());
        let _ = std::fs::remove_dir_all(&root);
    }
}
