use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};

/// Normalized permission / approval policy across all wrapped CLIs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ApprovalMode {
    /// Prompt the user before mutating tools or shell commands.
    Ask,
    /// Auto-approve file edits; prompt for shell/destructive commands where supported.
    AutoEdit,
    /// Auto-approve all tool calls without prompting (default, matching Pi's ungated semantics).
    #[default]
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

/// Reasoning / thinking depth matching Pi's thinking levels, mapped per driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ThinkingLevel {
    Off,
    Minimal,
    Low,
    #[default]
    Medium,
    High,
    Xhigh,
    Max,
}

impl ThinkingLevel {
    /// Standard levels offered by default when a driver does not advertise a custom list.
    #[must_use]
    pub const fn standard() -> &'static [Self] {
        &[
            Self::Off,
            Self::Minimal,
            Self::Low,
            Self::Medium,
            Self::High,
        ]
    }

    /// All supported Pi thinking levels in ascending order.
    #[must_use]
    pub const fn all() -> &'static [Self] {
        &[
            Self::Off,
            Self::Minimal,
            Self::Low,
            Self::Medium,
            Self::High,
            Self::Xhigh,
            Self::Max,
        ]
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }

    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::Off => "No reasoning",
            Self::Minimal => "Very brief reasoning (~1k tokens)",
            Self::Low => "Light reasoning (~2k tokens)",
            Self::Medium => "Moderate reasoning (~8k tokens)",
            Self::High => "Deep reasoning (~16k tokens)",
            Self::Xhigh => "Extra-deep reasoning (~32k tokens)",
            Self::Max => "Maximum reasoning budget",
        }
    }

    /// Return the next thinking level in `levels`, wrapping around.
    #[must_use]
    pub fn next_in(self, levels: &[Self]) -> Self {
        if levels.is_empty() {
            return self;
        }
        match levels.iter().position(|&l| l == self) {
            Some(idx) => levels[(idx + 1) % levels.len()],
            None => levels[0],
        }
    }
}

impl std::fmt::Display for ThinkingLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for ThinkingLevel {
    type Err = CoreError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" | "none" => Ok(Self::Off),
            "minimal" | "min" => Ok(Self::Minimal),
            "low" => Ok(Self::Low),
            "medium" | "med" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            "xhigh" | "extra-high" | "extra_high" => Ok(Self::Xhigh),
            "max" => Ok(Self::Max),
            other => Err(CoreError::Config(format!(
                "invalid thinking level '{other}' (expected off, minimal, low, medium, high, xhigh, or max)"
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

/// One candidate in the opt-in auto routing chain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RankedProvider {
    pub provider: String,
    pub model: Option<String>,
    pub effort: Option<String>,
}

/// Resolved target for `/handoff`, `/provider`, CLI `--handoff`/`--provider`, and ACP mode switches.
///
/// Accepts `<provider>`, `<provider>:<model>`, `<provider>/<model>`, `<provider> <model>`,
/// and optional trailing `[effort]` / `<effort>` thinking level.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderTarget {
    pub provider: String,
    pub model: Option<String>,
    pub effort: Option<String>,
}

impl ProviderTarget {
    /// Canonical argument string that round-trips cleanly through [`Config::parse_provider_target`].
    #[must_use]
    pub fn canonical_arg(&self) -> String {
        match (self.model.as_deref(), self.effort.as_deref()) {
            (Some(model), Some(effort)) => format!("{}:{model} {effort}", self.provider),
            (Some(model), None) => format!("{}:{model}", self.provider),
            (None, Some(effort)) => format!("{} [{effort}]", self.provider),
            (None, None) => self.provider.clone(),
        }
    }

    /// Human-readable display label matching `Auto selected <provider> (<model>) [<effort>]`.
    #[must_use]
    pub fn display_label(&self) -> String {
        format_provider_target_label(
            &self.provider,
            self.model.as_deref(),
            self.effort.as_deref(),
        )
    }

    /// Parse the optional effort string into a [`ThinkingLevel`].
    pub fn thinking_level(&self) -> Result<Option<ThinkingLevel>> {
        self.effort
            .as_deref()
            .map(str::parse::<ThinkingLevel>)
            .transpose()
    }
}

/// Format a provider + optional model + optional effort label consistently across TUI notices and logs.
#[must_use]
pub fn format_provider_target_label(
    provider: &str,
    model: Option<&str>,
    effort: Option<&str>,
) -> String {
    if provider == "auto" {
        return "auto".to_owned();
    }
    let mut out = provider.to_owned();
    if let Some(m) = model.filter(|m| !m.trim().is_empty()) {
        out.push_str(" (");
        out.push_str(m);
        out.push(')');
    }
    if let Some(e) = effort.filter(|e| !e.trim().is_empty()) {
        out.push_str(" [");
        out.push_str(e);
        out.push(']');
    }
    out
}

/// Global defaults section in `config.toml`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DefaultsConfig {
    pub provider: String,
    pub ranking: Vec<RankedProvider>,
    pub model: Option<String>,
    pub approval: ApprovalMode,
    pub store: Option<PathBuf>,
}

impl Default for DefaultsConfig {
    fn default() -> Self {
        Self {
            provider: "pi".to_owned(),
            ranking: Vec::new(),
            model: None,
            approval: ApprovalMode::Yolo,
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

/// TUI display settings in `config.toml`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TuiConfig {
    /// Theme name: `"auto"` (follow `~/.pi/agent/settings.json`), `"default"`, or a Pi theme name.
    pub theme: String,
}

impl Default for TuiConfig {
    fn default() -> Self {
        Self {
            theme: "auto".to_owned(),
        }
    }
}

/// Execution policy for bridging portable TypeScript Pi extensions onto non-Pi harnesses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TsBridgeMode {
    /// Never spawn the JS/TS extension compatibility bridge.
    Off,
    /// Automatically bridge discovered `.ts`/`.js` extensions classified as portable (excluding disabled).
    #[default]
    Portable,
    /// Only bridge extensions explicitly listed in `enabled_extensions`.
    Allowlist,
}

impl TsBridgeMode {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Portable => "portable",
            Self::Allowlist => "allowlist",
        }
    }
}

impl std::fmt::Display for TsBridgeMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Configuration for Pi extension, skill, prompt template, and theme compatibility.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PiCompatConfig {
    /// Master switch for Pi resource discovery and compatibility bridging.
    pub enabled: bool,
    /// Auto-discover resources from `~/.pi/agent/` (or `PI_CODING_AGENT_DIR`).
    pub discover_pi_dir: bool,
    /// Optional explicit override for the Pi agent directory (defaults to `~/.pi/agent`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pi_agent_dir: Option<PathBuf>,
    /// Allow loading repo-local `.pi/` resources (prompts, skills, themes, extensions).
    /// Disabled by default for safety, matching Pi's project trust model.
    pub trust_project_pi: bool,
    /// Discover and inject Agent Skills (`SKILL.md`) + `/skill:<name>`.
    pub skills: bool,
    /// Discover and expand Pi Markdown prompt templates (`prompts/*.md`).
    pub prompts: bool,
    /// Discover and load Pi JSON themes (`themes/*.json`) in `loomd-tui`.
    pub themes: bool,
    /// Bridging mode for portable TypeScript/JavaScript Pi extensions on non-Pi harnesses.
    pub ts_bridge: TsBridgeMode,
    /// Expose `pi.registerTool(...)` tools via a local MCP bridge on non-Pi harnesses.
    pub mcp_tool_bridge: bool,
    /// Additional Pi package directories to discover.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_packages: Vec<PathBuf>,
    /// Additional skill directories or `SKILL.md` files.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_skills: Vec<PathBuf>,
    /// Additional prompt template directories or `.md` files.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_prompts: Vec<PathBuf>,
    /// Additional theme directories or `.json` files.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_themes: Vec<PathBuf>,
    /// Additional extension files or directories.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_extensions: Vec<PathBuf>,
    /// Explicit extension allowlist (names or file stems) used in `allowlist` mode or to force-enable `partial` extensions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub enabled_extensions: Vec<String>,
    /// Extension names or file stems to skip in the non-Pi bridge.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled_extensions: Vec<String>,
}

impl Default for PiCompatConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            discover_pi_dir: true,
            pi_agent_dir: None,
            trust_project_pi: false,
            skills: true,
            prompts: true,
            themes: true,
            ts_bridge: TsBridgeMode::Portable,
            mcp_tool_bridge: true,
            extra_packages: Vec::new(),
            extra_skills: Vec::new(),
            extra_prompts: Vec::new(),
            extra_themes: Vec::new(),
            extra_extensions: Vec::new(),
            enabled_extensions: Vec::new(),
            disabled_extensions: vec!["herdr-agent-state".to_owned()],
        }
    }
}

/// Top-level `loomd` TOML configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub defaults: DefaultsConfig,
    pub tui: TuiConfig,
    pub pi_compat: PiCompatConfig,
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
            tui: TuiConfig::default(),
            pi_compat: PiCompatConfig::default(),
            providers,
        }
    }
}

/// Partial overlay struct used when merging user/project TOML files onto defaults.
#[derive(Debug, Default, Deserialize)]
struct PartialConfig {
    defaults: Option<PartialDefaults>,
    tui: Option<PartialTuiConfig>,
    pi_compat: Option<PartialPiCompatConfig>,
    providers: Option<BTreeMap<String, ProviderConfig>>,
}

#[derive(Debug, Default, Deserialize)]
struct PartialTuiConfig {
    theme: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct PartialPiCompatConfig {
    enabled: Option<bool>,
    discover_pi_dir: Option<bool>,
    pi_agent_dir: Option<PathBuf>,
    trust_project_pi: Option<bool>,
    skills: Option<bool>,
    prompts: Option<bool>,
    themes: Option<bool>,
    ts_bridge: Option<TsBridgeMode>,
    mcp_tool_bridge: Option<bool>,
    extra_packages: Option<Vec<PathBuf>>,
    extra_skills: Option<Vec<PathBuf>>,
    extra_prompts: Option<Vec<PathBuf>>,
    extra_themes: Option<Vec<PathBuf>>,
    extra_extensions: Option<Vec<PathBuf>>,
    enabled_extensions: Option<Vec<String>>,
    disabled_extensions: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
struct PartialDefaults {
    provider: Option<String>,
    ranking: Option<Vec<RankedProvider>>,
    model: Option<String>,
    approval: Option<ApprovalMode>,
    store: Option<PathBuf>,
}

impl Config {
    /// Standard XDG config path: `$XDG_CONFIG_HOME/loomd/config.toml` or `~/.config/loomd/config.toml`.
    #[must_use]
    pub fn default_config_path() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("loomd")
            .join("config.toml")
    }

    /// Standard XDG data path for SQLite sessions.
    #[must_use]
    pub fn default_store_path() -> PathBuf {
        dirs::data_local_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("loomd")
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

    /// Load configuration layering: built-in defaults -> XDG user config (or explicit `--config`) -> `.loomd.toml` in `cwd`.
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
            let project_path = dir.join(".loomd.toml");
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
            if let Some(ranking) = defaults.ranking {
                self.defaults.ranking = ranking;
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

        if let Some(tui) = partial.tui
            && let Some(theme) = tui.theme
        {
            self.tui.theme = theme;
        }

        if let Some(pi) = partial.pi_compat {
            if let Some(enabled) = pi.enabled {
                self.pi_compat.enabled = enabled;
            }
            if let Some(discover) = pi.discover_pi_dir {
                self.pi_compat.discover_pi_dir = discover;
            }
            if pi.pi_agent_dir.is_some() {
                self.pi_compat.pi_agent_dir = pi.pi_agent_dir;
            }
            if let Some(trust) = pi.trust_project_pi {
                self.pi_compat.trust_project_pi = trust;
            }
            if let Some(skills) = pi.skills {
                self.pi_compat.skills = skills;
            }
            if let Some(prompts) = pi.prompts {
                self.pi_compat.prompts = prompts;
            }
            if let Some(themes) = pi.themes {
                self.pi_compat.themes = themes;
            }
            if let Some(ts_bridge) = pi.ts_bridge {
                self.pi_compat.ts_bridge = ts_bridge;
            }
            if let Some(mcp_tool_bridge) = pi.mcp_tool_bridge {
                self.pi_compat.mcp_tool_bridge = mcp_tool_bridge;
            }
            if let Some(extra) = pi.extra_packages {
                self.pi_compat.extra_packages = extra;
            }
            if let Some(extra) = pi.extra_skills {
                self.pi_compat.extra_skills = extra;
            }
            if let Some(extra) = pi.extra_prompts {
                self.pi_compat.extra_prompts = extra;
            }
            if let Some(extra) = pi.extra_themes {
                self.pi_compat.extra_themes = extra;
            }
            if let Some(extra) = pi.extra_extensions {
                self.pi_compat.extra_extensions = extra;
            }
            if let Some(enabled) = pi.enabled_extensions {
                self.pi_compat.enabled_extensions = enabled;
            }
            if let Some(disabled) = pi.disabled_extensions {
                self.pi_compat.disabled_extensions = disabled;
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
        if self.providers.contains_key("auto") {
            return Err(CoreError::Config("provider name 'auto' is reserved".into()));
        }
        let mut candidates = std::collections::HashSet::new();
        for entry in &self.defaults.ranking {
            let cfg = self.provider(&entry.provider)?;
            if let Some(level) = entry.effort.as_deref()
                && (!matches!(cfg.driver, DriverKind::PiRpc | DriverKind::Acp)
                    || !matches!(
                        level,
                        "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
                    ))
            {
                return Err(CoreError::Config(format!(
                    "unsupported ranked effort {level:?} for {}",
                    entry.provider
                )));
            }
            if entry.model.as_ref().is_some_and(|m| m.trim().is_empty())
                || !candidates.insert((
                    &entry.provider,
                    entry.model.as_ref().or(cfg.model.as_ref()),
                    entry.effort.as_ref(),
                ))
            {
                return Err(CoreError::Config(format!(
                    "invalid or duplicate defaults.ranking entry: {entry:?}"
                )));
            }
        }
        if self.defaults.provider == "auto" {
            if self.defaults.ranking.is_empty() {
                return Err(CoreError::Config(
                    "auto requires a nonempty defaults.ranking".into(),
                ));
            }
        } else if !self.providers.contains_key(&self.defaults.provider) {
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

    /// Parse a provider or provider+model(+effort) target specification.
    ///
    /// Supported forms:
    /// - `<provider>` or `auto`
    /// - `<provider>:<model>` (e.g. `pi:ai-router/claude-opus-5-5`, `codex:gpt-5.4`)
    /// - `<provider>/<model>` when `<provider>` is an enabled configured provider
    /// - `<provider> <model>` or `<provider> (<model>)`
    /// - Optional trailing `<effort>` or `[<effort>]` thinking level (e.g. `medium`, `[high]`)
    pub fn parse_provider_target(&self, raw: &str) -> Result<ProviderTarget> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(CoreError::Config("empty provider target".to_owned()));
        }

        if trimmed == "auto" {
            return Ok(ProviderTarget {
                provider: "auto".to_owned(),
                model: None,
                effort: None,
            });
        }
        if self.provider(trimmed).is_ok() {
            return Ok(ProviderTarget {
                provider: trimmed.to_owned(),
                model: None,
                effort: None,
            });
        }

        let tokens: Vec<&str> = trimmed.split_whitespace().collect();
        match tokens.as_slice() {
            [single] => self.parse_inline_provider_model(single),
            [first, second] => {
                if let Some((provider, model)) = self.try_split_inline_combo(first)? {
                    let level = parse_effort_token(second)?;
                    return Ok(ProviderTarget {
                        provider,
                        model: Some(model),
                        effort: Some(level.as_str().to_owned()),
                    });
                }
                if *first == "auto" {
                    return Err(CoreError::Config(
                        "provider 'auto' follows defaults.ranking and does not accept model or effort overrides".to_owned(),
                    ));
                }
                self.provider(first)?;
                if second.starts_with('[') && second.ends_with(']') {
                    let level = parse_effort_token(second)?;
                    return Ok(ProviderTarget {
                        provider: (*first).to_owned(),
                        model: None,
                        effort: Some(level.as_str().to_owned()),
                    });
                }
                let model = strip_wrapping_parens(second);
                if model.is_empty() {
                    return Err(CoreError::Config(format!(
                        "missing model for provider '{first}'"
                    )));
                }
                Ok(ProviderTarget {
                    provider: (*first).to_owned(),
                    model: Some(model.to_owned()),
                    effort: None,
                })
            }
            [first, second, third] => {
                if *first == "auto" {
                    return Err(CoreError::Config(
                        "provider 'auto' follows defaults.ranking and does not accept model or effort overrides".to_owned(),
                    ));
                }
                self.provider(first)?;
                let model = strip_wrapping_parens(second);
                if model.is_empty() {
                    return Err(CoreError::Config(format!(
                        "missing model for provider '{first}'"
                    )));
                }
                let level = parse_effort_token(third)?;
                Ok(ProviderTarget {
                    provider: (*first).to_owned(),
                    model: Some(model.to_owned()),
                    effort: Some(level.as_str().to_owned()),
                })
            }
            _ => Err(CoreError::Config(format!(
                "invalid provider/model target '{trimmed}' (expected <provider>, <provider>:<model>, or <provider> <model> [effort])"
            ))),
        }
    }

    fn parse_inline_provider_model(&self, token: &str) -> Result<ProviderTarget> {
        if let Some((provider, model)) = self.try_split_inline_combo(token)? {
            return Ok(ProviderTarget {
                provider,
                model: Some(model),
                effort: None,
            });
        }
        Err(CoreError::UnknownProvider(token.to_owned()))
    }

    fn try_split_inline_combo(&self, token: &str) -> Result<Option<(String, String)>> {
        if let Some((left, right)) = token.split_once(':') {
            if left == "auto" {
                return Err(CoreError::Config(
                    "provider 'auto' follows defaults.ranking and does not accept a model override"
                        .to_owned(),
                ));
            }
            self.provider(left)?;
            let model = strip_wrapping_parens(right.trim());
            if model.is_empty() {
                return Err(CoreError::Config(format!("missing model after '{left}:'")));
            }
            return Ok(Some((left.to_owned(), model.to_owned())));
        }
        if let Some((left, right)) = token.split_once('/') {
            if left == "auto" {
                return Err(CoreError::Config(
                    "provider 'auto' follows defaults.ranking and does not accept a model override"
                        .to_owned(),
                ));
            }
            if self.provider(left).is_ok() {
                let model = strip_wrapping_parens(right.trim());
                if model.is_empty() {
                    return Err(CoreError::Config(format!("missing model after '{left}/'")));
                }
                return Ok(Some((left.to_owned(), model.to_owned())));
            }
        }
        Ok(None)
    }

    /// Render a clean, commented default TOML file suitable for `loomd init`.
    #[must_use]
    pub fn render_default_toml(&self) -> String {
        toml::to_string_pretty(self).unwrap_or_default()
    }
}

fn strip_wrapping_parens(raw: &str) -> &str {
    raw.strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .unwrap_or(raw)
        .trim()
}

fn parse_effort_token(raw: &str) -> Result<ThinkingLevel> {
    let inner = raw
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw)
        .trim();
    inner.parse::<ThinkingLevel>()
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
        assert_eq!(ApprovalMode::default(), ApprovalMode::Yolo);
        assert_eq!(cfg.defaults.approval, ApprovalMode::Yolo);
        for name in ["agy", "gemini", "opencode", "pi", "claude", "codex"] {
            assert!(cfg.provider(name).is_ok(), "missing provider {name}");
        }
    }

    #[test]
    fn auto_requires_distinct_enabled_candidates_and_project_ranking_replaces_user_list() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&dir).unwrap();
        let user = dir.join("user.toml");
        let project = dir.join(".loomd.toml");
        std::fs::write(
            &user,
            "[defaults]\nprovider='auto'\nranking=[{provider='agy'}]",
        )
        .unwrap();
        std::fs::write(
            &project,
            "[defaults]\nranking=[{provider='pi',model='one'},{provider='pi',model='two'}]",
        )
        .unwrap();
        let mut cfg = Config::load(Some(&user), Some(&dir)).unwrap();
        assert_eq!(cfg.defaults.ranking.len(), 2);
        assert_eq!(cfg.defaults.ranking[0].model.as_deref(), Some("one"));
        cfg.defaults.ranking[1].model = Some("one".into());
        assert!(cfg.validate().is_err());
        cfg.defaults.ranking.pop();
        cfg.providers.get_mut("pi").unwrap().enabled = Some(false);
        assert!(cfg.validate().is_err());
        cfg.defaults.ranking.clear();
        assert!(cfg.validate().is_err());
        std::fs::remove_dir_all(dir).unwrap();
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
        let dir = std::env::temp_dir().join(format!("loomd-cfg-test-{}", uuid::Uuid::new_v4()));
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

    #[test]
    fn parse_provider_target_supports_combos_and_effort() {
        let mut cfg = Config::default();

        // Bare providers and auto
        assert_eq!(
            cfg.parse_provider_target("codex").unwrap(),
            ProviderTarget {
                provider: "codex".to_owned(),
                model: None,
                effort: None,
            }
        );
        assert_eq!(
            cfg.parse_provider_target("auto").unwrap(),
            ProviderTarget {
                provider: "auto".to_owned(),
                model: None,
                effort: None,
            }
        );

        // Colon, slash, and whitespace combos
        for input in [
            "codex:gpt-5.4",
            "codex/gpt-5.4",
            "codex gpt-5.4",
            "codex (gpt-5.4)",
        ] {
            let parsed = cfg.parse_provider_target(input).unwrap();
            assert_eq!(
                parsed,
                ProviderTarget {
                    provider: "codex".to_owned(),
                    model: Some("gpt-5.4".to_owned()),
                    effort: None,
                },
                "input: {input}"
            );
            assert_eq!(
                cfg.parse_provider_target(&parsed.canonical_arg()).unwrap(),
                parsed
            );
            assert_eq!(parsed.display_label(), "codex (gpt-5.4)");
        }

        // Nested slash in model ID + effort variants
        for input in [
            "pi:ai-router/claude-opus-5-5 medium",
            "pi:ai-router/claude-opus-5-5 [medium]",
            "pi/ai-router/claude-opus-5-5 medium",
            "pi ai-router/claude-opus-5-5 medium",
            "pi (ai-router/claude-opus-5-5) [medium]",
        ] {
            let parsed = cfg.parse_provider_target(input).unwrap();
            assert_eq!(
                parsed,
                ProviderTarget {
                    provider: "pi".to_owned(),
                    model: Some("ai-router/claude-opus-5-5".to_owned()),
                    effort: Some("medium".to_owned()),
                },
                "input: {input}"
            );
            assert_eq!(parsed.thinking_level().unwrap(), Some(ThinkingLevel::Medium));
            assert_eq!(
                cfg.parse_provider_target(&parsed.canonical_arg()).unwrap(),
                parsed
            );
            assert_eq!(
                parsed.display_label(),
                "pi (ai-router/claude-opus-5-5) [medium]"
            );
        }

        // Model ID containing a colon (e.g. Ollama tag)
        assert_eq!(
            cfg.parse_provider_target("opencode:ollama/llama3:8b").unwrap(),
            ProviderTarget {
                provider: "opencode".to_owned(),
                model: Some("ollama/llama3:8b".to_owned()),
                effort: None,
            }
        );

        // Provider with bracketed effort only
        let effort_only = cfg.parse_provider_target("pi [high]").unwrap();
        assert_eq!(
            effort_only,
            ProviderTarget {
                provider: "pi".to_owned(),
                model: None,
                effort: Some("high".to_owned()),
            }
        );
        assert_eq!(
            cfg.parse_provider_target(&effort_only.canonical_arg())
                .unwrap(),
            effort_only
        );

        // Rejection cases
        assert!(cfg.parse_provider_target("").is_err());
        assert!(cfg.parse_provider_target("auto:gpt-5.4").is_err());
        assert!(cfg.parse_provider_target("auto gpt-5.4").is_err());
        assert!(cfg.parse_provider_target("unknown:gpt-5.4").is_err());
        assert!(cfg.parse_provider_target("ai-router/claude-opus-5-5").is_err());
        assert!(cfg.parse_provider_target("codex:").is_err());
        assert!(cfg.parse_provider_target("codex gpt-5.4 bogus").is_err());

        // Disabled provider rejected
        cfg.providers.get_mut("codex").unwrap().enabled = Some(false);
        assert!(cfg.parse_provider_target("codex:gpt-5.4").is_err());
    }
}
