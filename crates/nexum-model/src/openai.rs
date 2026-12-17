//! `openai`-compatible backend: `/chat/completions` in SSE streaming
//! (backlog NX-021).
//!
//! Compatible with OpenAI and any conforming `/v1/chat/completions`
//! endpoint (llama.cpp, vLLM, LM Studio, ...). Configuration by
//! environment variables: `NEXUM_OPENAI_BASE_URL`, `NEXUM_OPENAI_API_KEY`
//! (falling back to `OPENAI_API_KEY`).
//!
//! Rule 6: the errors carry neither API key nor response body.

use super::{
    ChatMessage, FinishReason, MessageRole, ModelError, ModelEvent, ModelInfo, ModelProvider,
    ModelRequest, ModelStream, ModelToolCall, ToolSpec, Usage,
};
use futures::Stream;
use serde_json::{Value, json};
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

/// Stream of bytes of the HTTP body (local alias, `reqwest` does not
/// expose the type).
type ByteStream = Pin<Box<dyn Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Send>>;

const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";

/// OpenAI-compatible provider.
///
/// The [`std::fmt::Debug`] is hand-written (rule 6: never an API key in
/// Debug — the derive would have exposed it in clear); `client` is omitted.
pub struct OpenAiProvider {
    client: reqwest::Client,
    /// Root of the API (e.g. `https://api.openai.com/v1`).
    base_url: String,
    /// API key (memory only, never serialized or logged).
    api_key: String,
    /// Name of the served model.
    model: String,
    info: ModelInfo,
}

impl std::fmt::Debug for OpenAiProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenAiProvider")
            .field("base_url", &self.base_url)
            .field("api_key", &"[redacted]")
            .field("model", &self.model)
            .field("info", &self.info)
            .finish_non_exhaustive()
    }
}

impl OpenAiProvider {
    /// Explicitly builds the provider (VCR tests, injection).
    #[must_use]
    pub fn new(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        let model = model.into();
        Self {
            client: reqwest::Client::new(),
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            api_key: api_key.into(),
            info: ModelInfo::for_model(&model),
            model,
        }
    }

    /// Builds the provider from the environment.
    ///
    /// - `NEXUM_OPENAI_BASE_URL` (default: `https://api.openai.com/v1`)
    /// - `NEXUM_OPENAI_API_KEY`, falling back to `OPENAI_API_KEY` (required):
    ///   the Nexum-specific variable wins, to not inherit the key of another
    ///   endpoint configured for other tools.
    pub fn from_env(model: impl Into<String>) -> Result<Self, ModelError> {
        let model = model.into();
        let base_url =
            std::env::var("NEXUM_OPENAI_BASE_URL").unwrap_or_else(|_| DEFAULT_BASE_URL.to_owned());
        let api_key = std::env::var("NEXUM_OPENAI_API_KEY")
            .or_else(|_| std::env::var("OPENAI_API_KEY"))
            .map_err(|_| {
                ModelError::Connect(
                    "no API key (NEXUM_OPENAI_API_KEY or OPENAI_API_KEY) in the environment"
                        .to_owned(),
                )
            })?;
        Ok(Self::new(base_url, api_key, model))
    }

    fn to_openai_messages(messages: &[ChatMessage]) -> Vec<Value> {
        messages
            .iter()
            .map(|m| match m.role {
                MessageRole::Assistant if !m.tool_calls.is_empty() => json!({
                    "role": "assistant",
                    "content": if m.content.is_empty() { Value::Null } else { Value::String(m.content.clone()) },
                    "tool_calls": m.tool_calls.iter().map(|c| json!({
                        "id": c.id,
                        "type": "function",
                        "function": { "name": c.name, "arguments": c.arguments.to_string() },
                    })).collect::<Vec<_>>(),
                }),
                MessageRole::Tool => json!({
                    "role": "tool",
                    "tool_call_id": m.tool_call_id,
                    "content": m.content,
                }),
                role => json!({
                    "role": match role {
                        MessageRole::System => "system",
                        MessageRole::User => "user",
                        MessageRole::Assistant => "assistant",
                        MessageRole::Tool => "tool (handled above)",
                    },
                    "content": m.content,
                }),
            })
            .collect()
    }

    fn to_openai_tools(tools: &[ToolSpec]) -> Vec<Value> {
        tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.input_schema,
                    },
                })
            })
            .collect()
    }
}

/// Accumulator of the SSE chunks `delta.tool_calls` (index → id / name /
/// arguments).
#[derive(Default)]
struct ToolCallAcc {
    ids: Vec<Option<String>>,
    names: Vec<Option<String>>,
    arguments: Vec<String>,
}

impl ToolCallAcc {
    fn push_delta(&mut self, index: usize, id: Option<String>, name: Option<String>, args: &str) {
        while self.ids.len() <= index {
            self.ids.push(None);
            self.names.push(None);
            self.arguments.push(String::new());
        }
        if let Some(id) = id {
            self.ids[index] = Some(id);
        }
        if let Some(name) = name {
            self.names[index] = Some(name);
        }
        self.arguments[index].push_str(args);
    }

    fn calls(&self) -> Vec<ModelToolCall> {
        self.ids
            .iter()
            .zip(self.names.iter().zip(&self.arguments))
            .filter_map(|(id, (name, args))| {
                Some(ModelToolCall {
                    id: id.clone()?,
                    name: name.clone()?,
                    arguments: serde_json::from_str(args).unwrap_or(Value::Null),
                })
            })
            .collect()
    }
}

/// Parser of a SSE stream `chat/completions`.
struct SseParser {
    buffer: String,
    content: String,
    acc: ToolCallAcc,
    usage: Usage,
    finish_reason: FinishReason,
}

impl SseParser {
    fn new() -> Self {
        Self {
            buffer: String::new(),
            content: String::new(),
            acc: ToolCallAcc::default(),
            usage: Usage::default(),
            finish_reason: FinishReason::Stop,
        }
    }

    /// Final event (end of stream or `finish_reason`).
    ///
    /// The content is cloned, not consumed: depending on the provider, the
    /// usage chunk arrives after the `finish_reason` chunk; the engine keeps
    /// the last `Final`, which must therefore carry the full content and the
    /// definitive usage.
    fn final_event(&mut self) -> ModelEvent {
        ModelEvent::Final {
            content: self.content.clone(),
            tool_calls: self.acc.calls(),
            usage: self.usage,
            finish_reason: self.finish_reason,
        }
    }

    /// Processes a complete SSE line; returns an event if there is one.
    fn on_line(&mut self, line: &str) -> Option<Result<ModelEvent, ModelError>> {
        let payload = line.trim().strip_prefix("data:")?;
        let payload = payload.trim();
        if payload == "[DONE]" {
            return Some(Ok(self.final_event()));
        }
        let Ok(value) = serde_json::from_str::<Value>(payload) else {
            return None;
        };

        if let Some(usage) = value.get("usage") {
            self.usage.input_tokens = usage
                .get("prompt_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0) as u32;
            self.usage.output_tokens = usage
                .get("completion_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0) as u32;
        }

        // Borrow (no clone): `value` is local and lives for the whole chunk.
        // `?` on the `Option` keeps the current behavior: no delta → no event.
        let delta = value.pointer("/choices/0/delta")?;
        if let Some(text) = delta.get("content").and_then(Value::as_str)
            && !text.is_empty()
        {
            self.content.push_str(text);
            return Some(Ok(ModelEvent::TextDelta(text.to_owned())));
        }
        if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for call in calls {
                let Some(index) = call.get("index").and_then(Value::as_u64) else {
                    continue;
                };
                let id = call.get("id").and_then(Value::as_str).map(str::to_owned);
                let name = call
                    .pointer("/function/name")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let args = call
                    .pointer("/function/arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                self.acc.push_delta(index as usize, id, name, args);
            }
        }

        if let Some(reason) = value
            .pointer("/choices/0/finish_reason")
            .and_then(Value::as_str)
        {
            self.finish_reason = FinishReason::from_api(reason);
            if self.finish_reason == FinishReason::Stop {
                return Some(Ok(self.final_event()));
            }
        }
        None
    }
}

/// SSE stream wired to the turn cancellation: emits `Aborted` if the token
/// is cancelled before the end of the completion.
struct SseStream {
    bytes: ByteStream,
    parser: SseParser,
    /// `cancelled()` future of the token, pinned to be polled between two
    /// `poll_next` (the future is not `Unpin`).
    cancel: Pin<Box<dyn Future<Output = ()> + Send>>,
    /// Byte stream finished.
    eof: bool,
    /// The final EOF event has been emitted: the stream is done.
    done: bool,
}

impl Stream for SseStream {
    type Item = Result<ModelEvent, ModelError>;

    fn poll_next(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<ModelEvent, ModelError>>> {
        let this = &mut *self;
        if let Poll::Ready(()) = Pin::as_mut(&mut this.cancel).poll(cx) {
            return Poll::Ready(Some(Err(ModelError::Aborted)));
        }
        if this.done {
            return Poll::Ready(None);
        }
        // Incoming bytes (the buffer may already contain lines to process).
        if !this.eof {
            match Pin::as_mut(&mut this.bytes).poll_next(cx) {
                Poll::Pending => {}
                Poll::Ready(None) => this.eof = true,
                Poll::Ready(Some(Ok(data))) => {
                    this.parser.buffer.push_str(&String::from_utf8_lossy(&data));
                }
                Poll::Ready(Some(Err(_))) => {
                    return Poll::Ready(Some(Err(ModelError::Decode(
                        "stream interrupted by the provider".to_owned(),
                    ))));
                }
            }
        }
        // Buffered lines: one event per poll.
        if let Some(pos) = this.parser.buffer.find('\n') {
            let line: String = this.parser.buffer.drain(..=pos).collect();
            if let Some(event) = this.parser.on_line(&line) {
                return Poll::Ready(Some(event));
            }
            // Line without event (empty, comment): re-poll immediately.
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        // No more complete line in the buffer.
        if this.eof {
            this.done = true;
            return Poll::Ready(Some(Ok(this.parser.final_event())));
        }
        Poll::Pending
    }
}

impl ModelProvider for OpenAiProvider {
    fn model_info(&self) -> ModelInfo {
        self.info.clone()
    }

    fn complete<'a>(
        &'a self,
        request: ModelRequest<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<ModelStream, ModelError>> + Send + 'a>> {
        Box::pin(async move {
            let mut body = json!({
                "model": self.model,
                "messages": Self::to_openai_messages(request.messages),
                "stream": true,
                "stream_options": { "include_usage": true },
                "max_tokens": self.info.clamp_max_output(request.max_output_tokens),
            });
            if !request.tools.is_empty() {
                body["tools"] = Value::Array(Self::to_openai_tools(request.tools));
            }

            let url = format!("{}/chat/completions", self.base_url);
            // `url` is built right above: the path is always this one.
            let path = "/chat/completions".to_owned();

            if request.cancel.is_cancelled() {
                return Err(ModelError::Aborted);
            }
            let response = self
                .client
                .post(&url)
                .bearer_auth(&self.api_key)
                .json(&body)
                .send()
                .await
                .map_err(|e| {
                    if e.is_connect() {
                        ModelError::Connect("server unreachable".to_owned())
                    } else {
                        ModelError::Connect(e.to_string())
                    }
                })?;

            let status = response.status();
            if !status.is_success() {
                // Bounded excerpt of the body (rule 6): enough to diagnose a
                // 429/5xx, never a token and never the full body.
                let retry_after_secs = response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.parse::<u64>().ok());
                let raw = response.text().await.unwrap_or_default();
                let body = super::truncate_error_body(&raw);
                return Err(ModelError::Http {
                    status: status.as_u16(),
                    path,
                    body,
                    retry_after_secs,
                });
            }

            // The token is cloned: the `cancelled()` future must be
            // `'static` (the stream outlives the request).
            let cancel_token = request.cancel.clone();
            let stream: ModelStream = Box::pin(SseStream {
                bytes: Box::pin(response.bytes_stream()),
                parser: SseParser::new(),
                cancel: Box::pin(cancel_token.cancelled_owned()),
                eof: false,
                done: false,
            });
            Ok(stream)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;

    fn feed(parser: &mut SseParser, chunk: &str) -> Vec<Result<ModelEvent, ModelError>> {
        parser.buffer.push_str(chunk);
        let mut events = Vec::new();
        while let Some(pos) = parser.buffer.find('\n') {
            let line: String = parser.buffer.drain(..=pos).collect();
            if let Some(event) = parser.on_line(&line) {
                events.push(event);
            }
        }
        events
    }

    #[test]
    fn sse_parses_text_deltas_and_final() {
        let mut parser = SseParser::new();
        let mut events = Vec::new();
        events.extend(feed(
            &mut parser,
            "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n",
        ));
        events.extend(feed(
            &mut parser,
            "data: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}]}\n",
        ));
        events.extend(feed(
            &mut parser,
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2}}\n",
        ));
        assert_eq!(events.len(), 3);
        assert!(matches!(events[0], Ok(ModelEvent::TextDelta(ref t)) if t == "Hel"));
        match &events[2] {
            Ok(ModelEvent::Final {
                content,
                tool_calls,
                usage,
                finish_reason,
            }) => {
                assert_eq!(content, "Hello");
                assert!(tool_calls.is_empty());
                assert_eq!(usage.input_tokens, 3);
                assert_eq!(usage.output_tokens, 2);
                assert_eq!(*finish_reason, FinishReason::Stop);
            }
            other => panic!("expected Final, got {other:?}"),
        }
    }

    /// `finish_reason = length` is mapped to [`FinishReason::MaxTokens`]
    /// (basis of the NOOP summary, spec §7.3). Emitted at EOF, not on the
    /// line.
    #[test]
    fn sse_maps_length_to_max_tokens() {
        let mut parser = SseParser::new();
        let mut events = Vec::new();
        events.extend(feed(
            &mut parser,
            "data: {\"choices\":[{\"delta\":{\"content\":\"summary too long\"}}]}\n",
        ));
        events.extend(feed(
            &mut parser,
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}\n",
        ));
        events.extend(feed(&mut parser, "data: [DONE]\n"));
        // `length` does not trigger the Final on the line: it is emitted
        // at EOF.
        let final_event = parser.final_event();
        match final_event {
            ModelEvent::Final { finish_reason, .. } => {
                assert_eq!(finish_reason, FinishReason::MaxTokens)
            }
            other => panic!("expected Final, got {other:?}"),
        }
        // And the parser did capture the delta before the truncation.
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Ok(ModelEvent::TextDelta(t)) if t == "summary too long"))
        );
    }

    /// The other values of `finish_reason` are mapped cleanly.
    #[test]
    fn finish_reason_from_api_mapping() {
        assert_eq!(FinishReason::from_api("stop"), FinishReason::Stop);
        assert_eq!(
            FinishReason::from_api("tool_calls"),
            FinishReason::ToolCalls
        );
        assert_eq!(FinishReason::from_api("length"), FinishReason::MaxTokens);
        assert_eq!(
            FinishReason::from_api("content_filter"),
            FinishReason::ContentFilter
        );
        assert_eq!(FinishReason::from_api("unknown"), FinishReason::Other);
    }

    #[test]
    fn sse_assembles_tool_call_fragments() {
        let mut parser = SseParser::new();
        feed(
            &mut parser,
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_42\",\"function\":{\"name\":\"shell\",\"arguments\":\"\"}}]}}]}\n",
        );
        feed(
            &mut parser,
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\"}}]}}]}\n",
        );
        feed(
            &mut parser,
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"command\\\":\\\"dir\\\"}\"}}]}}]}\n",
        );
        feed(&mut parser, "data: [DONE]\n");
        let event = parser.final_event();
        match event {
            ModelEvent::Final {
                tool_calls,
                content,
                ..
            } => {
                assert!(content.is_empty());
                assert_eq!(tool_calls.len(), 1);
                assert_eq!(tool_calls[0].id, "call_42");
                assert_eq!(tool_calls[0].name, "shell");
                assert_eq!(tool_calls[0].arguments, json!({"command": "dir"}));
            }
            other => panic!("expected Final, got {other:?}"),
        }
    }

    /// The usage chunk can arrive after the `finish_reason` chunk
    /// (Mammouth, some OpenAI-compatible conversions). The engine keeps
    /// the last `Final`: it must carry the full content and the definitive
    /// usage, not a content emptied by an earlier `Final`.
    #[test]
    fn sse_late_usage_keeps_content_in_last_final() {
        let mut parser = SseParser::new();
        let mut events = Vec::new();
        events.extend(feed(
            &mut parser,
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n",
        ));
        events.extend(feed(
            &mut parser,
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n",
        ));
        events.extend(feed(
            &mut parser,
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":18,\"completion_tokens\":4}}\n",
        ));
        events.extend(feed(&mut parser, "data: [DONE]\n"));
        match events.last().expect("a final event") {
            Ok(ModelEvent::Final {
                content,
                usage,
                finish_reason,
                ..
            }) => {
                assert_eq!(content, "ok");
                assert_eq!(usage.input_tokens, 18);
                assert_eq!(usage.output_tokens, 4);
                assert_eq!(*finish_reason, FinishReason::Stop);
            }
            other => panic!("expected Final, got {other:?}"),
        }
    }

    #[test]
    fn sse_handles_lines_split_across_chunks() {
        // A SSE line cut in two chunks (without a newline in the middle)
        // must be reconstituted without loss.
        let mut parser = SseParser::new();
        let line = "data: {\"choices\":[{\"delta\":{\"content\":\"me\"}}]}";
        let mid = line.len() / 2;
        let mut events = feed(&mut parser, &line[..mid]);
        // No newline yet: no event, buffer kept.
        assert!(events.is_empty());
        assert!(!parser.buffer.is_empty());
        events.extend(feed(&mut parser, format!("{}\n", &line[mid..]).as_str()));
        assert_eq!(events.len(), 1);
        assert!(matches!(
            events[0],
            Ok(ModelEvent::TextDelta(ref t)) if t == "me"
        ));
    }

    #[tokio::test]
    async fn sse_stream_terminates_after_eof() {
        // Regression: after the EOF of the byte stream, the stream must
        // terminate (before the fix, `Final` was re-emitted infinitely).
        let payload = "data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}]}\n\ndata: [DONE]\n\n";
        let bytes = Box::pin(futures::stream::iter(vec![bytes::Bytes::from(payload)]).map(Ok))
            as ByteStream;
        let mut s = SseStream {
            bytes,
            parser: SseParser::new(),
            cancel: Box::pin(tokio_util::sync::CancellationToken::new().cancelled_owned()),
            eof: false,
            done: false,
        };
        let mut finals = 0usize;
        let mut deltas = 0usize;
        let done = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(item) = s.next().await {
                match item.expect("no error") {
                    ModelEvent::TextDelta(_) => deltas += 1,
                    ModelEvent::Final { .. } => finals += 1,
                }
            }
        })
        .await;
        assert!(done.is_ok(), "the stream must terminate after EOF");
        assert_eq!(deltas, 1);
        assert!((1..=2).contains(&finals), "Final emitted {finals} times");
    }

    #[test]
    fn messages_map_to_openai_format() {
        let messages = vec![
            ChatMessage::text(MessageRole::System, "you are Nexum"),
            ChatMessage::text(MessageRole::User, "hello"),
            ChatMessage::assistant_with_calls(
                String::new(),
                vec![ModelToolCall {
                    id: "c1".to_owned(),
                    name: "shell".to_owned(),
                    arguments: json!({"command": "dir"}),
                }],
            ),
            ChatMessage::tool("c1", "ok"),
        ];
        let wire = OpenAiProvider::to_openai_messages(&messages);
        assert_eq!(wire[0]["role"], "system");
        assert_eq!(wire[2]["role"], "assistant");
        assert_eq!(wire[2]["tool_calls"][0]["id"], "c1");
        assert_eq!(wire[3]["role"], "tool");
        assert_eq!(wire[3]["tool_call_id"], "c1");
    }

    /// Rule 6: the Debug of the provider never exposes the API key
    /// (synthetic marker absent, `[redacted]` present).
    #[test]
    fn debug_never_exposes_api_key() {
        let provider = OpenAiProvider::new(
            "https://api.example.com/v1",
            "sk-testSYNTHETICkey1234567890",
            "gpt-test",
        );
        let dbg = format!("{provider:?}");
        assert!(
            !dbg.contains("sk-testSYNTHETICkey1234567890"),
            "key exposed in Debug: {dbg}"
        );
        assert!(dbg.contains("[redacted]"), "Debug : {dbg}");
        assert!(dbg.contains("base_url"), "Debug : {dbg}");
        assert!(dbg.contains("model"), "Debug : {dbg}");
    }
}
