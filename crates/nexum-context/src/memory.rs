//! Mémoire sémantique de workspace (backlog NX-042, Q6 tranchée : N max + LRU).
//!
//! La mémoire est **par workspace** (le store vit dans `.nexum/`). Une mémoire
//! écrite (sur demande utilisateur) est injectée au tour suivant. La rétention
//! est un N max avec remplacement LRU : au-delà de [`N_MAX`], la mémoire la
//! moins récemment utilisée est évincée.

use nexum_store::{MemoryRow, Store};

/// N max de mémoires par workspace (Q6 : LRU au-delà de ce plafond).
pub const N_MAX: i64 = 20;

/// Facade de mémoire sémantique sur le store.
#[derive(Clone)]
pub struct Memory {
    store: Store,
    /// Plafond de mémoires (défaut [`N_MAX`]).
    max: i64,
}

impl Memory {
    /// Construit la facade avec le plafond [`N_MAX`].
    #[must_use]
    pub fn new(store: Store) -> Self {
        Self { store, max: N_MAX }
    }

    /// Plafond personnalisé (tests).
    #[must_use]
    pub fn with_max(store: Store, max: i64) -> Self {
        Self { store, max }
    }

    /// Écrit (ou met à jour) une mémoire ; la rétention LRU est appliquée.
    /// Renvoie le nombre d'évictions.
    pub async fn remember(&self, key: &str, content: &str) -> nexum_store::Result<usize> {
        self.store.remember_lru(key, content, self.max).await
    }

    /// Mémoires du workspace, les plus récentes d'abord (injection).
    pub async fn recall(&self) -> nexum_store::Result<Vec<MemoryRow>> {
        self.store.load_memories().await
    }

    /// Bloc d'injection pour le contexte : `None` si aucune mémoire.
    #[must_use]
    pub async fn injection_block(&self) -> Option<String> {
        let Ok(rows) = self.recall().await else {
            return None;
        };
        if rows.is_empty() {
            return None;
        }
        let mut out = String::from("Mémoires du workspace :\n");
        for r in &rows {
            out.push_str(&format!("- {} : {}\n", r.key, r.content));
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    async fn temp_store() -> Store {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("nexum-memory-{}-{n}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        Store::open(&path).await.unwrap()
    }

    /// NX-042 (Q6) : N max mémoires avec remplacement LRU.
    #[tokio::test]
    async fn lru_evicts_beyond_n_max() {
        let store = temp_store().await;
        let mem = Memory::with_max(store.clone(), 3);
        for i in 0..5 {
            mem.remember(&format!("k{i}"), &format!("v{i}"))
                .await
                .unwrap();
        }
        let rows = mem.recall().await.unwrap();
        assert_eq!(rows.len(), 3, "plafond de 3 respecté");
        // Les 3 plus récentes (k2, k3, k4) sont conservées.
        let keys: Vec<&str> = rows.iter().map(|r| r.key.as_str()).collect();
        assert!(keys.contains(&"k4"));
        assert!(keys.contains(&"k3"));
        assert!(keys.contains(&"k2"));
        assert!(!keys.contains(&"k0"), "k0 (la plus ancienne) doit partir");
        assert!(!keys.contains(&"k1"));
    }

    /// Une mémoire écrite est injectée (bloc non vide) ; aucune → `None`.
    #[tokio::test]
    async fn injection_block_reflects_memories() {
        let store = temp_store().await;
        let mem = Memory::new(store);
        assert!(mem.injection_block().await.is_none());
        mem.remember("préférence", "toujours en français")
            .await
            .unwrap();
        let block = mem.injection_block().await.unwrap();
        assert!(block.contains("préférence"));
        assert!(block.contains("toujours en français"));
    }
}
