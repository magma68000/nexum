//! Local tracing-overhead measurement: runs identical deterministic mock
//! turns with and without an active tracing subscriber, in separate child
//! processes so the global subscriber state cannot contaminate the other arm.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use nexum_core::{
    Budgets, DEFAULT_PCT, EngineEvent, FsTool, MockProvider, ModelProvider, PermissionAsk,
    PermissionDecision, PermissionGate, Registry, SYSTEM_PROMPT, ShellTool, SqlTool, Store,
    ToolCall, TurnConfig, TurnEngine,
};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::span;
use tracing::subscriber::Subscriber;
use tracing::{Event, Metadata};

use super::corpus;
use super::provider::parse_mock_script;
use super::report::{median_f64, now_utc};
use super::schema::TracingOverheadReport;
use super::temp::TempDir;

#[derive(Debug, Serialize, Deserialize)]
pub struct TraceProbeOutput {
    pub samples_ms: Vec<f64>,
    pub events: u64,
}

struct CountingSubscriber {
    events: Arc<AtomicU64>,
}

impl Subscriber for CountingSubscriber {
    fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(1)
    }

    fn record(&self, _span: &span::Id, _values: &span::Record<'_>) {}

    fn record_follows_from(&self, _span: &span::Id, _follows: &span::Id) {}

    fn event(&self, _event: &Event<'_>) {
        self.events.fetch_add(1, Ordering::Relaxed);
    }

    fn enter(&self, _span: &span::Id) {}

    fn exit(&self, _span: &span::Id) {}
}

struct AllowAsk;

impl PermissionAsk for AllowAsk {
    fn ask<'s>(
        &'s self,
        _call: &'s ToolCall,
        _scope: &'s str,
        _target: &'s str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = PermissionDecision> + Send + 's>> {
        Box::pin(async { PermissionDecision::AllowOnce })
    }
}

fn copy_base_files(src: &Path, dest: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dest).map_err(|e| format!("creating {}: {e}", dest.display()))?;
    for entry in std::fs::read_dir(src).map_err(|e| format!("reading {}: {e}", src.display()))? {
        let entry = entry.map_err(|e| format!("reading {}: {e}", src.display()))?;
        let path = entry.path();
        let target = dest.join(entry.file_name());
        let meta = std::fs::symlink_metadata(&path)
            .map_err(|e| format!("metadata {}: {e}", path.display()))?;
        if meta.is_dir() {
            copy_base_files(&path, &target)?;
        } else if meta.is_file() {
            let bytes =
                std::fs::read(&path).map_err(|e| format!("reading {}: {e}", path.display()))?;
            let normalized = String::from_utf8_lossy(&bytes).replace("\r\n", "\n");
            std::fs::write(&target, normalized)
                .map_err(|e| format!("writing {}: {e}", target.display()))?;
        }
    }
    Ok(())
}

async fn run_turn_once(
    base_dir: &Path,
    steps: &[nexum_model::mock::ScriptStep],
    prompt: &str,
) -> Result<(), String> {
    let tmp = TempDir::new("nexum-perf-trace")?;
    let workspace = tmp.path().join("workspace");
    copy_base_files(base_dir, &workspace)?;
    let store_dir = tmp.path().join("store");
    std::fs::create_dir_all(&store_dir).map_err(|e| format!("store dir: {e}"))?;
    let store = Store::open(store_dir.join("nexum.db"))
        .await
        .map_err(|e| format!("store open: {e}"))?;
    store
        .create_session("s-trace", &workspace.to_string_lossy(), "mock")
        .await
        .map_err(|e| format!("session: {e}"))?;
    let registry = Arc::new(
        Registry::new()
            .register(FsTool::tool())
            .register(ShellTool::tool())
            .register(SqlTool::tool(Arc::new(store.clone()))),
    );
    let gate = Arc::new(PermissionGate::new(store.clone()));
    let provider: Arc<dyn ModelProvider> =
        Arc::new(MockProvider::with_call_id_seed(steps.to_vec(), 0xBEEF));
    let engine = TurnEngine::new(provider, registry, gate, store, Arc::new(AllowAsk));
    let cfg = TurnConfig {
        session_id: "s-trace".to_owned(),
        turn_id: "t-trace".to_owned(),
        system_prompt: SYSTEM_PROMPT.to_owned(),
        model: "mock".to_owned(),
        cwd: workspace,
        budgets: Budgets::default(),
        user_message: Some(prompt.to_owned()),
        compact_pct: DEFAULT_PCT,
        completion: None,
        lease_owner: None,
    };
    let (tx, mut rx) = mpsc::unbounded_channel::<EngineEvent>();
    let pump = tokio::spawn(async move { while rx.recv().await.is_some() {} });
    let cancel = CancellationToken::new();
    let _ = engine.run_turn(&cfg, &cancel, tx).await;
    let _ = tokio::time::timeout(Duration::from_millis(200), pump).await;
    Ok(())
}

/// Child-process probe: runs the deterministic workload and returns timings.
pub fn probe(
    enabled: bool,
    iterations: u32,
    warmup: u32,
    task_id: &str,
) -> Result<TraceProbeOutput, String> {
    let events = Arc::new(AtomicU64::new(0));
    if enabled {
        let subscriber = CountingSubscriber {
            events: Arc::clone(&events),
        };
        tracing::subscriber::set_global_default(subscriber)
            .map_err(|e| format!("setting tracing subscriber: {e}"))?;
    }
    let (corpus_root, manifest) = corpus::load_manifest()?;
    let task = manifest
        .tasks
        .iter()
        .find(|t| t.id == task_id)
        .ok_or_else(|| format!("unknown task id: {task_id}"))?;
    let base_dir = corpus::resolve(&corpus_root, &task.base_dir);
    let steps = parse_mock_script(&corpus::resolve(&corpus_root, &task.mock_script))?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("runtime: {e}"))?;
    for _ in 0..warmup {
        rt.block_on(run_turn_once(&base_dir, &steps, &task.prompt))?;
    }
    if enabled {
        events.store(0, Ordering::Relaxed);
    }
    let mut samples = Vec::new();
    for _ in 0..iterations {
        let start = Instant::now();
        rt.block_on(run_turn_once(&base_dir, &steps, &task.prompt))?;
        samples.push(start.elapsed().as_secs_f64() * 1000.0);
    }
    Ok(TraceProbeOutput {
        samples_ms: samples,
        events: events.load(Ordering::Relaxed),
    })
}

/// Parent orchestration: alternates child blocks off/on and summarizes.
pub fn run_overhead() -> Result<TracingOverheadReport, String> {
    let (_, manifest) = corpus::load_manifest()?;
    let task_id = manifest
        .tasks
        .iter()
        .find(|t| t.id == "pilot-local-bug")
        .map(|t| t.id.clone())
        .ok_or_else(|| "pilot-local-bug missing from corpus".to_owned())?;
    let exe = std::env::current_exe().map_err(|e| format!("current exe: {e}"))?;
    let blocks = 4u32;
    let iterations = 6u32;
    let warmup = 2u32;
    let mut off_samples = Vec::new();
    let mut on_samples = Vec::new();
    let mut on_events = 0u64;
    let mut on_turns = 0u64;
    for block in 0..blocks {
        let order = if block % 2 == 0 {
            [false, true]
        } else {
            [true, false]
        };
        for enabled in order {
            let mut cmd = Command::new(&exe);
            cmd.args([
                "efficiency",
                "trace-probe",
                if enabled { "on" } else { "off" },
                &iterations.to_string(),
                &warmup.to_string(),
                &task_id,
            ]);
            let out = super::process::run_with_timeout(&mut cmd, Duration::from_secs(120));
            if out.spawn_error.is_some() || out.exit_code != Some(0) {
                return Err(format!(
                    "trace-probe failed: spawn={:?} exit={:?} stderr={}",
                    out.spawn_error,
                    out.exit_code,
                    out.stderr_lossy()
                ));
            }
            let parsed: TraceProbeOutput = serde_json::from_slice(&out.stdout)
                .map_err(|e| format!("trace-probe JSON: {e}"))?;
            if enabled {
                on_samples.extend(parsed.samples_ms);
                on_events += parsed.events;
                on_turns += u64::from(iterations);
            } else {
                off_samples.extend(parsed.samples_ms);
            }
        }
    }
    let off_median = median_f64(off_samples).unwrap_or(0.0);
    let on_median = median_f64(on_samples).unwrap_or(0.0);
    let delta = on_median - off_median;
    let delta_pct = (off_median > 0.0).then(|| delta / off_median * 100.0);
    let events_per_turn = if on_turns > 0 {
        on_events as f64 / on_turns as f64
    } else {
        0.0
    };
    let report = TracingOverheadReport {
        schema_version: 1,
        generated_at: now_utc(),
        profile: if cfg!(debug_assertions) {
            "debug".to_owned()
        } else {
            "release".to_owned()
        },
        iterations,
        warmup,
        off_median_ms: off_median,
        on_median_ms: on_median,
        delta_ms: delta,
        delta_pct,
        events_per_turn,
        notes: vec![
            "Separate child processes per arm; block order alternated off/on and on/off.".to_owned(),
            "Workload: fresh-store mock replay turn (pilot-local-bug) per iteration; results are harness-only.".to_owned(),
            "Subscriber enables all event levels and counts events; no formatting or I/O sink.".to_owned(),
        ],
    };
    let path = corpus::workspace_root()?
        .join("target")
        .join("efficiency")
        .join("tracing-overhead.json");
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("creating {}: {e}", parent.display()))?;
    }
    let json = serde_json::to_string_pretty(&report)
        .map_err(|e| format!("serializing tracing report: {e}"))?;
    std::fs::write(&path, format!("{json}\n"))
        .map_err(|e| format!("writing {}: {e}", path.display()))?;
    Ok(report)
}
