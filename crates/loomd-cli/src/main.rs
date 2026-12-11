use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};
use loomd_acp_server::{AcpServerOptions, serve_stdio};
use loomd_core::{
    ApprovalDecision, ApprovalMode, Config, DriverFactory, RuntimeEvent, SessionStartOptions,
    SessionStore, StopReason, UiDialogResponse,
};
use loomd_drivers::{DefaultDriverFactory, StartedSession, check_providers_health, start_selected};
use loomd_pi_compat::{
    ExpandedInput, PiCompatRegistry, extension_tier_counts, run_mcp_bridge_stdio,
};
use loomd_tui::{TuiLaunchOptions, run_tui};
use serde_json::json;

#[derive(Debug, Parser)]
#[command(
    name = "loomd",
    version,
    about = "Unified Rust TUI, headless CLI, and ACP proxy wrapping native AI coding agent CLIs"
)]
struct Cli {
    /// Path to a custom TOML config file (defaults to ~/.config/loomd/config.toml).
    #[arg(long, global = true, env = "LOOMD_CONFIG")]
    config: Option<PathBuf>,

    /// Working directory for the agent session.
    #[arg(long, global = true)]
    cwd: Option<PathBuf>,

    /// Enable verbose debug logs on stderr.
    #[arg(short, long, global = true)]
    verbose: bool,

    /// Provider to launch in default TUI mode.
    #[arg(long)]
    provider: Option<String>,

    /// Model to request in default TUI mode.
    #[arg(long)]
    model: Option<String>,

    /// Approval policy for default TUI mode (ask | auto-edit | yolo | plan).
    #[arg(long)]
    approval: Option<String>,

    /// Resume a saved session ID (or prefix) in TUI mode.
    #[arg(short = 'r', long)]
    resume: Option<String>,

    /// Continue the most recent session for this directory in TUI mode.
    #[arg(short = 'c', long)]
    r#continue: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Run a non-interactive headless prompt against any configured provider.
    #[command(alias = "exec")]
    Run(RunArgs),

    /// Run a standards-compliant Agent Client Protocol (ACP) JSON-RPC 2.0 server over stdio.
    Acp(AcpArgs),

    /// List configured providers and verify local CLI installations.
    Providers {
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },

    /// Inspect or manage persisted SQLite sessions.
    Sessions(SessionsArgs),

    /// Inspect Herdr pane integration status or print launcher config snippets.
    Herdr(HerdrArgs),

    /// Inspect discovered Pi packages, skills, prompt templates, themes, and extensions.
    #[command(alias = "ext")]
    Extensions {
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },

    /// Internal stdio MCP proxy bridging Pi extension tools to non-Pi harnesses.
    #[command(hide = true)]
    McpBridge {
        /// Loopback HTTP URL of the active Pi bridge MCP endpoint.
        #[arg(long, env = "LOOMD_MCP_BRIDGE_URL")]
        url: String,
        /// Per-session bearer token for the loopback MCP endpoint.
        #[arg(long, env = "LOOMD_MCP_BRIDGE_TOKEN")]
        token: String,
    },

    /// Write a default TOML configuration file.
    Init {
        /// Print default TOML to stdout instead of writing to disk.
        #[arg(long)]
        stdout: bool,
        /// Overwrite existing config file.
        #[arg(long)]
        force: bool,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum OutputFormat {
    Text,
    Json,
    StreamJson,
}

#[derive(Debug, Args)]
struct RunArgs {
    /// Prompt text (if omitted, reads from stdin).
    #[arg(short, long)]
    prompt: Option<String>,

    /// Target provider name from config.toml.
    #[arg(long)]
    provider: Option<String>,

    /// Model identifier override.
    #[arg(long)]
    model: Option<String>,

    /// Approval policy: ask | auto-edit | yolo | plan.
    #[arg(long)]
    approval: Option<String>,

    /// Shorthand for --approval yolo.
    #[arg(long)]
    yolo: bool,

    /// Output format: text | json | stream-json (NDJSON canonical events).
    #[arg(short, long, value_enum, default_value_t = OutputFormat::Text)]
    format: OutputFormat,

    /// Resume an existing loomd session by ID (or prefix).
    #[arg(short = 'r', long)]
    session: Option<String>,

    /// Continue the most recent session for this directory.
    #[arg(short = 'c', long)]
    r#continue: bool,

    /// Hand off the resumed/continued session's transcript into this target provider or provider:model combo.
    #[arg(long)]
    handoff: Option<String>,

    /// Do not persist this run to SQLite.
    #[arg(long)]
    no_session: bool,
}

#[derive(Debug, Args)]
struct AcpArgs {
    /// Pin the ACP server to a specific provider (otherwise defaults.provider is used and clients can switch via ACP modes).
    #[arg(long)]
    provider: Option<String>,

    /// Default model override.
    #[arg(long)]
    model: Option<String>,

    /// Approval policy: ask | auto-edit | yolo | plan.
    #[arg(long)]
    approval: Option<String>,

    /// Use an in-memory session store instead of SQLite on disk.
    #[arg(long)]
    ephemeral: bool,
}

#[derive(Debug, Args)]
struct SessionsArgs {
    #[command(subcommand)]
    action: Option<SessionAction>,

    /// Output machine-readable JSON.
    #[arg(long, global = true)]
    json: bool,
}

#[derive(Debug, Subcommand)]
enum SessionAction {
    /// List recent sessions.
    List {
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Show messages in a session.
    Show { id: String },
    /// Print the synthesized cross-provider handoff context for a session.
    Handoff { id: String },
    /// Delete a session by ID.
    Delete { id: String },
}

#[derive(Debug, Args)]
struct HerdrArgs {
    #[command(subcommand)]
    action: Option<HerdrAction>,

    /// Output machine-readable JSON (for `status`).
    #[arg(long, global = true)]
    json: bool,
}

#[derive(Debug, Subcommand)]
enum HerdrAction {
    /// Inspect Herdr environment variables and probe the local Herdr socket.
    Status,
    /// Print an optional `~/.config/herdr/config.toml` launcher snippet for `loomd`.
    ConfigSnippet,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    init_tracing(cli.verbose);

    let cwd = match cli.cwd {
        Some(dir) => dir,
        None => std::env::current_dir().context("failed to determine current directory")?,
    };

    let config = Config::load(cli.config.as_deref(), Some(&cwd))?;
    let factory: Arc<dyn DriverFactory> = Arc::new(DefaultDriverFactory::default());

    match cli.command {
        None => {
            let (provider, target_model, thinking_level) = match cli.provider {
                Some(raw) => {
                    let parsed = config.parse_provider_target(&raw)?;
                    let thinking = parsed.thinking_level()?;
                    (parsed.provider, parsed.model, thinking)
                }
                None => (config.defaults.provider.clone(), None, None),
            };
            let model = cli
                .model
                .or(target_model)
                .or_else(|| config.defaults.model.clone());
            let approval = match cli.approval {
                Some(raw) => raw.parse::<ApprovalMode>()?,
                None => config.defaults.approval,
            };
            run_tui(
                config,
                factory,
                TuiLaunchOptions {
                    provider,
                    model,
                    thinking_level,
                    approval,
                    cwd,
                    resume_session_id: cli.resume,
                    continue_latest: cli.r#continue,
                },
            )
            .await?;
        }
        Some(Commands::Run(args)) => {
            run_headless(&config, &factory, &cwd, args).await?;
        }
        Some(Commands::Acp(args)) => {
            let approval = match args.approval {
                Some(raw) => raw.parse::<ApprovalMode>()?,
                None => config.defaults.approval,
            };
            serve_stdio(
                config,
                factory,
                AcpServerOptions {
                    pinned_provider: args.provider,
                    default_model: args.model,
                    approval,
                    cwd,
                    ephemeral: args.ephemeral,
                },
            )
            .await?;
        }
        Some(Commands::Providers { json: as_json }) => {
            let list = check_providers_health(&config);
            if as_json {
                println!("{}", serde_json::to_string_pretty(&list)?);
            } else {
                println!(
                    "{:<12} {:<18} {:<10} BINARY",
                    "PROVIDER", "DRIVER", "STATUS"
                );
                for item in list {
                    let status = if item.installed { "ready" } else { "missing" };
                    let marker = if item.name == config.defaults.provider {
                        "*"
                    } else {
                        " "
                    };
                    println!(
                        "{marker}{:<11} {:<18} {:<10} {}",
                        item.name,
                        item.driver,
                        status,
                        item.resolved_path.unwrap_or(item.binary)
                    );
                }
            }
        }
        Some(Commands::Sessions(args)) => {
            handle_sessions(&config, args)?;
        }
        Some(Commands::Herdr(args)) => {
            handle_herdr(args).await?;
        }
        Some(Commands::Extensions { json: as_json }) => {
            handle_extensions(&config, &cwd, as_json)?;
        }
        Some(Commands::McpBridge { url, token }) => {
            run_mcp_bridge_stdio(&url, &token).await?;
        }
        Some(Commands::Init { stdout, force }) => {
            let rendered = config.render_default_toml();
            if stdout {
                print!("{rendered}");
            } else {
                let target = Config::default_config_path();
                if target.exists() && !force {
                    bail!(
                        "config already exists at {} (pass --force to overwrite)",
                        target.display()
                    );
                }
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(&target, rendered)?;
                println!("Wrote default configuration to {}", target.display());
            }
        }
    }

    Ok(())
}

async fn run_headless(
    config: &Config,
    factory: &Arc<dyn DriverFactory>,
    cwd: &Path,
    args: RunArgs,
) -> Result<()> {
    let prompt = if let Some(p) = args.prompt {
        p
    } else {
        if std::io::stdin().is_terminal() {
            bail!("no prompt provided; pass -p \"...\" or pipe prompt text on stdin");
        }
        let mut buf = String::new();
        std::io::stdin().read_to_string(&mut buf)?;
        let trimmed = buf.trim().to_owned();
        if trimmed.is_empty() {
            bail!("stdin prompt was empty");
        }
        trimmed
    };

    let approval = if args.yolo {
        ApprovalMode::Yolo
    } else if let Some(raw) = args.approval {
        raw.parse::<ApprovalMode>()?
    } else {
        config.defaults.approval
    };

    let store = if args.no_session {
        SessionStore::open_in_memory()?
    } else {
        SessionStore::open(&config.store_path())?
    };

    let cwd_str = cwd.to_string_lossy().into_owned();
    let existing = if let Some(ref sid) = args.session {
        Some(
            store
                .get_session(sid)?
                .with_context(|| format!("session not found: {sid}"))?,
        )
    } else if args.r#continue {
        store.latest_session(Some(&cwd_str))?
    } else {
        None
    };

    let parsed_target = match args.handoff.as_deref().or(args.provider.as_deref()) {
        Some(raw) => Some(config.parse_provider_target(raw)?),
        None => None,
    };
    let target_thinking = match parsed_target.as_ref() {
        Some(t) => t.thinking_level()?,
        None => None,
    };
    let target_model_from_combo = parsed_target.as_ref().and_then(|t| t.model.clone());
    let model = args.model.or(target_model_from_combo.clone());

    let (session_id, target_provider, resume_native_id, handoff_prefix) = if let Some(rec) =
        existing
    {
        let requested = parsed_target
            .as_ref()
            .map_or_else(|| rec.provider.clone(), |t| t.provider.clone());
        if requested != rec.provider || args.handoff.is_some() || requested == "auto" {
            let handoff = store.build_handoff_context(&rec.id, 16_000)?;
            (rec.id, requested, None, Some(handoff))
        } else {
            (rec.id, rec.provider, rec.native_session_id, None)
        }
    } else {
        let provider = parsed_target
            .as_ref()
            .map_or_else(|| config.defaults.provider.clone(), |t| t.provider.clone());
        let title: String = prompt.chars().take(60).collect();
        let rec = store.create_session(&title, &provider, model.as_deref(), &cwd_str, None)?;
        (rec.id, provider, None, None)
    };

    let pi_compat = PiCompatRegistry::load(&config.pi_compat, cwd);
    let mut start_opts = SessionStartOptions::new(
        target_provider.clone(),
        cwd.to_path_buf(),
        approval,
        model.clone(),
        resume_native_id,
    );
    start_opts.thinking_level = target_thinking;
    start_opts.require_model = target_model_from_combo.is_some();
    let StartedSession {
        driver,
        events: mut events_rx,
        bridge,
        ..
    } = start_selected(config, factory, &pi_compat, start_opts).await?;

    if handoff_prefix.is_some() {
        let _ = store.update_session_runtime(
            &session_id,
            &target_provider,
            driver.current_model().or_else(|| model.clone()).as_deref(),
            driver.native_session_id().as_deref(),
        );
    }

    let mut expanded_prompt = match pi_compat.expand_slash_input(&prompt) {
        Some(
            ExpandedInput::Skill { expanded, .. } | ExpandedInput::PromptTemplate { expanded, .. },
        ) => expanded,
        None => prompt.clone(),
    };
    let mut bridge_ctx = None;
    if let Some(ref b) = bridge
        && let Ok(res) = b.before_prompt(&expanded_prompt).await
    {
        expanded_prompt = res.prompt;
        bridge_ctx = res.injected_context;
    }

    let mut sections = Vec::new();
    if let Some(ctx) = handoff_prefix {
        sections.push(ctx);
    }
    if let Some(ctx) = bridge_ctx {
        sections.push(format!("<pi_extension_context>\n{ctx}\n</pi_extension_context>"));
    }
    sections.push(expanded_prompt);
    let effective_prompt = sections.join("\n\n");

    store.append_message(
        &session_id,
        "user",
        &prompt,
        &target_provider,
        model.as_deref(),
    )?;
    let mut pre_events = std::collections::VecDeque::new();
    {
        let send_fut = driver.send_prompt(&effective_prompt);
        tokio::pin!(send_fut);
        let mut rx_open = true;
        loop {
            tokio::select! {
                biased;
                res = &mut send_fut => {
                    res?;
                    break;
                }
                maybe_evt = events_rx.recv(), if rx_open => match maybe_evt {
                    Some(RuntimeEvent::ApprovalRequested(req)) => {
                        let decision = match approval {
                            ApprovalMode::Yolo => ApprovalDecision::AllowOnce { option_id: None },
                            _ => ApprovalDecision::Deny {
                                option_id: None,
                                reason: Some("headless non-interactive run without --yolo".to_owned()),
                            },
                        };
                        let _ = driver.respond_approval(&req.request_id, decision).await;
                    }
                    Some(RuntimeEvent::UiDialogRequested(dlg)) => {
                        let _ = driver
                            .respond_ui_dialog(&dlg.request_id, UiDialogResponse::Cancelled)
                            .await;
                    }
                    Some(evt) => pre_events.push_back(evt),
                    None => rx_open = false,
                }
            }
        }
    }

    let mut full_text = String::new();
    let mut thinking_text = String::new();
    let mut final_usage = None;
    let mut final_stop = StopReason::EndTurn;
    let mut errors = Vec::new();
    let mut rate_limits = Vec::new();
    let mut tool_calls = Vec::new();

    let mut stdout = std::io::stdout();

    while let Some(event) = match pre_events.pop_front() {
        Some(evt) => Some(evt),
        None => events_rx.recv().await,
    } {
        if matches!(args.format, OutputFormat::StreamJson) {
            writeln!(stdout, "{}", serde_json::to_string(&event)?)?;
            stdout.flush()?;
        }

        match event {
            RuntimeEvent::SessionStarted {
                native_session_id,
                model: started_model,
                ..
            } => {
                let _ = store.update_session_runtime(
                    &session_id,
                    &target_provider,
                    started_model.as_deref(),
                    native_session_id.as_deref(),
                );
            }
            RuntimeEvent::TextDelta { text } => {
                full_text.push_str(&text);
                if matches!(args.format, OutputFormat::Text) {
                    write!(stdout, "{text}")?;
                    stdout.flush()?;
                }
            }
            RuntimeEvent::ThinkingDelta { text } => {
                thinking_text.push_str(&text);
            }
            RuntimeEvent::ToolCall {
                id,
                title,
                status,
                output,
                ..
            } => {
                tool_calls.push(json!({
                    "id": id,
                    "title": title,
                    "status": status,
                    "output": output
                }));
            }
            RuntimeEvent::ApprovalRequested(req) => {
                let decision = match approval {
                    ApprovalMode::Yolo => ApprovalDecision::AllowOnce { option_id: None },
                    _ => ApprovalDecision::Deny {
                        option_id: None,
                        reason: Some("headless non-interactive run without --yolo".to_owned()),
                    },
                };
                let _ = driver.respond_approval(&req.request_id, decision).await;
            }
            RuntimeEvent::Usage(u) => {
                final_usage = Some(u);
            }
            RuntimeEvent::RateLimit(rl) => {
                rate_limits.push(rl);
            }
            RuntimeEvent::Error { message, .. } => {
                errors.push(message);
            }
            RuntimeEvent::TurnCompleted { stop_reason, usage } => {
                final_stop = stop_reason;
                if usage.is_some() {
                    final_usage = usage;
                }
                break;
            }
            RuntimeEvent::UiDialogRequested(dlg) => {
                let _ = driver
                    .respond_ui_dialog(&dlg.request_id, UiDialogResponse::Cancelled)
                    .await;
            }
            RuntimeEvent::Notice { message, .. }
                if target_provider == "auto" && matches!(args.format, OutputFormat::Text) =>
            {
                eprintln!("[loomd] {message}");
            }
            RuntimeEvent::Notice { .. }
            | RuntimeEvent::UiStatus { .. }
            | RuntimeEvent::UiWidget { .. }
            | RuntimeEvent::UiTitle { .. }
            | RuntimeEvent::SetEditorText { .. }
            | RuntimeEvent::ProviderExtension { .. } => {}
        }
    }

    if !full_text.is_empty() {
        let _ = store.append_message(
            &session_id,
            "assistant",
            &full_text,
            &target_provider,
            driver.current_model().as_deref().or(model.as_deref()),
        );
    }

    let final_native_id = driver.native_session_id();
    let final_model = driver.current_model().or(model);
    let _ = store.update_session_runtime(
        &session_id,
        &target_provider,
        final_model.as_deref(),
        final_native_id.as_deref(),
    );

    if let Some(ref b) = bridge {
        b.shutdown().await;
    }
    let _ = driver.close().await;

    match args.format {
        OutputFormat::Text => {
            if !full_text.ends_with('\n') && !full_text.is_empty() {
                println!();
            }
            if !errors.is_empty() {
                for err in &errors {
                    eprintln!("[loomd error] {err}");
                }
            }
        }
        OutputFormat::Json => {
            let summary = json!({
                "session_id": session_id,
                "native_session_id": final_native_id,
                "provider": target_provider,
                "model": final_model,
                "stop_reason": final_stop,
                "text": full_text,
                "thinking": if thinking_text.is_empty() { None } else { Some(thinking_text) },
                "tool_calls": tool_calls,
                "usage": final_usage,
                "rate_limits": rate_limits,
                "errors": errors,
            });
            println!("{}", serde_json::to_string_pretty(&summary)?);
        }
        OutputFormat::StreamJson => {}
    }
    if target_provider == "auto" && final_stop == StopReason::Error {
        bail!("auto turn failed: {}", errors.join("; "));
    }

    Ok(())
}

fn handle_sessions(config: &Config, args: SessionsArgs) -> Result<()> {
    let store = SessionStore::open(&config.store_path())?;
    match args.action.unwrap_or(SessionAction::List { limit: 20 }) {
        SessionAction::List { limit } => {
            let sessions = store.list_sessions(limit)?;
            if args.json {
                println!("{}", serde_json::to_string_pretty(&sessions)?);
            } else {
                println!("{:<10} {:<12} {:<20} TITLE", "ID", "PROVIDER", "UPDATED");
                for s in sessions {
                    println!(
                        "{:<10} {:<12} {:<20} {}",
                        &s.id[..8.min(s.id.len())],
                        s.provider,
                        s.updated_at.format("%Y-%m-%d %H:%M"),
                        s.title
                    );
                }
            }
        }
        SessionAction::Show { id } => {
            let sess = store
                .get_session(&id)?
                .with_context(|| format!("session not found: {id}"))?;
            let msgs = store.get_messages(&sess.id)?;
            if args.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({ "session": sess, "messages": msgs }))?
                );
            } else {
                println!("Session: {} ({})", sess.id, sess.provider);
                for m in msgs {
                    println!("\n[{} / {}]\n{}", m.role, m.provider, m.content);
                }
            }
        }
        SessionAction::Handoff { id } => {
            let ctx = store.build_handoff_context(&id, 16_000)?;
            println!("{ctx}");
        }
        SessionAction::Delete { id } => {
            let sess = store
                .get_session(&id)?
                .with_context(|| format!("session not found: {id}"))?;
            store.delete_session(&sess.id)?;
            println!("Deleted session {}", sess.id);
        }
    }
    Ok(())
}

async fn handle_herdr(args: HerdrArgs) -> Result<()> {
    match args.action.unwrap_or(HerdrAction::Status) {
        HerdrAction::Status => {
            let detected = loomd_core::HerdrConfig::from_env();
            let (active, reachable, error) = match &detected {
                Some(cfg) => {
                    match loomd_core::herdr::probe_socket(&cfg.socket_path, cfg.timeout).await {
                        Ok(()) => (true, true, None),
                        Err(err) => (true, false, Some(err.to_string())),
                    }
                }
                None => (false, false, None),
            };

            if args.json {
                let payload = json!({
                    "active": active,
                    "socket_reachable": reachable,
                    "pane_id": detected.as_ref().map(|c| &c.pane_id),
                    "socket_path": detected.as_ref().map(|c| c.socket_path.display().to_string()),
                    "source": loomd_core::herdr::HERDR_SOURCE,
                    "agent": loomd_core::herdr::HERDR_AGENT,
                    "error": error,
                });
                println!("{}", serde_json::to_string_pretty(&payload)?);
            } else if let Some(cfg) = detected {
                println!("Herdr integration: active");
                println!("  pane_id: {}", cfg.pane_id);
                println!("  socket:  {}", cfg.socket_path.display());
                println!("  source:  {}", cfg.source);
                println!("  agent:   {}", cfg.agent);
                if reachable {
                    println!("  status:  reachable");
                } else {
                    println!(
                        "  status:  unreachable ({})",
                        error.as_deref().unwrap_or("unknown error")
                    );
                }
            } else {
                println!("Herdr integration: inactive (no-op outside a Herdr pane)");
                println!("  Requires HERDR_ENV=1, HERDR_SOCKET_PATH, and HERDR_PANE_ID.");
            }
        }
        HerdrAction::ConfigSnippet => {
            print!(
                r#"# Optional ~/.config/herdr/config.toml launcher binding for loomd
#
# Pane state reporting (working/blocked/idle), session resume metadata, and
# provider display labels activate automatically whenever loomd runs inside a
# Herdr pane — no Herdr config changes are required.
#
# To launch loomd on demand in a Herdr pane with a keybinding, add:
[[keys.command]]
key = "prefix+u"
type = "pane"
command = "loomd"
"#
            );
        }
    }
    Ok(())
}

fn handle_extensions(config: &Config, cwd: &Path, as_json: bool) -> Result<()> {
    let reg = PiCompatRegistry::load(&config.pi_compat, cwd);
    let bridgeable: Vec<String> = reg
        .bridgeable_extensions(&config.pi_compat)
        .into_iter()
        .map(|e| e.name.clone())
        .collect();
    let active_theme = reg
        .resolve_theme(&config.tui.theme)
        .map_or_else(|| "default".to_owned(), |t| t.name.clone());

    if as_json {
        let payload = json!({
            "enabled": config.pi_compat.enabled,
            "ts_bridge_mode": config.pi_compat.ts_bridge,
            "mcp_tool_bridge": config.pi_compat.mcp_tool_bridge,
            "trust_project_pi": config.pi_compat.trust_project_pi,
            "active_theme": active_theme,
            "bridgeable_for_non_pi": bridgeable,
            "registry": reg,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
        return Ok(());
    }

    println!(
        "Pi compatibility: {} (ts_bridge={}, mcp_tool_bridge={}, active_theme={})",
        if config.pi_compat.enabled {
            "enabled"
        } else {
            "disabled"
        },
        config.pi_compat.ts_bridge,
        config.pi_compat.mcp_tool_bridge,
        active_theme
    );
    if let Some(ref dir) = reg.pi_agent_dir {
        println!("Pi agent dir:     {}", dir.display());
    }

    println!("\nPackages ({}):", reg.packages.len());
    for pkg in &reg.packages {
        println!("  - {:24} ({})", pkg.name, pkg.source);
    }

    println!("\nSkills ({}):", reg.skills.len());
    for s in &reg.skills {
        let desc: String = s.description.chars().take(72).collect();
        println!("  - /skill:{:<22} [{}] {}", s.name, s.source, desc);
    }

    println!("\nPrompt Templates ({}):", reg.prompts.len());
    for p in &reg.prompts {
        let desc: String = p.description.chars().take(72).collect();
        println!("  - /{:<28} [{}] {}", p.name, p.source, desc);
    }

    println!("\nThemes ({}):", reg.themes.len());
    for t in &reg.themes {
        let marker = if t.name == active_theme { "*" } else { " " };
        println!("  {marker} {:28} [{}]", t.name, t.source);
    }

    let counts = extension_tier_counts(&reg.extensions);
    let summary: Vec<String> = counts.into_iter().map(|(k, v)| format!("{k}:{v}")).collect();
    println!(
        "\nExtensions ({}{}):",
        reg.extensions.len(),
        if summary.is_empty() {
            String::new()
        } else {
            format!(" — {}", summary.join(", "))
        }
    );
    for ext in &reg.extensions {
        let bridged = if bridgeable.iter().any(|b| b == &ext.name) {
            " [bridged]"
        } else {
            ""
        };
        println!(
            "  - {:<10} {:<24} ({}){} — {}",
            ext.compatibility.as_str(),
            ext.name,
            ext.source,
            bridged,
            ext.reason
        );
    }

    if !reg.diagnostics.is_empty() {
        println!("\nDiagnostics:");
        for d in &reg.diagnostics {
            println!("  ! {d}");
        }
    }
    Ok(())
}

fn init_tracing(verbose: bool) {
    let filter = if verbose {
        "loomd=debug,loomd_core=debug,loomd_drivers=debug,loomd_acp_server=debug"
    } else {
        "warn"
    };
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(filter)),
        )
        .try_init();
}
