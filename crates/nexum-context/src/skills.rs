//! Skills — chargement à la demande (backlog NX-043).
//!
//! Une skill vit dans `<root>/.nexum/skills/<name>/SKILL.md` avec un
//! frontmatter (nom + description). Le chargement est **paresseux** : la liste
//! est construite à la demande, et l'absence du dossier de skills coûte rien
//! (pas de lecture, pas d'erreur).

use std::path::{Path, PathBuf};

/// Une skill chargée.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    /// Nom (identifiant du sous-dossier).
    pub name: String,
    /// Description (frontmatter) — sert au matching de pertinence.
    pub description: String,
    /// Corps de la skill (après le frontmatter).
    pub body: String,
    /// Chemin du fichier `SKILL.md`.
    pub path: PathBuf,
}

/// Chemin du dossier de skills relatif à la racine.
pub fn skills_dir(root: &Path) -> PathBuf {
    root.join(".nexum").join("skills")
}

/// Liste les skills sous `<root>/.nexum/skills` (triées par nom).
///
/// Coût nul si le dossier n'existe pas : retourne une liste vide sans lecture.
#[must_use]
pub fn list(root: &Path) -> Vec<Skill> {
    let dir = skills_dir(root);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new(); // pas de skills : coût nul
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

/// Charge une skill par nom (à la demande). `None` si absente.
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

/// Sépare le frontmatter (`--- ... ---`) du corps. Retourne
/// `(description, corps)` ; sans frontmatter, la description est vide.
fn split_frontmatter(raw: &str) -> (String, String) {
    let trimmed = raw.trim_start();
    if let Some(rest) = trimmed.strip_prefix("---") {
        // Frontmatter entre le premier `---` et le suivant.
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

    /// NX-043 : une skill est lisible (frontmatter + corps).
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

    /// NX-043 : aucune skill = coût nul (liste vide, pas d'erreur).
    #[test]
    fn no_skills_is_empty_and_free() {
        let root = setup("none");
        std::fs::create_dir_all(&root).unwrap();
        assert!(list(&root).is_empty());
        assert!(load(&root, "n'importe").is_none());
        let _ = std::fs::remove_dir_all(&root);
    }
}
