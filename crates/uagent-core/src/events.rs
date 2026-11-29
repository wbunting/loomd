use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Status of an individual agent tool call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolCallStatus {
    Pending,
    InProgress,
    Completed,
    Failed,
}

/// Kind of approval option presented by a provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalOptionKind {
    AllowOnce,
    AllowAlways,
    RejectOnce,
    RejectAlways,
}

/// One selectable option in an approval request.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalOption {
    pub id: String,
    pub label: String,
    pub kind: ApprovalOptionKind,
}

/// Interactive permission / approval request surfaced by a wrapped CLI.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalRequest {
    pub request_id: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_input: Option<Value>,
    pub options: Vec<ApprovalOption>,
}

/// User or policy decision sent back to a provider in response to an `ApprovalRequest`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum ApprovalDecision {
    AllowOnce {
        #[serde(skip_serializing_if = "Option::is_none")]
        option_id: Option<String>,
    },
    AllowSession {
        #[serde(skip_serializing_if = "Option::is_none")]
        option_id: Option<String>,
    },
    Deny {
        #[serde(skip_serializing_if = "Option::is_none")]
        option_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    Cancel,
}

/// Token & cost telemetry normalized across providers.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UsageStats {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
}

/// Rate-limit / quota status surfaced by subscription-backed CLIs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RateLimitInfo {
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Reason a turn terminated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    Cancelled,
    MaxTokens,
    Refusal,
    Error,
    Other(String),
}

/// Static + runtime capabilities reported by a driver.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DriverCapabilities {
    pub supports_streaming: bool,
    pub supports_thinking: bool,
    pub supports_approvals: bool,
    pub supports_cancel: bool,
    pub supports_session_resume: bool,
    pub supports_model_switch: bool,
}

/// Health-check record returned by `uagent providers`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderHealth {
    pub name: String,
    pub driver: String,
    pub binary: String,
    pub installed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Canonical streaming event emitted by all `ProviderDriver` implementations.
///
/// Serializes as clean NDJSON (`{"type":"text_delta","text":"..."}`) for headless
/// scripting and external UI integration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RuntimeEvent {
    SessionStarted {
        provider: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        native_session_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    TextDelta {
        text: String,
    },
    ThinkingDelta {
        text: String,
    },
    ToolCall {
        id: String,
        title: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
        status: ToolCallStatus,
        #[serde(skip_serializing_if = "Option::is_none")]
        input: Option<Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        output: Option<String>,
    },
    ApprovalRequested(ApprovalRequest),
    Usage(UsageStats),
    RateLimit(RateLimitInfo),
    Notice {
        level: String,
        message: String,
    },
    TurnCompleted {
        stop_reason: StopReason,
        #[serde(skip_serializing_if = "Option::is_none")]
        usage: Option<UsageStats>,
    },
    Error {
        message: String,
        fatal: bool,
    },
    /// Escape hatch preserving provider-specific payloads without stripping superpowers.
    ProviderExtension {
        provider: String,
        event_type: String,
        payload: Value,
    },
}
