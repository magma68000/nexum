//! `nexum-context` : carte AGENTS.md, mémoire, skills, repo map (M3, E6).
//!
//! Ces sources de contexte sont injectées **en début de tour** (FR-6). Le
//! crate ne dépend que de `nexum-store` (spec §5.2) ; les primitives sont
//! pures ou bornées, le moteur orchestre l'injection.

pub mod agents_md;
pub mod memory;
pub mod repo_map;
pub mod skills;

pub use agents_md::{AgentsMdRule, collect as collect_agents_md, nearest as nearest_agents_md};
pub use memory::{Memory, N_MAX};
use nexum_store::Store;
pub use repo_map::{RepoMap, RepoSymbol, build as build_repo_map};
pub use skills::{Skill, list as list_skills, load as load_skill};
use std::path::Path;

/// Nombre max de symboles injectés dans le contexte (repo map compacte).
const REPO_MAP_CAP: usize = 150;

/// Bloc de contexte injecté **en début de tour** (FR-6) : mémoires du
/// workspace, AGENTS.md de racine et repo map compacte.
///
/// `None` s'il n'y a rien à injecter. Ne lève pas d'erreur : une source
/// indisponible est simplement omise (le contexte est un plus, pas un
/// prérequis du tour).
#[must_use]
pub async fn context_block(store: &Store, root: &Path) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();

    // 1. Mémoires du workspace (injection au tour suivant — NX-042).
    if let Some(block) = Memory::new(store.clone()).injection_block().await {
        parts.push(block);
    }

    // 2. AGENTS.md de racine (la carte hiérarchique complète reste disponible
    //    via [`collect_agents_md`] quand un fichier est ciblé — NX-040).
    let agents = root.join(agents_md::FILE_NAME);
    if let Ok(content) = std::fs::read_to_string(&agents)
        && !content.trim().is_empty()
    {
        parts.push(format!("AGENTS.md (racine du workspace) :\n{content}"));
    }

    // 3. Repo map compacte (NX-041) : donne une vue d'ensemble sans LSP.
    let map = repo_map::build(root);
    if !map.symbols.is_empty() {
        let mut block = format!("Repo map ({} fichiers) :\n", map.file_count);
        for s in map.symbols.iter().take(REPO_MAP_CAP) {
            block.push_str(&format!("- {} {} ({})\n", s.kind, s.name, s.file));
        }
        if map.symbols.len() > REPO_MAP_CAP {
            block.push_str(&format!(
                "… ({} symboles supplémentaires)\n",
                map.symbols.len() - REPO_MAP_CAP
            ));
        }
        parts.push(block);
    }

    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// FR-6 : le bloc d'injection rassemble mémoire + AGENTS.md + repo map.
    #[tokio::test]
    async fn context_block_aggregates_sources() {
        let base = std::env::temp_dir().join(format!("nexum-ctx-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("src")).unwrap();
        std::fs::write(base.join("AGENTS.md"), "règle de racine").unwrap();
        std::fs::write(base.join("src").join("lib.rs"), "pub fn hello() {}\n").unwrap();

        let db = base.join("store.db");
        let _ = std::fs::remove_file(&db);
        let store = Store::open(&db).await.unwrap();
        Memory::new(store.clone())
            .remember("préférence", "répondre en français")
            .await
            .unwrap();

        let block = context_block(&store, &base).await.unwrap();
        assert!(block.contains("répondre en français"), "mémoire : {block}");
        assert!(block.contains("règle de racine"), "AGENTS.md : {block}");
        assert!(block.contains("hello"), "repo map : {block}");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Rien à injecter (pas de store mémoire, pas d'AGENTS.md, pas de .rs) :
    /// `None`.
    #[tokio::test]
    async fn context_block_empty_when_nothing() {
        let base = std::env::temp_dir().join(format!("nexum-ctx-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let db = base.join("store.db");
        let _ = std::fs::remove_file(&db);
        let store = Store::open(&db).await.unwrap();
        assert!(context_block(&store, &base).await.is_none());
        let _ = std::fs::remove_dir_all(&base);
    }
}
