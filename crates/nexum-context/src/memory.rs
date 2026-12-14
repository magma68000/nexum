//! Semantic workspace memory (backlog NX-042, Q6 decided: N max + LRU).
//!
//! The memory is **per workspace** (the store lives in `.nexum/`). A memory
//! written (on user request) is injected at the next turn. The retention is
//! an N max with LRU replacement: beyond [`N_MAX`], the least recently used
//! memory is evicted.

use nexum_store::{MemoryRow, Store};

/// N max of memories per workspace (Q6: LRU beyond this ceiling).
pub const N_MAX: i64 = 20;

/// Facade of semantic memory on the store.
#[derive(Clone)]
pub struct Memory {
    store: Store,
    /// Ceiling of memories (default [`N_MAX`]).
    max: i64,
}

impl Memory {
    /// Builds the facade with the [`N_MAX`] ceiling.
    #[must_use]
    pub fn new(store: Store) -> Self {
        Self { store, max: N_MAX }
    }

    /// Custom ceiling (tests).
    #[cfg(test)]
    #[must_use]
    pub fn with_max(store: Store, max: i64) -> Self {
        Self { store, max }
    }

    /// Writes (or updates) a memory; the LRU retention is applied. Returns
    /// the number of evictions.
    pub async fn remember(&self, key: &str, content: &str) -> nexum_store::Result<usize> {
        self.store.remember_lru(key, content, self.max).await
    }

    /// Memories of the workspace, the most recent first (injection).
    pub async fn recall(&self) -> nexum_store::Result<Vec<MemoryRow>> {
        self.store.load_memories().await
    }

    /// Injection block for the context: `None` if no memory.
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

    /// NX-042 (Q6): N max memories with LRU replacement.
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
        // The 3 most recent (k2, k3, k4) are kept.
        let keys: Vec<&str> = rows.iter().map(|r| r.key.as_str()).collect();
        assert!(keys.contains(&"k4"));
        assert!(keys.contains(&"k3"));
        assert!(keys.contains(&"k2"));
        assert!(!keys.contains(&"k0"), "k0 (la plus ancienne) doit partir");
        assert!(!keys.contains(&"k1"));
    }

    /// A written memory is injected (non-empty block); none → `None`.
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
