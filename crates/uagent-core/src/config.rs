use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};

/// Normalized permission / approval policy across all wrapped CLIs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ApprovalMode {
    /// Prompt the user before mutating tools or shell commands.
    #[default]
    Ask,
    /// Auto-approve file edits; prompt for shell/destructive commands where supported.
    AutoEdit,
    /// Auto-approve all tool calls without prompting.
    Yolo,
    /// Read-only / planning mode where mutating actions are denied or restricted.
    Plan,
}

impl ApprovalMode {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::AutoEdit => "auto-edit",
            Self::Yolo => "yolo",
            Self::Plan => "plan",
        }
    }
}

impl std::fmt::Display for ApprovalMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for ApprovalMode {
    type Err = CoreError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "ask" | "default" => Ok(Self::Ask),
            "auto-edit" | "auto_edit" | "accept-edits" | "acceptedits" => Ok(Self::AutoEdit),
            "yolo" | "auto" | "bypass" | "full-access" => Ok(Self::Yolo),
            "plan" | "read-only" | "readonly" => Ok(Self::Plan),
            other => Err(CoreError::Config(format!(
                "invalid approval mode '{other}' (expected ask, auto-edit, yolo, or plan)"
            ))),
        }
    }
}

/// Wire protocol family used to communicate with a wrapped CLI harness.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DriverKind {
    /// Agent Client Protocol (JSON-RPC 2.0 over stdio).
    Acp,
    /// Pi coding agent JSONL RPC (`pi --mode rpc`).
    PiRpc,
    /// Anthropic Claude Code bidirectional `stream-json` over stdio.
    ClaudeStreamJson,
    /// `OpenAI` Codex `app-server` JSON-RPC over stdio.
    CodexAppServer,
}

impl DriverKind {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Acp => "acp",
            Self::PiRpc => "pi-rpc",
            Self::ClaudeStreamJson => "claude-stream-json",
            Self::CodexAppServer => "codex-app-server",
        }
    }
}

impl std::fmt::Display for DriverKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Global defaults section in `config.toml`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DefaultsConfig {
    pub provider: String,
    pub model: Option<String>,
    pub approval: ApprovalMode,
    pub store: Option<PathBuf>,
}

impl Default for DefaultsConfig {
    fn default() -> Self {
        Self {
            provider: "pi".to_owned(),
            model: None,
            approval: ApprovalMode::Ask,
            store: None,
        }
    }
}

/// Per-provider configuration entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderConfig {
    pub driver: DriverKind,
    pub command: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
}

impl ProviderConfig {
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }

    #[must_use]
    pub fn binary(&self) -> Option<&str> {
        self.command.first().map(String::as_str)
    }
}

/// Top-level `uagent` TOML configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub defaults: DefaultsConfig,
    pub providers: BTreeMap<String, ProviderConfig>,
}

impl Default for Config {
    fn default() -> Self {
        let mut providers = BTreeMap::new();
        providers.insert(
            "agy".to_owned(),
            ProviderConfig {
                driver: DriverKind::Acp,
                command: vec!["agy".to_owned(), "acp".to_owned()],
                env: BTreeMap::new(),
                model: None,
                description: Some("Antigravity CLI via ACP".to_owned()),
                enabled: Some(true),
            },
        );
        providers.insert(
            "gemini".to_owned(),
            ProviderConfig {
                driver: DriverKind::Acp,
                command: vec!["gemini".to_owned(), "--acp".to_owned()],
                env: BTreeMap::new(),
                model: None,
                description: Some("Google Gemini CLI via ACP".to_owned()),
                enabled: Some(true),
            },
        );
        providers.insert(
            "opencode".to_owned(),
            ProviderConfig {
                driver: DriverKind::Acp,
                command: vec!["opencode".to_owned(), "acp".to_owned()],
                env: BTreeMap::new(),
                model: None,
                description: Some("OpenCode CLI via ACP".to_owned()),
                enabled: Some(true),
            },
        );
        providers.insert(
            "pi".to_owned(),
            ProviderConfig {
                driver: DriverKind::PiRpc,
                command: vec!["pi".to_owned(), "--mode".to_owned(), "rpc".to_owned()],
                env: BTreeMap::new(),
                model: None,
                description: Some("Pi Coding Agent via JSONL RPC".to_owned()),
                enabled: Some(true),
            },
        );
        providers.insert(
            "claude".to_owned(),
            ProviderConfig {
                driver: DriverKind::ClaudeStreamJson,
                command: vec!["claude".to_owned()],
                env: BTreeMap::new(),
                model: None,
                description: Some("Anthropic Claude Code via stream-json".to_owned()),
                enabled: Some(true),
            },
        );
        providers.insert(
            "codex".to_owned(),
            ProviderConfig {
                driver: DriverKind::CodexAppServer,
                command: vec!["codex".to_owned(), "app-server".to_owned()],
                env: BTreeMap::new(),
                model: None,
                description: Some("OpenAI Codex CLI via app-server JSON-RPC".to_owned()),
                enabled: Some(true),
            },
        );

        Self {
            defaults: DefaultsConfig::default(),
            providers,
        }
    }
}

/// Partial overlay struct used when merging user/project TOML files onto defaults.
#[derive(Debug, Default, Deserialize)]
struct PartialConfig {
    defaults: Option<PartialDefaults>,
    providers: Option<BTreeMap<String, ProviderConfig>>,
}

#[derive(Debug, Default, Deserialize)]
struct PartialDefaults {
    provider: Option<String>,
    model: Option<String>,
    approval: Option<ApprovalMode>,
    store: Option<PathBuf>,
}

impl Config {
    /// Standard XDG config path: `$XDG_CONFIG_HOME/uagent/config.toml` or `~/.config/uagent/config.toml`.
    #[must_use]
    pub fn default_config_path() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("uagent")
            .join("config.toml")
    }

    /// Standard XDG data path for SQLite sessions.
    #[must_use]
    pub fn default_store_path() -> PathBuf {
        dirs::data_local_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("uagent")
            .join("sessions.db")
    }

    /// Resolve effective SQLite database path (expanding leading `~/`).
    #[must_use]
    pub fn store_path(&self) -> PathBuf {
        match &self.defaults.store {
            Some(p) => expand_tilde(p),
            None => Self::default_store_path(),
        }
    }

    /// Load configuration layering: built-in defaults -> XDG user config (or explicit `--config`) -> `.uagent.toml` in `cwd`.
    pub fn load(explicit_path: Option<&Path>, cwd: Option<&Path>) -> Result<Self> {
        let mut config = Self::default();

        if let Some(path) = explicit_path {
            config.merge_file(path)?;
        } else {
            let user_path = Self::default_config_path();
            if user_path.exists() {
                config.merge_file(&user_path)?;
            }
        }

        if let Some(dir) = cwd {
            let project_path = dir.join(".uagent.toml");
            if project_path.exists() {
                config.merge_file(&project_path)?;
            }
        }

        config.validate()?;
        Ok(config)
    }

    fn merge_file(&mut self, path: &Path) -> Result<()> {
        let raw = std::fs::read_to_string(path).map_err(|source| CoreError::ConfigRead {
            path: path.to_path_buf(),
            source,
        })?;
        let partial: PartialConfig =
            toml::from_str(&raw).map_err(|source| CoreError::ConfigParse {
                path: path.to_path_buf(),
                source,
            })?;

        if let Some(defaults) = partial.defaults {
            if let Some(provider) = defaults.provider {
                self.defaults.provider = provider;
            }
            if defaults.model.is_some() {
                self.defaults.model = defaults.model;
            }
            if let Some(approval) = defaults.approval {
                self.defaults.approval = approval;
            }
            if defaults.store.is_some() {
                self.defaults.store = defaults.store;
            }
        }

        if let Some(providers) = partial.providers {
            for (name, entry) in providers {
                self.providers.insert(name, entry);
            }
        }

        Ok(())
    }

    /// Validate that all enabled providers have non-empty commands and default provider exists.
    pub fn validate(&self) -> Result<()> {
        for (name, provider) in &self.providers {
            if provider.is_enabled() && provider.command.is_empty() {
                return Err(CoreError::Config(format!(
                    "provider '{name}' has an empty command array"
                )));
            }
        }
        if !self.providers.contains_key(&self.defaults.provider) {
            return Err(CoreError::Config(format!(
                "default provider '{}' is not defined in [providers]",
                self.defaults.provider
            )));
        }
        Ok(())
    }

    pub fn provider(&self, name: &str) -> Result<&ProviderConfig> {
        self.providers
            .get(name)
            .filter(|p| p.is_enabled())
            .ok_or_else(|| CoreError::UnknownProvider(name.to_owned()))
    }

    /// Render a clean, commented default TOML file suitable for `uagent init`.
    #[must_use]
    pub fn render_default_toml(&self) -> String {
        toml::to_string_pretty(self).unwrap_or_default()
    }
}

#[must_use]
pub fn expand_tilde(path: &Path) -> PathBuf {
    if let Ok(stripped) = path.strip_prefix("~")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(stripped);
    }
    path.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_is_valid_and_has_all_six_providers() {
        let cfg = Config::default();
        cfg.validate().expect("default config should validate");
        for name in ["agy", "gemini", "opencode", "pi", "claude", "codex"] {
            assert!(cfg.provider(name).is_ok(), "missing provider {name}");
        }
    }

    #[test]
    fn approval_mode_parsing() {
        assert_eq!("ask".parse::<ApprovalMode>().unwrap(), ApprovalMode::Ask);
        assert_eq!(
            "auto-edit".parse::<ApprovalMode>().unwrap(),
            ApprovalMode::AutoEdit
        );
        assert_eq!("yolo".parse::<ApprovalMode>().unwrap(), ApprovalMode::Yolo);
        assert_eq!("plan".parse::<ApprovalMode>().unwrap(), ApprovalMode::Plan);
        assert!("nonsense".parse::<ApprovalMode>().is_err());
    }

    #[test]
    fn toml_roundtrip_and_overlay_merge() {
        let dir = std::env::temp_dir().join(format!("uagent-cfg-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.toml");
        std::fs::write(
            &cfg_path,
            r#"
[defaults]
provider = "codex"
approval = "auto-edit"

[providers.custom]
driver = "acp"
command = ["my-agent", "--acp"]
"#,
        )
        .unwrap();

        let loaded = Config::load(Some(&cfg_path), None).unwrap();
        assert_eq!(loaded.defaults.provider, "codex");
        assert_eq!(loaded.defaults.approval, ApprovalMode::AutoEdit);
        assert!(loaded.provider("custom").is_ok());
        assert!(loaded.provider("claude").is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
