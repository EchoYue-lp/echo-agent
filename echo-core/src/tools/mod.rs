//! Tool system core trait and types

pub mod artifact;
pub mod cell;
pub mod control;
pub mod filesystem;
pub mod native_execution;
pub mod pagination;
pub mod permission;
pub mod search;
pub mod skill;
pub mod tool_execution;

pub use native_execution::{NativeExecutionAdmissionError, NativeExecutionResourceAdmission};

pub use search::{ContentSearchOutcome, ContentSearchProvider, ContentSearchRequest};

use crate::error::{ReactError, Result, SandboxError, ToolError};
use crate::sandbox::SandboxExecutor;
use futures::future::BoxFuture;
use futures::stream::{self, Stream};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Arc;

/// Stable failure category shared by tool execution, traces, checkpoints, and UIs.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum ToolFailureCategory {
    InvalidArguments,
    Unavailable,
    Timeout,
    Cancelled,
    Transient,
    Permanent,
    PartialSideEffect,
}

impl ToolFailureCategory {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidArguments => "invalid_arguments",
            Self::Unavailable => "unavailable",
            Self::Timeout => "timeout",
            Self::Cancelled => "cancelled",
            Self::Transient => "transient",
            Self::Permanent => "permanent",
            Self::PartialSideEffect => "partial_side_effect",
        }
    }
}

/// What must happen before the same logical tool operation can continue.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum ToolRecoveryAction {
    CorrectArguments,
    Retry,
    RestoreThenRetry,
    VerifyThenRetry,
    Stop,
}

impl ToolRecoveryAction {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CorrectArguments => "correct_arguments",
            Self::Retry => "retry",
            Self::RestoreThenRetry => "restore_then_retry",
            Self::VerifyThenRetry => "verify_then_retry",
            Self::Stop => "stop",
        }
    }
}

/// Whether an unsuccessful attempt may already have changed external state.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum ToolSideEffect {
    None,
    Possible,
    Confirmed,
}

/// Structured recovery facts for an unsuccessful tool result.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolFailure {
    pub category: ToolFailureCategory,
    pub recovery: ToolRecoveryAction,
    pub side_effect: ToolSideEffect,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub retry_after_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub idempotency_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub postcondition: Option<String>,
}

impl ToolFailure {
    pub fn new(category: ToolFailureCategory) -> Self {
        let recovery = match category {
            ToolFailureCategory::InvalidArguments => ToolRecoveryAction::CorrectArguments,
            ToolFailureCategory::Unavailable => ToolRecoveryAction::RestoreThenRetry,
            ToolFailureCategory::Timeout | ToolFailureCategory::PartialSideEffect => {
                ToolRecoveryAction::VerifyThenRetry
            }
            ToolFailureCategory::Transient => ToolRecoveryAction::Retry,
            ToolFailureCategory::Cancelled | ToolFailureCategory::Permanent => {
                ToolRecoveryAction::Stop
            }
        };
        let side_effect = if category == ToolFailureCategory::PartialSideEffect {
            ToolSideEffect::Possible
        } else {
            ToolSideEffect::None
        };
        Self {
            category,
            recovery,
            side_effect,
            retry_after_ms: None,
            idempotency_key: None,
            postcondition: None,
        }
    }

    pub fn retryable(mut self) -> Self {
        if matches!(
            self.category,
            ToolFailureCategory::Unavailable
                | ToolFailureCategory::Timeout
                | ToolFailureCategory::Transient
        ) {
            self.recovery = ToolRecoveryAction::Retry;
        }
        self
    }

    pub fn with_retry_after(mut self, retry_after_ms: u64) -> Self {
        self.retry_after_ms = Some(retry_after_ms);
        self
    }

    pub fn with_side_effect(mut self, side_effect: ToolSideEffect) -> Self {
        self.side_effect = side_effect;
        if side_effect != ToolSideEffect::None && self.idempotency_key.is_none() {
            self.recovery = ToolRecoveryAction::VerifyThenRetry;
        }
        self
    }

    pub fn with_idempotency_key(mut self, key: impl Into<String>) -> Self {
        self.idempotency_key = Some(key.into());
        self
    }

    pub fn with_postcondition(mut self, postcondition: impl Into<String>) -> Self {
        self.postcondition = Some(postcondition.into());
        self
    }

    /// Automatic replay is deliberately narrower than "might recover".
    pub fn allows_automatic_retry(&self) -> bool {
        matches!(
            self.category,
            ToolFailureCategory::Unavailable
                | ToolFailureCategory::Timeout
                | ToolFailureCategory::Transient
        ) && self.recovery == ToolRecoveryAction::Retry
            && self.side_effect == ToolSideEffect::None
    }

    /// Conservatively classify framework execution errors.
    pub fn from_error(error: &ReactError, may_have_side_effects: bool) -> Self {
        let possible_side_effect = |mut failure: Self| {
            if may_have_side_effects {
                if matches!(
                    failure.category,
                    ToolFailureCategory::Unavailable
                        | ToolFailureCategory::Transient
                        | ToolFailureCategory::Permanent
                ) {
                    failure.category = ToolFailureCategory::PartialSideEffect;
                }
                let side_effect = if failure.side_effect == ToolSideEffect::Confirmed {
                    ToolSideEffect::Confirmed
                } else {
                    ToolSideEffect::Possible
                };
                return failure.with_side_effect(side_effect);
            }
            failure
        };
        match error {
            ReactError::Tool(tool_error) => match tool_error.as_ref() {
                ToolError::RemoteFailure { failure, .. } => {
                    possible_side_effect(failure.as_ref().clone())
                }
                ToolError::MissingParameter(_)
                | ToolError::InvalidParameter { .. }
                | ToolError::InvalidPath { .. }
                | ToolError::AccessDenied { .. }
                | ToolError::FileTooLarge { .. } => {
                    Self::new(ToolFailureCategory::InvalidArguments)
                }
                ToolError::Timeout(_) => {
                    possible_side_effect(Self::new(ToolFailureCategory::Timeout).retryable())
                }
                ToolError::Cancelled(_) => {
                    possible_side_effect(Self::new(ToolFailureCategory::Cancelled))
                }
                ToolError::NotFound(_) | ToolError::ExecutionFailed { .. } => {
                    possible_side_effect(Self::new(ToolFailureCategory::Permanent))
                }
            },
            ReactError::Agent(agent_error)
                if matches!(
                    agent_error.as_ref(),
                    crate::error::AgentError::Cancelled(_) | crate::error::AgentError::Interrupted
                ) =>
            {
                possible_side_effect(Self::new(ToolFailureCategory::Cancelled))
            }
            ReactError::Sandbox(sandbox_error) => match sandbox_error.as_ref() {
                SandboxError::Unavailable(_) | SandboxError::StartFailed(_) => {
                    Self::new(ToolFailureCategory::Unavailable)
                }
                SandboxError::Timeout(_) => {
                    possible_side_effect(Self::new(ToolFailureCategory::Timeout).retryable())
                }
                SandboxError::Cancelled(_) => {
                    possible_side_effect(Self::new(ToolFailureCategory::Cancelled))
                }
                SandboxError::ResourceExceeded(_)
                | SandboxError::PermissionDenied(_)
                | SandboxError::IoError(_) => {
                    possible_side_effect(Self::new(ToolFailureCategory::Permanent))
                }
            },
            ReactError::Io(io_error) => match io_error.kind() {
                std::io::ErrorKind::TimedOut => {
                    possible_side_effect(Self::new(ToolFailureCategory::Timeout).retryable())
                }
                std::io::ErrorKind::Interrupted
                | std::io::ErrorKind::WouldBlock
                | std::io::ErrorKind::ConnectionAborted
                | std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::NotConnected => {
                    possible_side_effect(Self::new(ToolFailureCategory::Transient).retryable())
                }
                std::io::ErrorKind::InvalidInput | std::io::ErrorKind::InvalidData => {
                    Self::new(ToolFailureCategory::InvalidArguments)
                }
                _ => possible_side_effect(Self::new(ToolFailureCategory::Permanent)),
            },
            #[cfg(feature = "mcp")]
            ReactError::Mcp(mcp_error) => match mcp_error.as_ref() {
                crate::error::McpError::ConnectionFailed(_)
                | crate::error::McpError::InitializationFailed(_)
                | crate::error::McpError::TransportClosed => {
                    let failure = Self::new(ToolFailureCategory::Unavailable);
                    if may_have_side_effects {
                        possible_side_effect(failure)
                    } else {
                        failure.retryable()
                    }
                }
                crate::error::McpError::ToolCallFailed { code: -32602, .. } => {
                    Self::new(ToolFailureCategory::InvalidArguments)
                }
                crate::error::McpError::ToolCallFailed {
                    code: -32603 | -32099..=-32000,
                    ..
                } => possible_side_effect(Self::new(ToolFailureCategory::Transient).retryable()),
                crate::error::McpError::ProtocolError(_)
                | crate::error::McpError::ToolCallFailed { .. } => {
                    possible_side_effect(Self::new(ToolFailureCategory::Permanent))
                }
            },
            _ => possible_side_effect(Self::new(ToolFailureCategory::Permanent)),
        }
    }
}

/// Classifies the kind of result a tool produced.
///
/// This enriches [`ToolResult`] so downstream consumers (CLI rendering,
/// trace analysis, eval scoring) can handle results appropriately without
/// parsing the raw output string.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind_type", rename_all = "snake_case")]
pub enum ToolResultKind {
    /// Plain text output.
    #[default]
    Text,
    /// Structured JSON data (also available in `ToolResult.data`).
    Json,
    /// An image (MIME type in `ToolResult.mime_type`).
    Image { mime_type: String },
    /// Tabular data with column headers and row data.
    Table {
        columns: Vec<String>,
        rows: Vec<Vec<String>>,
    },
    /// A unified diff (e.g., from `apply_patch`).
    Diff { unified_diff: String },
    /// A reference to a file (path in metadata).
    FileReference { path: String },
    /// Command execution output with exit code.
    CommandOutput { exit_code: Option<i32> },
    /// A skill prompt block that must become the canonical activation projection.
    SkillActivation { name: String },
    /// A structured error with an error code.
    StructuredError { error_code: String },
}

/// Provider-visible rich content produced by a tool.
///
/// This payload is intentionally excluded from serialized tool events and
/// logs. The ReAct runtime projects it into the model conversation after the
/// matching text tool result, so binary data reaches multimodal models without
/// leaking large data URLs into UI events, traces, or audit output.
#[derive(Clone, PartialEq, Eq)]
pub enum ToolResultContent {
    /// Image data represented as an HTTPS URL or a Base64 data URL.
    ImageUrl { url: String, detail: Option<String> },
}

/// Authoritative execution facts produced by the tool implementation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "effect", rename_all = "snake_case")]
pub enum ToolEffect {
    FileRead {
        path: String,
    },
    FileEdit {
        path: String,
    },
    TestRun {
        command: String,
        passed: bool,
        /// Exact count from a structured test report; absent when unknown.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failure_count: Option<usize>,
    },
    SubagentRun {
        agent_name: String,
        task: String,
        outcome: String,
    },
}

/// Invocation-scoped continuation for effects whose producer settles after
/// the tool call has returned (for example, a background Subagent dispatch).
pub type ToolEffectSinkFn = Arc<dyn Fn(ToolEffect) -> BoxFuture<'static, ()> + Send + Sync>;

/// One original, verified application reference resolved into a read-only
/// package path. `root` bounds the reader; `path` is relative to that root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactReadResolution {
    pub root: std::path::PathBuf,
    pub path: std::path::PathBuf,
    pub byte_length: u64,
    pub sha256: String,
}

impl std::fmt::Debug for ToolResultContent {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ImageUrl { url, detail } => formatter
                .debug_struct("ImageUrl")
                .field(
                    "url",
                    &format_args!("<omitted:{} chars>", url.chars().count()),
                )
                .field("detail", detail)
                .finish(),
        }
    }
}

/// 工具执行结果
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolResult {
    /// The kind of result (enables type-aware downstream handling).
    #[serde(default)]
    pub kind: ToolResultKind,
    /// Whether the tool completed successfully.
    pub success: bool,
    /// Text output returned to the caller.
    pub output: String,
    /// Error message when `success` is false.
    pub error: Option<String>,
    /// Structured failure and recovery facts when `success` is false.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub failure: Option<ToolFailure>,
    /// Optional structured data (JSON). When present, callers can render it
    /// directly instead of parsing the `output` string.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub data: Option<serde_json::Value>,
    /// Whether the output was truncated to fit within a length limit.
    #[serde(default)]
    pub truncated: bool,
    /// MIME type of the output content, when known (e.g. `text/html`, `image/png`).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub mime_type: Option<String>,
    /// Complete output artifact when the result was spilled from inline output.
    ///
    /// This is a typed terminal fact. Consumers must not reconstruct artifact
    /// identity or integrity from the open-ended `metadata` map.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub artifact: Option<artifact::ToolOutputArtifactRef>,
    /// Arbitrary key-value metadata (e.g. source URL, file path, duration, token count).
    #[serde(default)]
    pub metadata: HashMap<String, String>,
    /// Confirmed execution facts emitted by their owning tool implementation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub effects: Vec<ToolEffect>,
    /// Rich content projected only into the live model conversation.
    #[serde(skip)]
    pub model_content: Vec<ToolResultContent>,
}

impl ToolResult {
    /// Construct a successful text result.
    pub fn success(output: impl Into<String>) -> Self {
        Self {
            kind: ToolResultKind::Text,
            success: true,
            output: output.into(),
            error: None,
            failure: None,
            data: None,
            truncated: false,
            mime_type: None,
            artifact: None,
            metadata: HashMap::new(),
            effects: Vec::new(),
            model_content: Vec::new(),
        }
    }

    /// Construct a successful result with structured JSON data.
    ///
    /// The `output` field is set to a compact JSON representation so
    /// plain-text consumers still see something useful.
    pub fn success_json(data: serde_json::Value) -> Self {
        let output = serde_json::to_string(&data).unwrap_or_default();
        Self {
            kind: ToolResultKind::Json,
            success: true,
            output,
            error: None,
            failure: None,
            data: Some(data),
            truncated: false,
            mime_type: None,
            artifact: None,
            metadata: HashMap::new(),
            effects: Vec::new(),
            model_content: Vec::new(),
        }
    }

    /// Construct a successful result with a specific [`ToolResultKind`].
    pub fn success_with_kind(kind: ToolResultKind, output: impl Into<String>) -> Self {
        Self {
            kind,
            success: true,
            output: output.into(),
            error: None,
            failure: None,
            data: None,
            truncated: false,
            mime_type: None,
            artifact: None,
            metadata: HashMap::new(),
            effects: Vec::new(),
            model_content: Vec::new(),
        }
    }

    /// Construct a failed result with an error message.
    pub fn error(error: impl Into<String>) -> Self {
        Self {
            kind: ToolResultKind::StructuredError {
                error_code: "tool_error".into(),
            },
            success: false,
            output: String::new(),
            error: Some(error.into()),
            failure: Some(ToolFailure::new(ToolFailureCategory::Permanent)),
            data: None,
            truncated: false,
            mime_type: None,
            artifact: None,
            metadata: HashMap::new(),
            effects: Vec::new(),
            model_content: Vec::new(),
        }
    }

    /// Override the text output on an existing result.
    pub fn with_output(mut self, output: impl Into<String>) -> Self {
        self.output = output.into();
        self
    }

    /// Override the error text on an existing result.
    pub fn with_error(mut self, error: impl Into<String>) -> Self {
        self.success = false;
        self.error = Some(error.into());
        if self.failure.is_none() {
            self.failure = Some(ToolFailure::new(ToolFailureCategory::Permanent));
        }
        self
    }

    /// Construct a failed result with an explicit category.
    pub fn failure(category: ToolFailureCategory, error: impl Into<String>) -> Self {
        let mut result = Self::error(error);
        result.failure = Some(ToolFailure::new(category));
        result
    }

    /// Construct a failed result that requires corrected arguments.
    pub fn invalid_arguments(error: impl Into<String>) -> Self {
        Self::failure(ToolFailureCategory::InvalidArguments, error)
    }

    /// Replace structured recovery facts on an unsuccessful result.
    pub fn with_failure(mut self, failure: ToolFailure) -> Self {
        self.success = false;
        self.failure = Some(failure);
        self
    }

    pub fn with_effect(mut self, effect: ToolEffect) -> Self {
        self.effects.push(effect);
        self
    }

    /// Attach structured data to an existing result.
    pub fn with_data(mut self, data: serde_json::Value) -> Self {
        self.data = Some(data);
        self
    }

    /// Mark the output as truncated.
    pub fn with_truncated(mut self, truncated: bool) -> Self {
        self.truncated = truncated;
        self
    }

    /// Set the MIME type for the output content.
    pub fn with_mime_type(mut self, mime_type: impl Into<String>) -> Self {
        self.mime_type = Some(mime_type.into());
        self
    }

    /// Attach the complete typed artifact descriptor to this result.
    pub fn with_artifact(mut self, artifact: artifact::ToolOutputArtifactRef) -> Self {
        self.artifact = Some(artifact);
        self
    }

    /// Insert a key-value metadata entry.
    pub fn with_meta(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.metadata.insert(key.into(), value.into());
        self
    }

    /// Bulk-insert metadata entries.
    pub fn with_metadata(mut self, meta: HashMap<String, String>) -> Self {
        self.metadata = meta;
        self
    }

    /// Attach rich content that should be visible to the model but omitted
    /// from serialized tool events and logs.
    pub fn with_model_content(mut self, content: ToolResultContent) -> Self {
        self.model_content.push(content);
        self
    }
}

/// Logical channel for incremental tool output.
///
/// Tools such as shell map process pipes onto these channels; other tools may
/// use [`ToolOutputChannel::Log`] for unstructured progress text.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ToolOutputChannel {
    /// Primary process / command stdout.
    Stdout,
    /// Process stderr or equivalent error stream.
    Stderr,
    /// Tool-defined log / diagnostic stream.
    Log,
}

/// Streaming tool output event
///
/// When a tool implements [`Tool::execute_stream_with_context`] and
/// [`Tool::supports_streaming`], it produces a sequence of these events during
/// execution, enabling real-time progress reporting and incremental output
/// delivery to the UI / caller.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event_type", rename_all = "snake_case")]
// Complete stays inline to preserve the public stream event API.
#[allow(clippy::large_enum_variant)]
pub enum ToolStreamEvent {
    /// Progress notification with optional percentage (0-100).
    Progress {
        /// Human-readable progress description.
        message: String,
        /// Optional completion percentage (0-100).
        percent: Option<u8>,
    },
    /// Incremental output chunk on a named channel.
    Output {
        /// Which logical stream the chunk belongs to.
        channel: ToolOutputChannel,
        /// Output fragment (UTF-8 text; may be a partial line).
        chunk: String,
    },
    /// Terminal event carrying the final [`ToolResult`].
    /// The stream ends after this event is emitted.
    Complete(ToolResult),
}

/// Tool execution config: timeout, retry, concurrency
#[derive(Debug, Clone)]
pub struct ToolExecutionConfig {
    /// Maximum execution time for a single attempt.
    pub timeout_ms: u64,
    /// Whether failed executions should be retried automatically.
    pub retry_on_fail: bool,
    /// Maximum number of retry attempts.
    pub max_retries: u32,
    /// Delay between retry attempts.
    pub retry_delay_ms: u64,
    /// Optional concurrency cap shared by the tool manager (write/execute tools).
    pub max_concurrency: Option<usize>,
    /// Optional concurrency cap for read-only tools (higher limit, default 32).
    pub max_read_concurrency: Option<usize>,
}

impl Default for ToolExecutionConfig {
    fn default() -> Self {
        Self {
            timeout_ms: 30_000,
            retry_on_fail: true,
            max_retries: 2,
            retry_delay_ms: 200,
            max_concurrency: None,
            max_read_concurrency: Some(32),
        }
    }
}

/// Tool parameter type (simple key-value from LLM).
pub type ToolParameters = HashMap<String, serde_json::Value>;

/// A type-safe parameter value extracted from raw JSON.
#[derive(Debug, Clone, PartialEq)]
pub enum ParamValue {
    String(String),
    Number(f64),
    Bool(bool),
    Array(Vec<ParamValue>),
    Object(HashMap<String, ParamValue>),
    Null,
}

impl ParamValue {
    /// Extract from a JSON value.
    pub fn from_json(v: &serde_json::Value) -> Self {
        match v {
            serde_json::Value::String(s) => Self::String(s.clone()),
            serde_json::Value::Number(n) => Self::Number(n.as_f64().unwrap_or(0.0)),
            serde_json::Value::Bool(b) => Self::Bool(*b),
            serde_json::Value::Array(arr) => Self::Array(arr.iter().map(Self::from_json).collect()),
            serde_json::Value::Object(obj) => Self::Object(
                obj.iter()
                    .map(|(k, v)| (k.clone(), Self::from_json(v)))
                    .collect(),
            ),
            serde_json::Value::Null => Self::Null,
        }
    }

    /// Get as string, if this is a String variant.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    /// Get as number, if this is a Number variant.
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Number(n) => Some(*n),
            _ => None,
        }
    }

    /// Get as bool, if this is a Bool variant.
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    /// Type name for error messages.
    pub fn type_name(&self) -> &str {
        match self {
            Self::String(_) => "string",
            Self::Number(_) => "number",
            Self::Bool(_) => "bool",
            Self::Array(_) => "array",
            Self::Object(_) => "object",
            Self::Null => "null",
        }
    }
}

/// Type-safe tool call parameters with validation support.
#[derive(Debug, Clone)]
pub struct ToolCallParams {
    /// Original raw JSON from the LLM.
    pub raw: serde_json::Value,
    /// Parsed type-safe values.
    parsed: HashMap<String, ParamValue>,
}

impl ToolCallParams {
    /// Create from a raw JSON value.
    pub fn from_value(value: &serde_json::Value) -> Self {
        let parsed = if let serde_json::Value::Object(map) = value {
            map.iter()
                .map(|(k, v)| (k.clone(), ParamValue::from_json(v)))
                .collect()
        } else {
            HashMap::new()
        };
        Self {
            raw: value.clone(),
            parsed,
        }
    }

    /// Create from a ToolParameters map.
    pub fn from_params(params: &ToolParameters) -> Self {
        let mut map = serde_json::Map::new();
        for (k, v) in params {
            map.insert(k.clone(), v.clone());
        }
        Self::from_value(&serde_json::Value::Object(map))
    }

    /// Get a string parameter.
    pub fn get_str(&self, key: &str) -> Option<&str> {
        self.parsed.get(key).and_then(|v| v.as_str())
    }

    /// Get a numeric parameter.
    pub fn get_number(&self, key: &str) -> Option<f64> {
        self.parsed.get(key).and_then(|v| v.as_f64())
    }

    /// Get a boolean parameter.
    pub fn get_bool(&self, key: &str) -> Option<bool> {
        self.parsed.get(key).and_then(|v| v.as_bool())
    }

    /// Get a parameter value by key.
    pub fn get(&self, key: &str) -> Option<&ParamValue> {
        self.parsed.get(key)
    }

    /// Validate that a required parameter exists and has the expected type.
    /// Returns `Ok(())` or `Err(error_message)`.
    pub fn validate_required(
        &self,
        key: &str,
        expected_type: &str,
    ) -> std::result::Result<(), String> {
        match self.parsed.get(key) {
            None => Err(format!("Missing required parameter: {key}")),
            Some(v) if v.type_name() != expected_type => Err(format!(
                "Parameter '{key}': expected {expected_type}, got {}",
                v.type_name()
            )),
            _ => Ok(()),
        }
    }

    /// Check if a parameter exists.
    pub fn has(&self, key: &str) -> bool {
        self.parsed.contains_key(key)
    }

    /// Number of parameters.
    pub fn len(&self) -> usize {
        self.parsed.len()
    }

    /// Whether there are no parameters.
    pub fn is_empty(&self) -> bool {
        self.parsed.is_empty()
    }
}

/// Tool risk level
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum ToolRiskLevel {
    /// Read-only operation, no side effects (e.g. search, read file)
    ReadOnly,
    /// Standard operation, limited side effects (e.g. write file, call API)
    #[default]
    Standard,
    /// Dangerous operation, irreversible side effects (e.g. execute shell command, delete data, SQL write)
    Dangerous,
}

/// Whether a tool can change state outside the current model invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ToolAccess {
    /// The tool only observes state.
    ReadOnly,
    /// The tool may create, update, or delete state.
    #[default]
    Mutating,
}

/// Stable capability metadata used to compose and filter tool surfaces.
///
/// Capabilities describe what a tool can do. Approval policy remains a
/// separate runtime concern, so applications can expose the same pack under
/// different interaction policies without maintaining name-based allowlists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCapabilities {
    pub access: ToolAccess,
    pub risk: ToolRiskLevel,
    pub permissions: Vec<permission::ToolPermission>,
}

impl ToolCapabilities {
    pub fn read_only(permissions: Vec<permission::ToolPermission>) -> Self {
        Self {
            access: ToolAccess::ReadOnly,
            risk: ToolRiskLevel::ReadOnly,
            permissions,
        }
    }

    pub fn mutating(risk: ToolRiskLevel, permissions: Vec<permission::ToolPermission>) -> Self {
        Self {
            access: ToolAccess::Mutating,
            risk,
            permissions,
        }
    }

    pub fn is_read_only(&self) -> bool {
        self.access == ToolAccess::ReadOnly
    }
}

/// One concrete tool plus the capability facts used by a [`ToolPack`].
pub struct ToolPackEntry {
    pub tool: Box<dyn Tool>,
    pub capabilities: ToolCapabilities,
}

impl ToolPackEntry {
    pub fn new(tool: Box<dyn Tool>) -> Self {
        let capabilities = tool.capabilities();
        Self { tool, capabilities }
    }

    pub fn read_only(tool: Box<dyn Tool>) -> Self {
        let permissions = tool.permissions();
        Self {
            tool,
            capabilities: ToolCapabilities::read_only(permissions),
        }
    }
}

/// A reusable, named composition of tools.
pub trait ToolPack: Send + Sync {
    fn name(&self) -> &str;
    fn tools(&self) -> Vec<ToolPackEntry>;

    fn install(&self, registrar: &mut dyn ToolRegistrar) {
        for entry in self.tools() {
            registrar.register(entry.tool);
        }
    }

    fn install_read_only(&self, registrar: &mut dyn ToolRegistrar) {
        for entry in self
            .tools()
            .into_iter()
            .filter(|entry| entry.capabilities.is_read_only())
        {
            registrar.register(entry.tool);
        }
    }
}

/// Result of applying a command policy before process execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandPolicyDecision {
    Safe,
    RequiresApproval(String),
    Dangerous(String),
}

/// Policy contract for tools that execute local commands.
pub trait CommandPolicy: Send + Sync {
    fn evaluate(&self, command: &str) -> CommandPolicyDecision;
}

/// Trait for types that can register tools.
///
/// Decouples tool registration from any concrete tool-manager implementation.
pub trait ToolRegistrar {
    fn register(&mut self, tool: Box<dyn Tool>);
}

/// Helper trait for `#[derive(Tool)]` — provides a typed `run` method that
/// the derive macro's generated `execute()` delegates to.
///
/// Users override `run()` with their tool's business logic; the derive macro
/// handles JSON Schema generation, parameter deserialization, and `Tool` trait
/// boilerplate automatically.
pub trait ToolRunner<P = ToolParameters>: Tool + Sized {
    /// Execute the tool with typed, deserialized parameters.
    fn run(&self, params: P) -> impl std::future::Future<Output = Result<ToolResult>> + Send;
}

/// Tool interface trait
pub trait Tool: Send + Sync {
    /// Stable tool identifier exposed to the model.
    fn name(&self) -> &str;
    /// Human-readable tool description.
    fn description(&self) -> &str;
    /// JSON Schema describing accepted parameters.
    fn parameters(&self) -> serde_json::Value;
    /// Monotonic revision for tools whose schema depends on runtime metadata.
    fn schema_revision(&self) -> u64 {
        0
    }
    /// Model input modalities required to consume this tool's result.
    ///
    /// Runtimes omit incompatible tools from model-visible schemas when an
    /// explicit model capability contract is available.
    fn required_input_modalities(&self) -> &'static [crate::llm::ModelInputModality] {
        &[]
    }

    /// Owned modality projection for runtime-defined tools whose required
    /// modalities are negotiated over a wire connection. Static tool
    /// implementations keep using [`Self::required_input_modalities`].
    #[doc(hidden)]
    fn required_input_modalities_owned(&self) -> Vec<crate::llm::ModelInputModality> {
        self.required_input_modalities().to_vec()
    }
    /// 为read-before-edit提供本工具的真实文件来源与路径；只能在原blocking边界调用。
    /// parameters/ctx为该次最终调用值，不得从host同名路径或其它工具代次猜目标。
    /// 读工具接到已确认FileRead路径时仅绑定原source，不能事后重写该事实。
    /// 缺能力必须明确Unsupported；普通执行与未启用的guard不因此增加权限闸。
    fn resolve_file_tracking_path(
        &self,
        _path: &str,
        _parameters: &ToolParameters,
        _ctx: &ToolContext,
    ) -> Result<(
        std::sync::Arc<dyn filesystem::FileSystem>,
        std::path::PathBuf,
    )> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "tool does not provide bound read-before-edit target facts",
        )
        .into())
    }

    /// Execute the tool with untyped JSON parameters.
    ///
    /// **Default implementation** delegates to [`Self::execute_with_context`]
    /// with an empty [`ToolContext`] — so tools that override
    /// `execute_with_context` need NOT also implement `execute`. Legacy tools
    /// that only implement `execute` keep working because the default
    /// `execute_with_context` delegates back to `execute` (no infinite
    /// recursion: a concrete `impl Tool` must override at least one of the two).
    fn execute<'a>(&'a self, parameters: ToolParameters) -> BoxFuture<'a, Result<ToolResult>> {
        // Cannot delegate to execute_with_context directly because its ctx
        // borrow is tied to 'a (self's lifetime) and a default() temporary
        // would not live that long. Inline a default ctx owned by the future.
        Box::pin(async move {
            let ctx = ToolContext::default();
            self.execute_with_context(parameters, &ctx).await
        })
    }

    /// Execute the tool with a runtime [`ToolContext`].
    ///
    /// **Default implementation** ignores `ctx` and delegates to
    /// [`Self::execute`] — therefore existing `impl Tool` blocks need no
    /// changes to keep working. Tools that care about `working_dir`
    /// (ShellTool, file tools, git, worktree_tool) override this method to
    /// honor `ctx.working_dir` / `ctx.resolve_path` when building
    /// `SandboxCommand`s or resolving file paths.
    ///
    /// The framework's `ToolManager::execute_tool_with_context` always
    /// routes through this method, so a per-agent `working_dir` is naturally
    /// delivered to tools without the (shared, stateless) ToolManager holding
    /// any session state — avoiding cross-session cwd contamination.
    fn execute_with_context<'a>(
        &'a self,
        parameters: ToolParameters,
        _ctx: &'a ToolContext,
    ) -> BoxFuture<'a, Result<ToolResult>> {
        self.execute(parameters)
    }

    /// Optional sandbox injection (P2: run_code 真沙箱).
    ///
    /// Tools that hold a sandbox (`ShellTool`/`RunCodeTool`) override this to
    /// receive the executor at agent-setup time (via `set_sandbox_manager` →
    /// `ToolManager::apply_sandbox`). Returns `true` if the tool accepted the
    /// sandbox, `false` (default) for tools that don't use one.
    fn set_sandbox(&self, _sandbox: Arc<dyn SandboxExecutor>) -> bool {
        false
    }

    /// Inject an application-owned persisted-script runtime resolver.
    fn set_script_execution_profile_resolver(
        &self,
        _resolver: Arc<dyn ScriptExecutionProfileResolver>,
    ) -> bool {
        false
    }

    /// 此工具只接纳并监督已有执行器。等待子执行时不占物理工具并发槽；
    /// 子工具仍走同一原准入。此标志不改变风险、权限、计数或保活责任。
    fn is_execution_supervisor(&self) -> bool {
        false
    }

    /// Whether this tool is exempt from the parallel batch timeout.
    ///
    /// Long-running tools (subagent dispatch such as `agent_tool` /
    /// `delegate_readonly`, web research) that internally run their own
    /// multi-step ReAct should override this to return `true`. Such tools are
    /// separated out of the concurrent batch's total timeout (see
    /// `react_loop.rs`) and instead run with their own per-execution timeout
    /// (e.g. the subagent 600s default in `SubagentExecutor`), because their
    /// latency is inherently far higher than typical file/shell tools and would
    /// otherwise dominate the batch budget, prematurely cancelling peers.
    ///
    /// Default: `false` (subject to the batch timeout like all other tools).
    fn exempt_from_batch_timeout(&self) -> bool {
        false
    }

    /// Whether calls to this tool may run concurrently with peer calls from
    /// the same model response.
    ///
    /// Stateful tools whose inputs depend on a revision, cursor, or result of
    /// another call should return `false`.
    fn allows_parallel_batch_execution(&self) -> bool {
        true
    }

    /// Whether this tool enforces its own execution deadline.
    ///
    /// Tools that opt out of the outer batch timeout are long-running by
    /// design and normally own a more appropriate deadline (for example, a
    /// Subagent dispatch timeout). Keep that established behavior as the
    /// default while exposing the decision explicitly to `ToolManager`,
    /// which otherwise applies the ordinary per-tool timeout as well.
    fn manages_own_timeout(&self) -> bool {
        self.exempt_from_batch_timeout()
    }

    /// Stream tool execution with full [`ToolContext`].
    ///
    /// Prefer this over [`Self::execute_stream`]. The default implementation
    /// calls [`Self::execute_with_context`] and yields a single
    /// [`ToolStreamEvent::Complete`]. Override together with
    /// [`Self::supports_streaming`] when the tool can emit real-time
    /// [`ToolStreamEvent::Progress`] / [`ToolStreamEvent::Output`].
    ///
    /// The returned stream MUST end with [`ToolStreamEvent::Complete`].
    fn execute_stream_with_context<'a>(
        &'a self,
        params: ToolParameters,
        ctx: &ToolContext,
    ) -> BoxFuture<'a, Result<Pin<Box<dyn Stream<Item = ToolStreamEvent> + Send + 'a>>>> {
        let ctx = ctx.clone();
        Box::pin(async move {
            let result = self.execute_with_context(params, &ctx).await?;
            let stream: Pin<Box<dyn Stream<Item = ToolStreamEvent> + Send + 'a>> = Box::pin(
                stream::once(async move { ToolStreamEvent::Complete(result) }),
            );
            Ok(stream)
        })
    }

    /// Stream tool execution with an empty [`ToolContext`].
    ///
    /// Compatibility entry point — delegates to
    /// [`Self::execute_stream_with_context`]. New call sites should pass a
    /// real context instead.
    fn execute_stream<'a>(
        &'a self,
        params: ToolParameters,
    ) -> BoxFuture<'a, Result<Pin<Box<dyn Stream<Item = ToolStreamEvent> + Send + 'a>>>> {
        Box::pin(async move {
            let ctx = ToolContext::default();
            self.execute_stream_with_context(params, &ctx).await
        })
    }

    /// Whether this tool supports streaming execution.
    ///
    /// Return `true` only if [`Self::execute_stream_with_context`] emits
    /// meaningful intermediate events (`Progress` / `Output`). The default is
    /// `false` so that non-streaming tools are not inadvertently routed
    /// through the stream path.
    fn supports_streaming(&self) -> bool {
        false
    }

    /// Validate parameters before execution.
    fn validate_parameters<'a>(&'a self, _params: &'a ToolParameters) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Permissions required to invoke this tool.
    fn permissions(&self) -> Vec<permission::ToolPermission> {
        vec![]
    }

    /// Risk level of this tool. Dangerous tools require explicit approval.
    fn risk_level(&self) -> ToolRiskLevel {
        ToolRiskLevel::Standard
    }

    /// Whether repeated read calls may reuse a result without running the tool.
    fn cache_read_result(&self) -> bool {
        true
    }

    /// Capability metadata used by tool packs and surface filters.
    fn capabilities(&self) -> ToolCapabilities {
        match self.risk_level() {
            ToolRiskLevel::ReadOnly => ToolCapabilities::read_only(self.permissions()),
            risk => ToolCapabilities::mutating(risk, self.permissions()),
        }
    }

    /// Human-readable capability declaration (e.g. "Reads files", "Executes shell commands").
    fn capability_description(&self) -> &str {
        match self.risk_level() {
            ToolRiskLevel::ReadOnly => "Read-only: no side effects",
            ToolRiskLevel::Standard => "Standard: limited side effects",
            ToolRiskLevel::Dangerous => "Dangerous: irreversible side effects",
        }
    }
}

/// 应用层注入的 run 级上下文（跨 spawn 安全，值传递）。
///
/// 由应用层在每次 run 启动时构造，经 `AgentInvocationContext` 随单次调用
/// 传入，最终由 pipeline 填入 [`ToolContext`]。
///
/// 为什么需要这个：`tokio::task_local!` 不会跨 `tokio::spawn` 继承。subagent 在框架
/// 层的 `tokio::spawn`（subagent_executor.rs）里执行，task_local 全部丢失。而
/// `ExternalRunContext` 是值传递（Clone），天然跨 spawn 安全，是传递 run_id /
/// cancel / trace_sink 的正确通路。
///
/// `trace_sink` 用 `serde_json::Value`（而非应用层的具体事件类型）以避免框架依赖
/// 应用层类型——应用层在填入时把自己的事件序列化成 Value。
pub type TraceSinkFn = std::sync::Arc<dyn Fn(serde_json::Value) + Send + Sync>;

/// Opaque ownership token retained for the lifetime of one Agent invocation.
///
/// Applications can wrap a permit, lease, temporary-directory owner, or any
/// other `Send + Sync + 'static` resource whose destructor releases ownership.
/// The framework only clones and retains the token while an invocation, its
/// subagents, and their tools are running. The wrapped value cannot be read or
/// downcast through this API, keeping application policy out of the framework.
///
/// Debug output contains only the Rust type name and never formats the wrapped
/// value.
#[derive(Clone)]
pub struct InvocationResourceGuard {
    resource_type: &'static str,
    _resource: std::sync::Arc<dyn std::any::Any + Send + Sync>,
    identity: Option<std::sync::Arc<dyn std::any::Any + Send + Sync>>,
}

impl InvocationResourceGuard {
    /// Retain `resource` until the last clone of this guard is dropped.
    pub fn new<T>(resource: T) -> Self
    where
        T: Send + Sync + 'static,
    {
        Self {
            resource_type: std::any::type_name::<T>(),
            _resource: std::sync::Arc::new(resource),
            identity: None,
        }
    }

    /// Retain `resource` with one immutable, typed identity descriptor.
    ///
    /// The descriptor can only be compared through [`Self::matches_identity`].
    /// Neither the resource nor its identity can be read or downcast through
    /// the public API.
    pub fn new_identified<T, I>(resource: T, identity: I) -> Self
    where
        T: Send + Sync + 'static,
        I: Send + Sync + 'static,
    {
        Self {
            resource_type: std::any::type_name::<T>(),
            _resource: std::sync::Arc::new(resource),
            identity: Some(std::sync::Arc::new(identity)),
        }
    }

    /// Whether this guard retains exactly `T`.
    ///
    /// This predicate supports typed filtering when one invocation carries
    /// several independent resources. It never returns or downcasts the
    /// wrapped value. If the guard was constructed with `Arc<T>`, query
    /// `retains::<Arc<T>>()`, because the exact wrapped type is `Arc<T>`.
    pub fn retains<T>(&self) -> bool
    where
        T: Send + Sync + 'static,
    {
        self._resource.is::<T>()
    }

    /// Whether the optional identity has exactly type `I` and equals `expected`.
    ///
    /// A missing identity or a descriptor with a different concrete type
    /// returns `false`. This method never exposes the stored descriptor.
    pub fn matches_identity<I>(&self, expected: &I) -> bool
    where
        I: PartialEq + Send + Sync + 'static,
    {
        self.identity
            .as_ref()
            .and_then(|identity| identity.downcast_ref::<I>())
            .is_some_and(|identity| identity == expected)
    }
}

impl std::fmt::Debug for InvocationResourceGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InvocationResourceGuard")
            .field("resource_type", &self.resource_type)
            .field("has_identity", &self.identity.is_some())
            .finish_non_exhaustive()
    }
}

/// Nested delegation policy for agents and subagents.
///
/// Lives in `echo_core` because [`ToolContext`] is the cross-spawn channel used
/// by `agent_tool`; higher-level task/runtime crates may re-export this type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NestedDelegationPolicy {
    /// Whether this subagent role may spawn child subagents.
    pub can_spawn_subagents: bool,
    /// Current delegation depth for this subagent.
    pub delegate_depth: u8,
    /// Maximum permitted delegation depth.
    pub max_delegate_depth: u8,
}

impl Default for NestedDelegationPolicy {
    fn default() -> Self {
        Self {
            can_spawn_subagents: false,
            delegate_depth: 0,
            max_delegate_depth: 2,
        }
    }
}

impl NestedDelegationPolicy {
    /// Whether a child subagent can be created under this policy.
    pub fn can_delegate(&self) -> bool {
        self.can_spawn_subagents && self.delegate_depth < self.max_delegate_depth
    }

    /// Policy to pass to a child subagent, if delegation is allowed.
    pub fn child_policy(&self) -> Option<Self> {
        if !self.can_delegate() {
            return None;
        }

        Some(Self {
            can_spawn_subagents: self.can_spawn_subagents,
            delegate_depth: self.delegate_depth.saturating_add(1),
            max_delegate_depth: self.max_delegate_depth,
        })
    }
}

/// A caller-resolved runtime for executing one persisted script.
///
/// This is an execution mechanism rather than a model-visible parameter. An
/// application can prepare a deterministic language environment, then inject
/// the resolved executable through [`ToolContext`]. Tools must not expose the
/// executable or environment map in their JSON schema.
#[derive(Clone, PartialEq, Eq)]
pub struct ScriptExecutionProfile {
    /// Stable, content-derived identity recorded in tool metadata.
    pub id: String,
    /// Normalized language this profile can execute, such as `python`.
    pub language: String,
    /// Resolved executable path or backend-visible executable name.
    pub program: std::path::PathBuf,
    /// Arguments inserted before the relative script path.
    pub args_prefix: Vec<String>,
    /// Environment supplied only to the sandboxed child process.
    pub env: HashMap<String, String>,
    /// Runtime files that the sandbox must be allowed to read.
    pub read_only_paths: Vec<std::path::PathBuf>,
}

impl std::fmt::Debug for ScriptExecutionProfile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScriptExecutionProfile")
            .field("id", &self.id)
            .field("language", &self.language)
            .field("program", &self.program)
            .field("args_prefix", &self.args_prefix)
            .field("environment_keys", &self.env.keys().collect::<Vec<_>>())
            .field("read_only_paths", &self.read_only_paths)
            .finish()
    }
}

impl ScriptExecutionProfile {
    pub fn new(
        id: impl Into<String>,
        language: impl Into<String>,
        program: impl Into<std::path::PathBuf>,
    ) -> Self {
        Self {
            id: id.into(),
            language: language.into(),
            program: program.into(),
            args_prefix: Vec::new(),
            env: HashMap::new(),
            read_only_paths: Vec::new(),
        }
    }

    pub fn with_arg_prefix(mut self, argument: impl Into<String>) -> Self {
        self.args_prefix.push(argument.into());
        self
    }

    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(key.into(), value.into());
        self
    }

    pub fn with_read_only_path(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        self.read_only_paths.push(path.into());
        self
    }
}

/// Resolves an application-owned runtime for persisted scripts.
///
/// Implementations may lazily provision a locked environment. The framework
/// owns invocation and sandboxing; applications own interpreter and package
/// policy. Returning `None` preserves the built-in language executable.
pub trait ScriptExecutionProfileResolver: Send + Sync {
    fn resolve<'a>(
        &'a self,
        language: &'a str,
    ) -> BoxFuture<'a, Result<Option<Arc<ScriptExecutionProfile>>>>;
}

/// Identity and lineage of one dispatched Subagent attempt.
///
/// Value-carried through [`ExternalRunContext`] so tools executing inside a
/// Subagent know who they are, who dispatched them, and where they sit in the
/// dispatch tree — without holding agent handles. All fields are `Option`;
/// a context with `subagent_lineage: None` belongs to a primary agent.
#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct SubagentLineage {
    /// Role name of this Subagent (own identity).
    pub agent_name: Option<String>,
    /// Own execution id for this attempt (self-contained addressing).
    pub execution_id: Option<String>,
    /// Own application run id, when dispatched inside a formal run.
    pub run_id: Option<String>,
    /// Name of the dispatching parent agent.
    pub parent_agent: Option<String>,
    /// Execution id of the parent's current attempt, when the parent is
    /// itself a dispatched Subagent. Lets the default uplink steer the
    /// parent's active turn instead of only emitting an event.
    pub parent_execution_id: Option<String>,
    /// 原派发工具调用的call_id，由实际ToolContext直接传递；与展示event_id
    /// 独立。独立嵌入/正式图没有该来源时保持None，不能从全局索引猜测。
    pub parent_tool_call_id: Option<String>,
    /// Stable framework event id of the parent tool-start event that created
    /// this child dispatch, when the parent is itself envelope-observed.
    pub parent_event_id: Option<String>,
    /// Canonical dispatch-tree path (`root/<child>/<grandchild>`). Stable
    /// across attempts of one logical tree; assigned at dispatch time.
    pub agent_path: Option<String>,
    /// Task-graph task id this attempt executes, when dispatched by a
    /// revisioned task runtime.
    pub task_id: Option<String>,
    /// Attempt number within the task (1-based).
    pub attempt: Option<u32>,
    /// Revision of the task-graph plan this attempt belongs to.
    pub plan_revision: Option<u64>,
}

/// Where one uplink message is heading.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SubagentUplinkTarget {
    /// The dispatching parent (an agent, or an application run driver).
    Parent {
        /// Intent: informational report vs blocking clarification request.
        kind: SubagentUplinkKind,
        /// Message body (already bounded by the calling tool).
        text: String,
    },
    /// A sibling in the same dispatch graph. Delivery is queue-only: the
    /// message steers the sibling's active turn at its next model boundary
    /// and never starts a new one.
    Sibling {
        to: SubagentPeerAddress,
        text: String,
    },
}

/// How a sibling peer is addressed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SubagentPeerAddress {
    /// A currently active attempt — deliverable by the shared control plane
    /// (live steer).
    ByExecutionId(String),
    /// A task in the same graph that has no live attempt yet. The framework
    /// default sink cannot resolve the next attempt number, so delivery
    /// requires an application sink that owns attempt scheduling (e.g.
    /// queue-for-next-attempt).
    ByTaskId(String),
}

/// Intent of a parent-directed uplink message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubagentUplinkKind {
    /// Non-blocking informational report; the sending attempt keeps running.
    Report,
    /// Blocking request for clarification. The sender does NOT wait — the
    /// host decides (pause the run, answer via guidance, or ignore) while
    /// the attempt continues with its best-effort work.
    Escalate,
}

/// One message from a running Subagent toward its parent or a sibling.
#[derive(Clone, Debug)]
pub struct SubagentUplinkMessage {
    /// Sender identity captured from the dispatching runtime context.
    pub from: SubagentLineage,
    /// Where the message goes and what it says.
    pub target: SubagentUplinkTarget,
}

/// Bounded acknowledgment for one uplink message. Infallible by design:
/// delivery problems are reported through `accepted`/`status` so calling
/// tools can turn them into model-visible results instead of errors.
#[derive(Clone, Debug)]
pub struct SubagentUplinkReceipt {
    pub accepted: bool,
    /// Machine-readable disposition, e.g. `event_emitted`, `parent_steered`,
    /// `delivered_to_sibling`, `no_parent`, `sibling_not_active`, `rejected`.
    pub status: String,
    pub detail: String,
}

/// Uplink channel installed by the dispatcher into a Subagent's
/// [`ExternalRunContext`]. Mirrors the `TraceSinkFn` injection pattern: the
/// framework provides a default sink (event bus + control-registry steer) and
/// applications may install their own (journal, pause policy, surface
/// notification) before dispatch.
pub type SubagentUplinkFn = std::sync::Arc<
    dyn Fn(SubagentUplinkMessage) -> futures::future::BoxFuture<'static, SubagentUplinkReceipt>
        + Send
        + Sync,
>;

/// 本次宿主调用绑定的委派行为。实现捕获原业务 owner；框架只消费合同，
/// 不读取产品表、全局焦点或保活 guard 中的服务。
///
/// `definition` 是实际选中 registration 的完整定义。准入在 factory、隔离和
/// 模型副作用前执行，返回子调用自己的绑定。后台接纳不表示执行已结算。
pub trait DelegationScope: Send + Sync {
    fn admit<'a>(
        &'a self,
        definition: &'a serde_json::Value,
        child: &'a ExternalRunContext,
    ) -> BoxFuture<'a, Result<Arc<dyn DelegationScope>>>;

    /// 在原future创建实际模型/工具工作前安装本调用的HITL等宿主作用域。
    /// 默认透传；具体执行结果由调用者以原类型保留，不经JSON转换。
    fn scope_execution<'a>(
        &'a self,
        _child: &'a ExternalRunContext,
        future: BoxFuture<'a, Result<()>>,
    ) -> BoxFuture<'a, Result<()>> {
        future
    }

    /// 子调用的工具作用域；不借用父前台的 task-local/responder。
    fn tool_execution_scope(&self) -> Option<Arc<dyn ToolExecutionScope>> {
        None
    }

    /// 暴露实际执行 Agent 的中立调用能力。宿主若保留它应使用 Weak，
    /// 避免子 Agent 的工具 scope 与其原 Agent 形成保活循环。
    fn agent_ready<'a>(
        &'a self,
        _child: &'a ExternalRunContext,
        _agent: &'a Arc<dyn crate::agent::Agent>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    /// 保存实际调用输入。成功后即使 factory 未启动模型，也必须有失败结算。
    fn started<'a>(
        &'a self,
        _child: &'a ExternalRunContext,
        _input: &'a serde_json::Value,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    /// 原物理执行结算后保存调用结果。失败必须保留，不能制造成功。
    fn settled<'a>(
        &'a self,
        _child: &'a ExternalRunContext,
        _outcome: &'a serde_json::Value,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }
}

#[derive(Clone, Default)]
pub struct ExternalRunContext {
    /// 只属于这次调用的宿主委派绑定，不是可读服务容器。
    pub delegation_scope: Option<Arc<dyn DelegationScope>>,
    /// 可继续工作的子 Agent 会话身份，与每次 execution 身份分开。
    pub agent_session_id: Option<String>,
    /// 子会话的原父上下文；不随 GUI 焦点变化。
    pub parent_conversation_id: Option<String>,
    pub parent_turn_id: Option<String>,
    pub parent_message_id: Option<String>,
    /// 显式继续已有子会话；宿主必须核对原持久目标存在。
    pub agent_session_resume: bool,
    /// 当前会话标识，跨主 agent/subagent 保持稳定。
    pub conversation_id: Option<String>,
    /// 当前应用层正式 run 标识。普通对话 turn 尚未创建任务 run 时为 None。
    pub run_id: Option<String>,
    /// 当前用户输入/agent turn 的稳定标识。
    pub turn_id: Option<String>,
    /// 当前 run 内的一次具体执行标识。
    ///
    /// `None` 表示只有 run 级上下文。设置后，subagent / tool trace 应使用它
    /// 作为前端可见执行记录的稳定 id，而不是再临时分配一套 dispatch id。
    pub execution_id: Option<String>,
    /// 隔离资源的稳定标识，可跨同一逻辑任务的多次执行尝试复用。
    ///
    /// 与 `execution_id` 不同，此字段不表示一次具体执行，也不用于事件关联。
    /// Worktree / workspace 等隔离资源可优先使用它来避免重试时重复创建。
    pub isolation_id: Option<String>,
    /// 触发本次 run 的消息 id（chat 场景下 = message_key，用于把 subagent
    /// 执行流钉到聊天流里对应的消息区块上）。`None` = 非 chat 路径（cron 等）。
    pub message_id: Option<String>,
    /// 当前 run 的取消令牌。
    pub cancel: Option<std::sync::Arc<tokio_util::sync::CancellationToken>>,
    /// Subagent trace 事件回传通道。
    pub trace_sink: Option<TraceSinkFn>,
    /// Nested delegation policy to propagate into tools such as `agent_tool`.
    pub delegation_policy: Option<NestedDelegationPolicy>,
    /// Opaque resources retained across main Agent, subagent, and tool spawns.
    pub resource_guards: Vec<InvocationResourceGuard>,
    /// Identity/lineage of the dispatched Subagent attempt this context
    /// belongs to. `None` for primary agent invocations.
    pub subagent_lineage: Option<SubagentLineage>,
    /// Uplink channel for Subagent→parent / Subagent→sibling messaging,
    /// installed by the dispatcher. `None` means no uplink is wired; message
    /// tools must report unavailable instead of silently dropping.
    pub uplink: Option<SubagentUplinkFn>,
}

impl std::fmt::Debug for ExternalRunContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExternalRunContext")
            .field("has_delegation_scope", &self.delegation_scope.is_some())
            .field("agent_session_id", &self.agent_session_id)
            .field("conversation_id", &self.conversation_id)
            .field("run_id", &self.run_id)
            .field("turn_id", &self.turn_id)
            .field("execution_id", &self.execution_id)
            .field("isolation_id", &self.isolation_id)
            .field("message_id", &self.message_id)
            .field(
                "cancel",
                &self.cancel.as_ref().map(|_| "<CancellationToken>"),
            )
            .field("trace_sink", &self.trace_sink.as_ref().map(|_| "<sink>"))
            .field("delegation_policy", &self.delegation_policy)
            .field("resource_guard_count", &self.resource_guards.len())
            .field("resource_guards", &self.resource_guards)
            .field("subagent_lineage", &self.subagent_lineage)
            .field("uplink", &self.uplink.as_ref().map(|_| "<uplink>"))
            .finish()
    }
}

/// Optional host scope around a selected tool's original lazy execution.
///
/// The scope is a value of one invocation, not a service registry. It may
/// validate that invocation and install host task-local state only while the
/// original future is polled. It grants no new execution or approval authority.
pub trait ToolExecutionScope: Send + Sync {
    /// 本次调用已捕获的持久执行作用域。只传入原始数据库绑定，不依赖任务局部状态。
    /// 独立宿主未配置持久化时保持原行为。
    fn model_execution_scope(&self) -> Option<crate::execution::ExecutionScope> {
        None
    }

    /// Receive the original managed transcript producer's live session identity.
    fn pin_conversation_authority(
        &self,
        _authority: &crate::memory::ConversationProjectionAuthority,
    ) -> Result<()> {
        Ok(())
    }

    /// Return this invocation's stable host-owned permission session identity.
    /// The authority is pinned by the framework's original successful managed
    /// transcript producer. This synchronous callback must not perform I/O or
    /// infer services from opaque guards. None preserves standalone behavior;
    /// errors and empty explicit identities reject before permission effects.
    fn permission_scope_id(
        &self,
        _context: &ToolContext,
        _authority: Option<&crate::memory::ConversationProjectionAuthority>,
    ) -> Result<Option<String>> {
        Ok(None)
    }

    /// Resolve an artifact reference for a bounded read through this exact
    /// invocation owner. `None` preserves independent-host behavior; a host
    /// with an active verified package should return an error for an unknown
    /// path so the caller cannot fall back to a stale source location.
    fn resolve_artifact<'a>(
        &'a self,
        _context: &'a ToolContext,
        _original_path: &'a std::path::Path,
        _expected_sha256: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<ArtifactReadResolution>>> {
        Box::pin(async { Ok(None) })
    }

    /// Observe one original tool stream chunk before the framework publishes
    /// it to other consumers. Persistence errors are observation failures:
    /// the host must preserve its own incomplete-capture fact, while the
    /// framework continues to supervise the physical tool and its real result.
    fn stream_output<'a>(
        &'a self,
        _context: &'a ToolContext,
        _channel: ToolOutputChannel,
        _chunk: &'a str,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    /// 在实际工具调用前为本次物理尝试取得可选资源。首次尝试编号为 0，
    /// 每次重试独立申请。缓存命中不会进入此处。默认不获取额外资源。
    /// capabilities 取自本次已选定工具的 [`Tool::capabilities`]。
    /// 宿主可据此区分读写，不能用请求参数或同名工具替代原实例的声明。
    ///
    /// 等待可以被取消或超时，不得在这里记录已开始或产生工具副作用。
    /// 返回的 guard 只追加到本次尝试的上下文，供 `before_effect` 和工具
    /// 使用。派生的阻塞或异步生产者应克隆该上下文的资源并保留到物理结束。
    /// 此回调不授予权限，也不替代原工具准入和宿主的持久化检查。
    fn acquire_effect<'a>(
        &'a self,
        _context: &'a ToolContext,
        _invocation: &'a crate::agent::ToolInvocation,
        _attempt: usize,
        _capabilities: ToolCapabilities,
    ) -> BoxFuture<'a, Result<Option<InvocationResourceGuard>>> {
        Box::pin(async { Ok(None) })
    }

    /// Await the host's durable admission for this final invocation before a
    /// physical attempt can call the selected tool. The manager has already
    /// validated input, permissions and permits; cached results do not enter
    /// this callback. Independent hosts keep their original behavior.
    fn before_effect<'a>(
        &'a self,
        _context: &'a ToolContext,
        _invocation: &'a crate::agent::ToolInvocation,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Save the final logical tool result through this invocation's original
    /// host owner before the Agent consumes it or publishes its notification.
    /// This runs after policy, retries, hooks, guards and output budgeting,
    /// including cached and rejected calls that never entered `before_effect`.
    /// The context carries the final requested/effective invocation. A physical
    /// execution whose closure remains unknown does not enter this callback.
    ///
    /// Returning an error stops result delivery; it does not authorize another
    /// tool attempt or roll back external effects. Independent hosts retain
    /// their existing behavior through this no-op default.
    fn terminal_result<'a>(
        &'a self,
        _context: &'a ToolContext,
        _result: &'a ToolResult,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn scope<'a>(
        &'a self,
        context: &'a ToolContext,
        future: BoxFuture<'a, Result<ToolResult>>,
    ) -> BoxFuture<'a, Result<ToolResult>>;
}

/// 运行时上下文，工具执行时由 ExecuteStage 注入。
///
/// 可选字段的 `None` 保留原行为；能力上界只收窄，资源 guard 继续持有原生命周期。
/// 工具 override `Tool::execute_with_context` 时可读取这些字段。
///
/// `cancel` / `trace_sink` 由应用层经 [`ExternalRunContext`] 注入 subagent，
/// 再由 pipeline 填入此处——这是一条跨 `tokio::spawn` 安全的值传递通路（替代会跨
/// spawn 断裂的 task_local）。
#[derive(Clone, Default)]
pub struct ToolContext {
    /// 只属于这次调用的宿主委派绑定，不是可读服务容器。
    pub delegation_scope: Option<Arc<dyn DelegationScope>>,
    /// 可继续工作的子 Agent 会话身份，与每次 execution 身份分开。
    pub agent_session_id: Option<String>,
    /// 子会话的原父上下文；不随 GUI 焦点变化。
    pub parent_conversation_id: Option<String>,
    pub parent_turn_id: Option<String>,
    pub parent_message_id: Option<String>,
    /// 显式继续已有子会话；宿主必须核对原持久目标存在。
    pub agent_session_resume: bool,
    /// Host-selected scope for the original invocation. Independent tools may
    /// ignore it; scoped host tools explicitly wrap their own execution future.
    pub tool_execution_scope: Option<Arc<dyn ToolExecutionScope>>,
    /// Final invocation after policy/HITL rewrites. This belongs only to the
    /// current tool call; child invocations build their own canonical value.
    pub canonical_invocation: Option<Arc<crate::agent::ToolInvocation>>,
    /// 会话绑定的默认工作目录（通常是 worktree 路径）。
    /// None = 回退进程 `current_dir`。
    pub working_dir: Option<std::path::PathBuf>,
    /// 会话标识（透传给 trace/audit）。
    pub conversation_id: Option<String>,
    /// 当前 run 标识（透传给 trace/audit）。
    pub run_id: Option<String>,
    /// 当前用户输入/agent turn 标识。
    pub turn_id: Option<String>,
    /// 触发当前工具调用的消息标识。Chat 场景用于把工具派生的执行流绑定到
    /// 正确的消息区块；非 Chat 路径为 `None`。
    pub message_id: Option<String>,
    /// 当前 run 内的一次具体执行标识。
    pub execution_id: Option<String>,
    /// Stable identity for this logical tool call and all of its retry attempts.
    pub call_id: Option<String>,
    /// Permission authority receipt for this exact final tool invocation.
    ///
    /// The receipt is invocation-local and must not be retained by a shared
    /// tool implementation.  Effectful tools may require it after their own
    /// command/resource policy has classified the effective operation.
    pub approval_receipt: Option<permission::ToolApprovalReceipt>,
    /// Optional effect observer bound by the caller to this exact trace run
    /// and tool call. A shared tool must not retain it across invocations.
    pub effect_sink: Option<ToolEffectSinkFn>,
    /// User message that triggered the current turn. Delegation tools forward
    /// this typed value so binary attachments remain intact.
    pub active_message: Option<crate::llm::types::Message>,
    /// Optional application-selected root and retention policy for complete
    /// tool-output artifacts. Streaming tools should use this instead of
    /// retaining unbounded output in memory.
    pub output_artifacts: Option<artifact::ToolOutputArtifactConfig>,
    /// Invocation-scoped schema visibility shared with `tool_search`.
    pub tool_visibility: Option<std::sync::Arc<ToolVisibilityState>>,
    /// 原执行快照已经求值的能力上界；后代只能继续收窄。
    pub tool_access: Option<ToolAccess>,
    /// Application-resolved runtime for a persisted script execution.
    ///
    /// This value is intentionally absent from model-visible tool parameters.
    /// `run_code` applies it only when `script_path` is used and its normalized
    /// language matches the tool call.
    pub script_execution_profile: Option<std::sync::Arc<ScriptExecutionProfile>>,
    /// 可选原生资源准入能力。这里只传引用，已获取 guard 只属于单次物理 command。
    pub native_execution_admission: Option<Arc<dyn NativeExecutionResourceAdmission>>,
    /// 跨 spawn 安全的取消令牌（值传递，非 task_local）。
    pub cancel: Option<std::sync::Arc<tokio_util::sync::CancellationToken>>,
    /// 跨 spawn 安全的 trace 回传（值传递）。
    pub trace_sink: Option<TraceSinkFn>,
    /// Nested delegation policy for LLM-callable dispatch tools.
    pub delegation_policy: Option<NestedDelegationPolicy>,
    /// Opaque invocation resources. Tools may clone and retain these guards
    /// when work crosses an internal spawn or blocking boundary.
    pub resource_guards: Vec<InvocationResourceGuard>,
    /// Identity/lineage of the Subagent attempt invoking this tool.
    /// `None` when a primary agent invokes the tool.
    pub subagent_lineage: Option<SubagentLineage>,
    /// Uplink channel for Subagent→parent / Subagent→sibling messaging.
    /// `None` when the invocation has no uplink wired.
    pub uplink: Option<SubagentUplinkFn>,
}

impl std::fmt::Debug for ToolContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolContext")
            .field(
                "has_canonical_invocation",
                &self.canonical_invocation.is_some(),
            )
            .field("has_delegation_scope", &self.delegation_scope.is_some())
            .field("agent_session_id", &self.agent_session_id)
            .field(
                "has_tool_execution_scope",
                &self.tool_execution_scope.is_some(),
            )
            .field("working_dir", &self.working_dir)
            .field("conversation_id", &self.conversation_id)
            .field("run_id", &self.run_id)
            .field("turn_id", &self.turn_id)
            .field("message_id", &self.message_id)
            .field("execution_id", &self.execution_id)
            .field("call_id", &self.call_id)
            .field(
                "approval_receipt",
                &self
                    .approval_receipt
                    .as_ref()
                    .map(|receipt| receipt.tool_name()),
            )
            .field("effect_sink", &self.effect_sink.as_ref().map(|_| "<sink>"))
            .field("has_active_message", &self.active_message.is_some())
            .field("output_artifacts", &self.output_artifacts)
            .field("tool_access", &self.tool_access)
            .field(
                "native_execution_admission",
                &self
                    .native_execution_admission
                    .as_ref()
                    .map(|_| "<provider>"),
            )
            .field(
                "visible_tool_count",
                &self
                    .tool_visibility
                    .as_ref()
                    .map(|visibility| visibility.visible_names().len()),
            )
            .field(
                "script_execution_profile",
                &self
                    .script_execution_profile
                    .as_ref()
                    .map(|profile| profile.id.as_str()),
            )
            .field(
                "cancel",
                &self.cancel.as_ref().map(|_| "<CancellationToken>"),
            )
            .field("trace_sink", &self.trace_sink.as_ref().map(|_| "<sink>"))
            .field("delegation_policy", &self.delegation_policy)
            .field("resource_guard_count", &self.resource_guards.len())
            .field("resource_guards", &self.resource_guards)
            .field("subagent_lineage", &self.subagent_lineage)
            .field("uplink", &self.uplink.as_ref().map(|_| "<uplink>"))
            .finish()
    }
}

/// Mutable per-invocation tool visibility without duplicating the tool registry.
#[derive(Debug)]
pub struct ToolVisibilityState {
    available: std::collections::HashSet<String>,
    eligible: std::sync::RwLock<std::collections::HashSet<String>>,
    visible: std::sync::RwLock<std::collections::HashSet<String>>,
}

impl ToolVisibilityState {
    pub fn new(
        eligible: std::collections::HashSet<String>,
        initial: std::collections::HashSet<String>,
    ) -> Self {
        Self::with_available(eligible.clone(), eligible, initial)
    }

    /// Build visibility with a wider activation catalog than the currently
    /// eligible policy surface. Product policy and skills may later promote
    /// names from `available` through [`Self::extend_eligibility_and_activate`].
    pub fn with_available(
        available: std::collections::HashSet<String>,
        eligible: std::collections::HashSet<String>,
        initial: std::collections::HashSet<String>,
    ) -> Self {
        let eligible = eligible
            .into_iter()
            .filter(|name| available.contains(name))
            .collect();
        let state = Self {
            available,
            eligible: std::sync::RwLock::new(eligible),
            visible: std::sync::RwLock::new(std::collections::HashSet::new()),
        };
        state.activate(initial);
        state
    }

    pub fn is_eligible(&self, name: &str) -> bool {
        self.eligible
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(name)
    }

    pub fn is_visible(&self, name: &str) -> bool {
        self.visible
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(name)
    }

    pub fn activate<I>(&self, names: I) -> Vec<String>
    where
        I: IntoIterator<Item = String>,
    {
        let eligible = self
            .eligible
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut visible = self
            .visible
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut activated = Vec::new();
        for name in names {
            if eligible.contains(&name) && visible.insert(name.clone()) {
                activated.push(name);
            }
        }
        activated.sort();
        activated
    }

    /// Extend the invocation policy and expose the promoted schemas together.
    pub fn extend_eligibility_and_activate<I>(&self, names: I) -> Vec<String>
    where
        I: IntoIterator<Item = String>,
    {
        let promoted = {
            let mut eligible = self
                .eligible
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            names
                .into_iter()
                .filter(|name| self.available.contains(name))
                .inspect(|name| {
                    eligible.insert(name.clone());
                })
                .collect::<Vec<_>>()
        };
        self.activate(promoted)
    }

    pub fn available_names(&self) -> Vec<String> {
        let mut names = self.available.iter().cloned().collect::<Vec<_>>();
        names.sort();
        names
    }

    pub fn visible_names(&self) -> Vec<String> {
        let mut names = self
            .visible
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .cloned()
            .collect::<Vec<_>>();
        names.sort();
        names
    }
}

impl ToolContext {
    /// 从当前工具调用复制原中立运行身份；不重新选择 owner 或读取保活资源。
    pub fn external_run_context(&self) -> ExternalRunContext {
        ExternalRunContext {
            delegation_scope: self.delegation_scope.clone(),
            agent_session_id: self.agent_session_id.clone(),
            parent_conversation_id: self.parent_conversation_id.clone(),
            parent_turn_id: self.parent_turn_id.clone(),
            parent_message_id: self.parent_message_id.clone(),
            agent_session_resume: self.agent_session_resume,
            conversation_id: self.conversation_id.clone(),
            run_id: self.run_id.clone(),
            turn_id: self.turn_id.clone(),
            execution_id: self.execution_id.clone(),
            isolation_id: None,
            message_id: self.message_id.clone(),
            cancel: self.cancel.clone(),
            trace_sink: self.trace_sink.clone(),
            delegation_policy: self.delegation_policy,
            resource_guards: self.resource_guards.clone(),
            subagent_lineage: self.subagent_lineage.clone(),
            uplink: self.uplink.clone(),
        }
    }

    /// 解析路径：有绑定且为相对路径则 join；绝对路径或无绑定则原样返回。
    pub fn resolve_path<'a>(
        &self,
        path: &'a std::path::Path,
    ) -> std::borrow::Cow<'a, std::path::Path> {
        match &self.working_dir {
            Some(base) if !path.is_absolute() => std::borrow::Cow::Owned(base.join(path)),
            _ => std::borrow::Cow::Borrowed(path),
        }
    }
}

#[cfg(test)]
mod tool_context_tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct DropCounter {
        drops: std::sync::Arc<AtomicUsize>,
        _secret: &'static str,
    }

    struct OtherResource;

    #[derive(PartialEq, Eq)]
    struct GuardIdentity {
        secret: &'static str,
        generation: u64,
    }

    #[derive(PartialEq, Eq)]
    struct OtherIdentity {
        generation: u64,
    }

    impl Drop for DropCounter {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn invocation_resource_guard_is_opaque_cloneable_and_redacted() {
        let drops = std::sync::Arc::new(AtomicUsize::new(0));
        let guard = InvocationResourceGuard::new(DropCounter {
            drops: std::sync::Arc::clone(&drops),
            _secret: "must-not-appear",
        });
        let retained = guard.clone();
        let guards = [guard.clone(), InvocationResourceGuard::new(OtherResource)];

        let debug = format!("{guard:?}");
        assert!(debug.contains("DropCounter"));
        assert!(!debug.contains("must-not-appear"));
        assert!(guard.retains::<DropCounter>());
        assert!(!guard.retains::<OtherResource>());
        assert_eq!(
            guards
                .iter()
                .filter(|candidate| candidate.retains::<DropCounter>())
                .count(),
            1
        );
        assert!(!format!("{guards:?}").contains("must-not-appear"));
        drop(guards);
        drop(guard);
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        drop(retained);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn identified_resource_guard_matches_exact_type_and_value_without_disclosure() {
        let drops = std::sync::Arc::new(AtomicUsize::new(0));
        let guard = InvocationResourceGuard::new_identified(
            DropCounter {
                drops: std::sync::Arc::clone(&drops),
                _secret: "resource-secret",
            },
            GuardIdentity {
                secret: "identity-secret",
                generation: 7,
            },
        );
        let retained = guard.clone();

        assert!(guard.retains::<DropCounter>());
        assert!(guard.matches_identity(&GuardIdentity {
            secret: "identity-secret",
            generation: 7,
        }));
        assert!(!guard.matches_identity(&GuardIdentity {
            secret: "identity-secret",
            generation: 8,
        }));
        assert!(!guard.matches_identity(&OtherIdentity { generation: 7 }));
        assert!(
            !InvocationResourceGuard::new(OtherResource).matches_identity(&GuardIdentity {
                secret: "identity-secret",
                generation: 7,
            })
        );
        assert!(retained.matches_identity(&GuardIdentity {
            secret: "identity-secret",
            generation: 7,
        }));

        let debug = format!("{guard:?}");
        assert!(debug.contains("has_identity: true"));
        assert!(!debug.contains("resource-secret"));
        assert!(!debug.contains("identity-secret"));
        assert!(!debug.contains("generation"));
        drop(guard);
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        drop(retained);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn test_default_is_all_none() {
        let ctx = ToolContext::default();
        assert!(ctx.working_dir.is_none());
        assert!(ctx.conversation_id.is_none());
        assert!(ctx.run_id.is_none());
        assert!(ctx.message_id.is_none());
        assert!(ctx.delegation_policy.is_none());
        assert!(ctx.resource_guards.is_empty());
    }

    #[test]
    fn test_effect_without_exact_count_keeps_unknown_distinct_from_zero()
    -> std::result::Result<(), serde_json::Error> {
        let effect: ToolEffect = serde_json::from_value(serde_json::json!({
            "effect": "test_run",
            "command": "cargo test",
            "passed": false
        }))?;
        assert!(matches!(
            effect,
            ToolEffect::TestRun {
                failure_count: None,
                ..
            }
        ));
        Ok(())
    }

    #[test]
    fn permanent_and_partial_failures_cannot_be_made_automatically_retryable() {
        let permanent = ToolFailure::new(ToolFailureCategory::Permanent).retryable();
        let partial = ToolFailure::new(ToolFailureCategory::PartialSideEffect)
            .with_idempotency_key("call-1")
            .retryable();

        assert!(!permanent.allows_automatic_retry());
        assert!(!partial.allows_automatic_retry());
        let uncertain = ToolFailure::new(ToolFailureCategory::Transient)
            .with_idempotency_key("key")
            .with_side_effect(ToolSideEffect::Possible)
            .retryable();
        assert!(!uncertain.allows_automatic_retry());
    }

    // ── stage4 P4.1: cache_user_id single-source ────────────────────────────
    // The external cache_user_id channel (ExternalRunContext.cache_user_id +
    // ToolContext.cache_user_id) was dead — no tool ever read ToolContext's
    // field. Removed in favor of the single config source. These compile-time
    // assertions guard the removal: both structs must construct without it.

    #[test]
    fn external_run_context_constructs_without_cache_user_id() {
        let _ctx = ExternalRunContext {
            delegation_scope: None,
            agent_session_id: None,
            parent_conversation_id: None,
            parent_turn_id: None,
            parent_message_id: None,
            agent_session_resume: false,

            conversation_id: Some("conv-1".to_string()),
            run_id: Some("run-1".to_string()),
            turn_id: Some("turn-1".to_string()),
            execution_id: None,
            isolation_id: None,
            message_id: None,
            cancel: None,
            trace_sink: None,
            delegation_policy: None,
            resource_guards: Vec::new(),
            subagent_lineage: None,
            uplink: None,
            // No cache_user_id field — if it still exists, this fails to compile.
        };
    }

    #[test]
    fn tool_context_constructs_without_cache_user_id() {
        let _ctx = ToolContext {
            delegation_scope: None,
            agent_session_id: None,
            parent_conversation_id: None,
            parent_turn_id: None,
            parent_message_id: None,
            agent_session_resume: false,

            tool_execution_scope: None,
            canonical_invocation: None,
            working_dir: None,
            conversation_id: None,
            run_id: None,
            turn_id: None,
            message_id: None,
            execution_id: None,
            call_id: None,
            approval_receipt: None,
            effect_sink: None,
            output_artifacts: None,
            tool_visibility: None,
            tool_access: None,
            script_execution_profile: None,
            native_execution_admission: None,
            cancel: None,
            trace_sink: None,
            delegation_policy: None,
            active_message: None,
            resource_guards: Vec::new(),
            subagent_lineage: None,
            uplink: None,
            // No cache_user_id field — if it still exists, this fails to compile.
        };
    }

    #[test]
    fn test_new_sets_fields() {
        let ctx = ToolContext {
            working_dir: Some(PathBuf::from("/tmp/wt")),
            conversation_id: Some("conv-1".into()),
            run_id: Some("run-1".into()),
            ..Default::default()
        };
        assert_eq!(
            ctx.working_dir.as_deref(),
            Some(std::path::Path::new("/tmp/wt"))
        );
        assert_eq!(ctx.conversation_id.as_deref(), Some("conv-1"));
        assert_eq!(ctx.run_id.as_deref(), Some("run-1"));
    }

    #[test]
    fn test_resolve_path_relative_joins() {
        let ctx = ToolContext {
            working_dir: Some(PathBuf::from("/repo/wt")),
            ..Default::default()
        };
        let resolved = ctx.resolve_path(std::path::Path::new("src/main.rs"));
        assert_eq!(
            resolved.as_ref(),
            std::path::Path::new("/repo/wt/src/main.rs")
        );
    }

    #[test]
    fn test_resolve_path_absolute_not_joined() {
        let ctx = ToolContext {
            working_dir: Some(PathBuf::from("/repo/wt")),
            ..Default::default()
        };
        let resolved = ctx.resolve_path(std::path::Path::new("/etc/hosts"));
        assert_eq!(resolved.as_ref(), std::path::Path::new("/etc/hosts"));
    }

    #[test]
    fn test_resolve_path_no_working_dir_passthrough() {
        let ctx = ToolContext::default();
        let resolved = ctx.resolve_path(std::path::Path::new("a/b"));
        assert_eq!(resolved.as_ref(), std::path::Path::new("a/b"));
    }

    #[test]
    fn visibility_can_promote_available_policy_names() {
        let state = ToolVisibilityState::with_available(
            ["tool_search", "git_status", "git_commit"]
                .into_iter()
                .map(str::to_string)
                .collect(),
            ["tool_search", "git_status"]
                .into_iter()
                .map(str::to_string)
                .collect(),
            ["tool_search", "git_commit"]
                .into_iter()
                .map(str::to_string)
                .collect(),
        );

        assert!(state.is_visible("tool_search"));
        assert!(!state.is_visible("git_commit"));
        assert_eq!(
            state.extend_eligibility_and_activate(["git_commit".to_string()]),
            vec!["git_commit"]
        );
        assert!(state.is_eligible("git_commit"));
        assert!(state.is_visible("git_commit"));
    }

    #[test]
    fn cancelled_mutation_reports_possible_side_effect() {
        let error = ReactError::from(ToolError::Cancelled("git_branch".to_string()));
        let failure = ToolFailure::from_error(&error, true);

        assert_eq!(failure.category, ToolFailureCategory::Cancelled);
        assert_eq!(failure.side_effect, ToolSideEffect::Possible);
        assert_eq!(failure.recovery, ToolRecoveryAction::VerifyThenRetry);
        assert!(!failure.allows_automatic_retry());
    }
}

#[cfg(test)]
mod remote_failure_tests {
    use super::*;

    #[test]
    fn remote_failure_preserves_facts_and_only_narrows_effect_recovery() {
        let expected = ToolFailure::new(ToolFailureCategory::Transient)
            .retryable()
            .with_retry_after(1_234)
            .with_postcondition("read response");
        let error = ReactError::from(ToolError::RemoteFailure {
            tool: "web_search".to_string(),
            message: "rate limited".to_string(),
            http_status: Some(429),
            failure: Box::new(expected.clone()),
        });
        assert_eq!(ToolFailure::from_error(&error, false), expected);
        let narrowed = ToolFailure::from_error(&error, true);
        assert_eq!(narrowed.side_effect, ToolSideEffect::Possible);
        assert_eq!(narrowed.retry_after_ms, Some(1_234));
        assert!(!narrowed.allows_automatic_retry());

        let confirmed = ReactError::from(ToolError::RemoteFailure {
            tool: "remote_write".to_string(),
            message: "response lost after commit".to_string(),
            http_status: None,
            failure: Box::new(expected.with_side_effect(ToolSideEffect::Confirmed)),
        });
        let narrowed = ToolFailure::from_error(&confirmed, true);
        assert_eq!(narrowed.side_effect, ToolSideEffect::Confirmed);
        assert!(!narrowed.allows_automatic_retry());
    }

    #[test]
    fn agent_cancellation_keeps_cancelled_category_and_legacy_errors_stay_permanent() {
        for error in [
            ReactError::from(crate::error::AgentError::Cancelled("stopped".to_string())),
            ReactError::from(crate::error::AgentError::Interrupted),
        ] {
            let failure = ToolFailure::from_error(&error, false);
            assert_eq!(failure.category, ToolFailureCategory::Cancelled);
            assert_eq!(failure.recovery, ToolRecoveryAction::Stop);
            assert!(!failure.allows_automatic_retry());
        }
        let legacy = ReactError::from(ToolError::ExecutionFailed {
            tool: "web_search".to_string(),
            message: "HTTP429 words are not a typed cause".to_string(),
        });
        assert_eq!(
            ToolFailure::from_error(&legacy, false).category,
            ToolFailureCategory::Permanent
        );
    }
}

#[cfg(test)]
mod exempt_from_batch_timeout_tests {
    use super::*;

    /// A tool that does NOT override `exempt_from_batch_timeout`. Verifies the
    /// trait default is `false` (subject to the batch timeout like all ordinary
    /// tools). Guards against accidental default flip.
    struct OrdinaryTool;

    impl Tool for OrdinaryTool {
        fn name(&self) -> &str {
            "ordinary"
        }
        fn description(&self) -> &str {
            "test tool"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({})
        }
    }

    /// A tool that DOES override `exempt_from_batch_timeout -> true`, modeling
    /// long-running dispatch tools (agent_tool / delegate_readonly).
    struct LongRunningTool;

    impl Tool for LongRunningTool {
        fn name(&self) -> &str {
            "long_running"
        }
        fn description(&self) -> &str {
            "long-running dispatch tool"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({})
        }
        fn exempt_from_batch_timeout(&self) -> bool {
            true
        }
    }

    #[test]
    fn ordinary_tool_is_not_exempt_by_default() {
        let t = OrdinaryTool;
        assert!(
            !t.exempt_from_batch_timeout(),
            "default must be false — ordinary tools are subject to the batch timeout"
        );
    }

    #[test]
    fn long_running_tool_can_opt_into_exempt() {
        let t = LongRunningTool;
        assert!(
            t.exempt_from_batch_timeout(),
            "override -> true must be honored so long-running tools bypass the batch timeout"
        );
    }

    /// Trait-object dispatch: the exemption must be observable through
    /// `dyn Tool` (this is how `react_loop` reads it via `ToolManager::get_tool`).
    #[test]
    fn exemption_visible_through_dyn_trait_object() {
        let tools: Vec<Box<dyn Tool>> = vec![Box::new(OrdinaryTool), Box::new(LongRunningTool)];
        let ordinary = tools
            .iter()
            .find(|t| t.name() == "ordinary")
            .expect("ordinary tool present");
        let long_running = tools
            .iter()
            .find(|t| t.name() == "long_running")
            .expect("long_running tool present");
        assert!(!ordinary.exempt_from_batch_timeout());
        assert!(long_running.exempt_from_batch_timeout());
        assert!(long_running.manages_own_timeout());
    }
}

#[cfg(test)]
mod execute_with_context_tests {
    use super::*;

    /// A "legacy-style" tool that only implements `execute`. Verifies the
    /// trait's default `execute_with_context` delegates to `execute`
    /// regardless of the supplied context.
    struct LegacyTool;

    impl Tool for LegacyTool {
        fn name(&self) -> &str {
            "legacy"
        }
        fn description(&self) -> &str {
            "old-style tool, no context awareness"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}})
        }
        fn execute<'a>(&'a self, params: ToolParameters) -> BoxFuture<'a, Result<ToolResult>> {
            Box::pin(async move {
                let msg = format!(
                    "echo: {}",
                    params.get("x").and_then(|v| v.as_str()).unwrap_or("")
                );
                Ok(ToolResult::success(msg))
            })
        }
    }

    #[tokio::test]
    async fn test_default_delegates_to_execute_ignoring_ctx() {
        let tool = LegacyTool;
        // A non-default ctx that the default impl must ignore.
        let ctx = ToolContext {
            working_dir: Some(std::path::PathBuf::from("/wt")),
            conversation_id: Some("c".into()),
            run_id: Some("r".into()),
            ..Default::default()
        };
        let mut params = ToolParameters::new();
        params.insert("x".into(), serde_json::json!("hello"));
        let result = tool.execute_with_context(params, &ctx).await.unwrap();
        assert!(result.success, "expected success");
        assert_eq!(result.output, "echo: hello");
    }
}

#[cfg(test)]
mod tool_stream_event_contract_tests {
    use super::*;

    #[test]
    fn tool_stream_event_serde_round_trip_output_channels() {
        let events = vec![
            ToolStreamEvent::Progress {
                message: "running".into(),
                percent: Some(40),
            },
            ToolStreamEvent::Output {
                channel: ToolOutputChannel::Stdout,
                chunk: "hello 中文 🦀".into(),
            },
            ToolStreamEvent::Output {
                channel: ToolOutputChannel::Stderr,
                chunk: "warn\n".into(),
            },
            ToolStreamEvent::Output {
                channel: ToolOutputChannel::Log,
                chunk: "note".into(),
            },
            ToolStreamEvent::Complete(ToolResult::success("done").with_meta("exit_code", "0")),
        ];

        for event in events {
            let json = serde_json::to_string(&event).expect("serialize");
            let back: ToolStreamEvent = serde_json::from_str(&json).expect("deserialize");
            let again = serde_json::to_string(&back).expect("re-serialize");
            assert_eq!(json, again, "serde round-trip must be stable");
        }
    }

    #[test]
    fn tool_stream_event_json_uses_output_not_partial_output() {
        let event = ToolStreamEvent::Output {
            channel: ToolOutputChannel::Stdout,
            chunk: "x".into(),
        };
        let json = serde_json::to_value(&event).expect("to_value");
        assert_eq!(json["event_type"], "output");
        assert!(json.get("chunk").is_some() || json.get("channel").is_some());
        assert!(
            json.get("event_type").and_then(|v| v.as_str()) != Some("partial_output"),
            "PartialOutput variant must not exist"
        );
    }
}
