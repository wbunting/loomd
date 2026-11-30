//! Pi extension, skill, prompt template, and theme compatibility layer for `loomd`.
//!
//! Supports four tiers:
//! 1. Declarative Pi resources (`SKILL.md`, `prompts/*.md`, `themes/*.json`) in pure Rust.
//! 2. Static classification of `.ts`/`.js` Pi extensions (`portable` / `partial` / `pi-only` / `disabled`).
//! 3. Optional Node/Bun compatibility sidecar (`PiExtensionBridge`) for portable `.ts` extensions on non-Pi harnesses.
//! 4. Local stdio MCP bridge (`loomd mcp-bridge`) exposing `pi.registerTool(...)` to Claude, Codex, and ACP harnesses.

pub mod bridge;
pub mod classify;
pub mod discovery;
pub mod frontmatter;
pub mod mcp_proxy;
pub mod prompts;
pub mod skills;
pub mod themes;

use std::path::Path;
use std::sync::Arc;

use loomd_core::{DriverKind, McpServerSpec, PiCompatConfig, SessionStartOptions};
use tokio::sync::mpsc;

pub use bridge::{BeforePromptResult, BridgeAction, PiExtensionBridge};
pub use classify::{DiscoveredExtension, ExtensionCompatibility, classify_extension};
pub use discovery::{
    DiscoveredPackage, PiCompatRegistry, PiUiSettings, discover_pi_resources,
    extension_tier_counts, resolve_pi_agent_dir,
};
pub use mcp_proxy::run_mcp_bridge_stdio;
pub use prompts::{PiPromptTemplate, split_shell_args};
pub use skills::{PiSkill, render_skills_catalog};
pub use themes::{PiTheme, ThemeColor};

/// Result of expanding a user slash command against discovered Pi skills or prompt templates.
#[derive(Debug, Clone)]
pub enum ExpandedInput {
    /// `/skill:<name> [args]` expanded to full `<skill>...</skill>` prompt instructions.
    Skill { name: String, expanded: String },
    /// `/<template> [args]` expanded from a Pi Markdown prompt template.
    PromptTemplate { name: String, expanded: String },
}

impl PiCompatRegistry {
    /// Discover Pi resources from config and `cwd`.
    #[must_use]
    pub fn load(config: &PiCompatConfig, cwd: &Path) -> Self {
        discover_pi_resources(config, cwd)
    }

    /// Try to expand `/skill:<name> [args]` or `/<prompt_template> [args]`.
    #[must_use]
    pub fn expand_slash_input(&self, input: &str) -> Option<ExpandedInput> {
        let trimmed = input.trim();
        let rest = trimmed.strip_prefix('/')?;
        let (cmd, args) = match rest.split_once(char::is_whitespace) {
            Some((c, a)) => (c, a.trim()),
            None => (rest, ""),
        };

        if let Some(skill_name) = cmd.strip_prefix("skill:") {
            let skill = self.find_skill(skill_name)?;
            return Some(ExpandedInput::Skill {
                name: skill.name.clone(),
                expanded: skill.render_invocation(args),
            });
        }

        if let Some(tpl) = self.find_prompt(cmd) {
            return Some(ExpandedInput::PromptTemplate {
                name: tpl.name.clone(),
                expanded: tpl.expand(args),
            });
        }

        None
    }

    /// Build the `<available_skills>` system context block (or `None` when disabled/empty).
    #[must_use]
    pub fn skills_system_context(&self) -> Option<String> {
        render_skills_catalog(&self.skills)
    }

    /// Populate `SessionStartOptions` and optionally spin up a `PiExtensionBridge` for non-Pi providers.
    ///
    /// When `driver_kind == DriverKind::PiRpc`, Pi already loads `~/.pi/agent/` natively, so we:
    /// - do NOT start the TS extension bridge (avoiding double execution),
    /// - do NOT inject `<available_skills>` (Pi already does it),
    /// - ONLY forward explicit `loomd`-only extra paths (`extra_skills`, `extra_prompts`, `extra_extensions`).
    pub async fn prepare_session(
        &self,
        config: &PiCompatConfig,
        driver_kind: DriverKind,
        opts: &mut SessionStartOptions,
    ) -> Option<(Arc<PiExtensionBridge>, mpsc::UnboundedReceiver<BridgeAction>)> {
        if !config.enabled {
            return None;
        }

        if driver_kind == DriverKind::PiRpc {
            opts.extra_pi_skills = config
                .extra_skills
                .iter()
                .map(|p| loomd_core::config::expand_tilde(p))
                .collect();
            opts.extra_pi_prompts = config
                .extra_prompts
                .iter()
                .map(|p| loomd_core::config::expand_tilde(p))
                .collect();
            opts.extra_pi_extensions = config
                .extra_extensions
                .iter()
                .map(|p| loomd_core::config::expand_tilde(p))
                .collect();
            return None;
        }

        // Non-Pi harness: inject skills catalog + optional portable TS extension sidecar + MCP tool bridge.
        let mut system_parts = Vec::new();
        if config.skills
            && let Some(catalog) = self.skills_system_context()
        {
            system_parts.push(catalog);
        }

        let bridgeable = self.bridgeable_extensions(config);
        let bridge_pair = if bridgeable.is_empty() {
            None
        } else {
            match PiExtensionBridge::start(
                &bridgeable,
                &opts.cwd,
                self.pi_agent_dir.as_deref(),
                config.mcp_tool_bridge,
            )
            .await
            {
                Ok((bridge, rx)) => {
                    if let Some(guidelines) = bridge.rendered_tool_guidelines() {
                        system_parts.push(guidelines);
                    }
                    opts.mcp_servers.extend(bridge.mcp_servers.clone());
                    Some((bridge, rx))
                }
                Err(err) => {
                    tracing::warn!(%err, "failed to start Pi TS extension bridge; continuing without TS extensions");
                    None
                }
            }
        };

        if !system_parts.is_empty() {
            let combined = system_parts.join("\n\n");
            opts.system_context = match opts.system_context.take() {
                Some(existing) => Some(format!("{existing}\n\n{combined}")),
                None => Some(combined),
            };
        }

        bridge_pair
    }
}

/// Helper to build a Claude `--mcp-config` JSON document from `McpServerSpec`s.
#[must_use]
pub fn build_claude_mcp_config_json(servers: &[McpServerSpec]) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    for srv in servers {
        map.insert(
            srv.name.clone(),
            serde_json::json!({
                "command": srv.command,
                "args": srv.args,
                "env": srv.env,
            }),
        );
    }
    serde_json::json!({ "mcpServers": map })
}
