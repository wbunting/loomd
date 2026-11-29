use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::config::{ApprovalMode, ProviderConfig};
use crate::error::Result;
use crate::events::{ApprovalDecision, DriverCapabilities, RuntimeEvent};

/// Model descriptor exposed by a provider.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
}

/// Options supplied when spawning a provider session.
#[derive(Debug, Clone)]
pub struct SessionStartOptions {
    pub provider_name: String,
    pub cwd: PathBuf,
    pub approval: ApprovalMode,
    pub model: Option<String>,
    pub resume_native_id: Option<String>,
}

/// Live, stateful session bound to an underlying agent CLI process.
#[async_trait]
pub trait DriverSession: Send + Sync {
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

    /// Request interruption/cancellation of the currently running turn.
    async fn interrupt(&self) -> Result<()>;

    /// Answer an interactive approval/permission request emitted via `RuntimeEvent::ApprovalRequested`.
    async fn respond_approval(&self, request_id: &str, decision: ApprovalDecision) -> Result<()>;

    /// Switch the model inside the current session, if supported.
    async fn set_model(&self, model: &str) -> Result<()>;

    /// Return known/advertised models for this session, if available.
    async fn list_models(&self) -> Result<Vec<ModelInfo>> {
        Ok(Vec::new())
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

/// Factory interface allowing crates like `uagent-acp-server` and `uagent-tui`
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
