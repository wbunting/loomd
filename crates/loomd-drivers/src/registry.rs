use std::sync::Arc;

use async_trait::async_trait;
use loomd_core::{
    Config, DriverFactory, DriverKind, DriverSession, ProviderConfig, ProviderDriver,
    ProviderHealth, Result, RuntimeEvent, SessionStartOptions,
};
use tokio::sync::mpsc;

use crate::{AcpDriver, ClaudeDriver, CodexDriver, PiRpcDriver};

/// Default factory dispatching configured providers to their native Rust protocol drivers.
#[derive(Debug, Default)]
pub struct DefaultDriverFactory {
    acp: AcpDriver,
    pi: PiRpcDriver,
    claude: ClaudeDriver,
    codex: CodexDriver,
}

#[async_trait]
impl DriverFactory for DefaultDriverFactory {
    async fn start(
        &self,
        _provider_name: &str,
        provider_cfg: &ProviderConfig,
        opts: SessionStartOptions,
    ) -> Result<(
        Arc<dyn DriverSession>,
        mpsc::UnboundedReceiver<RuntimeEvent>,
    )> {
        match provider_cfg.driver {
            DriverKind::Acp => self.acp.start_session(provider_cfg, opts).await,
            DriverKind::PiRpc => self.pi.start_session(provider_cfg, opts).await,
            DriverKind::ClaudeStreamJson => self.claude.start_session(provider_cfg, opts).await,
            DriverKind::CodexAppServer => self.codex.start_session(provider_cfg, opts).await,
        }
    }
}

/// Inspect all configured providers and check whether their CLI binaries are present on `PATH`.
#[must_use]
pub fn check_providers_health(config: &Config) -> Vec<ProviderHealth> {
    let mut health: Vec<_> = config
        .providers
        .iter()
        .filter(|(_, p)| p.is_enabled())
        .map(|(name, cfg)| {
            let binary = cfg.binary().unwrap_or("").to_owned();
            let resolved = if binary.is_empty() {
                None
            } else {
                which::which(&binary)
                    .ok()
                    .map(|p| p.to_string_lossy().into_owned())
            };
            ProviderHealth {
                name: name.clone(),
                driver: cfg.driver.to_string(),
                binary,
                installed: resolved.is_some(),
                resolved_path: resolved,
                description: cfg.description.clone(),
            }
        })
        .collect();
    if !config.defaults.ranking.is_empty() {
        let ready = config
            .defaults
            .ranking
            .iter()
            .any(|e| health.iter().any(|p| p.name == e.provider && p.installed));
        health.push(ProviderHealth {
            name: "auto".into(),
            driver: "ranked".into(),
            binary: "—".into(),
            installed: ready,
            resolved_path: None,
            description: Some("Follow defaults.ranking".into()),
        });
    }
    health
}
