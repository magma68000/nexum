//! Harness de mesure : setup hors chrono, warmup + N itérations, stats, CPU/RSS.
//!
//! - **Seule l'opération cible est chronométrée** : `setup(i)` (création du
//!   store, pré-remplissage d'historique, écriture de fixtures…) s'exécute
//!   avant le `Instant::now()` et n'entre pas dans la mesure ;
//! - La médiane est la statistique primaire (robuste aux outiers) ;
//! - Le warmup (page cache, migrations store, pools) est jeté ;
//! - CPU : pourcentage moyen sur le batch via deux échantillons `sysinfo`
//!   séparés d'au moins `MINIMUM_CPU_UPDATE_INTERVAL` (sous ce seuil la
//!   métrique est `None` — jamais une valeur inventée) ;
//! - RSS : début / pic / fin du processus xtask (échantillons pris **hors**
//!   du chrono). Pour les scénarios `process`, le RSS du processus enfant
//!   n'est pas capturé (limite documentée dans PERFORMANCE_BASELINE.md).
//! - Allocations : non instrumentées (l'allocateur global exigerait `unsafe`,
//!   interdit par les lints du workspace) — limite documentée.

use std::future::Future;
use std::time::Instant;

use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

use crate::bench::stats;

#[derive(Debug)]
pub struct Measurement {
    /// Échantillons en ms, triés croissant (warmup retiré).
    pub values: Vec<f64>,
    /// Utilisation CPU moyenne du batch, en % (`None` si le batch est plus
    /// court que l'intervalle minimal de `sysinfo`).
    pub cpu_pct: Option<f64>,
    /// Working set du processus xtask au début du batch, en Mio.
    pub rss_start_mb: Option<f64>,
    /// Working set du processus xtask à la fin du batch, en Mio.
    pub rss_end_mb: Option<f64>,
    /// Pic du working set observé entre les itérations, en Mio.
    pub rss_peak_mb: Option<f64>,
}

impl Measurement {
    #[must_use]
    pub fn median_ms(&self) -> Option<f64> {
        stats::median(&self.values)
    }
}

fn refresh_cpu_mem(sys: &mut System, pid: Pid) {
    sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        true,
        ProcessRefreshKind::nothing().with_cpu().with_memory(),
    );
}

fn refresh_mem(sys: &mut System, pid: Pid) {
    sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        true,
        ProcessRefreshKind::nothing().with_memory(),
    );
}

fn mem_mb(sys: &System, pid: Pid) -> Option<f64> {
    sys.process(pid)
        .map(|p| p.memory() as f64 / (1024.0 * 1024.0))
}

/// Mesure `iters` itérations de `run` après `warmup` itérations jetées.
///
/// `setup(i)` prépare un état neuf **hors chrono** ; `run(i, état)` est
/// l'opération mesurée. Le numéro d'itération permet des chemins/ids uniques.
pub async fn measure<S, SetupFut, RunFut>(
    warmup: u32,
    iters: u32,
    mut setup: impl FnMut(usize) -> SetupFut,
    mut run: impl FnMut(usize, S) -> RunFut,
) -> Result<Measurement, String>
where
    SetupFut: Future<Output = Result<S, String>>,
    RunFut: Future<Output = Result<(), String>>,
{
    let pid = sysinfo::get_current_pid().unwrap_or(Pid::from(0));
    let mut sys = System::new();
    // Échantillon initial (base du delta CPU + RSS de départ).
    refresh_cpu_mem(&mut sys, pid);
    let cpu_window_start = Instant::now();
    let rss_start_mb = mem_mb(&sys, pid);
    let mut rss_peak_mb = rss_start_mb;
    let mut rss_end_mb = rss_start_mb;

    let mut values = Vec::with_capacity(iters as usize);
    for i in 0..warmup + iters {
        let state = setup(i as usize).await?;
        let iter_start = Instant::now();
        run(i as usize, state).await?;
        let elapsed_ms = iter_start.elapsed().as_secs_f64() * 1000.0;
        if i >= warmup {
            values.push(elapsed_ms);
        }
        // Échantillon mémoire hors chrono (n'affecte pas la latence mesurée).
        refresh_mem(&mut sys, pid);
        if let Some(mb) = mem_mb(&sys, pid) {
            rss_peak_mb = Some(rss_peak_mb.map_or(mb, |peak| peak.max(mb)));
            rss_end_mb = Some(mb);
        }
    }

    let wall = cpu_window_start.elapsed();
    let cpu_pct = if wall >= sysinfo::MINIMUM_CPU_UPDATE_INTERVAL {
        refresh_cpu_mem(&mut sys, pid);
        sys.process(pid).map(|p| f64::from(p.cpu_usage()))
    } else {
        None
    };

    values.sort_by(f64::total_cmp);
    Ok(Measurement {
        values,
        cpu_pct,
        rss_start_mb,
        rss_end_mb,
        rss_peak_mb,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[tokio::test]
    async fn setup_is_not_timed_and_warmup_is_discarded() {
        let calls = Arc::new(AtomicU32::new(0));
        let counter = Arc::clone(&calls);
        let m = measure(
            1,
            3,
            |i| async move {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                Ok::<usize, String>(i)
            },
            {
                let counter = Arc::clone(&counter);
                move |_i, _state| {
                    let counter = Arc::clone(&counter);
                    async move {
                        let _ = counter.fetch_add(1, Ordering::SeqCst);
                        tokio::task::yield_now().await;
                        Ok::<(), String>(())
                    }
                }
            },
        )
        .await
        .expect("mesure");
        assert_eq!(
            m.values.len(),
            3,
            "seules les itérations hors warmup comptent"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 4, "1 warmup + 3 itérations");
        assert!(
            m.values.iter().all(|v| *v < 20.0),
            "le setup (20 ms) ne doit pas être chronométré : {:?}",
            m.values
        );
    }
}
