use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::config::{ApprovalMode, ProviderConfig, ThinkingLevel};
use crate::error::{CoreError, Result};
use crate::events::{
    ApprovalDecision, DriverCapabilities, RuntimeEvent, SlashCommandInfo, UiDialogResponse,
};

/// Stdio MCP server specification injected into underlying harnesses (Claude, Codex, ACP).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpServerSpec {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// Model descriptor exposed by a provider.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_reasoning: Option<bool>,
}

/// Options supplied when spawning a provider session.
#[derive(Debug, Clone)]
pub struct SessionStartOptions {
    pub provider_name: String,
    pub cwd: PathBuf,
    pub approval: ApprovalMode,
    pub model: Option<String>,
    pub thinking_level: Option<ThinkingLevel>,
    pub resume_native_id: Option<String>,
    /// Ranked candidates must not silently substitute another model.
    pub require_model: bool,
    /// Keep the configured model across wrapped catalog changes, not just at startup.
    pub pin_model: bool,
    pub effort: Option<String>,
    /// Additional system-level context (e.g. Pi Agent Skills catalog and tool guidelines)
    /// injected into the underlying harness when supported.
    pub system_context: Option<String>,
    /// Additional stdio MCP servers (e.g. `loomd mcp-bridge` for bridged Pi extension tools)
    /// injected into the underlying harness when supported.
    pub mcp_servers: Vec<McpServerSpec>,
    /// Extra skill paths configured solely in `loomd` (forwarded to `pi --skill`).
    pub extra_pi_skills: Vec<PathBuf>,
    /// Extra prompt template paths configured solely in `loomd` (forwarded to `pi --prompt-template`).
    pub extra_pi_prompts: Vec<PathBuf>,
    /// Extra extension paths configured solely in `loomd` (forwarded to `pi --extension`).
    pub extra_pi_extensions: Vec<PathBuf>,
    /// Whether the caller continuously drains `events_rx` while idle (e.g. interactive TUI).
    /// Request/response callers (ACP server, `auto`, CLI) keep this `false` so unsolicited
    /// background runs (such as Pi monitors) do not buffer stale `TurnCompleted` events.
    pub emit_unsolicited_events: bool,
}

impl SessionStartOptions {
    #[must_use]
    pub fn new(
        provider_name: String,
        cwd: PathBuf,
        approval: ApprovalMode,
        model: Option<String>,
        resume_native_id: Option<String>,
    ) -> Self {
        Self {
            provider_name,
            cwd,
            approval,
            model,
            thinking_level: None,
            resume_native_id,
            require_model: false,
            pin_model: false,
            effort: None,
            system_context: None,
            mcp_servers: Vec::new(),
            extra_pi_skills: Vec::new(),
            extra_pi_prompts: Vec::new(),
            extra_pi_extensions: Vec::new(),
            emit_unsolicited_events: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PromptDispatch {
    Sent,
    CancelledBeforeSend,
}

/// Live, stateful session bound to an underlying agent CLI process.
#[async_trait]
pub trait DriverSession: Send + Sync + 'static {
    /// Logical provider name from `config.toml`.
    fn provider_name(&self) -> &str;

    /// Native session/thread ID reported by the underlying CLI, if available.
    fn native_session_id(&self) -> Option<String>;

    /// Active model identifier, if reported by the underlying CLI.
    fn current_model(&self) -> Option<String>;

    /// Capabilities supported by this session.
    fn capabilities(&self) -> DriverCapabilities;

    /// Send a user prompt turn to the active session.
    /// Events stream asynchronously via the channel returned by `ProviderDriver::start_session`.
    async fn send_prompt(&self, prompt: &str) -> Result<()>;

    /// Report whether the body was delivered. No turn events are emitted for
    /// CancelledBeforeSend; callers can retain one-shot context and reply directly.
    async fn dispatch_prompt(&self, prompt: &str) -> Result<PromptDispatch> {
        self.send_prompt(prompt).await?;
        Ok(PromptDispatch::Sent)
    }

    /// Wrapped drivers can register their enqueue/cancel ordering before outer hooks run.
    fn prompt_epoch(&self) -> Option<tokio::sync::watch::Receiver<u64>> {
        None
    }
    /// Synchronously invalidate any registered prompt dispatch that has not yet been sent.
    fn cancel_pending_prompt(&self) {}
    /// Register an asynchronous prompt dispatch synchronously before spawning it so
    /// the driver knows a requested turn is pending even before the future is polled.
    fn start_registered_prompt(
        self: Arc<Self>,
        prompt: String,
        registration: Option<tokio::sync::watch::Receiver<u64>>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<PromptDispatch>> + Send + 'static>>
    {
        Box::pin(async move { self.dispatch_registered(&prompt, registration).await })
    }
    async fn dispatch_registered(
        &self,
        prompt: &str,
        _registration: Option<tokio::sync::watch::Receiver<u64>>,
    ) -> Result<PromptDispatch> {
        self.dispatch_prompt(prompt).await
    }

    /// Request interruption/cancellation of the currently running turn.
    async fn interrupt(&self) -> Result<()>;

    /// Change the live tool policy. Implementations must update both native protocol
    /// settings (where available) and their handling of future permission requests.
    /// Apply an independent, process-local approval policy without provider I/O.
    /// False leaves policy unchanged and requires the serialized async setter.
    fn set_local_approval(&self, _mode: ApprovalMode) -> bool {
        false
    }
    /// Capture the ordering of a native write before releasing the session lock.
    /// Drivers with a local fast path must not commit over a later local policy.
    fn prepare_approval_write(
        self: Arc<Self>,
        mode: ApprovalMode,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'static>> {
        Box::pin(async move { self.set_approval_mode(mode).await })
    }
    async fn set_approval_mode(&self, _mode: ApprovalMode) -> Result<()> {
        Err(CoreError::Unsupported {
            provider: self.provider_name().to_owned(),
            operation: "set approval mode".to_owned(),
        })
    }

    /// Answer an interactive approval/permission request emitted via `RuntimeEvent::ApprovalRequested`.
    async fn respond_approval(&self, request_id: &str, decision: ApprovalDecision) -> Result<()>;

    /// Answer an interactive extension UI dialog emitted via `RuntimeEvent::UiDialogRequested`.
    async fn respond_ui_dialog(
        &self,
        _request_id: &str,
        _response: UiDialogResponse,
    ) -> Result<()> {
        Ok(())
    }

    /// Return slash commands advertised natively by the provider (e.g. Pi extension commands).
    async fn list_commands(&self) -> Result<Vec<SlashCommandInfo>> {
        Ok(Vec::new())
    }

    /// Switch the model inside the current session, if supported.
    async fn set_model(&self, model: &str) -> Result<()>;

    fn config_option_changes(&self) -> Option<tokio::sync::watch::Receiver<u64>> {
        None
    }

    /// Non-model ACP options supported by the active wrapped session.
    async fn config_options(&self) -> Result<Vec<serde_json::Value>> {
        Ok(Vec::new())
    }

    /// Metadata for an already-live client. Discovery is not authorization to
    /// dispatch a prompt or confirmation that a candidate is ready for handoff.
    async fn live_config_options(&self) -> Result<Vec<serde_json::Value>> {
        self.config_options().await
    }

    /// Options advertised for write validation. A protocol driver with a local
    /// catalog can validate recovery writes even when policy reconciliation fails.
    async fn config_options_for_write(&self) -> Result<Vec<serde_json::Value>> {
        self.config_options().await
    }

    /// Routers can validate an option outside the caller's write lock. Pin the
    /// child that advertised it so a failover cannot redirect the mutation.
    async fn prepare_option_target(&self, _id: &str) -> Result<Option<Arc<dyn DriverSession>>> {
        Ok(None)
    }
    async fn set_prepared_option(
        &self,
        _target: Option<Arc<dyn DriverSession>>,
        id: &str,
        value: &serde_json::Value,
    ) -> Result<()> {
        self.set_config_option(id, value).await
    }

    async fn set_config_option(&self, id: &str, _value: &serde_json::Value) -> Result<()> {
        Err(crate::error::CoreError::Protocol {
            provider: self.provider_name().to_owned(),
            message: format!("unsupported config option: {id}"),
        })
    }

    /// Return known/advertised models for this session, if available.
    async fn list_models(&self) -> Result<Vec<ModelInfo>> {
        Ok(Vec::new())
    }

    /// Active thinking/reasoning level reported by the underlying CLI, if available.
    fn current_thinking_level(&self) -> Option<ThinkingLevel> {
        None
    }

    /// Update the thinking/reasoning level for the current session, if supported.
    async fn set_thinking_level(&self, _level: ThinkingLevel) -> Result<()> {
        Ok(())
    }

    /// Return the thinking levels supported by the current model/provider.
    async fn available_thinking_levels(&self) -> Result<Vec<ThinkingLevel>> {
        Ok(ThinkingLevel::standard().to_vec())
    }

    /// Queue a steering message while a turn is currently streaming, if supported natively.
    async fn steer(&self, _prompt: &str) -> Result<()> {
        Err(CoreError::Unsupported {
            provider: self.provider_name().to_owned(),
            operation: "steer".to_owned(),
        })
    }

    /// Queue a follow-up message to run after the active turn finishes, if supported natively.
    async fn follow_up(&self, _prompt: &str) -> Result<()> {
        Err(CoreError::Unsupported {
            provider: self.provider_name().to_owned(),
            operation: "follow_up".to_owned(),
        })
    }

    /// Clear provider-managed queued steering/follow-up messages and return them
    /// so an interactive frontend can restore them to the editor.
    async fn clear_queued_messages(&self) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    /// Compact conversation context with optional custom instructions.
    /// Returns an optional human-readable compaction summary.
    async fn compact(&self, _instructions: Option<&str>) -> Result<Option<String>> {
        Err(CoreError::Unsupported {
            provider: self.provider_name().to_owned(),
            operation: "compact".to_owned(),
        })
    }

    /// Update the display name of the active session on the underlying provider, if supported.
    async fn set_session_name(&self, _name: &str) -> Result<()> {
        Ok(())
    }

    /// Gracefully shut down the underlying child process.
    async fn close(&self) -> Result<()>;
}

/// Spawns sessions for a specific wire protocol family.
#[async_trait]
pub trait ProviderDriver: Send + Sync {
    async fn start_session(
        &self,
        provider_cfg: &ProviderConfig,
        opts: SessionStartOptions,
    ) -> Result<(
        Arc<dyn DriverSession>,
        mpsc::UnboundedReceiver<RuntimeEvent>,
    )>;
}

/// Factory interface allowing crates like `loomd-acp-server` and `loomd-tui`
/// to spawn any configured provider without depending directly on concrete drivers.
#[async_trait]
pub trait DriverFactory: Send + Sync {
    async fn start(
        &self,
        provider_name: &str,
        provider_cfg: &ProviderConfig,
        opts: SessionStartOptions,
    ) -> Result<(
        Arc<dyn DriverSession>,
        mpsc::UnboundedReceiver<RuntimeEvent>,
    )>;
}
