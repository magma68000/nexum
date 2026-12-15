//! Measurement harness: setup outside the timer, warmup + N iterations, stats, CPU/RSS.
//!
//! - **Only the target operation is timed**: `setup(i)` (store creation,
//!   history prefill, fixture writing, etc.) runs before `Instant::now()`
//!   and is not included in the measurement;
//! - The median is the primary statistic (robust to outliers);
//! - Warmup (page cache, store migrations, pools) is discarded;
//! - CPU: average percentage over the batch via two `sysinfo` samples
//!   at least `MINIMUM_CPU_UPDATE_INTERVAL` apart (below that threshold the
//!   metric is `None` — never a fabricated value);
//! - RSS: start / peak / end of the xtask process (samples taken **outside**
//!   the timer). For `process` scenarios, the child process RSS is not
//!   captured (limitation documented in PERFORMANCE_BASELINE.md).
//! - Allocations: not instrumented (the global allocator would require `unsafe`,
//!   forbidden by the workspace lints) — documented limitation.

use std::future::Future;
use std::time::Instant;

use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

use crate::bench::stats;

#[derive(Debug)]
pub struct Measurement {
    /// Samples in ms, sorted ascending (warmup removed).
    pub values: Vec<f64>,
    /// Average CPU usage of the batch, in % (`None` if the batch is shorter
    /// than `sysinfo`'s minimum interval).
    pub cpu_pct: Option<f64>,
    /// Working set of the xtask process at the start of the batch, in MiB.
    pub rss_start_mb: Option<f64>,
    /// Working set of the xtask process at the end of the batch, in MiB.
    pub rss_end_mb: Option<f64>,
    /// Peak working set observed between iterations, in MiB.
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

/// Measures `iters` iterations of `run` after `warmup` discarded iterations.
///
/// `setup(i)` prepares a fresh state **outside the timer**; `run(i, state)` is
/// the measured operation. The iteration number allows unique paths/ids.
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
    // Initial sample (basis for the CPU delta + starting RSS).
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
        // Memory sample outside the timer (does not affect measured latency).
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
        .expect("measurement");
        assert_eq!(m.values.len(), 3, "only iterations outside warmup count");
        assert_eq!(calls.load(Ordering::SeqCst), 4, "1 warmup + 3 iterations");
        assert!(
            m.values.iter().all(|v| *v < 20.0),
            "setup (20 ms) must not be timed: {:?}",
            m.values
        );
    }
}
