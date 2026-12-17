//! `ModelProvider`: completion trait + backends (spec §7.2, backlog
//! NX-020→023).
//!
//! The turn engine (`nexum-core`) depends only on this trait; the backends
//! are interchangeable. The `mock` backend is scripted and deterministic
//! (tests, evals, TCK).
//!
//! Rule 6: no sensitive data (API key, response body) appears in an error
//! message.

pub mod mock;
pub mod model_info;
pub mod openai;

use futures::Stream;
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::pin::Pin;

pub use model_info::ModelInfo;

/// Role of a conversation message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRole {
    /// System message (personality, constraints).
    System,
    /// User message.
    User,
    /// Assistant message.
    Assistant,
    /// Tool result (answers to `tool_call_id`).
    Tool,
}

/// Tool call requested by the assistant.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelToolCall {
    /// Stable identifier assigned by the provider (NX-010).
    pub id: String,
    /// Name of the invoked tool.
    pub name: String,
    /// Arguments JSON of the call.
    pub arguments: serde_json::Value,
}

/// Conversation message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatMessage {
    /// Sender role.
    pub role: MessageRole,
    /// Text content (empty for an assistant message carrying only tool
    /// calls).
    pub content: String,
    /// Requested tool calls (assistant messages only).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ModelToolCall>,
    /// Identifier of the tool call this message answers (tool messages).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl ChatMessage {
    /// Builds a simple text message.
    #[must_use]
    pub fn text(role: MessageRole, content: impl Into<String>) -> Self {
        Self {
            role,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
        }
    }

    /// Builds an assistant message with tool calls.
    #[must_use]
    pub fn assistant_with_calls(content: impl Into<String>, calls: Vec<ModelToolCall>) -> Self {
        Self {
            role: MessageRole::Assistant,
            content: content.into(),
            tool_calls: calls,
            tool_call_id: None,
        }
    }

    /// Builds the result of a tool.
    #[must_use]
    pub fn tool(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: MessageRole::Tool,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: Some(tool_call_id.into()),
        }
    }
}

/// Tool specification exposed to the model (input JSON schema).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    /// Tool name (identical to the registry).
    pub name: String,
    /// Description readable by the model.
    pub description: String,
    /// JSON schema of the parameters.
    pub input_schema: serde_json::Value,
}

/// Completion request.
#[derive(Debug, Clone)]
pub struct ModelRequest<'a> {
    /// Conversation history (system first).
    pub messages: &'a [ChatMessage],
    /// Available tools (empty if none).
    pub tools: &'a [ToolSpec],
    /// Requested maximum output (bounded by
    /// [`ModelInfo::max_output_tokens`]).
    pub max_output_tokens: u32,
    /// Stop of the current turn (the stream then emits
    /// [`ModelError::Aborted`]).
    pub cancel: tokio_util::sync::CancellationToken,
}

impl<'a> ModelRequest<'a> {
    /// Builds a request without cancellation (tests).
    #[must_use]
    pub fn new(messages: &'a [ChatMessage], tools: &'a [ToolSpec], max_output_tokens: u32) -> Self {
        Self {
            messages,
            tools,
            max_output_tokens,
            cancel: tokio_util::sync::CancellationToken::new(),
        }
    }
}

/// Token count of a completion.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// Consumed input tokens.
    pub input_tokens: u32,
    /// Produced output tokens.
    pub output_tokens: u32,
}

impl Usage {
    /// Total of the two counters.
    #[must_use]
    pub fn total(&self) -> u32 {
        self.input_tokens.saturating_add(self.output_tokens)
    }
}

/// End reason of a completion (specified by the provider).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FinishReason {
    /// Normal end (text only).
    #[default]
    Stop,
    /// The model requested tool calls.
    ToolCalls,
    /// Output ceiling reached (truncation) — `max_tokens` on the API side.
    MaxTokens,
    /// Content filter.
    ContentFilter,
    /// Other (not modeled).
    Other,
}

impl FinishReason {
    /// Mapping from the `finish_reason` string of OpenAI-compatible APIs.
    #[must_use]
    pub fn from_api(s: &str) -> Self {
        match s {
            "stop" => Self::Stop,
            "tool_calls" | "function_call" => Self::ToolCalls,
            "length" => Self::MaxTokens,
            "content_filter" => Self::ContentFilter,
            _ => Self::Other,
        }
    }
}

/// Event produced by the stream of a completion.
#[derive(Debug, Clone, PartialEq)]
pub enum ModelEvent {
    /// Streamed text fragment (in production order).
    TextDelta(String),
    /// End of the response: full content + tool calls + usage.
    Final {
        /// Full text of the response (concatenation of the deltas).
        content: String,
        /// Requested tool calls (empty if the response is text only).
        tool_calls: Vec<ModelToolCall>,
        /// Token count.
        usage: Usage,
        /// End reason (in particular [`FinishReason::MaxTokens`] → the
        /// NOOP summary, spec §7.3).
        finish_reason: FinishReason,
    },
}

/// Stream of completion events.
pub type ModelStream = Pin<Box<dyn Stream<Item = Result<ModelEvent, ModelError>> + Send>>;

/// Maximum length of a captured provider response body (bounded excerpt;
/// rule 6: never a full body, never a token).
pub const MAX_ERROR_BODY_CHARS: usize = 300;

/// Truncates a provider error body to a bounded excerpt. Returns `None` when
/// the body is empty or whitespace only.
#[must_use]
pub fn truncate_error_body(body: &str) -> Option<String> {
    let body = body.trim();
    if body.is_empty() {
        return None;
    }
    let chars = body.chars().count();
    if chars <= MAX_ERROR_BODY_CHARS {
        Some(body.to_owned())
    } else {
        let bounded: String = body.chars().take(MAX_ERROR_BODY_CHARS).collect();
        Some(format!("{bounded}…"))
    }
}

/// Error of a model backend.
#[derive(Debug, thiserror::Error)]
pub enum ModelError {
    /// Provider HTTP failure. `body` is a bounded excerpt of the response
    /// body (≈300 chars, never a token); `retry_after_secs` is the parsed
    /// `Retry-After` header, if present.
    #[error("provider HTTP: status {status} on {path}")]
    Http {
        /// Returned HTTP status.
        status: u16,
        /// Resource path (never the full URL, never a token).
        path: String,
        /// Truncated response body (~300 chars), if captured.
        body: Option<String>,
        /// `Retry-After` header (seconds), if present and parseable.
        retry_after_secs: Option<u64>,
    },
    /// Failure to connect to the provider.
    #[error("provider: connection failed ({0})")]
    Connect(String),
    /// Provider response unreadable.
    #[error("provider: unreadable response ({0})")]
    Decode(String),
    /// The completion was cancelled (turn cancellation).
    #[error("completion cancelled")]
    Aborted,
    /// The mock script is exhausted.
    #[error("mock: script exhausted (no more script steps)")]
    ScriptExhausted,
}

impl ModelError {
    /// Whether the error is retryable with backoff (HTTP 429 or 5xx).
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Http { status, .. } => *status == 429 || (500..=599).contains(status),
            _ => false,
        }
    }

    /// The `Retry-After` hint in seconds (from the header), if present.
    #[must_use]
    pub fn retry_after_secs(&self) -> Option<u64> {
        match self {
            Self::Http {
                retry_after_secs, ..
            } => *retry_after_secs,
            _ => None,
        }
    }

    /// A bounded diagnostic string: status + truncated body (never a token).
    #[must_use]
    pub fn diagnostic(&self) -> String {
        match self {
            Self::Http { status, body, .. } => match body {
                Some(b) => format!("status {status}: {b}"),
                None => format!("status {status}"),
            },
            other => other.to_string(),
        }
    }
}

/// Completion provider (spec §7.2).
///
/// An implementation is stateless from the conversation point of view:
/// the whole history is carried by [`ModelRequest`].
pub trait ModelProvider: Send + Sync {
    /// Metadata of the served model (window, maximum output).
    fn model_info(&self) -> ModelInfo;

    /// Starts a completion; returns the stream to consume.
    ///
    /// Boxed future (object-safe): the engine holds a `dyn ModelProvider`.
    /// The produced future is `Send` (consumed in tokio tasks).
    fn complete<'a>(
        &'a self,
        request: ModelRequest<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<ModelStream, ModelError>> + Send + 'a>>;
}
