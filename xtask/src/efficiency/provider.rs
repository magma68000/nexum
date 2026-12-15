//! Recording model provider decorator and scripted mock replay parser.
//!
//! Captures metadata only (counts, estimated context sizes, token usage,
//! finish reasons, timings, tool statuses and content-free repetition
//! counters). Raw prompts, responses, tool arguments, outputs and file
//! contents are never stored.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use futures::{StreamExt, stream};
use nexum_compact::estimate_tokens;
use nexum_core::{EngineEvent, ScriptStep};
use nexum_model::{
    FinishReason, MessageRole, ModelError, ModelEvent, ModelInfo, ModelProvider, ModelRequest,
    ModelStream,
};
use serde_json::Value;

use super::hash::sha256_hex;
use super::schema::NexumTraceRecord;

/// Parses a Nexum mock script JSON file into deterministic script steps.
pub fn parse_mock_script(path: &Path) -> Result<Vec<ScriptStep>, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("reading mock script {}: {e}", path.display()))?;
    let value: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("parsing mock script {}: {e}", path.display()))?;
    let Some(arr) = value.as_array() else {
        return Err("mock script: expected a JSON array of steps".to_owned());
    };
    arr.iter()
        .enumerate()
        .map(|(n, step)| {
            let text = match step.get("text") {
                None => None,
                Some(t) => Some(
                    t.as_str()
                        .ok_or_else(|| format!("mock step {n}: 'text' must be a string"))?
                        .to_owned(),
                ),
            };
            let calls = match step.get("calls") {
                None => None,
                Some(c) => Some(
                    c.as_array()
                        .ok_or_else(|| format!("mock step {n}: 'calls' must be an array"))?
                        .iter()
                        .map(|call| {
                            let name = call
                                .get("name")
                                .and_then(Value::as_str)
                                .ok_or_else(|| format!("mock step {n}: 'name' missing"))?
                                .to_owned();
                            let args = call.get("args").cloned().unwrap_or(Value::Null);
                            Ok((name, args))
                        })
                        .collect::<Result<Vec<_>, String>>()?,
                ),
            };
            match (text, calls) {
                (Some(t), None) => Ok(ScriptStep::Text(t)),
                (None, Some(cs)) => Ok(ScriptStep::ToolCalls(cs)),
                (Some(t), Some(cs)) => Ok(ScriptStep::Mixed { text: t, calls: cs }),
                (None, None) => Err(format!("mock step {n}: 'text' and/or 'calls' required")),
            }
        })
        .collect()
}

#[derive(Debug, Clone)]
struct ModelCallRecord {
    start_ms: u64,
    end_ms: Option<u64>,
    wait_ms: Option<u64>,
    purpose: String,
    messages: u64,
    estimated_input_tokens: u64,
    injected_context_chars: u64,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    finish_reason: Option<String>,
    model_error: bool,
}

#[derive(Debug, Clone)]
struct ToolRecord {
    name: String,
    started_at: Option<Instant>,
    finished_at: Option<Instant>,
    status: Option<String>,
    op: Option<String>,
    path: Option<String>,
}

#[derive(Debug)]
struct PendingOp {
    name: String,
    op: Option<String>,
    path: Option<String>,
}

/// Mutable per-attempt tracing state shared by the provider decorator and
/// the engine event pump.
#[derive(Debug)]
pub struct TraceState {
    origin: Instant,
    turn_start: Option<Instant>,
    first_model_call_ms: Option<u64>,
    model_calls: Vec<ModelCallRecord>,
    first_text_delta_ms: Option<u64>,
    compactions: u64,
    tools: BTreeMap<String, ToolRecord>,
    last_model_error: bool,
    seen_signatures: BTreeMap<String, u64>,
    repeated_tool_calls: u64,
    global_epoch: u64,
    reads: BTreeMap<String, (u64, String)>,
    repeat_read_wasted: u64,
    repeat_read_useful: u64,
    pending_ops: BTreeMap<String, PendingOp>,
}

impl TraceState {
    /// Creates a fresh trace state.
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
            turn_start: None,
            first_model_call_ms: None,
            model_calls: Vec::new(),
            first_text_delta_ms: None,
            compactions: 0,
            tools: BTreeMap::new(),
            last_model_error: false,
            seen_signatures: BTreeMap::new(),
            repeated_tool_calls: 0,
            global_epoch: 0,
            reads: BTreeMap::new(),
            repeat_read_wasted: 0,
            repeat_read_useful: 0,
            pending_ops: BTreeMap::new(),
        }
    }

    /// Marks the start of the engine turn.
    pub fn mark_turn_start(&mut self) {
        self.turn_start = Some(Instant::now());
    }

    /// True if a turn was started.
    pub fn turn_started(&self) -> bool {
        self.turn_start.is_some()
    }

    /// True if the last/any model call returned a provider/stream error.
    pub fn last_model_error(&self) -> bool {
        self.last_model_error
    }

    /// Processes one engine event, keeping only metadata.
    pub fn record_event(&mut self, event: EngineEvent) {
        let now = Instant::now();
        match event {
            EngineEvent::TextDelta(_) => {
                if self.first_text_delta_ms.is_none() {
                    self.first_text_delta_ms = Some(self.elapsed_ms(now));
                }
            }
            EngineEvent::ToolCallStarted {
                id,
                name,
                raw_input,
                ..
            } => {
                let op = raw_input
                    .get("op")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let path = raw_input
                    .get("path")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let signature = format!(
                    "{name}:{}",
                    serde_json::to_string(&raw_input).unwrap_or_default()
                );
                let sig_hash = sha256_hex(signature.as_bytes());
                let count = self.seen_signatures.entry(sig_hash).or_insert(0);
                *count += 1;
                if *count > 1 {
                    self.repeated_tool_calls += 1;
                }
                self.pending_ops.insert(
                    id.clone(),
                    PendingOp {
                        name: name.clone(),
                        op: op.clone(),
                        path: path.clone(),
                    },
                );
                self.tools.insert(
                    id,
                    ToolRecord {
                        name,
                        started_at: Some(now),
                        finished_at: None,
                        status: None,
                        op,
                        path,
                    },
                );
            }
            EngineEvent::ToolCallFinished { id, status, output } => {
                let status_label = status.as_str().to_owned();
                let pending = self.pending_ops.remove(&id);
                if let Some(record) = self.tools.get_mut(&id) {
                    record.started_at.get_or_insert(now);
                    record.finished_at = Some(now);
                    record.status = Some(status_label.clone());
                    if status_label == "completed" {
                        if record.name == "shell"
                            || (record.name == "fs"
                                && matches!(record.op.as_deref(), Some("write") | Some("edit")))
                        {
                            self.global_epoch += 1;
                        } else if record.name == "fs"
                            && record.op.as_deref() == Some("read")
                            && let Some(path) = record.path.clone()
                        {
                            let result_hash = sha256_hex(output.as_bytes());
                            if let Some((prev_epoch, prev_hash)) = self.reads.get(&path) {
                                if *prev_epoch == self.global_epoch && *prev_hash == result_hash {
                                    self.repeat_read_wasted += 1;
                                } else {
                                    self.repeat_read_useful += 1;
                                }
                            }
                            self.reads.insert(path, (self.global_epoch, result_hash));
                        }
                    }
                } else if let Some(pending) = pending {
                    self.tools.insert(
                        id,
                        ToolRecord {
                            name: pending.name,
                            started_at: Some(now),
                            finished_at: Some(now),
                            status: Some(status_label),
                            op: pending.op,
                            path: pending.path,
                        },
                    );
                }
            }
            EngineEvent::Usage { .. } => {}
            EngineEvent::ContextWarning { .. } => {}
            EngineEvent::Compacted { .. } => {
                self.compactions += 1;
            }
        }
    }

    fn elapsed_ms(&self, now: Instant) -> u64 {
        now.saturating_duration_since(self.origin).as_millis() as u64
    }

    /// Builds the public Nexum trace record.
    pub fn nexum_record(&self, verification_enabled: bool) -> NexumTraceRecord {
        let tool_intervals: Vec<(Instant, Instant)> = self
            .tools
            .values()
            .filter_map(|t| Some((t.started_at?, t.finished_at?)))
            .collect();
        let tool_execution_ms = if self.turn_started() {
            Some(union_duration_ms(&tool_intervals))
        } else {
            None
        };
        let wait_values: Vec<u64> = self.model_calls.iter().filter_map(|c| c.wait_ms).collect();
        let model_wait_ms = if wait_values.is_empty() {
            None
        } else {
            Some(wait_values.iter().sum())
        };
        let verification_ms = if verification_enabled {
            let waits: Vec<u64> = self
                .model_calls
                .iter()
                .filter(|c| c.purpose == "verifier")
                .filter_map(|c| c.wait_ms)
                .collect();
            if waits.is_empty() {
                None
            } else {
                Some(waits.iter().sum())
            }
        } else {
            None
        };
        let max_messages = self.model_calls.iter().map(|c| c.messages).max();
        let max_estimated = self
            .model_calls
            .iter()
            .map(|c| c.estimated_input_tokens)
            .max();
        let max_injected = self
            .model_calls
            .iter()
            .map(|c| c.injected_context_chars)
            .max();
        NexumTraceRecord {
            context_preparation_ms: self.first_model_call_ms,
            model_wait_ms,
            tool_execution_ms,
            verification_ms,
            verification_enabled,
            context_builds: self.turn_started().then_some(1 + self.compactions),
            compactions: self.compactions,
            repeated_tool_calls: Some(self.repeated_tool_calls),
            repeated_read_wasted: Some(self.repeat_read_wasted),
            repeated_read_useful: Some(self.repeat_read_useful),
            first_text_delta_ms: self.first_text_delta_ms,
            max_messages_per_request: max_messages,
            max_estimated_input_tokens: max_estimated,
            max_injected_context_chars: max_injected,
        }
    }

    /// Number of model calls observed.
    pub fn model_call_count(&self) -> u64 {
        self.model_calls.len() as u64
    }

    /// Number of tool calls observed (unique calls).
    pub fn tool_call_count(&self) -> u64 {
        self.tools.len() as u64
    }

    /// Total usage tokens, or `None` if any model call lacks usage.
    pub fn token_totals(&self) -> (Option<u64>, Option<u64>) {
        if self.model_calls.is_empty() {
            return (Some(0), Some(0));
        }
        let mut input = 0u64;
        let mut output = 0u64;
        for call in &self.model_calls {
            let (Some(i), Some(o)) = (call.input_tokens, call.output_tokens) else {
                return (None, None);
            };
            input = input.saturating_add(i);
            output = output.saturating_add(o);
        }
        (Some(input), Some(output))
    }
}

fn union_duration_ms(intervals: &[(Instant, Instant)]) -> u64 {
    if intervals.is_empty() {
        return 0;
    }
    let mut sorted = intervals.to_vec();
    sorted.sort_by_key(|(start, _)| *start);
    let mut total = 0u64;
    let mut cur_start = sorted[0].0;
    let mut cur_end = sorted[0].1;
    for (start, end) in sorted.into_iter().skip(1) {
        if start <= cur_end {
            if end > cur_end {
                cur_end = end;
            }
        } else {
            total += cur_end.saturating_duration_since(cur_start).as_millis() as u64;
            cur_start = start;
            cur_end = end;
        }
    }
    total += cur_end.saturating_duration_since(cur_start).as_millis() as u64;
    total
}

fn finish_reason_label(reason: &FinishReason) -> String {
    match reason {
        FinishReason::Stop => "stop",
        FinishReason::ToolCalls => "tool_calls",
        FinishReason::MaxTokens => "max_tokens",
        FinishReason::ContentFilter => "content_filter",
        FinishReason::Other => "other",
    }
    .to_owned()
}

fn request_metrics(
    request: &ModelRequest<'_>,
    base_system_chars: usize,
) -> (u64, u64, u64, String, u32) {
    let mut estimated = 0u64;
    for message in request.messages {
        estimated = estimated.saturating_add(u64::from(estimate_tokens(&message.content)));
        for call in &message.tool_calls {
            let args = serde_json::to_string(&call.arguments).unwrap_or_default();
            estimated = estimated.saturating_add(u64::from(estimate_tokens(&args)));
        }
    }
    for spec in request.tools {
        estimated = estimated.saturating_add(u64::from(estimate_tokens(&spec.description)));
        let schema = serde_json::to_string(&spec.input_schema).unwrap_or_default();
        estimated = estimated.saturating_add(u64::from(estimate_tokens(&schema)));
    }
    let injected_chars = request
        .messages
        .first()
        .filter(|m| m.role == MessageRole::System)
        .map(|m| {
            m.content
                .len()
                .saturating_sub(base_system_chars.saturating_add(2)) as u64
        })
        .unwrap_or(0);
    let purpose = if request.tools.is_empty() {
        if request.max_output_tokens == 1_024 {
            "verifier"
        } else if request.max_output_tokens != 4_096 {
            "summary"
        } else {
            "auxiliary"
        }
    } else {
        "main"
    }
    .to_owned();
    (
        request.messages.len() as u64,
        estimated,
        injected_chars,
        purpose,
        request.max_output_tokens,
    )
}

/// Decorator implementing `ModelProvider` that records timing, usage and
/// request-shape metrics without touching the inner provider.
pub struct RecordingProvider {
    inner: Arc<dyn ModelProvider>,
    state: Arc<Mutex<TraceState>>,
    base_system_chars: usize,
}

impl RecordingProvider {
    /// Wraps `inner` and records into `state`.
    pub fn new(
        inner: Arc<dyn ModelProvider>,
        state: Arc<Mutex<TraceState>>,
        base_system_chars: usize,
    ) -> Self {
        Self {
            inner,
            state,
            base_system_chars,
        }
    }
}

impl ModelProvider for RecordingProvider {
    fn model_info(&self) -> ModelInfo {
        self.inner.model_info()
    }

    fn complete<'a>(
        &'a self,
        request: ModelRequest<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<ModelStream, ModelError>> + Send + 'a>> {
        let base_system_chars = self.base_system_chars;
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            let (messages, estimated, injected, purpose, _max_out) =
                request_metrics(&request, base_system_chars);
            let call_index = {
                let mut st = state.lock().unwrap();
                let start_ms = st.elapsed_ms(Instant::now());
                if let Some(turn_start) = st.turn_start {
                    let rel = Instant::now()
                        .saturating_duration_since(turn_start)
                        .as_millis() as u64;
                    if st.first_model_call_ms.is_none() {
                        st.first_model_call_ms = Some(rel);
                    }
                }
                let idx = st.model_calls.len();
                st.model_calls.push(ModelCallRecord {
                    start_ms,
                    end_ms: None,
                    wait_ms: None,
                    purpose,
                    messages,
                    estimated_input_tokens: estimated,
                    injected_context_chars: injected,
                    input_tokens: None,
                    output_tokens: None,
                    finish_reason: None,
                    model_error: false,
                });
                idx
            };
            match self.inner.complete(request).await {
                Ok(inner_stream) => {
                    let wrapped = stream::unfold(
                        (inner_stream, state, call_index),
                        |(mut inner, state, idx)| async move {
                            match inner.next().await {
                                Some(item) => {
                                    let mut st = state.lock().unwrap();
                                    let now_ms = st.elapsed_ms(Instant::now());
                                    match &item {
                                        Ok(ModelEvent::TextDelta(_)) => {
                                            if st.first_text_delta_ms.is_none() {
                                                st.first_text_delta_ms = Some(now_ms);
                                            }
                                        }
                                        Ok(ModelEvent::Final {
                                            usage,
                                            finish_reason,
                                            ..
                                        }) => {
                                            if let Some(rec) = st.model_calls.get_mut(idx)
                                                && rec.finish_reason.is_none()
                                            {
                                                rec.end_ms = Some(now_ms);
                                                rec.wait_ms =
                                                    Some(now_ms.saturating_sub(rec.start_ms));
                                                rec.input_tokens =
                                                    Some(u64::from(usage.input_tokens));
                                                rec.output_tokens =
                                                    Some(u64::from(usage.output_tokens));
                                                rec.finish_reason =
                                                    Some(finish_reason_label(finish_reason));
                                            }
                                        }
                                        Err(_) => {
                                            st.last_model_error = true;
                                            if let Some(rec) = st.model_calls.get_mut(idx) {
                                                rec.model_error = true;
                                                rec.end_ms = Some(now_ms);
                                                rec.wait_ms =
                                                    Some(now_ms.saturating_sub(rec.start_ms));
                                            }
                                        }
                                    }
                                    drop(st);
                                    Some((item, (inner, state, idx)))
                                }
                                None => None,
                            }
                        },
                    );
                    Ok(Box::pin(wrapped) as ModelStream)
                }
                Err(e) => {
                    let mut st = state.lock().unwrap();
                    st.last_model_error = true;
                    let now_ms = st.elapsed_ms(Instant::now());
                    if let Some(rec) = st.model_calls.get_mut(call_index) {
                        rec.model_error = true;
                        rec.end_ms = Some(now_ms);
                        rec.wait_ms = Some(now_ms.saturating_sub(rec.start_ms));
                    }
                    Err(e)
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn union_of_overlapping_intervals_is_wall_time() {
        let base = Instant::now();
        let intervals = vec![
            (base, base + std::time::Duration::from_millis(30)),
            (
                base + std::time::Duration::from_millis(10),
                base + std::time::Duration::from_millis(50),
            ),
        ];
        assert_eq!(union_duration_ms(&intervals), 50);
    }

    #[test]
    fn union_does_not_double_count_parallel_tools() {
        let base = Instant::now();
        let intervals = vec![
            (base, base + std::time::Duration::from_millis(40)),
            (
                base + std::time::Duration::from_millis(5),
                base + std::time::Duration::from_millis(40),
            ),
        ];
        assert_eq!(union_duration_ms(&intervals), 40);
    }
}
