//! Interactive Pi-fidelity Ratatui + Crossterm TUI for `loomd`.

pub mod app;
pub mod editor;
pub mod fuzzy;
pub mod markdown;
pub mod menu;
pub mod render;
pub mod selection;
pub mod theme;

use std::collections::HashSet;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
    EventStream, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use futures::StreamExt;
use loomd_core::herdr::{
    format_approval_message, format_error_message, format_rate_limit_message,
    is_blocking_rate_limit, is_rate_limit_error_message,
};
use loomd_core::{
    ApprovalDecision, ApprovalMode, ApprovalOptionKind, Config, DriverFactory, DriverKind,
    DriverSession, HerdrAgentState, HerdrReporter, ModelInfo, Result, RuntimeEvent,
    SessionStartOptions, SessionStore, SlashCommandInfo, StopReason, ThinkingLevel, UiDialogKind,
    UiDialogResponse, UiWidgetPlacement, format_provider_target_label,
};
use loomd_drivers::{StartedSession, check_providers_health, start_selected};
use loomd_pi_compat::{
    BridgeAction, ExpandedInput, PiCompatRegistry, PiExtensionBridge, extension_tier_counts,
};
use ratatui::Terminal;
use ratatui::backend::{CrosstermBackend, TestBackend};
use ratatui::style::{Color, Modifier};
use tokio::sync::{mpsc, oneshot};

use crate::app::{
    AppState, DialogOrigin, NoticeLevel, PendingUiDialog, ResourceSummary, SlashCommand,
    TranscriptItem, expand_at_files, parse_slash_command,
};
use crate::menu::{
    AutocompleteState, AutocompleteTrigger, MenuItem, PickerKind, PickerState, SettingsSnapshot,
    all_model_items, format_token_count, handoff_items, session_items, settings_items, theme_items,
    thinking_items,
};
use crate::render::draw_ui;
use crate::selection::copy_to_clipboard;
use crate::theme::UiTheme;

/// Launch parameters for the interactive TUI.
#[derive(Debug, Clone)]
pub struct TuiLaunchOptions {
    pub provider: String,
    pub model: Option<String>,
    pub thinking_level: Option<ThinkingLevel>,
    pub approval: ApprovalMode,
    pub cwd: PathBuf,
    pub resume_session_id: Option<String>,
    pub continue_latest: bool,
}

struct BashRunResult {
    command: String,
    output: String,
    exit_code: Option<i32>,
    excluded: bool,
}

struct ActiveRuntime {
    driver: Arc<dyn DriverSession>,
    events_rx: mpsc::UnboundedReceiver<RuntimeEvent>,
    models_rx: Option<oneshot::Receiver<(Option<String>, Vec<ModelInfo>)>>,
    thinking_levels_rx: Option<oneshot::Receiver<Vec<ThinkingLevel>>>,
    bash_rx: Option<oneshot::Receiver<BashRunResult>>,
    bash_abort_tx: Option<oneshot::Sender<()>>,
    prompt_rx: Option<oneshot::Receiver<Result<loomd_core::driver::PromptDispatch>>>,
    pending_handoff: Option<String>,
    assistant_buf: String,
    herdr: HerdrReporter,
    turn_blocked_by_error: bool,
    pi_compat: PiCompatRegistry,
    bridge: Option<Arc<PiExtensionBridge>>,
    bridge_rx: Option<mpsc::UnboundedReceiver<BridgeAction>>,
    provider_commands: Vec<SlashCommandInfo>,
    driver_kind: Option<DriverKind>,
    catalog: CatalogDiscovery,
}

/// Background model-catalog discovery for providers other than the active one,
/// so `/model` (`Ctrl+L`) can list every installed provider's models.
struct CatalogDiscovery {
    /// Providers whose catalog was requested (or delivered) during this process.
    requested: HashSet<String>,
    /// Providers with a discovery task still in flight.
    pending: HashSet<String>,
    /// Providers whose most recent discovery failed (shown in the subtitle).
    failed: std::collections::BTreeSet<String>,
    tx: mpsc::UnboundedSender<(String, std::result::Result<Vec<ModelInfo>, String>)>,
    rx: mpsc::UnboundedReceiver<(String, std::result::Result<Vec<ModelInfo>, String>)>,
}

impl Default for CatalogDiscovery {
    fn default() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            requested: HashSet::new(),
            pending: HashSet::new(),
            failed: std::collections::BTreeSet::new(),
            tx,
            rx,
        }
    }
}

fn resolve_concrete_provider(provider: &str, model: Option<&str>) -> Option<String> {
    if provider != "auto" {
        return (!provider.trim().is_empty()).then(|| provider.to_owned());
    }
    model
        .and_then(|m| m.split_once(':').map(|(p, _)| p))
        .filter(|p| !p.trim().is_empty() && *p != "auto")
        .map(str::to_owned)
}

/// Active `(concrete provider, model id)` with any `auto` child prefix stripped.
fn active_concrete_target(state: &AppState) -> (Option<String>, Option<String>) {
    let provider = resolve_concrete_provider(&state.provider, state.model.as_deref());
    let model = state.model.as_deref().map(|m| {
        if state.provider == "auto" {
            m.split_once(':').map_or(m, |(_, rest)| rest).to_owned()
        } else {
            m.to_owned()
        }
    });
    (provider, model)
}

fn model_picker_items(state: &AppState) -> Vec<MenuItem> {
    let (provider, model) = active_concrete_target(state);
    let mut catalog = state.provider_models.clone();
    if let Some(ref p) = provider
        && !state.cached_models.is_empty()
    {
        catalog.insert(p.clone(), state.cached_models.clone());
    }
    all_model_items(
        &state.cached_providers,
        &catalog,
        provider.as_deref(),
        model.as_deref(),
    )
}

fn model_picker_subtitle(pending: usize, failed: &std::collections::BTreeSet<String>) -> String {
    let mut out = "All providers \u{b7} other providers hand off with full context".to_owned();
    if pending > 0 {
        out = format!("{out} \u{b7} discovering {pending} provider(s)\u{2026}");
    }
    if !failed.is_empty() {
        let names: Vec<&str> = failed.iter().map(String::as_str).collect();
        out = format!("{out} \u{b7} unavailable: {}", names.join(", "));
    }
    out
}

/// Discover model catalogs of every installed provider (other than the active
/// one) in the background, once per process. Results arrive on
/// `runtime.catalog.rx` and are persisted via `cache_discovered_models`.
fn spawn_catalog_discovery(
    config: &Config,
    factory: &Arc<dyn DriverFactory>,
    cwd: &Path,
    state: &AppState,
    runtime: &mut ActiveRuntime,
) {
    let (active, _) = active_concrete_target(state);
    for health in &state.cached_providers {
        let name = health.name.as_str();
        if name == "auto"
            || !health.installed
            || active.as_deref() == Some(name)
            || runtime.catalog.requested.contains(name)
        {
            continue;
        }
        let Ok(cfg) = config.provider(name) else {
            continue;
        };
        runtime.catalog.requested.insert(name.to_owned());
        runtime.catalog.pending.insert(name.to_owned());
        runtime.catalog.failed.remove(name);
        let name = name.to_owned();
        let cfg = cfg.clone();
        let factory = Arc::clone(factory);
        let tx = runtime.catalog.tx.clone();
        let mut opts = SessionStartOptions::new(
            name.clone(),
            cwd.to_path_buf(),
            ApprovalMode::Plan,
            cfg.model.clone().or_else(|| config.defaults.model.clone()),
            None,
        );
        opts.require_model = false;
        tokio::spawn(async move {
            let result = tokio::time::timeout(Duration::from_secs(45), async {
                let (driver, _events) = factory
                    .start(&name, &cfg, opts)
                    .await
                    .map_err(|e| e.to_string())?;
                let models = driver.list_models().await.map_err(|e| e.to_string());
                let _ = driver.close().await;
                models
            })
            .await
            .unwrap_or_else(|_| Err("timed out".to_owned()));
            let _ = tx.send((name, result));
        });
    }
}

/// Split `<provider>:<model>` when `<provider>` is a configured loomd provider.
fn split_provider_model<'a>(config: &Config, raw: &'a str) -> Option<(&'a str, &'a str)> {
    let (p, m) = raw.split_once(':')?;
    (p != "auto" && config.provider(p).is_ok() && !m.trim().is_empty()).then_some((p, m))
}

fn spawn_model_prefetch(
    driver: Arc<dyn DriverSession>,
) -> oneshot::Receiver<(Option<String>, Vec<ModelInfo>)> {
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let models = driver.list_models().await.unwrap_or_default();
        let concrete = resolve_concrete_provider(
            driver.provider_name(),
            driver.current_model().as_deref(),
        );
        let _ = tx.send((concrete, models));
    });
    rx
}

fn seed_handoff_caches(config: &Config, store: &SessionStore, state: &mut AppState) {
    state.ranked_providers.clone_from(&config.defaults.ranking);
    if let Ok(stored) = store.load_provider_models() {
        for (prov, models) in stored {
            let entry = state.provider_models.entry(prov).or_default();
            for m in models {
                if !entry.iter().any(|existing| existing.id == m.id) {
                    entry.push(m);
                }
            }
        }
    }
    for (name, cfg) in &config.providers {
        if !cfg.is_enabled() {
            continue;
        }
        if let Some(ref model_id) = cfg.model
            && !model_id.trim().is_empty()
        {
            let entry = state.provider_models.entry(name.clone()).or_default();
            if !entry.iter().any(|existing| existing.id == *model_id) {
                let nested_provider = model_id.split_once('/').map(|(p, _)| p.to_owned());
                entry.push(ModelInfo {
                    id: model_id.clone(),
                    name: model_id.clone(),
                    provider: nested_provider,
                    context_window: None,
                    supports_reasoning: None,
                });
            }
        }
    }
}

fn cache_discovered_models(
    concrete_provider: Option<&str>,
    models: &[ModelInfo],
    store: &SessionStore,
    state: &mut AppState,
) {
    let Some(prov) = concrete_provider else {
        return;
    };
    if prov == "auto" || models.is_empty() {
        return;
    }
    state
        .provider_models
        .insert(prov.to_owned(), models.to_vec());
    let _ = store.save_provider_models(prov, models);
    if let Some(picker) = state.picker.as_mut()
        && matches!(picker.kind, PickerKind::Handoff | PickerKind::Provider)
    {
        let selected_val = picker.selected_item().map(|f| f.item.value.clone());
        let updated = handoff_items(
            &state.cached_providers,
            &state.ranked_providers,
            &state.provider_models,
            &state.provider,
            state.model.as_deref(),
            state.thinking_level,
        );
        picker.replace_items(updated, selected_val.as_deref());
    }
}

fn refresh_model_picker(
    state: &mut AppState,
    status: Option<(usize, &std::collections::BTreeSet<String>)>,
) {
    if !matches!(
        state.picker.as_ref().map(|p| p.kind),
        Some(PickerKind::Model)
    ) {
        return;
    }
    let updated = model_picker_items(state);
    if let Some(picker) = state.picker.as_mut() {
        let selected_val = picker.selected_item().map(|f| f.item.value.clone());
        picker.replace_items(updated, selected_val.as_deref());
        if let Some((pending, failed)) = status {
            picker.subtitle = Some(model_picker_subtitle(pending, failed));
        }
    }
}

fn spawn_thinking_prefetch(
    driver: Arc<dyn DriverSession>,
) -> oneshot::Receiver<Vec<ThinkingLevel>> {
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let levels = driver
            .available_thinking_levels()
            .await
            .unwrap_or_else(|_| ThinkingLevel::standard().to_vec());
        let _ = tx.send(levels);
    });
    rx
}

/// Populate `state.dynamic_commands` and `state.resources` from Pi compat registry, bridge, and provider commands.
fn sync_pi_resources(
    state: &mut AppState,
    pi_compat: &PiCompatRegistry,
    bridge: Option<&Arc<PiExtensionBridge>>,
    provider_commands: &[SlashCommandInfo],
) {
    let mut dyn_cmds: Vec<MenuItem> = Vec::new();

    for tpl in &pi_compat.prompts {
        dyn_cmds.push(MenuItem {
            value: tpl.name.clone(),
            label: tpl.name.clone(),
            badge: Some("[prompt]".to_owned()),
            description: Some(tpl.description.clone()),
            detail: None,
            is_active: false,
            extra_search: tpl.source.clone(),
            accepts_arg: true,
        });
    }

    for skill in &pi_compat.skills {
        let cmd_name = format!("skill:{}", skill.name);
        dyn_cmds.push(MenuItem {
            value: cmd_name.clone(),
            label: cmd_name,
            badge: Some("[skill]".to_owned()),
            description: Some(skill.description.clone()),
            detail: None,
            is_active: false,
            extra_search: format!("{} {}", skill.name, skill.source),
            accepts_arg: true,
        });
    }

    if let Some(b) = bridge {
        for c in &b.commands {
            dyn_cmds.push(MenuItem {
                value: c.name.clone(),
                label: c.name.clone(),
                badge: Some("[ext]".to_owned()),
                description: c.description.clone(),
                detail: None,
                is_active: false,
                extra_search: "extension".to_owned(),
                accepts_arg: true,
            });
        }
    }

    for c in provider_commands {
        if !dyn_cmds.iter().any(|existing| existing.value == c.name) {
            dyn_cmds.push(MenuItem {
                value: c.name.clone(),
                label: c.name.clone(),
                badge: Some(format!("[{}]", c.source)),
                description: c.description.clone(),
                detail: None,
                is_active: false,
                extra_search: c.source.clone(),
                accepts_arg: true,
            });
        }
    }

    state.dynamic_commands = dyn_cmds;

    let mut mcp_servers = Vec::new();
    if let Some(b) = bridge
        && !b.tools.is_empty()
    {
        mcp_servers.push(("loomd-pi-bridge".to_owned(), b.tools.clone()));
    }

    state.resources = ResourceSummary {
        skill_names: pi_compat.skills.iter().map(|s| s.name.clone()).collect(),
        prompt_names: pi_compat.prompts.iter().map(|p| p.name.clone()).collect(),
        extension_names: pi_compat.extensions.iter().map(|e| e.name.clone()).collect(),
        mcp_servers,
        theme_entries: pi_compat
            .themes
            .iter()
            .map(|t| (t.name.clone(), t.source.clone()))
            .collect(),
    };
}

fn apply_theme_by_name(
    state: &mut AppState,
    pi_compat: &PiCompatRegistry,
    requested: &str,
) -> bool {
    if requested.eq_ignore_ascii_case("dark") || requested.eq_ignore_ascii_case("default") {
        "dark".clone_into(&mut state.theme_name);
        state.theme = UiTheme::dark();
        true
    } else if requested.eq_ignore_ascii_case("light") {
        "light".clone_into(&mut state.theme_name);
        state.theme = UiTheme::light();
        true
    } else if let Some(pi_theme) = pi_compat.resolve_theme(requested) {
        state.theme_name.clone_from(&pi_theme.name);
        state.theme = UiTheme::from_pi_theme(pi_theme);
        true
    } else {
        false
    }
}

/// Run the interactive Pi-fidelity TUI until the user exits.
pub async fn run_tui(
    config: Config,
    factory: Arc<dyn DriverFactory>,
    opts: TuiLaunchOptions,
) -> Result<()> {
    let store = SessionStore::open(&config.store_path())?;

    // Resolve initial session (resume, continue, or create fresh)
    let (mut session_record, initial_provider, initial_model, resume_native_id, resumed_existing) =
        if let Some(ref sid) = opts.resume_session_id {
            let rec = store
                .get_session(sid)?
                .ok_or_else(|| loomd_core::CoreError::SessionNotFound(sid.clone()))?;
            let p = rec.provider.clone();
            let m = opts.model.clone().or_else(|| rec.model.clone());
            let n = rec.native_session_id.clone();
            (rec, p, m, n, true)
        } else if opts.continue_latest {
            let cwd_str = opts.cwd.to_string_lossy().into_owned();
            if let Some(rec) = store.latest_session(Some(&cwd_str))? {
                let p = rec.provider.clone();
                let m = opts.model.clone().or_else(|| rec.model.clone());
                let n = rec.native_session_id.clone();
                (rec, p, m, n, true)
            } else {
                let rec = store.create_session(
                    "TUI session",
                    &opts.provider,
                    opts.model.as_deref(),
                    &cwd_str,
                    None,
                )?;
                (rec, opts.provider.clone(), opts.model.clone(), None, false)
            }
        } else {
            let cwd_str = opts.cwd.to_string_lossy().into_owned();
            let rec = store.create_session(
                "TUI session",
                &opts.provider,
                opts.model.as_deref(),
                &cwd_str,
                None,
            )?;
            (rec, opts.provider.clone(), opts.model.clone(), None, false)
        };

    let pi_compat = PiCompatRegistry::load(&config.pi_compat, &opts.cwd);
    let initial_thinking = opts.thinking_level.or_else(|| {
        pi_compat
            .ui_settings
            .default_thinking_level
            .as_deref()
            .and_then(|s| s.parse::<ThinkingLevel>().ok())
    });

    let mut start_opts = SessionStartOptions::new(
        initial_provider.clone(),
        opts.cwd.clone(),
        opts.approval,
        initial_model.clone(),
        resume_native_id,
    );
    start_opts.thinking_level = initial_thinking;
    start_opts.emit_unsolicited_events = true;

    let StartedSession {
        driver,
        events: events_rx,
        bridge,
        bridge_events: bridge_rx,
        kind: driver_kind,
    } = start_selected(&config, &factory, &pi_compat, start_opts).await?;
    let provider_commands = driver.list_commands().await.unwrap_or_default();
    if let Some(ref b) = bridge {
        b.notify_event("session_start", serde_json::json!({})).await;
    }

    let mut state = AppState::with_cwd(
        opts.cwd.clone(),
        initial_provider.clone(),
        driver.current_model().or(initial_model),
        opts.approval,
        session_record.id.clone(),
    );
    state.cached_providers = check_providers_health(&config);
    seed_handoff_caches(&config, &store, &mut state);
    if let Some(lvl) = driver.current_thinking_level().or(initial_thinking) {
        state.thinking_level = lvl;
    }
    if session_record.title != "TUI session" && !session_record.title.is_empty() {
        state.session_name = Some(session_record.title.clone());
    }

    // Apply user's Pi settings.json UI preferences (quietStartup, hideThinkingBlock, editorPaddingX, theme, etc.)
    if let Some(q) = pi_compat.ui_settings.quiet_startup {
        state.quiet_startup = q;
    }
    if let Some(h) = pi_compat.ui_settings.hide_thinking_block {
        state.hide_thinking = h;
    }
    if let Some(p) = pi_compat.ui_settings.editor_padding_x {
        state.editor_padding_x = p;
    }
    if let Some(max_items) = pi_compat.ui_settings.autocomplete_max_items {
        state.autocomplete_max_items = max_items;
    }

    if config.pi_compat.themes {
        let _ = apply_theme_by_name(&mut state, &pi_compat, &config.tui.theme);
    }
    sync_pi_resources(&mut state, &pi_compat, bridge.as_ref(), &provider_commands);

    // Preload prior messages when resuming a saved session.
    if let Ok(prior) = store.get_messages(&session_record.id)
        && !prior.is_empty()
    {
        for msg in prior {
            if msg.role == "user" {
                state.items.push(TranscriptItem::User { text: msg.content });
            } else {
                state.items.push(TranscriptItem::Assistant {
                    provider: msg.provider,
                    model: msg.model,
                    thinking: String::new(),
                    text: msg.content,
                });
            }
        }
    }

    let herdr = HerdrReporter::from_env();
    let start_source = if resumed_existing {
        "resume"
    } else {
        "startup"
    };
    herdr.report_state(HerdrAgentState::Idle, Some(&session_record.id), None);
    herdr.report_session(&session_record.id, Some(start_source));
    herdr.report_metadata(&state.provider, state.model.as_deref());

    let models_rx = Some(spawn_model_prefetch(Arc::clone(&driver)));
    let thinking_levels_rx = Some(spawn_thinking_prefetch(Arc::clone(&driver)));
    let mut runtime = ActiveRuntime {
        catalog: CatalogDiscovery::default(),
        driver,
        events_rx,
        models_rx,
        thinking_levels_rx,
        bash_rx: None,
        bash_abort_tx: None,
        prompt_rx: None,
        pending_handoff: if resumed_existing && initial_provider == "auto" {
            Some(store.build_handoff_context(&session_record.id, 16_000)?)
        } else {
            None
        },
        assistant_buf: String::new(),
        herdr,
        turn_blocked_by_error: false,
        pi_compat,
        bridge,
        bridge_rx,
        provider_commands,
        driver_kind,
    };

    // Enter terminal raw mode with RAII-like cleanup guarantee.
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(
        stdout,
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste
    )?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    let _ = terminal.hide_cursor();

    let run_result = tui_event_loop(
        &mut terminal,
        &config,
        &factory,
        &store,
        &opts.cwd,
        &mut session_record.id,
        &mut state,
        &mut runtime,
    )
    .await;

    if let Some(ref b) = runtime.bridge {
        b.shutdown().await;
    }
    let _ = runtime.driver.close().await;
    runtime.herdr.release_and_shutdown().await;
    let _ = disable_raw_mode();
    let _ = execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture,
        DisableBracketedPaste
    );
    let _ = terminal.show_cursor();

    run_result
}

async fn recv_bridge_action(
    rx: &mut Option<mpsc::UnboundedReceiver<BridgeAction>>,
) -> Option<BridgeAction> {
    match rx {
        Some(ch) => ch.recv().await,
        None => std::future::pending().await,
    }
}

#[allow(clippy::too_many_arguments)]
async fn tui_event_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    config: &Config,
    factory: &Arc<dyn DriverFactory>,
    store: &SessionStore,
    cwd: &Path,
    session_id: &mut String,
    state: &mut AppState,
    runtime: &mut ActiveRuntime,
) -> Result<()> {
    let mut term_events = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_millis(120));

    loop {
        terminal.draw(|frame| draw_ui(frame, state))?;

        tokio::select! {
            _ = tick.tick() => {
                if state.streaming || state.running_bash {
                    state.spinner_tick = state.spinner_tick.wrapping_add(1);
                }
                state.expire_copied_badge(Instant::now());
                if let Some(armed) = state.ctrl_c_armed_at
                    && armed.elapsed() > Duration::from_millis(1800)
                {
                    state.ctrl_c_armed_at = None;
                    if state.transient_notice.as_deref() == Some("Press Ctrl+C again to exit") {
                        state.clear_notice();
                    }
                }
            }
            models_res = async {
                match runtime.models_rx.as_mut() {
                    Some(rx) => rx.await.ok(),
                    None => std::future::pending().await,
                }
            } => {
                runtime.models_rx = None;
                if let Some((concrete_provider, models)) = models_res {
                    state.cached_models.clone_from(&models);
                    state.models_loaded = true;
                    cache_discovered_models(concrete_provider.as_deref(), &models, store, state);
                    refresh_model_picker(state, None);
                    state.sync_context_window_from_models();
                    state.refresh_autocomplete(cwd, store);
                }
            }
            Some((provider, result)) = runtime.catalog.rx.recv() => {
                runtime.catalog.pending.remove(&provider);
                match result {
                    Ok(models) if !models.is_empty() => {
                        cache_discovered_models(Some(&provider), &models, store, state);
                    }
                    Ok(_) => {}
                    Err(err) => {
                        // Allow the next `/model` open to retry this provider.
                        runtime.catalog.requested.remove(&provider);
                        runtime.catalog.failed.insert(provider.clone());
                        tracing::debug!(provider = %provider, error = %err, "model catalog discovery failed");
                    }
                }
                refresh_model_picker(
                    state,
                    Some((runtime.catalog.pending.len(), &runtime.catalog.failed)),
                );
            }
            thinking_res = async {
                match runtime.thinking_levels_rx.as_mut() {
                    Some(rx) => rx.await.ok(),
                    None => std::future::pending().await,
                }
            } => {
                runtime.thinking_levels_rx = None;
                if let Some(levels) = thinking_res
                    && !levels.is_empty()
                {
                    state.available_thinking_levels = levels;
                }
            }
            prompt_res = async {
                match runtime.prompt_rx.as_mut() {
                    Some(rx) => rx.await.ok(),
                    None => std::future::pending().await,
                }
            } => {
                runtime.prompt_rx = None;
                match prompt_res {
                    Some(Ok(loomd_core::driver::PromptDispatch::CancelledBeforeSend)) => {
                        state.streaming = false;
                        runtime.herdr.report_state(HerdrAgentState::Idle, Some(session_id), None);
                    }
                    Some(Err(err)) => {
                        handle_prompt_send_error(&err, session_id, state, runtime);
                    }
                    _ => {}
                }
            }
            bash_res = async {
                match runtime.bash_rx.as_mut() {
                    Some(rx) => rx.await.ok(),
                    None => std::future::pending().await,
                }
            } => {
                runtime.bash_rx = None;
                runtime.bash_abort_tx = None;
                state.running_bash = false;
                if let Some(res) = bash_res {
                    if !res.excluded {
                        state.pending_bash_context.push((res.command.clone(), res.output.clone()));
                    }
                    state.items.push(TranscriptItem::Bash {
                        command: res.command,
                        output: res.output,
                        exit_code: res.exit_code,
                        excluded_from_context: res.excluded,
                    });
                    state.scroll_from_bottom = 0;
                }
            }
            maybe_bridge = recv_bridge_action(&mut runtime.bridge_rx) => {
                match maybe_bridge {
                    Some(BridgeAction::Runtime(evt)) => {
                        handle_runtime_event(evt, DialogOrigin::PiBridge, state, runtime, store, session_id);
                    }
                    Some(BridgeAction::SendUserMessage { content }) => {
                        submit_prompt_text(
                            &content,
                            &content,
                            cwd,
                            store,
                            session_id,
                            state,
                            runtime,
                        ).await;
                    }
                    None => {
                        runtime.bridge_rx = None;
                    }
                }
            }
            maybe_evt = runtime.events_rx.recv() => {
                if let Some(evt) = maybe_evt {
                    let completed = matches!(evt, RuntimeEvent::TurnCompleted { .. });
                    handle_runtime_event(evt, DialogOrigin::Driver, state, runtime, store, session_id);
                    if completed {
                        if let Some(ref b) = runtime.bridge {
                            b.notify_event("agent_end", serde_json::json!({})).await;
                        }
                        // Drain locally queued follow-up message (for non-Pi drivers that don't natively queue follow-ups).
                        if !state.streaming && !state.queued_followups.is_empty() {
                            let next_msg = state.queued_followups.remove(0);
                            submit_prompt_text(
                                &next_msg,
                                &next_msg,
                                cwd,
                                store,
                                session_id,
                                state,
                                runtime,
                            ).await;
                        }
                    }
                } else {
                    let was_streaming = state.streaming;
                    state.streaming = false;
                    state.push_notice(
                        "Provider process exited (use /provider <name> to reconnect).",
                        NoticeLevel::Warning,
                    );
                    if was_streaming {
                        runtime.herdr.report_state(
                            HerdrAgentState::Blocked,
                            Some(session_id),
                            Some("Provider exited unexpectedly"),
                        );
                    } else {
                        runtime.herdr.report_state(
                            HerdrAgentState::Idle,
                            Some(session_id),
                            None,
                        );
                    }
                }
            }
            maybe_input = term_events.next() => {
                match maybe_input {
                    Some(Ok(Event::Key(key))) => {
                        // Ctrl+G external editor needs terminal control, so intercept here.
                        if key.modifiers.contains(KeyModifiers::CONTROL)
                            && key.code == KeyCode::Char('g')
                            && state.picker.is_none()
                            && state.pending_approval.is_none()
                            && state.pending_dialog.is_none()
                        {
                            open_external_editor(terminal, state)?;
                            state.refresh_autocomplete(cwd, store);
                            continue;
                        }
                        if handle_key_event(
                            key,
                            config,
                            factory,
                            store,
                            cwd,
                            session_id,
                            state,
                            runtime,
                        ).await? {
                            break;
                        }
                    }
                    Some(Ok(Event::Paste(pasted))) => {
                        handle_paste_event(&pasted, cwd, store, state);
                    }
                    Some(Ok(Event::Mouse(mouse))) => {
                        if let Some(copied) = handle_mouse_event(mouse, state, Instant::now()) {
                            copy_to_clipboard(terminal.backend_mut(), &copied);
                        }
                    }
                    Some(Ok(Event::Resize(_, _))) => {
                        state.clear_selection();
                    }
                    Some(Err(err)) => return Err(err.into()),
                    None => break,
                    _ => {}
                }
            }
        }
    }

    Ok(())
}

/// Handle a terminal mouse event (wheel scroll or click-and-drag text selection).
/// Returns `Some(text)` when a drag or multi-click finishes over non-empty text and should be
/// copied to the clipboard.
fn handle_mouse_event(mouse: MouseEvent, state: &mut AppState, now: Instant) -> Option<String> {
    match mouse.kind {
        MouseEventKind::ScrollUp => {
            state.clear_idle_selection();
            if let Some(picker) = state.picker.as_mut() {
                picker.move_up();
            } else {
                state.scroll_from_bottom = state.scroll_from_bottom.saturating_add(3);
            }
            None
        }
        MouseEventKind::ScrollDown => {
            state.clear_idle_selection();
            if let Some(picker) = state.picker.as_mut() {
                picker.move_down();
            } else {
                state.scroll_from_bottom = state.scroll_from_bottom.saturating_sub(3);
            }
            None
        }
        MouseEventKind::Down(MouseButton::Left) => {
            state.begin_selection(mouse.column, mouse.row, now);
            None
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            state.update_selection(mouse.column, mouse.row);
            None
        }
        MouseEventKind::Up(MouseButton::Left) => {
            state.finish_selection(mouse.column, mouse.row, now)
        }
        _ => None,
    }
}

fn sanitize_single_line_paste(text: &str) -> String {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let trimmed = normalized.trim_end_matches('\n');
    let mut out = String::with_capacity(trimmed.len());
    for ch in trimmed.chars() {
        if ch == '\n' || ch == '\t' {
            out.push(' ');
        } else if !ch.is_control() {
            out.push(ch);
        }
    }
    out
}

fn sanitize_editor_paste(text: &str) -> String {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let trimmed = normalized.trim_end_matches('\n');
    let mut out = String::with_capacity(trimmed.len());
    for ch in trimmed.chars() {
        if ch == '\n' || ch == '\t' || !ch.is_control() {
            out.push(ch);
        }
    }
    out
}

fn handle_paste_event(text: &str, cwd: &Path, store: &SessionStore, state: &mut AppState) {
    state.clear_idle_selection();
    if state.pending_approval.is_some() {
        return;
    }
    if let Some(dlg) = state.pending_dialog.as_mut() {
        if matches!(dlg.request.kind, UiDialogKind::Input | UiDialogKind::Editor) {
            let cleaned = sanitize_single_line_paste(text);
            dlg.text_input.push_str(&cleaned);
        }
        return;
    }
    if let Some(picker) = state.picker.as_mut() {
        let cleaned = sanitize_single_line_paste(text);
        if !cleaned.is_empty() {
            picker.insert_str(&cleaned);
        }
        return;
    }
    let cleaned = sanitize_editor_paste(text);
    if cleaned.is_empty() {
        return;
    }
    state.editor.insert_str(&cleaned);
    state.refresh_autocomplete(cwd, store);
}

/// Suspend raw mode, open current editor text in `$VISUAL` / `$EDITOR` / `nano`, and restore TUI (`Ctrl+G`).
fn open_external_editor(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    state: &mut AppState,
) -> Result<()> {
    let editor_cmd = std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .unwrap_or_else(|_| "nano".to_owned());

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let tmp_path = std::env::temp_dir().join(format!("loomd-edit-{}-{stamp}.md", std::process::id()));
    std::fs::write(&tmp_path, &state.editor.text)?;

    let _ = disable_raw_mode();
    let _ = execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture,
        DisableBracketedPaste
    );
    let _ = terminal.show_cursor();

    let status = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!("{editor_cmd} \"$1\""))
        .arg("loomd-editor")
        .arg(&tmp_path)
        .status();

    let _ = enable_raw_mode();
    let _ = execute!(
        terminal.backend_mut(),
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste
    );
    let _ = terminal.clear();

    if status.is_ok_and(|s| s.success())
        && let Ok(updated) = std::fs::read_to_string(&tmp_path)
    {
        let trimmed = updated.trim_end_matches('\n').to_owned();
        state.editor.set_text(trimmed);
    }
    let _ = std::fs::remove_file(&tmp_path);
    Ok(())
}

fn handle_runtime_event(
    event: RuntimeEvent,
    origin: DialogOrigin,
    state: &mut AppState,
    runtime: &mut ActiveRuntime,
    store: &SessionStore,
    session_id: &str,
) {
    match event {
        RuntimeEvent::SessionStarted {
            native_session_id,
            model,
            ..
        } => {
            if model.is_some() {
                state.model.clone_from(&model);
                state.sync_context_window_from_models();
                runtime
                    .herdr
                    .report_metadata(&state.provider, state.model.as_deref());
            }
            let _ = store.update_session_runtime(
                session_id,
                &state.provider,
                model.as_deref(),
                native_session_id.as_deref(),
            );
        }
        RuntimeEvent::TextDelta { text } => {
            runtime.assistant_buf.push_str(&text);
            state.append_text_delta(&text);
        }
        RuntimeEvent::ThinkingDelta { text } => {
            state.append_thinking_delta(&text);
        }
        RuntimeEvent::ToolCall {
            id,
            title,
            kind,
            status,
            input,
            output,
        } => {
            state.upsert_tool(&id, &title, kind, status, input, output);
        }
        RuntimeEvent::ApprovalRequested(req) => {
            let herdr_msg = format_approval_message(&req);
            state.approval_selected = 0;
            state.pending_approval = Some(req);
            runtime.herdr.report_state(
                HerdrAgentState::Blocked,
                Some(session_id),
                Some(&herdr_msg),
            );
        }
        RuntimeEvent::Usage(usage_stats) => {
            state.telemetry.record(&usage_stats);
        }
        RuntimeEvent::RateLimit(rl) => {
            state.push_notice(
                format!(
                    "Rate limit [{}]: {} {}",
                    rl.limit_type.as_deref().unwrap_or("quota"),
                    rl.status,
                    rl.message.as_deref().unwrap_or("")
                ),
                NoticeLevel::Warning,
            );
            if is_blocking_rate_limit(&rl) {
                runtime.turn_blocked_by_error = true;
                let herdr_msg = format_rate_limit_message(&rl);
                runtime.herdr.report_state(
                    HerdrAgentState::Blocked,
                    Some(session_id),
                    Some(&herdr_msg),
                );
            }
        }
        RuntimeEvent::Notice { level, message } => {
            let lvl = match level.to_ascii_lowercase().as_str() {
                "error" => NoticeLevel::Error,
                "warning" | "warn" => NoticeLevel::Warning,
                "info" => NoticeLevel::Info,
                _ => NoticeLevel::Muted,
            };
            state.push_notice(message, lvl);
        }
        RuntimeEvent::UiStatus { key, text } => match text {
            Some(val) if !val.trim().is_empty() => {
                state.status_badges.insert(key, val);
            }
            _ => {
                state.status_badges.remove(&key);
            }
        },
        RuntimeEvent::UiWidget {
            key,
            lines,
            placement,
        } => {
            let map = match placement {
                UiWidgetPlacement::AboveEditor => &mut state.above_widgets,
                UiWidgetPlacement::BelowEditor => &mut state.below_widgets,
            };
            match lines {
                Some(l) if !l.is_empty() => {
                    map.insert(key, l);
                }
                _ => {
                    map.remove(&key);
                }
            }
        }
        RuntimeEvent::UiTitle { title } => {
            let sanitized: String = title.chars().filter(|c| !c.is_control()).collect();
            let mut stdout = io::stdout();
            let _ = write!(stdout, "\x1b]0;{sanitized}\x07");
            let _ = stdout.flush();
        }
        RuntimeEvent::SetEditorText { text } => {
            state.editor.set_text(text);
        }
        RuntimeEvent::UiDialogRequested(req) => {
            let initial_text = req.prefill.clone().unwrap_or_default();
            state.pending_dialog = Some(PendingUiDialog {
                request: req,
                origin,
                selected: 0,
                text_input: initial_text,
            });
        }
        RuntimeEvent::Error { message, fatal } => {
            state.push_notice(format!("Error: {message}"), NoticeLevel::Error);
            if fatal || is_rate_limit_error_message(&message) {
                runtime.turn_blocked_by_error = true;
                let herdr_msg = format_error_message(&message);
                runtime.herdr.report_state(
                    HerdrAgentState::Blocked,
                    Some(session_id),
                    Some(&herdr_msg),
                );
            }
        }
        RuntimeEvent::TurnCompleted { stop_reason, usage } => {
            state.streaming = false;
            state.queued_steering.clear();
            if let Some(u) = usage {
                state.telemetry.record(&u);
            }
            if !runtime.assistant_buf.is_empty() {
                let _ = store.append_message(
                    session_id,
                    "assistant",
                    &runtime.assistant_buf,
                    &state.provider,
                    state.model.as_deref(),
                );
                runtime.assistant_buf.clear();
            }
            let keep_blocked = matches!(stop_reason, StopReason::Error | StopReason::TransportLost)
                && runtime.turn_blocked_by_error;
            runtime.turn_blocked_by_error = false;
            if !keep_blocked {
                runtime
                    .herdr
                    .report_state(HerdrAgentState::Idle, Some(session_id), None);
            }
        }
        RuntimeEvent::ProviderExtension { .. } => {}
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_key_event(
    key: KeyEvent,
    config: &Config,
    factory: &Arc<dyn DriverFactory>,
    store: &SessionStore,
    cwd: &Path,
    session_id: &mut String,
    state: &mut AppState,
    runtime: &mut ActiveRuntime,
) -> Result<bool> {
    state.clear_idle_selection();

    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);

    // Clear transient notice on any ordinary key press (except second Ctrl+C check below).
    if !(ctrl && key.code == KeyCode::Char('c')) {
        state.ctrl_c_armed_at = None;
        state.clear_notice();
    }

    // 1. Inline extension UI dialog takes priority.
    if let Some(mut dlg) = state.pending_dialog.take() {
        let mut response: Option<UiDialogResponse> = None;
        match dlg.request.kind {
            UiDialogKind::Confirm => match key.code {
                KeyCode::Char('y' | 'Y') => {
                    response = Some(UiDialogResponse::Confirmed { confirmed: true });
                }
                KeyCode::Char('n' | 'N') => {
                    response = Some(UiDialogResponse::Confirmed { confirmed: false });
                }
                KeyCode::Enter => {
                    response = Some(UiDialogResponse::Confirmed {
                        confirmed: dlg.selected == 0,
                    });
                }
                KeyCode::Left | KeyCode::Up | KeyCode::Char('k') => dlg.selected = 0,
                KeyCode::Right | KeyCode::Down | KeyCode::Char('j') => dlg.selected = 1,
                KeyCode::Esc => response = Some(UiDialogResponse::Cancelled),
                KeyCode::Char('c') if ctrl => response = Some(UiDialogResponse::Cancelled),
                _ => {}
            },
            UiDialogKind::Select => match key.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    dlg.selected = dlg.selected.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if !dlg.request.options.is_empty() {
                        dlg.selected = (dlg.selected + 1).min(dlg.request.options.len() - 1);
                    }
                }
                KeyCode::Enter => {
                    if let Some(val) = dlg.request.options.get(dlg.selected) {
                        response = Some(UiDialogResponse::Value { value: val.clone() });
                    } else {
                        response = Some(UiDialogResponse::Cancelled);
                    }
                }
                KeyCode::Esc => response = Some(UiDialogResponse::Cancelled),
                KeyCode::Char('c') if ctrl => response = Some(UiDialogResponse::Cancelled),
                _ => {}
            },
            UiDialogKind::Input | UiDialogKind::Editor => match key.code {
                KeyCode::Enter => {
                    response = Some(UiDialogResponse::Value {
                        value: dlg.text_input.clone(),
                    });
                }
                KeyCode::Esc => response = Some(UiDialogResponse::Cancelled),
                KeyCode::Char('c') if ctrl => response = Some(UiDialogResponse::Cancelled),
                KeyCode::Backspace => {
                    dlg.text_input.pop();
                }
                KeyCode::Char(c) if !ctrl && !alt => {
                    dlg.text_input.push(c);
                }
                _ => {}
            },
        }

        if let Some(resp) = response {
            match dlg.origin {
                DialogOrigin::Driver => {
                    let _ = runtime
                        .driver
                        .respond_ui_dialog(&dlg.request.request_id, resp)
                        .await;
                }
                DialogOrigin::PiBridge => {
                    if let Some(ref b) = runtime.bridge {
                        let _ = b.respond_ui_dialog(&dlg.request.request_id, &resp);
                    }
                }
            }
        } else {
            state.pending_dialog = Some(dlg);
        }
        return Ok(false);
    }

    // 2. Inline tool approval prompt (only when a wrapped non-Pi driver explicitly prompts).
    if let Some(req) = state.pending_approval.clone() {
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                state.approval_selected = state.approval_selected.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if !req.options.is_empty() {
                    state.approval_selected =
                        (state.approval_selected + 1).min(req.options.len() - 1);
                }
            }
            KeyCode::Enter => {
                let decision = req.options.get(state.approval_selected).map_or(
                    ApprovalDecision::Cancel,
                    |opt| match opt.kind {
                        ApprovalOptionKind::AllowOnce => ApprovalDecision::AllowOnce {
                            option_id: Some(opt.id.clone()),
                        },
                        ApprovalOptionKind::AllowAlways => ApprovalDecision::AllowSession {
                            option_id: Some(opt.id.clone()),
                        },
                        ApprovalOptionKind::RejectOnce | ApprovalOptionKind::RejectAlways => {
                            ApprovalDecision::Deny {
                                option_id: Some(opt.id.clone()),
                                reason: Some("denied in TUI".to_owned()),
                            }
                        }
                    },
                );
                let _ = runtime
                    .driver
                    .respond_approval(&req.request_id, decision)
                    .await;
                state.pending_approval = None;
                runtime
                    .herdr
                    .report_state(HerdrAgentState::Working, Some(session_id), None);
            }
            KeyCode::Char('y' | 'Y') => {
                let _ = runtime
                    .driver
                    .respond_approval(
                        &req.request_id,
                        ApprovalDecision::AllowOnce { option_id: None },
                    )
                    .await;
                state.pending_approval = None;
                runtime
                    .herdr
                    .report_state(HerdrAgentState::Working, Some(session_id), None);
            }
            KeyCode::Char('n' | 'N') | KeyCode::Esc => {
                let _ = runtime
                    .driver
                    .respond_approval(
                        &req.request_id,
                        ApprovalDecision::Deny {
                            option_id: None,
                            reason: Some("denied by user".to_owned()),
                        },
                    )
                    .await;
                state.pending_approval = None;
                runtime
                    .herdr
                    .report_state(HerdrAgentState::Working, Some(session_id), None);
            }
            _ => {}
        }
        return Ok(false);
    }

    if state.cached_providers.is_empty() {
        state.cached_providers = check_providers_health(config);
        seed_handoff_caches(config, store, state);
    }

    // 3. Inline Pi-style interactive selector (`/model`, `/thinking`, `/provider`, `/handoff`, `/resume`, `/settings`, `/theme`, `/mcp`).
    if state.picker.is_some() {
        return handle_picker_key(key, config, factory, store, cwd, session_id, state, runtime)
            .await;
    }

    // 4. Pi Global Application Shortcuts
    // Escape: abort running bash, abort streaming (restoring queued msgs), or dismiss autocomplete.
    if key.code == KeyCode::Esc {
        if state.autocomplete.is_visible() {
            state.autocomplete.dismiss(&state.editor.text);
            return Ok(false);
        }
        if state.running_bash {
            if let Some(tx) = runtime.bash_abort_tx.take() {
                let _ = tx.send(());
            }
            state.set_notice("Aborted bash command");
            return Ok(false);
        }
        if state.streaming {
            runtime.driver.cancel_pending_prompt();
            let native_cleared = runtime
                .driver
                .clear_queued_messages()
                .await
                .unwrap_or_default();
            let _ = runtime.driver.interrupt().await;
            restore_queued_to_editor(state, native_cleared);
            state.set_notice("Aborting...");
            return Ok(false);
        }
        return Ok(false);
    }

    // Ctrl+C: Pi's exact clear-first / double-press-to-exit behavior.
    if ctrl && key.code == KeyCode::Char('c') {
        if !state.editor.is_empty() {
            state.editor.clear();
            state.ctrl_c_armed_at = None;
            state.refresh_autocomplete(cwd, store);
            return Ok(false);
        }
        if let Some(armed) = state.ctrl_c_armed_at
            && armed.elapsed() <= Duration::from_millis(1800)
        {
            return Ok(true);
        }
        state.ctrl_c_armed_at = Some(Instant::now());
        state.set_notice("Press Ctrl+C again to exit");
        return Ok(false);
    }

    // Ctrl+D: Exit when editor empty; otherwise delete character forward (exact Pi behavior).
    if ctrl && key.code == KeyCode::Char('d') {
        if state.editor.is_empty() {
            return Ok(true);
        }
        state.editor.delete_forward();
        state.refresh_autocomplete(cwd, store);
        return Ok(false);
    }

    // Shift+Tab (BackTab) or Ctrl+Shift+Tab: Cycle thinking level and forward to driver!
    if key.code == KeyCode::BackTab || (key.code == KeyCode::Tab && shift) {
        cycle_thinking_level(state, runtime).await;
        return Ok(false);
    }

    // Ctrl+L: Open model selector (`/model`).
    if ctrl && key.code == KeyCode::Char('l') {
        return handle_slash_command(
            SlashCommand::Model(None),
            "/model",
            config,
            factory,
            store,
            cwd,
            session_id,
            state,
            runtime,
        )
        .await;
    }

    // Ctrl+P / Shift+Ctrl+P (or Alt+P): Cycle models forward / backward (when autocomplete is NOT visible).
    if !state.autocomplete.is_visible() {
        if ctrl && matches!(key.code, KeyCode::Char('p' | 'P')) {
            let backward = shift || key.code == KeyCode::Char('P');
            cycle_model(backward, store, session_id, state, runtime).await;
            return Ok(false);
        }
        if alt && key.code == KeyCode::Char('p') {
            cycle_model(true, store, session_id, state, runtime).await;
            return Ok(false);
        }
    }

    // Ctrl+O: Toggle startup help details (when empty) OR toggle tool output expansion!
    if ctrl && key.code == KeyCode::Char('o') {
        if state.items.is_empty() && !state.quiet_startup {
            state.show_startup_details = !state.show_startup_details;
        } else {
            state.expand_tools = !state.expand_tools;
            state.set_notice(if state.expand_tools {
                "Tool output: expanded"
            } else {
                "Tool output: collapsed"
            });
        }
        return Ok(false);
    }

    // Ctrl+T: Toggle thinking block visibility!
    if ctrl && key.code == KeyCode::Char('t') {
        state.hide_thinking = !state.hide_thinking;
        state.set_notice(if state.hide_thinking {
            "Thinking blocks: hidden"
        } else {
            "Thinking blocks: shown"
        });
        return Ok(false);
    }

    // Ctrl+X: Copy last assistant message to clipboard!
    if ctrl && key.code == KeyCode::Char('x') {
        copy_last_assistant_message(state);
        return Ok(false);
    }

    // Alt+Up: Restore queued steering/follow-up messages back to editor!
    if alt && key.code == KeyCode::Up {
        let native_cleared = runtime
            .driver
            .clear_queued_messages()
            .await
            .unwrap_or_default();
        if restore_queued_to_editor(state, native_cleared) {
            state.refresh_autocomplete(cwd, store);
        }
        return Ok(false);
    }

    // 5. Inline fzf autocomplete menu navigation when visible below the editor.
    if state.autocomplete.is_visible() {
        let max_vis = state.autocomplete_max_items;
        match key.code {
            KeyCode::Up => {
                state.autocomplete.move_up(max_vis);
                return Ok(false);
            }
            KeyCode::Down => {
                state.autocomplete.move_down(max_vis);
                return Ok(false);
            }
            KeyCode::Char('p') if ctrl => {
                state.autocomplete.move_up(max_vis);
                return Ok(false);
            }
            KeyCode::Char('n') if ctrl => {
                state.autocomplete.move_down(max_vis);
                return Ok(false);
            }
            KeyCode::Tab => {
                state.accept_autocomplete_completion(cwd, store);
                return Ok(false);
            }
            KeyCode::Enter if !shift && !alt => {
                let trigger = state.autocomplete.trigger.clone();
                let selected = state.autocomplete.selected_item().cloned();
                if let (Some(trig), Some(sel)) = (trigger, selected) {
                    match trig {
                        AutocompleteTrigger::AtFile { .. } => {
                            state.accept_autocomplete_completion(cwd, store);
                            return Ok(false);
                        }
                        AutocompleteTrigger::SlashCommand { .. } => {
                            let full_cmd = format!("/{}", sel.item.value);
                            let _ = state.editor.take_input();
                            state.autocomplete = AutocompleteState::default();
                            state.scroll_from_bottom = 0;
                            if let Some(cmd) = parse_slash_command(&full_cmd) {
                                return handle_slash_command(
                                    cmd, &full_cmd, config, factory, store, cwd, session_id, state,
                                    runtime,
                                )
                                .await;
                            }
                            return Ok(false);
                        }
                        AutocompleteTrigger::SlashArg { cmd_name, .. } => {
                            let full_cmd = format!("/{cmd_name} {}", sel.item.value);
                            let _ = state.editor.take_input();
                            state.autocomplete = AutocompleteState::default();
                            state.scroll_from_bottom = 0;
                            if let Some(cmd) = parse_slash_command(&full_cmd) {
                                return handle_slash_command(
                                    cmd, &full_cmd, config, factory, store, cwd, session_id, state,
                                    runtime,
                                )
                                .await;
                            }
                            return Ok(false);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    // 6. Transcript scrolling & Pi Multiline Editor bindings.
    match key.code {
        KeyCode::PageUp => {
            state.scroll_from_bottom = state.scroll_from_bottom.saturating_add(10);
        }
        KeyCode::PageDown => {
            state.scroll_from_bottom = state.scroll_from_bottom.saturating_sub(10);
        }
        KeyCode::Home if ctrl => {
            state.scroll_from_bottom = u16::MAX / 2;
        }
        KeyCode::End if ctrl => {
            state.scroll_from_bottom = 0;
        }
        KeyCode::Up => {
            state.editor.move_up_or_history();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Down => {
            state.editor.move_down_or_history();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Left if ctrl || alt => {
            state.editor.move_word_left();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Right if ctrl || alt => {
            state.editor.move_word_right();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Left => {
            state.editor.move_left();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Right => {
            state.editor.move_right();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Home => {
            state.editor.move_line_start();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::End => {
            state.editor.move_line_end();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Char('a') if ctrl => {
            state.editor.move_line_start();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Char('e') if ctrl => {
            state.editor.move_line_end();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Char('b') if ctrl => {
            state.editor.move_left();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Char('f') if ctrl => {
            state.editor.move_right();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Char('b') if alt => {
            state.editor.move_word_left();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Char('f') if alt => {
            state.editor.move_word_right();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Backspace if alt => {
            state.editor.delete_word_back();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Backspace => {
            state.editor.backspace();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Delete | KeyCode::Char('d') if alt => {
            state.editor.delete_word_forward();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Delete => {
            state.editor.delete_forward();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Char('u') if ctrl => {
            state.editor.delete_to_line_start();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Char('k') if ctrl => {
            state.editor.delete_to_line_end();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Char('w') if ctrl => {
            state.editor.delete_word_back();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Char('y') if ctrl => {
            state.editor.yank();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Char('-' | '_') if ctrl => {
            state.editor.undo();
            state.refresh_autocomplete(cwd, store);
        }
        // Shift+Enter or Ctrl+J inserts a newline in the multiline editor (exact Pi behavior).
        KeyCode::Enter if shift => {
            state.editor.insert_newline();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Char('j') if ctrl => {
            state.editor.insert_newline();
            state.refresh_autocomplete(cwd, store);
        }
        // Alt+Enter queues a follow-up message when streaming, or submits when idle.
        KeyCode::Enter if alt => {
            let raw = state.editor.take_input();
            state.autocomplete = AutocompleteState::default();
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Ok(false);
            }
            if state.streaming {
                queue_follow_up_message(trimmed, state, runtime).await;
            } else {
                state.scroll_from_bottom = 0;
                submit_prompt_text(trimmed, trimmed, cwd, store, session_id, state, runtime).await;
            }
        }
        KeyCode::Enter => {
            let raw = state.editor.take_input();
            state.autocomplete = AutocompleteState::default();
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Ok(false);
            }
            state.scroll_from_bottom = 0;

            // Local bash execution (`!` or `!!`) matching Pi!
            if let Some(cmd_rest) = trimmed.strip_prefix("!!") {
                let shell_cmd = cmd_rest.trim();
                if !shell_cmd.is_empty() {
                    spawn_local_bash(shell_cmd, true, cwd, state, runtime);
                }
                return Ok(false);
            }
            if let Some(cmd_rest) = trimmed.strip_prefix('!') {
                let shell_cmd = cmd_rest.trim();
                if !shell_cmd.is_empty() {
                    spawn_local_bash(shell_cmd, false, cwd, state, runtime);
                }
                return Ok(false);
            }

            if let Some(cmd) = parse_slash_command(trimmed) {
                return handle_slash_command(
                    cmd, trimmed, config, factory, store, cwd, session_id, state, runtime,
                )
                .await;
            }

            if state.streaming {
                queue_steering_message(trimmed, state, runtime).await;
            } else {
                submit_prompt_text(trimmed, trimmed, cwd, store, session_id, state, runtime).await;
            }
        }
        KeyCode::Char(c) if !ctrl && !alt => {
            state.editor.insert_char(c);
            state.refresh_autocomplete(cwd, store);
        }
        _ => {}
    }

    Ok(false)
}

#[allow(clippy::too_many_arguments)]
async fn handle_picker_key(
    key: KeyEvent,
    config: &Config,
    factory: &Arc<dyn DriverFactory>,
    store: &SessionStore,
    cwd: &Path,
    session_id: &mut String,
    state: &mut AppState,
    runtime: &mut ActiveRuntime,
) -> Result<bool> {
    state.clear_idle_selection();

    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);

    // Inline session rename mode inside `/resume` (`Ctrl+R`).
    if let Some(picker) = state.picker.as_mut()
        && let Some((target_id, mut buf)) = picker.renaming.take()
    {
        match key.code {
            KeyCode::Esc => {}
            KeyCode::Enter => {
                let new_title = buf.trim().to_owned();
                if !new_title.is_empty() {
                    let _ = store.rename_session(&target_id, &new_title);
                    if target_id == *session_id {
                        state.session_name = Some(new_title.clone());
                        let _ = runtime.driver.set_session_name(&new_title).await;
                    }
                    state.cached_sessions = store.list_sessions(50).unwrap_or_default();
                    let cwd_str = cwd.to_string_lossy().into_owned();
                    let scope_filter = (!picker.scope_all).then_some(cwd_str.as_str());
                    let items = session_items(&state.cached_sessions, session_id, scope_filter);
                    picker.replace_items(items, Some(&target_id));
                }
            }
            KeyCode::Backspace => {
                buf.pop();
                picker.renaming = Some((target_id, buf));
            }
            KeyCode::Char(c) if !ctrl && !alt => {
                buf.push(c);
                picker.renaming = Some((target_id, buf));
            }
            _ => {
                picker.renaming = Some((target_id, buf));
            }
        }
        return Ok(false);
    }

    let kind = state.picker.as_ref().map(|p| p.kind);

    match key.code {
        KeyCode::Esc => {
            state.picker = None;
            return Ok(false);
        }
        KeyCode::Char('c') if ctrl => {
            state.picker = None;
            return Ok(false);
        }
        KeyCode::Up => {
            if let Some(p) = state.picker.as_mut() {
                p.move_up();
            }
        }
        KeyCode::Down => {
            if let Some(p) = state.picker.as_mut() {
                p.move_down();
            }
        }
        KeyCode::Char('p') if ctrl => {
            if let Some(p) = state.picker.as_mut() {
                p.move_up();
            }
        }
        KeyCode::Char('n') if ctrl => {
            if let Some(p) = state.picker.as_mut() {
                p.move_down();
            }
        }
        KeyCode::PageUp => {
            if let Some(p) = state.picker.as_mut() {
                p.page_up();
            }
        }
        KeyCode::PageDown => {
            if let Some(p) = state.picker.as_mut() {
                p.page_down();
            }
        }
        KeyCode::Left => {
            if let Some(p) = state.picker.as_mut() {
                p.move_left();
            }
        }
        KeyCode::Right => {
            if let Some(p) = state.picker.as_mut() {
                p.move_right();
            }
        }
        KeyCode::Home => {
            if let Some(p) = state.picker.as_mut() {
                p.cursor = 0;
            }
        }
        KeyCode::End => {
            if let Some(p) = state.picker.as_mut() {
                p.cursor = p.query.len();
            }
        }
        KeyCode::Backspace => {
            if let Some(p) = state.picker.as_mut() {
                p.backspace();
            }
        }
        KeyCode::Delete => {
            if let Some(p) = state.picker.as_mut() {
                p.delete_forward();
            }
        }
        KeyCode::Char('u') if ctrl => {
            if let Some(p) = state.picker.as_mut() {
                p.clear_query();
            }
        }
        KeyCode::Char('w') if ctrl => {
            if let Some(p) = state.picker.as_mut() {
                p.delete_word_back();
            }
        }
        // `/resume`: Tab toggles Current Folder vs All sessions (exact Pi behavior!)
        KeyCode::Tab if kind == Some(PickerKind::Resume) => {
            if let Some(p) = state.picker.as_mut() {
                p.scope_all = !p.scope_all;
                p.title = if p.scope_all {
                    "Resume Session (All)".to_owned()
                } else {
                    "Resume Session (Current Folder)".to_owned()
                };
                let cwd_str = cwd.to_string_lossy().into_owned();
                let filter = (!p.scope_all).then_some(cwd_str.as_str());
                let items = session_items(&state.cached_sessions, session_id, filter);
                p.replace_items(items, None);
            }
        }
        // `/resume`: Ctrl+D deletes highlighted session
        KeyCode::Char('d') if ctrl && kind == Some(PickerKind::Resume) => {
            if let Some(p) = state.picker.as_mut()
                && let Some(sel) = p.selected_item().map(|f| f.item.value.clone())
                && sel != *session_id
            {
                let _ = store.delete_session(&sel);
                state.cached_sessions = store.list_sessions(50).unwrap_or_default();
                let cwd_str = cwd.to_string_lossy().into_owned();
                let filter = (!p.scope_all).then_some(cwd_str.as_str());
                let items = session_items(&state.cached_sessions, session_id, filter);
                p.replace_items(items, None);
            }
        }
        // `/resume`: Ctrl+R starts inline rename
        KeyCode::Char('r') if ctrl && kind == Some(PickerKind::Resume) => {
            if let Some(p) = state.picker.as_mut()
                && let Some(sel) = p.selected_item()
            {
                let id = sel.item.value.clone();
                let cur_label = sel.item.label.clone();
                p.renaming = Some((id, cur_label));
            }
        }
        // `/settings`: Space or Enter toggles/cycles setting live inside `/settings`!
        KeyCode::Char(' ') | KeyCode::Enter if kind == Some(PickerKind::Settings) => {
            let selected_key = state
                .picker
                .as_ref()
                .and_then(|p| p.selected_item())
                .map(|f| f.item.value.clone());
            if let Some(key_name) = selected_key {
                toggle_setting(&key_name, state, runtime).await;
                let updated = settings_items(SettingsSnapshot {
                    theme_name: &state.theme_name,
                    hide_thinking: state.hide_thinking,
                    expand_tools: state.expand_tools,
                    quiet_startup: state.quiet_startup,
                    auto_compact: state.auto_compact,
                    editor_padding_x: state.editor_padding_x,
                    approval: state.approval,
                });
                if let Some(p) = state.picker.as_mut() {
                    p.replace_items(updated, Some(&key_name));
                }
            }
        }
        KeyCode::Enter => {
            if kind == Some(PickerKind::Mcp) {
                state.picker = None;
                return Ok(false);
            }
            let picked = state.picker.as_ref().and_then(|p| {
                p.selected_item()
                    .map(|sel| (p.kind, sel.item.value.clone()))
                    .or_else(|| {
                        let raw = p.query.trim();
                        if matches!(p.kind, PickerKind::Handoff | PickerKind::Provider)
                            && !raw.is_empty()
                        {
                            Some((p.kind, raw.to_owned()))
                        } else {
                            None
                        }
                    })
            });
            if let Some((picked_kind, value)) = picked {
                state.picker = None;
                let cmd = match picked_kind {
                    PickerKind::Model => SlashCommand::Model(Some(value)),
                    PickerKind::Thinking => SlashCommand::Thinking(Some(value)),
                    PickerKind::Provider => SlashCommand::SwitchProvider(Some(value)),
                    PickerKind::Handoff => SlashCommand::Handoff(Some(value)),
                    PickerKind::Resume => SlashCommand::Resume(Some(value)),
                    PickerKind::Theme => SlashCommand::Theme(Some(value)),
                    PickerKind::Settings | PickerKind::Mcp => return Ok(false),
                };
                let raw_picked = match &cmd {
                    SlashCommand::Model(Some(v)) => format!("/model {v}"),
                    SlashCommand::Thinking(Some(v)) => format!("/thinking {v}"),
                    SlashCommand::SwitchProvider(Some(v)) => format!("/provider {v}"),
                    SlashCommand::Handoff(Some(v)) => format!("/handoff {v}"),
                    SlashCommand::Resume(Some(v)) => format!("/resume {v}"),
                    SlashCommand::Theme(Some(v)) => format!("/theme {v}"),
                    _ => String::new(),
                };
                return handle_slash_command(
                    cmd, &raw_picked, config, factory, store, cwd, session_id, state, runtime,
                )
                .await;
            }
        }
        KeyCode::Char(c) if !ctrl && !alt => {
            if let Some(p) = state.picker.as_mut() {
                p.insert_char(c);
            }
        }
        _ => {}
    }
    Ok(false)
}

async fn toggle_setting(key: &str, state: &mut AppState, runtime: &ActiveRuntime) {
    match key {
        "auto_compact" => state.auto_compact = !state.auto_compact,
        "hide_thinking" => state.hide_thinking = !state.hide_thinking,
        "expand_tools" => state.expand_tools = !state.expand_tools,
        "quiet_startup" => state.quiet_startup = !state.quiet_startup,
        "editor_padding" => state.editor_padding_x = (state.editor_padding_x + 1) % 5,
        "approval" => {
            let next = match state.approval {
                ApprovalMode::Ask => ApprovalMode::AutoEdit,
                ApprovalMode::AutoEdit => ApprovalMode::Yolo,
                ApprovalMode::Yolo => ApprovalMode::Plan,
                ApprovalMode::Plan => ApprovalMode::Ask,
            };
            apply_approval_mode(next, state, runtime).await;
        }
        "theme" => {
            let mut names = vec!["dark".to_owned(), "light".to_owned()];
            for (n, _) in &state.resources.theme_entries {
                if !names.iter().any(|x| x.eq_ignore_ascii_case(n)) {
                    names.push(n.clone());
                }
            }
            let next_idx = names
                .iter()
                .position(|n| n.eq_ignore_ascii_case(&state.theme_name))
                .map_or(0, |i| (i + 1) % names.len());
            let next_name = names[next_idx].clone();
            let _ = apply_theme_by_name(state, &runtime.pi_compat, &next_name);
        }
        _ => {}
    }
}

async fn apply_approval_mode(mode: ApprovalMode, state: &mut AppState, runtime: &ActiveRuntime) {
    match runtime.driver.set_approval_mode(mode).await {
        Ok(()) => {
            state.approval = mode;
            let timing = if runtime.driver_kind == Some(DriverKind::CodexAppServer)
                || runtime.driver_kind.is_none()
            {
                " (Codex sandbox changes apply next turn)"
            } else {
                ""
            };
            state.set_notice(format!("Tool approval: {mode}{timing}"));
        }
        Err(err) => state.push_notice(
            format!("Tool approval unchanged: {err}"),
            NoticeLevel::Error,
        ),
    }
}

async fn cycle_thinking_level(state: &mut AppState, runtime: &ActiveRuntime) {
    let next = state
        .thinking_level
        .next_in(&state.available_thinking_levels);
    match runtime.driver.set_thinking_level(next).await {
        Ok(()) => {
            state.thinking_level = next;
            state.set_notice(format!("Thinking level: {}", next.as_str()));
        }
        Err(err) => {
            state.push_notice(format!("Thinking level failed: {err}"), NoticeLevel::Error);
        }
    }
}

async fn cycle_model(
    backward: bool,
    store: &SessionStore,
    session_id: &str,
    state: &mut AppState,
    runtime: &ActiveRuntime,
) {
    if !state.models_loaded || state.cached_models.is_empty() {
        let fetched = runtime.driver.list_models().await.unwrap_or_default();
        state.cached_models = fetched;
        state.models_loaded = true;
    }
    if state.cached_models.len() <= 1 {
        state.set_notice("Only one model available for this provider");
        return;
    }
    let cur_idx = state
        .model
        .as_deref()
        .and_then(|cur| {
            state
                .cached_models
                .iter()
                .position(|m| m.id == cur || m.id.ends_with(&format!("/{cur}")))
        })
        .unwrap_or(0);
    let len = state.cached_models.len();
    let next_idx = if backward {
        (cur_idx + len - 1) % len
    } else {
        (cur_idx + 1) % len
    };
    let next_id = state.cached_models[next_idx].id.clone();
    match runtime.driver.set_model(&next_id).await {
        Ok(()) => {
            let effective_model = runtime
                .driver
                .current_model()
                .unwrap_or_else(|| next_id.clone());
            state.model = Some(effective_model.clone());
            state.sync_context_window_from_models();
            let _ = store.update_session_runtime(
                session_id,
                &state.provider,
                Some(&effective_model),
                None,
            );
            runtime
                .herdr
                .report_metadata(&state.provider, state.model.as_deref());
            state.set_notice(format!("Model: {effective_model}"));
        }
        Err(err) => state.push_notice(format!("Model switch failed: {err}"), NoticeLevel::Error),
    }
}

fn spawn_local_bash(
    command: &str,
    excluded: bool,
    cwd: &Path,
    state: &mut AppState,
    runtime: &mut ActiveRuntime,
) {
    if state.running_bash {
        state.set_notice("A bash command is already running (press Esc to abort)");
        return;
    }
    let cmd_str = command.to_owned();
    let workdir = cwd.to_path_buf();
    let (res_tx, res_rx) = oneshot::channel();
    let (abort_tx, abort_rx) = oneshot::channel::<()>();
    runtime.bash_rx = Some(res_rx);
    runtime.bash_abort_tx = Some(abort_tx);
    state.running_bash = true;

    tokio::spawn(async move {
        let mut child = match tokio::process::Command::new("sh")
            .arg("-c")
            .arg(&cmd_str)
            .current_dir(&workdir)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(c) => c,
            Err(err) => {
                let _ = res_tx.send(BashRunResult {
                    command: cmd_str,
                    output: format!("Failed to spawn shell: {err}"),
                    exit_code: Some(127),
                    excluded,
                });
                return;
            }
        };

        let out_handle = child.stdout.take();
        let err_handle = child.stderr.take();
        let wait_fut = async move {
            use tokio::io::AsyncReadExt;
            let mut stdout_buf = Vec::new();
            let mut stderr_buf = Vec::new();
            if let Some(mut o) = out_handle {
                let _ = o.read_to_end(&mut stdout_buf).await;
            }
            if let Some(mut e) = err_handle {
                let _ = e.read_to_end(&mut stderr_buf).await;
            }
            let status = child.wait().await.ok();
            let mut combined = String::from_utf8_lossy(&stdout_buf).into_owned();
            let err_str = String::from_utf8_lossy(&stderr_buf);
            if !err_str.is_empty() {
                if !combined.is_empty() && !combined.ends_with('\n') {
                    combined.push('\n');
                }
                combined.push_str(&err_str);
            }
            (combined, status.and_then(|s| s.code()))
        };

        tokio::select! {
            (combined, code) = wait_fut => {
                let _ = res_tx.send(BashRunResult {
                    command: cmd_str,
                    output: combined,
                    exit_code: code,
                    excluded,
                });
            }
            _ = abort_rx => {
                let _ = res_tx.send(BashRunResult {
                    command: cmd_str,
                    output: "[cancelled]".to_owned(),
                    exit_code: Some(130),
                    excluded,
                });
            }
        }
    });
}

async fn queue_steering_message(msg: &str, state: &mut AppState, runtime: &ActiveRuntime) {
    if runtime.driver.steer(msg).await.is_ok() {
        state.queued_steering.push(msg.to_owned());
    } else {
        // Driver doesn't support mid-turn steer natively: queue as follow-up so message isn't lost.
        state.queued_followups.push(msg.to_owned());
        state.set_notice("Queued follow-up (press Esc to abort current turn)");
    }
}

async fn queue_follow_up_message(msg: &str, state: &mut AppState, runtime: &ActiveRuntime) {
    if runtime.driver.follow_up(msg).await.is_ok() {
        state.set_notice("Queued follow-up on provider");
    } else {
        state.queued_followups.push(msg.to_owned());
    }
}

fn restore_queued_to_editor(state: &mut AppState, mut native_cleared: Vec<String>) -> bool {
    if native_cleared.is_empty()
        && state.queued_steering.is_empty()
        && state.queued_followups.is_empty()
    {
        return false;
    }
    let mut restored = Vec::new();
    if native_cleared.is_empty() {
        restored.append(&mut state.queued_steering);
    } else {
        // Provider-returned clear_queue is authoritative for native steering + follow-up items.
        state.queued_steering.clear();
        restored.append(&mut native_cleared);
    }
    restored.append(&mut state.queued_followups);
    if !state.editor.is_empty() {
        restored.push(state.editor.text.clone());
    }
    state.editor.set_text(restored.join("\n"));
    true
}

fn copy_last_assistant_message(state: &mut AppState) {
    let Some(text) = state.last_assistant_text().map(str::to_owned) else {
        state.set_notice("No assistant message to copy");
        return;
    };
    if write_system_clipboard(&text) {
        state.set_notice("Copied last assistant message to clipboard");
    } else {
        state.set_notice("Clipboard tool unavailable (install wl-copy or xclip)");
    }
}

fn write_system_clipboard(text: &str) -> bool {
    let candidates: &[(&str, &[&str])] = &[
        ("wl-copy", &[]),
        ("xclip", &["-selection", "clipboard"]),
        ("xsel", &["--clipboard", "--input"]),
        ("pbcopy", &[]),
    ];
    for (bin, args) in candidates {
        if let Ok(mut child) = std::process::Command::new(bin)
            .args(*args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            if child.wait().is_ok_and(|s| s.success()) {
                return true;
            }
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
async fn submit_prompt_text(
    display_text: &str,
    raw_prompt: &str,
    cwd: &Path,
    store: &SessionStore,
    session_id: &str,
    state: &mut AppState,
    runtime: &mut ActiveRuntime,
) {
    if state.streaming {
        queue_steering_message(raw_prompt, state, runtime).await;
        return;
    }

    let mut prompt_body = expand_at_files(raw_prompt, cwd);
    let mut bridge_ctx: Option<String> = None;

    if let Some(ref b) = runtime.bridge {
        match b.before_prompt(&prompt_body).await {
            Ok(res) => {
                if res.handled {
                    return;
                }
                prompt_body = res.prompt;
                bridge_ctx = res.injected_context;
            }
            Err(err) => {
                tracing::debug!(%err, "pi-bridge before_prompt skipped");
            }
        }
    }

    let mut sections = Vec::new();
    if let Some(handoff) = runtime.pending_handoff.take() {
        sections.push(handoff);
    }
    if !state.pending_bash_context.is_empty() {
        for (cmd, out) in state.pending_bash_context.drain(..) {
            sections.push(format!("Ran `{cmd}`\n```\n{out}\n```"));
        }
    }
    if let Some(ctx) = bridge_ctx {
        sections.push(format!(
            "<pi_extension_context>\n{ctx}\n</pi_extension_context>"
        ));
    }
    sections.push(prompt_body);
    let effective = sections.join("\n\n");

    let driver = Arc::clone(&runtime.driver);
    let registration = driver.prompt_epoch();
    // Synchronously register the pending dispatch before draining pre-existing events
    // so any prior background completion is processed before `state.streaming = true`
    // and no subsequent background completion can clear this requested turn's state.
    let dispatch_fut = driver.start_registered_prompt(effective, registration);
    while let Ok(evt) = runtime.events_rx.try_recv() {
        handle_runtime_event(evt, DialogOrigin::Driver, state, runtime, store, session_id);
    }

    state.items.push(TranscriptItem::User {
        text: display_text.to_owned(),
    });
    let _ = store.append_message(
        session_id,
        "user",
        display_text,
        &state.provider,
        state.model.as_deref(),
    );

    state.streaming = true;
    runtime.assistant_buf.clear();
    runtime.turn_blocked_by_error = false;
    runtime
        .herdr
        .report_state(HerdrAgentState::Working, Some(session_id), None);

    if let Some(ref b) = runtime.bridge {
        b.notify_event("agent_start", serde_json::json!({})).await;
    }

    let (tx, mut rx) = oneshot::channel();
    tokio::spawn(async move {
        let _ = tx.send(dispatch_fut.await);
    });
    tokio::task::yield_now().await;
    match rx.try_recv() {
        Ok(Ok(loomd_core::driver::PromptDispatch::Sent)) => {}
        Ok(Ok(loomd_core::driver::PromptDispatch::CancelledBeforeSend)) => {
            state.streaming = false;
            runtime
                .herdr
                .report_state(HerdrAgentState::Idle, Some(session_id), None);
        }
        Ok(Err(err)) => {
            handle_prompt_send_error(&err, session_id, state, runtime);
        }
        Err(oneshot::error::TryRecvError::Empty) => {
            runtime.prompt_rx = Some(rx);
        }
        Err(oneshot::error::TryRecvError::Closed) => {}
    }
}

fn handle_prompt_send_error(
    err: &loomd_core::CoreError,
    session_id: &str,
    state: &mut AppState,
    runtime: &mut ActiveRuntime,
) {
    state.streaming = false;
    let err_msg = format!("Failed to send prompt: {err}");
    runtime.herdr.report_state(
        HerdrAgentState::Blocked,
        Some(session_id),
        Some(&format_error_message(&err_msg)),
    );
    state.push_notice(err_msg, NoticeLevel::Error);
}

#[allow(clippy::too_many_arguments)]
async fn handle_slash_command(
    cmd: SlashCommand,
    raw_input: &str,
    config: &Config,
    factory: &Arc<dyn DriverFactory>,
    store: &SessionStore,
    cwd: &Path,
    session_id: &mut String,
    state: &mut AppState,
    runtime: &mut ActiveRuntime,
) -> Result<bool> {
    match cmd {
        SlashCommand::Quit => return Ok(true),
        SlashCommand::Hotkeys => {
            state.items.push(TranscriptItem::HotkeysTable);
        }
        SlashCommand::Settings => {
            let items = settings_items(SettingsSnapshot {
                theme_name: &state.theme_name,
                hide_thinking: state.hide_thinking,
                expand_tools: state.expand_tools,
                quiet_startup: state.quiet_startup,
                auto_compact: state.auto_compact,
                editor_padding_x: state.editor_padding_x,
                approval: state.approval,
            });
            state.picker = Some(PickerState::new(
                PickerKind::Settings,
                "Settings",
                None,
                items,
            ));
        }
        SlashCommand::Providers => {
            let health = check_providers_health(config);
            state.cached_providers.clone_from(&health);
            let lines: Vec<String> = health
                .into_iter()
                .map(|h| {
                    let marker = if h.name == state.provider { "✓" } else { " " };
                    let status = if h.installed { "installed" } else { "missing" };
                    format!("{marker} {:10} {:18} [{status}]", h.name, h.driver)
                })
                .collect();
            state.push_notice(
                format!("Providers\n{}", lines.join("\n")),
                NoticeLevel::Info,
            );
        }
        SlashCommand::SwitchProvider(None) => {
            let health = check_providers_health(config);
            state.cached_providers.clone_from(&health);
            seed_handoff_caches(config, store, state);
            let items = handoff_items(
                &health,
                &state.ranked_providers,
                &state.provider_models,
                &state.provider,
                state.model.as_deref(),
                state.thinking_level,
            );
            state.picker = Some(PickerState::new(
                PickerKind::Provider,
                "Provider / Model",
                Some("Switch to a provider or provider:model (starts fresh session)".to_owned()),
                items,
            ));
        }
        SlashCommand::SwitchProvider(Some(target)) => {
            if let Err(err) = switch_provider(
                config, factory, store, cwd, session_id, state, runtime, &target, false, "switch",
            )
            .await
            {
                state.push_notice(format!("Switch failed: {err}"), NoticeLevel::Error);
            }
        }
        SlashCommand::Handoff(None) => {
            let health = check_providers_health(config);
            state.cached_providers.clone_from(&health);
            seed_handoff_caches(config, store, state);
            let items = handoff_items(
                &health,
                &state.ranked_providers,
                &state.provider_models,
                &state.provider,
                state.model.as_deref(),
                state.thinking_level,
            );
            state.picker = Some(PickerState::new(
                PickerKind::Handoff,
                "Handoff to Provider / Model",
                Some(
                    "Transfer current conversation context to a provider or provider:model"
                        .to_owned(),
                ),
                items,
            ));
        }
        SlashCommand::Handoff(Some(target)) => {
            if let Err(err) = switch_provider(
                config, factory, store, cwd, session_id, state, runtime, &target, true, "handoff",
            )
            .await
            {
                state.push_notice(format!("Handoff failed: {err}"), NoticeLevel::Error);
            }
        }
        SlashCommand::Model(None) => {
            if !state.models_loaded || state.cached_models.is_empty() {
                let fetched = runtime.driver.list_models().await.unwrap_or_default();
                state.cached_models.clone_from(&fetched);
                state.models_loaded = true;
                let concrete = resolve_concrete_provider(&state.provider, state.model.as_deref());
                cache_discovered_models(concrete.as_deref(), &fetched, store, state);
                state.sync_context_window_from_models();
            }
            state.cached_providers = check_providers_health(config);
            seed_handoff_caches(config, store, state);
            spawn_catalog_discovery(config, factory, cwd, state, runtime);
            let items = model_picker_items(state);
            let pending = runtime.catalog.pending.len();
            if items.is_empty() && pending == 0 {
                state.push_notice(
                    format!(
                        "Active model: {} (no provider advertises a catalog; use /model <provider>:<id>)",
                        state.model.as_deref().unwrap_or("default")
                    ),
                    NoticeLevel::Muted,
                );
            } else {
                state.picker = Some(PickerState::new(
                    PickerKind::Model,
                    "Models",
                    Some(model_picker_subtitle(pending, &runtime.catalog.failed)),
                    items,
                ));
            }
        }
        SlashCommand::Model(Some(raw)) => {
            let (active_provider, active_model) = active_concrete_target(state);
            let (target_provider, model_id) = match split_provider_model(config, &raw) {
                Some((p, m)) => (Some(p.to_owned()), m.to_owned()),
                None => (active_provider.clone(), raw.clone()),
            };
            let same_provider = target_provider == active_provider;
            if same_provider && active_model.as_deref() == Some(model_id.as_str()) {
                state.set_notice(format!("Model: {model_id}"));
            } else if same_provider && state.provider != "auto" {
                set_model_in_place(&model_id, store, session_id, state, runtime).await;
            } else if let Some(provider) = target_provider {
                // Another provider (or leaving `auto` for a concrete model): hand off with context.
                let target = format!("{provider}:{model_id}");
                if let Err(err) = switch_provider(
                    config, factory, store, cwd, session_id, state, runtime, &target, true,
                    "handoff",
                )
                .await
                {
                    state.push_notice(format!("Model switch failed: {err}"), NoticeLevel::Error);
                }
            } else {
                set_model_in_place(&model_id, store, session_id, state, runtime).await;
            }
        }
        SlashCommand::Thinking(None) => {
            let items = thinking_items(&state.available_thinking_levels, state.thinking_level);
            state.picker = Some(PickerState::new(
                PickerKind::Thinking,
                "Thinking Level",
                Some("Shift+Tab cycles thinking levels in-session".to_owned()),
                items,
            ));
        }
        SlashCommand::Thinking(Some(raw)) => match raw.parse::<ThinkingLevel>() {
            Ok(level) => match runtime.driver.set_thinking_level(level).await {
                Ok(()) => {
                    state.thinking_level = level;
                    state.set_notice(format!("Thinking level: {}", level.as_str()));
                }
                Err(err) => {
                    state.push_notice(format!("Thinking level failed: {err}"), NoticeLevel::Error);
                }
            },
            Err(err) => state.push_notice(err.to_string(), NoticeLevel::Error),
        },
        // Kept for backward compatibility if typed directly, without cluttering the Pi UI.
        SlashCommand::Approval(None) => {
            state.push_notice(
                format!(
                    "Harness tool policy: {} (change in /settings or via /approval <ask|auto-edit|yolo|plan>)",
                    state.approval
                ),
                NoticeLevel::Muted,
            );
        }
        SlashCommand::Approval(Some(raw)) => match raw.parse::<ApprovalMode>() {
            Ok(mode) => apply_approval_mode(mode, state, runtime).await,
            Err(err) => state.push_notice(err.to_string(), NoticeLevel::Error),
        },
        SlashCommand::Name(None) => {
            let cur = state.session_name.as_deref().unwrap_or("(unnamed)");
            state.push_notice(format!("Session name: {cur}"), NoticeLevel::Muted);
        }
        SlashCommand::Name(Some(new_name)) => {
            let trimmed = new_name.trim().to_owned();
            if !trimmed.is_empty() {
                state.session_name = Some(trimmed.clone());
                let _ = store.rename_session(session_id, &trimmed);
                let _ = runtime.driver.set_session_name(&trimmed).await;
                state.set_notice(format!("Session renamed to '{trimmed}'"));
            }
        }
        SlashCommand::SessionInfo => {
            let user_cnt = state
                .items
                .iter()
                .filter(|i| matches!(i, TranscriptItem::User { .. }))
                .count();
            let asst_cnt = state
                .items
                .iter()
                .filter(|i| matches!(i, TranscriptItem::Assistant { .. }))
                .count();
            let tool_cnt = state
                .items
                .iter()
                .filter(|i| matches!(i, TranscriptItem::Tool { .. }))
                .count();
            let tel = &state.telemetry;
            let total_tokens = tel.total_input + tel.total_output;
            let info = format!(
                "Session\n  ID: {}\n  Name: {}\n  Provider: {} ({})\n  Thinking: {}\n\nMessages\n  User: {user_cnt}\n  Assistant: {asst_cnt}\n  Tools: {tool_cnt} calls\n\nTokens\n  Input: {}\n  Output: {}\n  Cache Read: {}\n  Total: {}\n  Cost: ${:.4}",
                &state.session_id[..8.min(state.session_id.len())],
                state.session_name.as_deref().unwrap_or("(unnamed)"),
                state.provider,
                state.model.as_deref().unwrap_or("default"),
                state.thinking_level.as_str(),
                format_token_count(tel.total_input),
                format_token_count(tel.total_output),
                format_token_count(tel.total_cache_read),
                format_token_count(total_tokens),
                tel.total_cost_usd,
            );
            state.push_notice(info, NoticeLevel::Muted);
        }
        SlashCommand::Compact(instructions) => {
            match runtime.driver.compact(instructions.as_deref()).await {
                Ok(Some(summary)) => state.push_notice(summary, NoticeLevel::Muted),
                Ok(None) => state.push_notice("Context compacted.", NoticeLevel::Muted),
                Err(_) => {
                    // Fallback cross-provider compaction: synthesize handoff summary and start fresh session on same provider!
                    let current = state.provider.clone();
                    if let Err(err) = switch_provider(
                        config, factory, store, cwd, session_id, state, runtime, &current, true,
                        "compact",
                    )
                    .await
                    {
                        state.push_notice(format!("Compact failed: {err}"), NoticeLevel::Error);
                    } else {
                        state.push_notice(
                            "Compacted transcript into a fresh session context.",
                            NoticeLevel::Muted,
                        );
                    }
                }
            }
        }
        SlashCommand::Copy => {
            copy_last_assistant_message(state);
        }
        SlashCommand::Resume(None) => {
            let list = store.list_sessions(50).unwrap_or_default();
            state.cached_sessions = list;
            let cwd_str = cwd.to_string_lossy().into_owned();
            let items = session_items(&state.cached_sessions, session_id, Some(&cwd_str));
            state.picker = Some(PickerState::new(
                PickerKind::Resume,
                "Resume Session (Current Folder)",
                None,
                items,
            ));
        }
        SlashCommand::Resume(Some(id_prefix)) => match store.get_session(&id_prefix)? {
            Some(rec) => {
                let mut start_opts = SessionStartOptions::new(
                    rec.provider.clone(),
                    cwd.to_path_buf(),
                    state.approval,
                    rec.model.clone(),
                    rec.native_session_id.clone(),
                );
                start_opts.thinking_level = Some(state.thinking_level);
                start_opts.emit_unsolicited_events = true;
                let StartedSession {
                    driver: new_driver,
                    events: new_rx,
                    bridge: new_bridge,
                    bridge_events: new_bridge_rx,
                    kind,
                } = start_selected(config, factory, &runtime.pi_compat, start_opts).await?;
                if let Some(ref b) = runtime.bridge {
                    b.shutdown().await;
                }
                let _ = runtime.driver.close().await;
                let new_commands = new_driver.list_commands().await.unwrap_or_default();
                if let Some(ref b) = new_bridge {
                    b.notify_event("session_start", serde_json::json!({})).await;
                }
                session_id.clone_from(&rec.id);
                state.session_id.clone_from(&rec.id);
                state.session_name = (rec.title != "TUI session" && !rec.title.is_empty())
                    .then_some(rec.title.clone());
                state.provider.clone_from(&rec.provider);
                state.model = new_driver.current_model().or(rec.model);
                if let Some(lvl) = new_driver.current_thinking_level() {
                    state.thinking_level = lvl;
                }
                state.items.clear();
                state.telemetry.reset();
                state.status_badges.clear();
                state.above_widgets.clear();
                state.below_widgets.clear();
                state.pending_dialog = None;
                for msg in store.get_messages(&rec.id)? {
                    if msg.role == "user" {
                        state.items.push(TranscriptItem::User { text: msg.content });
                    } else {
                        state.items.push(TranscriptItem::Assistant {
                            provider: msg.provider,
                            model: msg.model,
                            thinking: String::new(),
                            text: msg.content,
                        });
                    }
                }
                state.cached_models.clear();
                state.models_loaded = false;
                runtime.models_rx = Some(spawn_model_prefetch(Arc::clone(&new_driver)));
                runtime.thinking_levels_rx = Some(spawn_thinking_prefetch(Arc::clone(&new_driver)));
                runtime.prompt_rx = None;
                runtime.driver = new_driver;
                runtime.events_rx = new_rx;
                runtime.bridge = new_bridge;
                runtime.bridge_rx = new_bridge_rx;
                runtime.provider_commands = new_commands;
                runtime.driver_kind = kind;
                runtime.pending_handoff = if rec.provider == "auto" {
                    Some(store.build_handoff_context(session_id, 16_000)?)
                } else {
                    None
                };
                runtime.turn_blocked_by_error = false;
                state.streaming = false;
                state.pending_approval = None;
                sync_pi_resources(
                    state,
                    &runtime.pi_compat,
                    runtime.bridge.as_ref(),
                    &runtime.provider_commands,
                );
                runtime.herdr.report_session(session_id, Some("resume"));
                runtime
                    .herdr
                    .report_metadata(&state.provider, state.model.as_deref());
                runtime
                    .herdr
                    .report_state(HerdrAgentState::Idle, Some(session_id), None);
                state.set_notice(format!(
                    "Resumed session {}",
                    &rec.id[..8.min(rec.id.len())]
                ));
            }
            None => state.push_notice(
                format!("Session not found: {id_prefix}"),
                NoticeLevel::Error,
            ),
        },
        SlashCommand::Theme(None) => {
            let items = theme_items(&state.resources.theme_entries, &state.theme_name);
            state.picker = Some(PickerState::new(
                PickerKind::Theme,
                "Select Theme",
                Some(format!("Active: {}", state.theme_name)),
                items,
            ));
        }
        SlashCommand::Theme(Some(requested)) => {
            if apply_theme_by_name(state, &runtime.pi_compat, &requested) {
                state.set_notice(format!("Theme: {}", state.theme_name));
            } else {
                state.push_notice(
                    format!("Theme '{requested}' not found. Run /theme to select."),
                    NoticeLevel::Error,
                );
            }
        }
        SlashCommand::Mcp => {
            let mut items: Vec<MenuItem> = Vec::new();
            if runtime.driver_kind == Some(DriverKind::PiRpc) {
                items.push(MenuItem {
                    value: "native-pi".to_owned(),
                    label: "Native Pi Runtime".to_owned(),
                    badge: Some("[native]".to_owned()),
                    description: Some("~/.pi/agent extensions, skills & MCP loaded directly by pi".to_owned()),
                    detail: Some("Pi driver delegates MCP servers and extensions directly to the underlying pi process".to_owned()),
                    is_active: true,
                    extra_search: "pi native mcp".to_owned(),
                    accepts_arg: false,
                });
            } else {
                let skills_count = runtime.pi_compat.skills.len();
                items.push(MenuItem {
                    value: "skills-injection".to_owned(),
                    label: "Agent Skills Injection".to_owned(),
                    badge: Some(format!("[{skills_count} skills]")),
                    description: Some(format!("Injected into {} system context", state.provider)),
                    detail: Some(format!(
                        "Skills: {}",
                        if state.resources.skill_names.is_empty() {
                            "none".to_owned()
                        } else {
                            state.resources.skill_names.join(", ")
                        }
                    )),
                    is_active: skills_count > 0,
                    extra_search: "skills system prompt".to_owned(),
                    accepts_arg: false,
                });
                if let Some(ref b) = runtime.bridge {
                    let tools_desc = if b.tools.is_empty() {
                        "No extension tools registered".to_owned()
                    } else {
                        format!("{} bridged tool(s)", b.tools.len())
                    };
                    items.push(MenuItem {
                        value: "loomd-pi-bridge".to_owned(),
                        label: "loomd-pi-bridge".to_owned(),
                        badge: Some("[stdio MCP]".to_owned()),
                        description: Some(tools_desc),
                        detail: Some(format!("Tools: {}", b.tools.join(", "))),
                        is_active: !b.tools.is_empty(),
                        extra_search: b.tools.join(" "),
                        accepts_arg: false,
                    });
                } else {
                    items.push(MenuItem {
                        value: "no-bridge".to_owned(),
                        label: "Pi TS Extension MCP Bridge".to_owned(),
                        badge: Some("[inactive]".to_owned()),
                        description: Some(
                            "No portable TS extension tools active for this harness".to_owned(),
                        ),
                        detail: Some(
                            "Configure [pi_compat] in ~/.config/loomd/config.toml".to_owned(),
                        ),
                        is_active: false,
                        extra_search: "bridge inactive".to_owned(),
                        accepts_arg: false,
                    });
                }
            }
            let driver_label = runtime
                .driver_kind
                .map_or_else(|| "auto (ranked failover)".to_owned(), |k| k.to_string());
            state.picker = Some(PickerState::new(
                PickerKind::Mcp,
                format!("MCP & Harness Injection ({})", state.provider),
                Some(format!("Driver: {driver_label}")),
                items,
            ));
        }
        SlashCommand::Skills => {
            let mut lines = Vec::new();
            let counts = extension_tier_counts(&runtime.pi_compat.extensions);
            lines.push(format!(
                "Pi resources: {} packages · {} skills · {} prompts · {} themes · {} extensions",
                runtime.pi_compat.packages.len(),
                runtime.pi_compat.skills.len(),
                runtime.pi_compat.prompts.len(),
                runtime.pi_compat.themes.len(),
                runtime.pi_compat.extensions.len(),
            ));
            if !counts.is_empty() {
                let summary: Vec<String> =
                    counts.into_iter().map(|(k, v)| format!("{k}:{v}")).collect();
                lines.push(format!("  Extension tiers: {}", summary.join(" · ")));
            }
            if !runtime.pi_compat.skills.is_empty() {
                let names: Vec<&str> = runtime
                    .pi_compat
                    .skills
                    .iter()
                    .take(16)
                    .map(|s| s.name.as_str())
                    .collect();
                lines.push(format!("  Skills (/skill:<name>): {}", names.join(", ")));
            }
            if !runtime.pi_compat.prompts.is_empty() {
                let names: Vec<String> = runtime
                    .pi_compat
                    .prompts
                    .iter()
                    .map(|p| format!("/{}", p.name))
                    .collect();
                lines.push(format!("  Prompt templates: {}", names.join(", ")));
            }
            if let Some(ref b) = runtime.bridge {
                if !b.commands.is_empty() {
                    let cmds: Vec<String> =
                        b.commands.iter().map(|c| format!("/{}", c.name)).collect();
                    lines.push(format!("  Bridged commands: {}", cmds.join(", ")));
                }
                if !b.tools.is_empty() {
                    lines.push(format!("  Bridged MCP tools: {}", b.tools.join(", ")));
                }
            } else if runtime.driver_kind == Some(DriverKind::PiRpc)
                && !runtime.provider_commands.is_empty()
            {
                let cmds: Vec<String> = runtime
                    .provider_commands
                    .iter()
                    .take(16)
                    .map(|c| format!("/{}", c.name))
                    .collect();
                lines.push(format!("  Native Pi commands: {}", cmds.join(", ")));
            }
            state.push_notice(lines.join("\n"), NoticeLevel::Muted);
        }
        SlashCommand::Reload => {
            runtime.pi_compat = PiCompatRegistry::load(&config.pi_compat, cwd);
            if config.pi_compat.themes {
                let target = state.theme_name.clone();
                let _ = apply_theme_by_name(state, &runtime.pi_compat, &target);
            }
            if let Ok(cmds) = runtime.driver.list_commands().await {
                runtime.provider_commands = cmds;
            }
            sync_pi_resources(
                state,
                &runtime.pi_compat,
                runtime.bridge.as_ref(),
                &runtime.provider_commands,
            );
            state.files_loaded = false;
            state.set_notice(format!(
                "Reloaded ({} skills, {} prompts, {} themes)",
                runtime.pi_compat.skills.len(),
                runtime.pi_compat.prompts.len(),
                runtime.pi_compat.themes.len(),
            ));
        }
        SlashCommand::NewSession => {
            let current = state.provider.clone();
            if let Err(err) = switch_provider(
                config, factory, store, cwd, session_id, state, runtime, &current, false, "new",
            )
            .await
            {
                state.push_notice(format!("New session failed: {err}"), NoticeLevel::Error);
            } else {
                state.items.clear();
                state.telemetry.reset();
                state.session_name = None;
                state.set_notice("Started a new session");
            }
        }
        SlashCommand::Custom { name, args } => {
            let is_native_pi_cmd = runtime.driver_kind == Some(DriverKind::PiRpc)
                && (runtime
                    .provider_commands
                    .iter()
                    .any(|c| c.name.eq_ignore_ascii_case(&name))
                    || name.starts_with("skill:"));

            if is_native_pi_cmd {
                submit_prompt_text(raw_input, raw_input, cwd, store, session_id, state, runtime)
                    .await;
            } else if let Some(expanded) = runtime.pi_compat.expand_slash_input(raw_input) {
                match expanded {
                    ExpandedInput::Skill { expanded, .. }
                    | ExpandedInput::PromptTemplate { expanded, .. } => {
                        submit_prompt_text(
                            raw_input,
                            &expanded,
                            cwd,
                            store,
                            session_id,
                            state,
                            runtime,
                        )
                        .await;
                    }
                }
            } else if let Some(ref bridge) = runtime.bridge
                && bridge.has_command(&name)
            {
                if let Err(err) = bridge.run_command(&name, &args).await {
                    state.push_notice(
                        format!("Command '/{name}' failed: {err}"),
                        NoticeLevel::Error,
                    );
                }
            } else if runtime.driver_kind == Some(DriverKind::PiRpc) {
                submit_prompt_text(raw_input, raw_input, cwd, store, session_id, state, runtime)
                    .await;
            } else {
                state.push_notice(
                    format!("Unknown command '/{name}'. Type / for commands or /hotkeys."),
                    NoticeLevel::Error,
                );
            }
        }
    }
    Ok(false)
}

async fn set_model_in_place(
    model_id: &str,
    store: &SessionStore,
    session_id: &str,
    state: &mut AppState,
    runtime: &ActiveRuntime,
) {
    match runtime.driver.set_model(model_id).await {
        Ok(()) => {
            let effective_model = runtime
                .driver
                .current_model()
                .unwrap_or_else(|| model_id.to_owned());
            state.model = Some(effective_model.clone());
            state.sync_context_window_from_models();
            let _ = store.update_session_runtime(
                session_id,
                &state.provider,
                Some(&effective_model),
                None,
            );
            runtime
                .herdr
                .report_metadata(&state.provider, state.model.as_deref());
            state.set_notice(format!("Model: {effective_model}"));
        }
        Err(err) => state.push_notice(format!("Model switch failed: {err}"), NoticeLevel::Error),
    }
}

#[allow(clippy::too_many_arguments)]
async fn switch_provider(
    config: &Config,
    factory: &Arc<dyn DriverFactory>,
    store: &SessionStore,
    cwd: &Path,
    session_id: &mut String,
    state: &mut AppState,
    runtime: &mut ActiveRuntime,
    target: &str,
    with_handoff: bool,
    start_source: &str,
) -> Result<()> {
    let resolved = config.parse_provider_target(target)?;
    let requested_thinking = resolved.thinking_level()?;

    let handoff_ctx = if with_handoff {
        Some(store.build_handoff_context(session_id, 16_000)?)
    } else {
        None
    };

    let mut start_opts = SessionStartOptions::new(
        resolved.provider.clone(),
        cwd.to_path_buf(),
        state.approval,
        resolved.model.clone(),
        None,
    );
    start_opts.thinking_level = requested_thinking.or(Some(state.thinking_level));
    start_opts.require_model = resolved.model.is_some();
    start_opts.emit_unsolicited_events = true;
    let StartedSession {
        driver: new_driver,
        events: new_rx,
        bridge: new_bridge,
        bridge_events: new_bridge_rx,
        kind,
    } = start_selected(config, factory, &runtime.pi_compat, start_opts).await?;
    if let Some(ref b) = runtime.bridge {
        b.shutdown().await;
    }
    let _ = runtime.driver.close().await;
    let new_commands = new_driver.list_commands().await.unwrap_or_default();
    if let Some(ref b) = new_bridge {
        b.notify_event("session_start", serde_json::json!({})).await;
    }

    let new_model = new_driver.current_model().or_else(|| resolved.model.clone());
    let new_native = new_driver.native_session_id();

    if with_handoff {
        let _ = store.update_session_runtime(
            session_id,
            &resolved.provider,
            new_model.as_deref(),
            new_native.as_deref(),
        );
    } else {
        let rec = store.create_session(
            "TUI session",
            &resolved.provider,
            new_model.as_deref(),
            &cwd.to_string_lossy(),
            new_native.as_deref(),
        )?;
        session_id.clone_from(&rec.id);
        state.session_id = rec.id;
        state.session_name = None;
        state.telemetry.reset();
    }

    state.provider.clone_from(&resolved.provider);
    state.model = new_model;
    if let Some(lvl) = new_driver.current_thinking_level().or(requested_thinking) {
        state.thinking_level = lvl;
    }
    state.streaming = false;
    state.pending_approval = None;
    state.cached_models.clear();
    state.models_loaded = false;
    state.pending_dialog = None;
    state.status_badges.clear();
    state.above_widgets.clear();
    state.below_widgets.clear();
    runtime.models_rx = Some(spawn_model_prefetch(Arc::clone(&new_driver)));
    runtime.thinking_levels_rx = Some(spawn_thinking_prefetch(Arc::clone(&new_driver)));
    runtime.prompt_rx = None;
    runtime.driver = new_driver;
    runtime.events_rx = new_rx;
    runtime.bridge = new_bridge;
    runtime.bridge_rx = new_bridge_rx;
    runtime.provider_commands = new_commands;
    runtime.driver_kind = kind;
    runtime.pending_handoff = handoff_ctx;
    runtime.assistant_buf.clear();
    runtime.turn_blocked_by_error = false;
    sync_pi_resources(
        state,
        &runtime.pi_compat,
        runtime.bridge.as_ref(),
        &runtime.provider_commands,
    );
    runtime.herdr.report_session(session_id, Some(start_source));
    runtime
        .herdr
        .report_metadata(&state.provider, state.model.as_deref());
    runtime
        .herdr
        .report_state(HerdrAgentState::Idle, Some(session_id), None);

    let display_target = format_provider_target_label(
        &resolved.provider,
        state.model.as_deref(),
        resolved.effort.as_deref(),
    );
    if with_handoff {
        state.push_notice(
            format!(
                "Handed off transcript to '{display_target}'. Your next prompt includes full context."
            ),
            NoticeLevel::Muted,
        );
    } else {
        state.set_notice(format!("Switched provider to {display_target}"));
    }
    Ok(())
}

/// Render an `AppState` snapshot into a 24-bit ANSI string (for screenshot testing & visual fidelity verification).
#[must_use]
pub fn render_state_to_ansi(state: &mut AppState, width: u16, height: u16) -> String {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("test terminal");
    terminal
        .draw(|frame| draw_ui(frame, state))
        .expect("draw ui");
    buffer_to_ansi(terminal.backend().buffer())
}

fn buffer_to_ansi(buf: &ratatui::buffer::Buffer) -> String {
    let area = buf.area;
    let mut out = String::new();
    for y in area.top()..area.bottom() {
        let mut cur_foreground = Color::Reset;
        let mut cur_background = Color::Reset;
        let mut cur_modifier = Modifier::empty();
        for x in area.left()..area.right() {
            let cell = &buf[(x, y)];
            if cell.fg != cur_foreground
                || cell.bg != cur_background
                || cell.modifier != cur_modifier
            {
                out.push_str("\x1b[0m");
                if cell.modifier.contains(Modifier::BOLD) {
                    out.push_str("\x1b[1m");
                }
                if cell.modifier.contains(Modifier::DIM) {
                    out.push_str("\x1b[2m");
                }
                if cell.modifier.contains(Modifier::ITALIC) {
                    out.push_str("\x1b[3m");
                }
                if cell.modifier.contains(Modifier::UNDERLINED) {
                    out.push_str("\x1b[4m");
                }
                if cell.modifier.contains(Modifier::REVERSED) {
                    out.push_str("\x1b[7m");
                }
                push_ansi_color(&mut out, cell.fg, false);
                push_ansi_color(&mut out, cell.bg, true);
                cur_foreground = cell.fg;
                cur_background = cell.bg;
                cur_modifier = cell.modifier;
            }
            out.push_str(cell.symbol());
        }
        out.push_str("\x1b[0m\n");
    }
    out
}

fn push_ansi_color(out: &mut String, color: Color, is_bg: bool) {
    use std::fmt::Write as _;
    let base = if is_bg { 40 } else { 30 };
    let bright = if is_bg { 100 } else { 90 };
    let ext = if is_bg { 48 } else { 38 };
    match color {
        Color::Reset => {}
        Color::Black => {
            let _ = write!(out, "\x1b[{base}m");
        }
        Color::Red => {
            let _ = write!(out, "\x1b[{}m", base + 1);
        }
        Color::Green => {
            let _ = write!(out, "\x1b[{}m", base + 2);
        }
        Color::Yellow => {
            let _ = write!(out, "\x1b[{}m", base + 3);
        }
        Color::Blue => {
            let _ = write!(out, "\x1b[{}m", base + 4);
        }
        Color::Magenta => {
            let _ = write!(out, "\x1b[{}m", base + 5);
        }
        Color::Cyan => {
            let _ = write!(out, "\x1b[{}m", base + 6);
        }
        Color::Gray => {
            let _ = write!(out, "\x1b[{}m", base + 7);
        }
        Color::DarkGray => {
            let _ = write!(out, "\x1b[{bright}m");
        }
        Color::LightRed => {
            let _ = write!(out, "\x1b[{}m", bright + 1);
        }
        Color::LightGreen => {
            let _ = write!(out, "\x1b[{}m", bright + 2);
        }
        Color::LightYellow => {
            let _ = write!(out, "\x1b[{}m", bright + 3);
        }
        Color::LightBlue => {
            let _ = write!(out, "\x1b[{}m", bright + 4);
        }
        Color::LightMagenta => {
            let _ = write!(out, "\x1b[{}m", bright + 5);
        }
        Color::LightCyan => {
            let _ = write!(out, "\x1b[{}m", bright + 6);
        }
        Color::White => {
            let _ = write!(out, "\x1b[{}m", bright + 7);
        }
        Color::Indexed(n) => {
            let _ = write!(out, "\x1b[{ext};5;{n}m");
        }
        Color::Rgb(r, g, b) => {
            let _ = write!(out, "\x1b[{ext};2;{r};{g};{b}m");
        }
    }
}

#[cfg(all(test, unix))]
mod herdr_tui_tests {
    use super::*;
    use async_trait::async_trait;
    use loomd_core::{
        ApprovalOption, ApprovalRequest, DriverCapabilities, HerdrConfig, ProviderConfig,
        RateLimitInfo,
    };
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    struct StubSession {
        provider: String,
        model: Option<String>,
    }

    #[async_trait]
    impl DriverSession for StubSession {
        fn provider_name(&self) -> &str {
            &self.provider
        }

        fn native_session_id(&self) -> Option<String> {
            Some(format!("native-{}", self.provider))
        }

        fn current_model(&self) -> Option<String> {
            self.model.clone()
        }

        fn capabilities(&self) -> DriverCapabilities {
            DriverCapabilities::default()
        }

        async fn send_prompt(&self, _prompt: &str) -> Result<()> {
            Ok(())
        }

        async fn interrupt(&self) -> Result<()> {
            Ok(())
        }

        async fn respond_approval(
            &self,
            _request_id: &str,
            _decision: ApprovalDecision,
        ) -> Result<()> {
            Ok(())
        }

        async fn set_model(&self, _model: &str) -> Result<()> {
            Ok(())
        }

        async fn close(&self) -> Result<()> {
            Ok(())
        }
    }

    struct StubFactory;

    #[async_trait]
    impl DriverFactory for StubFactory {
        async fn start(
            &self,
            provider_name: &str,
            _provider_cfg: &ProviderConfig,
            opts: SessionStartOptions,
        ) -> Result<(
            Arc<dyn DriverSession>,
            mpsc::UnboundedReceiver<RuntimeEvent>,
        )> {
            let (_tx, rx) = mpsc::unbounded_channel();
            Ok((
                Arc::new(StubSession {
                    provider: provider_name.to_owned(),
                    model: opts.model.or_else(|| Some("stub-model".to_owned())),
                }),
                rx,
            ))
        }
    }

    fn spawn_mock_herdr_server(
        sock_path: &Path,
        expected: usize,
    ) -> tokio::task::JoinHandle<Vec<Value>> {
        let listener = UnixListener::bind(sock_path).expect("bind mock herdr socket");
        tokio::spawn(async move {
            let mut msgs = Vec::with_capacity(expected);
            for _ in 0..expected {
                let (stream, _) = listener.accept().await.expect("accept");
                let (reader, mut writer) = stream.into_split();
                let mut line = String::new();
                let mut buf = BufReader::new(reader);
                buf.read_line(&mut line).await.expect("read line");
                let val: Value = serde_json::from_str(line.trim()).expect("valid json");
                let id = val["id"].as_str().unwrap_or("").to_owned();
                let resp = json!({ "id": id, "result": { "type": "ok" } });
                writer
                    .write_all(format!("{resp}\n").as_bytes())
                    .await
                    .expect("write ok");
                msgs.push(val);
            }
            msgs
        })
    }

    fn short_test_socket_path(prefix: &str) -> PathBuf {
        let short = uuid::Uuid::new_v4().simple().to_string();
        PathBuf::from("/tmp").join(format!("{prefix}-{}.sock", &short[..8]))
    }

    #[tokio::test]
    async fn tui_reports_working_blocked_working_idle_and_session_switches() {
        let sock_path = short_test_socket_path("ua-tui");
        let server = spawn_mock_herdr_server(&sock_path, 11);

        let config = Config::default();
        let factory: Arc<dyn DriverFactory> = Arc::new(StubFactory);
        let store = SessionStore::open_in_memory().expect("in-memory store");
        let rec = store
            .create_session("Test", "pi", Some("stub-model"), "/tmp", None)
            .expect("create session");
        let mut session_id = rec.id.clone();

        let (_tx, rx) = mpsc::unbounded_channel();
        let mut state = AppState::new(
            "pi".to_owned(),
            Some("stub-model".to_owned()),
            ApprovalMode::Ask,
            session_id.clone(),
        );
        let mut runtime = ActiveRuntime {
            catalog: CatalogDiscovery::default(),
            driver: Arc::new(StubSession {
                provider: "pi".to_owned(),
                model: Some("stub-model".to_owned()),
            }),
            events_rx: rx,
            models_rx: None,
            thinking_levels_rx: None,
            bash_rx: None,
            bash_abort_tx: None,
            prompt_rx: None,
            pending_handoff: None,
            assistant_buf: String::new(),
            herdr: HerdrReporter::from_config(HerdrConfig::new(&sock_path, "w1:p9")),
            turn_blocked_by_error: false,
            pi_compat: PiCompatRegistry::default(),
            bridge: None,
            bridge_rx: None,
            provider_commands: Vec::new(),
            driver_kind: Some(DriverKind::PiRpc),
        };

        // 1. Submit prompt via Enter
        state.editor.set_text("hello world".to_owned());
        handle_key_event(
            KeyEvent::from(KeyCode::Enter),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut session_id,
            &mut state,
            &mut runtime,
        )
        .await
        .expect("submit prompt");

        // 2. ApprovalRequested opens -> blocked
        handle_runtime_event(
            RuntimeEvent::ApprovalRequested(ApprovalRequest {
                request_id: "req-1".to_owned(),
                title: "Run shell command".to_owned(),
                tool_name: Some("bash".to_owned()),
                detail: Some("ls -la".to_owned()),
                raw_input: None,
                options: vec![ApprovalOption {
                    id: "allow".to_owned(),
                    label: "Allow once".to_owned(),
                    kind: ApprovalOptionKind::AllowOnce,
                }],
            }),
            DialogOrigin::Driver,
            &mut state,
            &mut runtime,
            &store,
            &session_id,
        );

        // 3. Approve with 'y' -> working
        handle_key_event(
            KeyEvent::from(KeyCode::Char('y')),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut session_id,
            &mut state,
            &mut runtime,
        )
        .await
        .expect("approve");

        // 4. TurnCompleted -> idle
        handle_runtime_event(
            RuntimeEvent::TurnCompleted {
                stop_reason: StopReason::EndTurn,
                usage: None,
            },
            DialogOrigin::Driver,
            &mut state,
            &mut runtime,
            &store,
            &session_id,
        );

        // 5-7. /provider codex -> new session reported
        let original_sid = session_id.clone();
        handle_slash_command(
            SlashCommand::SwitchProvider(Some("codex".to_owned())),
            "/provider codex",
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut session_id,
            &mut state,
            &mut runtime,
        )
        .await
        .expect("switch provider");
        let switched_sid = session_id.clone();
        assert_ne!(original_sid, switched_sid);

        // 8-10. /handoff claude -> keeps switched_sid, updates session & metadata
        handle_slash_command(
            SlashCommand::Handoff(Some("claude".to_owned())),
            "/handoff claude",
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut session_id,
            &mut state,
            &mut runtime,
        )
        .await
        .expect("handoff");
        assert_eq!(session_id, switched_sid);

        // 11. Shutdown releases pane
        runtime.herdr.release_and_shutdown().await;

        let msgs = server.await.expect("server join");
        assert_eq!(msgs.len(), 11);
        assert_eq!(msgs[0]["params"]["state"], "working");
        assert_eq!(msgs[1]["params"]["state"], "blocked");
        assert_eq!(msgs[2]["params"]["state"], "working");
        assert_eq!(msgs[3]["params"]["state"], "idle");
        assert_eq!(msgs[4]["params"]["session_start_source"], "switch");
        assert_eq!(msgs[5]["params"]["display_agent"], "loomd (codex)");
        assert_eq!(msgs[7]["params"]["session_start_source"], "handoff");
        assert_eq!(msgs[8]["params"]["display_agent"], "loomd (claude)");
        assert_eq!(msgs[10]["method"], "pane.release_agent");

        let _ = std::fs::remove_file(&sock_path);
    }

    #[tokio::test]
    async fn fatal_and_rate_limit_errors_report_blocked_and_survive_error_turn_completion() {
        let sock_path = short_test_socket_path("ua-err");
        let server = spawn_mock_herdr_server(&sock_path, 4);

        let store = SessionStore::open_in_memory().expect("in-memory store");
        let rec = store
            .create_session("Test", "claude", None, "/tmp", None)
            .expect("create session");
        let (_tx, rx) = mpsc::unbounded_channel();
        let mut state = AppState::new("claude".to_owned(), None, ApprovalMode::Ask, rec.id.clone());
        let mut runtime = ActiveRuntime {
            catalog: CatalogDiscovery::default(),
            driver: Arc::new(StubSession {
                provider: "claude".to_owned(),
                model: None,
            }),
            events_rx: rx,
            models_rx: None,
            thinking_levels_rx: None,
            bash_rx: None,
            bash_abort_tx: None,
            prompt_rx: None,
            pending_handoff: None,
            assistant_buf: String::new(),
            herdr: HerdrReporter::from_config(HerdrConfig::new(&sock_path, "w1:p2")),
            turn_blocked_by_error: false,
            pi_compat: PiCompatRegistry::default(),
            bridge: None,
            bridge_rx: None,
            provider_commands: Vec::new(),
            driver_kind: Some(DriverKind::ClaudeStreamJson),
        };

        handle_runtime_event(
            RuntimeEvent::RateLimit(RateLimitInfo {
                status: "allowed_warning".to_owned(),
                limit_type: Some("five_hour".to_owned()),
                resets_at: None,
                message: None,
            }),
            DialogOrigin::Driver,
            &mut state,
            &mut runtime,
            &store,
            &rec.id,
        );
        handle_runtime_event(
            RuntimeEvent::RateLimit(RateLimitInfo {
                status: "rejected".to_owned(),
                limit_type: Some("five_hour".to_owned()),
                resets_at: None,
                message: Some("limit reached".to_owned()),
            }),
            DialogOrigin::Driver,
            &mut state,
            &mut runtime,
            &store,
            &rec.id,
        );
        handle_runtime_event(
            RuntimeEvent::Error {
                message: "ACP process exited during turn".to_owned(),
                fatal: true,
            },
            DialogOrigin::Driver,
            &mut state,
            &mut runtime,
            &store,
            &rec.id,
        );
        handle_runtime_event(
            RuntimeEvent::TurnCompleted {
                stop_reason: StopReason::Error,
                usage: None,
            },
            DialogOrigin::Driver,
            &mut state,
            &mut runtime,
            &store,
            &rec.id,
        );
        handle_runtime_event(
            RuntimeEvent::TurnCompleted {
                stop_reason: StopReason::EndTurn,
                usage: None,
            },
            DialogOrigin::Driver,
            &mut state,
            &mut runtime,
            &store,
            &rec.id,
        );
        runtime.herdr.release_and_shutdown().await;

        let msgs = server.await.expect("server join");
        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[0]["params"]["state"], "blocked");
        assert_eq!(msgs[1]["params"]["state"], "blocked");
        assert_eq!(msgs[2]["params"]["state"], "idle");
        assert_eq!(msgs[3]["method"], "pane.release_agent");

        let _ = std::fs::remove_file(&sock_path);
    }
}

#[cfg(test)]
mod pi_fidelity_tests {
    use super::*;
    use async_trait::async_trait;
    use loomd_core::{DriverCapabilities, ProviderConfig, ToolCallStatus, UsageStats};
    use serde_json::json;
    use tokio::sync::Mutex;

    struct ModelStubSession {
        provider: String,
        model: Mutex<Option<String>>,
        thinking: Mutex<ThinkingLevel>,
        approval: Mutex<ApprovalMode>,
        models: Vec<ModelInfo>,
    }

    #[async_trait]
    impl DriverSession for ModelStubSession {
        fn provider_name(&self) -> &str {
            &self.provider
        }

        fn native_session_id(&self) -> Option<String> {
            None
        }

        fn current_model(&self) -> Option<String> {
            self.model.try_lock().ok().and_then(|g| g.clone())
        }

        fn current_thinking_level(&self) -> Option<ThinkingLevel> {
            self.thinking.try_lock().ok().map(|g| *g)
        }

        async fn set_thinking_level(&self, level: ThinkingLevel) -> Result<()> {
            *self.thinking.lock().await = level;
            Ok(())
        }

        async fn set_approval_mode(&self, mode: ApprovalMode) -> Result<()> {
            if mode == ApprovalMode::Plan {
                return Err(loomd_core::CoreError::Config("mock rejected policy".into()));
            }
            *self.approval.lock().await = mode;
            Ok(())
        }

        fn capabilities(&self) -> DriverCapabilities {
            DriverCapabilities::default()
        }

        async fn send_prompt(&self, _prompt: &str) -> Result<()> {
            Ok(())
        }

        async fn interrupt(&self) -> Result<()> {
            Ok(())
        }

        async fn respond_approval(
            &self,
            _request_id: &str,
            _decision: ApprovalDecision,
        ) -> Result<()> {
            Ok(())
        }

        async fn set_model(&self, model: &str) -> Result<()> {
            *self.model.lock().await = Some(model.to_owned());
            Ok(())
        }

        async fn list_models(&self) -> Result<Vec<ModelInfo>> {
            Ok(self.models.clone())
        }

        async fn close(&self) -> Result<()> {
            Ok(())
        }
    }

    struct StubFactory;

    #[async_trait]
    impl DriverFactory for StubFactory {
        async fn start(
            &self,
            provider_name: &str,
            _provider_cfg: &ProviderConfig,
            opts: SessionStartOptions,
        ) -> Result<(
            Arc<dyn DriverSession>,
            mpsc::UnboundedReceiver<RuntimeEvent>,
        )> {
            let (_tx, rx) = mpsc::unbounded_channel();
            Ok((
                Arc::new(ModelStubSession {
                    provider: provider_name.to_owned(),
                    model: Mutex::new(opts.model),
                    thinking: Mutex::new(opts.thinking_level.unwrap_or(ThinkingLevel::Medium)),
                    approval: Mutex::new(opts.approval),
                    models: Vec::new(),
                }),
                rx,
            ))
        }
    }

    #[tokio::test]
    async fn shift_tab_cycles_thinking_and_ctrl_l_opens_model_picker() {
        let config = Config::default();
        let factory: Arc<dyn DriverFactory> = Arc::new(StubFactory);
        let store = SessionStore::open_in_memory().unwrap();
        let rec = store
            .create_session("Test", "pi", Some("ai-router/gpt-6.1-sol"), "/tmp", None)
            .unwrap();
        let mut sid = rec.id.clone();
        let (_tx, rx) = mpsc::unbounded_channel();

        let models = vec![
            ModelInfo {
                id: "ai-router/gpt-6.1-sol".to_owned(),
                name: "GPT-6.1 Sol".to_owned(),
                provider: Some("ai-router".to_owned()),
                context_window: Some(872_000),
                supports_reasoning: Some(true),
            },
            ModelInfo {
                id: "ai-router/claude-opus-5".to_owned(),
                name: "Claude Opus 5".to_owned(),
                provider: Some("ai-router".to_owned()),
                context_window: Some(200_000),
                supports_reasoning: Some(true),
            },
        ];

        let driver = Arc::new(ModelStubSession {
            provider: "pi".to_owned(),
            model: Mutex::new(Some("ai-router/gpt-6.1-sol".to_owned())),
            thinking: Mutex::new(ThinkingLevel::Medium),
            approval: Mutex::new(ApprovalMode::Ask),
            models: models.clone(),
        });

        let mut state = AppState::with_cwd(
            PathBuf::from("/tmp"),
            "pi".to_owned(),
            Some("ai-router/gpt-6.1-sol".to_owned()),
            ApprovalMode::Ask,
            sid.clone(),
        );
        state.cached_models = models;
        state.models_loaded = true;

        let mut runtime = ActiveRuntime {
            catalog: CatalogDiscovery::default(),
            driver: driver.clone(),
            events_rx: rx,
            models_rx: None,
            thinking_levels_rx: None,
            bash_rx: None,
            bash_abort_tx: None,
            prompt_rx: None,
            pending_handoff: None,
            assistant_buf: String::new(),
            herdr: HerdrReporter::noop(),
            turn_blocked_by_error: false,
            pi_compat: PiCompatRegistry::default(),
            bridge: None,
            bridge_rx: None,
            provider_commands: Vec::new(),
            driver_kind: Some(DriverKind::PiRpc),
        };

        // Both settings and the slash command must reach the existing session.
        toggle_setting("approval", &mut state, &runtime).await;
        assert_eq!(state.approval, ApprovalMode::AutoEdit);
        assert_eq!(*driver.approval.lock().await, ApprovalMode::AutoEdit);
        handle_slash_command(
            SlashCommand::Approval(Some("yolo".into())),
            "/approval yolo",
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        assert_eq!(state.approval, ApprovalMode::Yolo);
        assert_eq!(*driver.approval.lock().await, ApprovalMode::Yolo);
        // Rejected updates must not leave a misleading local setting behind.
        apply_approval_mode(ApprovalMode::Plan, &mut state, &runtime).await;
        assert_eq!(state.approval, ApprovalMode::Yolo);
        assert_eq!(*driver.approval.lock().await, ApprovalMode::Yolo);

        // Shift+Tab cycles thinking medium -> high and propagates to driver
        handle_key_event(
            KeyEvent::from(KeyCode::BackTab),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        assert_eq!(state.thinking_level, ThinkingLevel::High);
        assert_eq!(driver.current_thinking_level(), Some(ThinkingLevel::High));

        // Ctrl+L opens model selector
        handle_key_event(
            KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        assert_eq!(state.picker.as_ref().map(|p| p.kind), Some(PickerKind::Model));

        // Select Claude Opus 5
        handle_key_event(
            KeyEvent::from(KeyCode::Down),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        handle_key_event(
            KeyEvent::from(KeyCode::Enter),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        assert!(state.picker.is_none());
        assert_eq!(state.model.as_deref(), Some("ai-router/claude-opus-5"));
        assert_eq!(state.telemetry.context_window, Some(200_000));
    }

    #[test]
    fn startup_banner_shows_loomd_mark_not_pi_logo() {
        let mut state = AppState::with_cwd(
            PathBuf::from("/srv/dev/worktrees/loomd"),
            "pi".to_owned(),
            None,
            ApprovalMode::Ask,
            "12345678-abcd".to_owned(),
        );
        let ansi = render_state_to_ansi(&mut state, 100, 12);
        assert!(ansi.contains("▀▀▄▄"));
        assert!(ansi.contains("▄▄▀▀"));
        assert!(ansi.contains(&format!("loomd v{}", env!("CARGO_PKG_VERSION"))));
        assert!(!ansi.contains("▀▀█"));
        assert!(!ansi.contains("█▀ █"));
    }

    #[test]
    fn pi_layout_has_no_approval_cruft_and_renders_footer_and_cards() {
        let mut state = AppState::with_cwd(
            PathBuf::from("/srv/dev/worktrees/loomd"),
            "pi".to_owned(),
            Some("ai-router/gpt-6.1-sol".to_owned()),
            ApprovalMode::Ask,
            "12345678-abcd".to_owned(),
        );
        state.git_branch = Some("main".to_owned());
        state.thinking_level = ThinkingLevel::High;
        state.hide_thinking = true;
        state.telemetry.record(&UsageStats {
            input_tokens: Some(26_000),
            output_tokens: Some(560),
            cache_read_tokens: Some(20_000),
            cache_write_tokens: None,
            cost_usd: Some(0.029),
            context_tokens: Some(25_340),
            context_window: Some(872_000),
        });
        state.items.push(TranscriptItem::User {
            text: "Check Cargo.toml and run cargo --version".to_owned(),
        });
        state.items.push(TranscriptItem::Tool {
            id: "tc1".to_owned(),
            title: "read".to_owned(),
            kind: Some("read".to_owned()),
            status: ToolCallStatus::Completed,
            input: Some(json!({"path": "Cargo.toml", "offset": 1, "limit": 10})),
            output: Some("[workspace]\nresolver = \"2\"".to_owned()),
        });
        state.items.push(TranscriptItem::Assistant {
            provider: "pi".to_owned(),
            model: Some("ai-router/gpt-6.1-sol".to_owned()),
            thinking: "Checking workspace".to_owned(),
            text: "## Workspace Summary\n\nEverything is configured cleanly.".to_owned(),
        });

        let ansi = render_state_to_ansi(&mut state, 110, 34);
        // Must NOT contain old cruft
        assert!(!ansi.contains("policy:ask"));
        assert!(!ansi.contains("Conversation"));
        assert!(!ansi.contains("Prompt ("));
        assert!(!ansi.contains("You ›"));
        assert!(!ansi.contains("[OK ]"));
        // Must contain Pi elements
        assert!(ansi.contains("Check Cargo.toml and run cargo --version"));
        assert!(ansi.contains("read "));
        assert!(ansi.contains("Cargo.toml"));
        assert!(ansi.contains("Thinking..."));
        assert!(ansi.contains("(ai-router) gpt-6.1-sol • high"));
        assert!(ansi.contains("↑26k ↓560 R20k CH43.5% $0.029 2.9%/872k (auto)"));

        // Optional visual snapshot dump when LOOMD_DUMP_SNAPSHOTS=<dir> is set.
        if let Ok(dir) = std::env::var("LOOMD_DUMP_SNAPSHOTS") {
            let dir = PathBuf::from(dir);
            let _ = std::fs::create_dir_all(&dir);
            let pi_compat = PiCompatRegistry::load(&loomd_core::PiCompatConfig::default(), Path::new("."));
            let mut conv = AppState::with_cwd(
                PathBuf::from("/srv/dev/worktrees/loomd/t3-f7e94a09-d25ae0630aa36a60"),
                "pi".to_owned(),
                Some("ai-router/gpt-6.1-sol".to_owned()),
                ApprovalMode::Ask,
                "demo-0001".to_owned(),
            );
            conv.git_branch = Some("t3/match-pi-ui-fidelity".to_owned());
            conv.thinking_level = ThinkingLevel::High;
            conv.hide_thinking = true;
            conv.quiet_startup = true;
            let _ = apply_theme_by_name(&mut conv, &pi_compat, "opencode");
            conv.telemetry.record(&UsageStats {
                input_tokens: Some(26_000),
                output_tokens: Some(560),
                cache_read_tokens: Some(20_000),
                cache_write_tokens: None,
                cost_usd: Some(0.029),
                context_tokens: Some(25_340),
                context_window: Some(872_000),
            });
            conv.items.push(TranscriptItem::User {
                text: "Check Cargo.toml and run cargo --version".to_owned(),
            });
            conv.items.push(TranscriptItem::Assistant {
                provider: "pi".to_owned(),
                model: Some("ai-router/gpt-6.1-sol".to_owned()),
                thinking: "I should read Cargo.toml and run cargo --version to inspect the workspace setup.".to_owned(),
                text: String::new(),
            });
            conv.items.push(TranscriptItem::Tool {
                id: "tc1".to_owned(),
                title: "read".to_owned(),
                kind: Some("read".to_owned()),
                status: ToolCallStatus::Completed,
                input: Some(json!({"path": "Cargo.toml", "offset": 1, "limit": 10})),
                output: Some("[workspace]\nmembers = [\n  \"crates/loomd-core\",\n  \"crates/loomd-tui\",\n]\nresolver = \"2\"".to_owned()),
            });
            conv.items.push(TranscriptItem::Tool {
                id: "tc2".to_owned(),
                title: "bash".to_owned(),
                kind: Some("bash".to_owned()),
                status: ToolCallStatus::Completed,
                input: Some(json!({"command": "cargo --version"})),
                output: Some("cargo 1.86.0 (adf9b6ad1 2025-02-28)".to_owned()),
            });
            conv.items.push(TranscriptItem::Assistant {
                provider: "pi".to_owned(),
                model: Some("ai-router/gpt-6.1-sol".to_owned()),
                thinking: "Everything looks good. Let me summarize clearly.".to_owned(),
                text: "## Workspace Summary\n\nEverything is configured cleanly:\n\n- **Cargo**: `cargo 1.86.0`\n- **Workspace**: resolver `2` with `loomd-core` and `loomd-tui`\n\n```rust\nfn main() {\n    println!(\"hello from loomd\");\n}\n```".to_owned(),
            });
            let _ = std::fs::write(
                dir.join("loomd-conv-collapsed.ansi"),
                render_state_to_ansi(&mut conv, 110, 44),
            );

            conv.hide_thinking = false;
            conv.expand_tools = true;
            conv.set_notice("Tool output: expanded");
            let _ = std::fs::write(
                dir.join("loomd-conv-expanded.ansi"),
                render_state_to_ansi(&mut conv, 110, 44),
            );

            let mut banner = AppState::with_cwd(
                PathBuf::from("/srv/dev/worktrees/loomd/t3-f7e94a09-d25ae0630aa36a60"),
                "pi".to_owned(),
                Some("ai-router/gpt-6.1-sol".to_owned()),
                ApprovalMode::Ask,
                "demo-0002".to_owned(),
            );
            banner.git_branch = Some("t3/match-pi-ui-fidelity".to_owned());
            banner.thinking_level = ThinkingLevel::High;
            banner.quiet_startup = false;
            banner.resources.skill_names = vec![
                "diagnose-crash".to_owned(),
                "omarchy".to_owned(),
                "omarchy-app".to_owned(),
                "sentry-cli".to_owned(),
            ];
            let _ = std::fs::write(
                dir.join("loomd-startup-banner.ansi"),
                render_state_to_ansi(&mut banner, 110, 30),
            );
        }
    }

    #[tokio::test]
    async fn pi_hotkeys_ctrl_c_ctrl_d_ctrl_t_ctrl_o_and_settings_behave_like_pi() {
        let config = Config::default();
        let factory: Arc<dyn DriverFactory> = Arc::new(StubFactory);
        let store = SessionStore::open_in_memory().unwrap();
        let rec = store
            .create_session("Test", "pi", Some("ai-router/gpt-6.1-sol"), "/tmp", None)
            .unwrap();
        let mut sid = rec.id.clone();
        let (_tx, rx) = mpsc::unbounded_channel();

        let driver = Arc::new(ModelStubSession {
            provider: "pi".to_owned(),
            model: Mutex::new(Some("ai-router/gpt-6.1-sol".to_owned())),
            thinking: Mutex::new(ThinkingLevel::High),
            approval: Mutex::new(ApprovalMode::Ask),
            models: Vec::new(),
        });

        let mut state = AppState::with_cwd(
            PathBuf::from("/tmp"),
            "pi".to_owned(),
            Some("ai-router/gpt-6.1-sol".to_owned()),
            ApprovalMode::Ask,
            sid.clone(),
        );
        state.items.push(TranscriptItem::User {
            text: "hi".to_owned(),
        });

        let mut runtime = ActiveRuntime {
            catalog: CatalogDiscovery::default(),
            driver,
            events_rx: rx,
            models_rx: None,
            thinking_levels_rx: None,
            bash_rx: None,
            bash_abort_tx: None,
            prompt_rx: None,
            pending_handoff: None,
            assistant_buf: String::new(),
            herdr: HerdrReporter::noop(),
            turn_blocked_by_error: false,
            pi_compat: PiCompatRegistry::default(),
            bridge: None,
            bridge_rx: None,
            provider_commands: Vec::new(),
            driver_kind: Some(DriverKind::PiRpc),
        };

        // Ctrl+J inserts a newline in multiline editor
        state.editor.set_text("line1".to_owned());
        let quit = handle_key_event(
            KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        assert!(!quit);
        assert_eq!(state.editor.text, "line1\n");

        // Ctrl+C when editor non-empty clears editor instead of exiting
        let quit = handle_key_event(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        assert!(!quit);
        assert!(state.editor.is_empty());

        // First Ctrl+C when empty arms exit notice; second exits
        let quit1 = handle_key_event(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        assert!(!quit1);
        assert_eq!(
            state.transient_notice.as_deref(),
            Some("Press Ctrl+C again to exit")
        );
        let quit2 = handle_key_event(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        assert!(quit2);

        // Ctrl+D deletes forward when editor non-empty, exits when empty
        state.editor.set_text("ab".to_owned());
        state.editor.cursor = 0;
        let quit_d1 = handle_key_event(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        assert!(!quit_d1);
        assert_eq!(state.editor.text, "b");
        state.editor.clear();
        let quit_d2 = handle_key_event(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        assert!(quit_d2);

        // Ctrl+T toggles hide_thinking; Ctrl+O toggles expand_tools
        assert!(!state.hide_thinking);
        handle_key_event(
            KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        assert!(state.hide_thinking);

        assert!(!state.expand_tools);
        handle_key_event(
            KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        assert!(state.expand_tools);

        // ANSI-styled Pi extension status badges render cleanly without leaking raw escapes
        state.status_badges.insert(
            "mode".to_owned(),
            "\x1b[38;2;127;216;143mbuild\x1b[39m".to_owned(),
        );
        let ansi = render_state_to_ansi(&mut state, 100, 24);
        assert!(ansi.contains("build"));
        assert!(!ansi.contains("build72k"));

        // Pasting a screenshot path does not open slash autocomplete and submits as prompt
        handle_paste_event(
            "/home/will/dl/screenshots/shot.png\n",
            Path::new("/tmp"),
            &store,
            &mut state,
        );
        assert_eq!(state.editor.text, "/home/will/dl/screenshots/shot.png");
        assert!(!state.autocomplete.is_visible());
        assert_eq!(parse_slash_command(&state.editor.text), None);

        // Mouse drag selection extracts text and arms the Copied! badge
        let now = Instant::now();
        state.items.push(TranscriptItem::User {
            text: "hello selectable world".to_owned(),
        });
        let _ = render_state_to_ansi(&mut state, 100, 24);
        let row = (0..state.screen.area.height)
            .find(|&r| {
                let mut line = String::new();
                for c in 0..state.screen.area.width {
                    line.push_str(state.screen.buffer[(c, r)].symbol());
                }
                line.contains("selectable")
            })
            .expect("rendered user line");
        let start_col = (0..state.screen.area.width)
            .find(|&c| {
                let mut s = String::new();
                for x in c..(c + 10).min(state.screen.area.width) {
                    s.push_str(state.screen.buffer[(x, row)].symbol());
                }
                s == "selectable"
            })
            .expect("selectable column");
        handle_mouse_event(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: start_col,
                row,
                modifiers: KeyModifiers::NONE,
            },
            &mut state,
            now,
        );
        handle_mouse_event(
            MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: start_col + 9,
                row,
                modifiers: KeyModifiers::NONE,
            },
            &mut state,
            now,
        );
        let copied = handle_mouse_event(
            MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: start_col + 9,
                row,
                modifiers: KeyModifiers::NONE,
            },
            &mut state,
            now,
        );
        assert_eq!(copied.as_deref(), Some("selectable"));
        assert!(state.is_copied_badge_visible(now));
    }

    #[tokio::test]
    async fn handoff_to_model_provider_combo_via_slash_and_picker() {
        use std::sync::Mutex as StdMutex;

        struct RecordingSession {
            provider: String,
            model: Option<String>,
            thinking: Option<ThinkingLevel>,
            prompts: Arc<StdMutex<Vec<String>>>,
        }

        #[async_trait]
        impl DriverSession for RecordingSession {
            fn provider_name(&self) -> &str {
                &self.provider
            }
            fn native_session_id(&self) -> Option<String> {
                Some(format!("native-{}", self.provider))
            }
            fn current_model(&self) -> Option<String> {
                self.model.clone()
            }
            fn current_thinking_level(&self) -> Option<ThinkingLevel> {
                self.thinking
            }
            fn capabilities(&self) -> DriverCapabilities {
                DriverCapabilities::default()
            }
            async fn send_prompt(&self, prompt: &str) -> Result<()> {
                self.prompts.lock().unwrap().push(prompt.to_owned());
                Ok(())
            }
            async fn interrupt(&self) -> Result<()> {
                Ok(())
            }
            async fn respond_approval(&self, _: &str, _: ApprovalDecision) -> Result<()> {
                Ok(())
            }
            async fn set_model(&self, _: &str) -> Result<()> {
                Ok(())
            }
            async fn close(&self) -> Result<()> {
                Ok(())
            }
        }

        type RecordedStart = (String, Option<String>, Option<ThinkingLevel>, bool);

        struct RecordingFactory {
            starts: Arc<StdMutex<Vec<RecordedStart>>>,
            prompts: Arc<StdMutex<Vec<String>>>,
        }

        #[async_trait]
        impl DriverFactory for RecordingFactory {
            async fn start(
                &self,
                provider_name: &str,
                _provider_cfg: &loomd_core::ProviderConfig,
                opts: SessionStartOptions,
            ) -> Result<(
                Arc<dyn DriverSession>,
                mpsc::UnboundedReceiver<RuntimeEvent>,
            )> {
                self.starts.lock().unwrap().push((
                    provider_name.to_owned(),
                    opts.model.clone(),
                    opts.thinking_level,
                    opts.require_model,
                ));
                let (_tx, rx) = mpsc::unbounded_channel();
                Ok((
                    Arc::new(RecordingSession {
                        provider: provider_name.to_owned(),
                        model: opts.model,
                        thinking: opts.thinking_level,
                        prompts: Arc::clone(&self.prompts),
                    }),
                    rx,
                ))
            }
        }

        let mut config = Config::default();
        config.defaults.ranking = vec![
            loomd_core::RankedProvider {
                provider: "pi".to_owned(),
                model: Some("ai-router/claude-opus-5-5".to_owned()),
                effort: Some("medium".to_owned()),
            },
            loomd_core::RankedProvider {
                provider: "codex".to_owned(),
                model: Some("gpt-5.4".to_owned()),
                effort: Some("high".to_owned()),
            },
        ];

        let starts = Arc::new(StdMutex::new(Vec::new()));
        let prompts = Arc::new(StdMutex::new(Vec::new()));
        let factory: Arc<dyn DriverFactory> = Arc::new(RecordingFactory {
            starts: Arc::clone(&starts),
            prompts: Arc::clone(&prompts),
        });

        let store = SessionStore::open_in_memory().unwrap();
        let rec = store
            .create_session(
                "Combo Handoff",
                "pi",
                Some("ai-router/claude-opus-5-5"),
                "/tmp",
                None,
            )
            .unwrap();
        store
            .append_message(
                &rec.id,
                "user",
                "Remember token ORBIT-77",
                "pi",
                Some("ai-router/claude-opus-5-5"),
            )
            .unwrap();
        store
            .append_message(
                &rec.id,
                "assistant",
                "Noted ORBIT-77.",
                "pi",
                Some("ai-router/claude-opus-5-5"),
            )
            .unwrap();
        let mut sid = rec.id.clone();

        let (_tx, rx) = mpsc::unbounded_channel();
        let initial_driver: Arc<dyn DriverSession> = Arc::new(RecordingSession {
            provider: "pi".to_owned(),
            model: Some("ai-router/claude-opus-5-5".to_owned()),
            thinking: Some(ThinkingLevel::Medium),
            prompts: Arc::clone(&prompts),
        });

        let mut state = AppState::with_cwd(
            PathBuf::from("/tmp"),
            "pi".to_owned(),
            Some("ai-router/claude-opus-5-5".to_owned()),
            ApprovalMode::Ask,
            sid.clone(),
        );
        let mut runtime = ActiveRuntime {
            catalog: CatalogDiscovery::default(),
            driver: initial_driver,
            events_rx: rx,
            models_rx: None,
            thinking_levels_rx: None,
            bash_rx: None,
            bash_abort_tx: None,
            prompt_rx: None,
            pending_handoff: None,
            assistant_buf: String::new(),
            herdr: HerdrReporter::noop(),
            turn_blocked_by_error: false,
            pi_compat: PiCompatRegistry::default(),
            bridge: None,
            bridge_rx: None,
            provider_commands: Vec::new(),
            driver_kind: Some(DriverKind::PiRpc),
        };

        // 1. Direct `/handoff codex:gpt-5.4 high` hands off to provider+model+effort combo.
        handle_slash_command(
            SlashCommand::Handoff(Some("codex:gpt-5.4 high".to_owned())),
            "/handoff codex:gpt-5.4 high",
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();

        assert_eq!(sid, rec.id);
        assert_eq!(state.provider, "codex");
        assert_eq!(state.model.as_deref(), Some("gpt-5.4"));
        assert_eq!(state.thinking_level, ThinkingLevel::High);
        assert!(runtime.pending_handoff.as_deref().unwrap().contains("ORBIT-77"));
        assert!(
            state.items.iter().any(|i| matches!(
                i,
                TranscriptItem::System { text, .. }
                    if text.contains("Handed off transcript to 'codex (gpt-5.4) [high]'")
            )),
            "expected combo handoff notice in transcript"
        );
        {
            let recorded = starts.lock().unwrap();
            assert_eq!(recorded.len(), 1);
            assert_eq!(
                recorded[0],
                (
                    "codex".to_owned(),
                    Some("gpt-5.4".to_owned()),
                    Some(ThinkingLevel::High),
                    true
                )
            );
        }

        // Next prompt delivers `<loomd_handoff>` with prior transcript to the handed-off session.
        submit_prompt_text(
            "what was the token?",
            "what was the token?",
            Path::new("/tmp"),
            &store,
            &sid,
            &mut state,
            &mut runtime,
        )
        .await;
        state.streaming = false;
        assert!(prompts.lock().unwrap()[0].contains("<loomd_handoff"));
        assert!(prompts.lock().unwrap()[0].contains("ORBIT-77"));

        // 2. Bare `/handoff` opens picker containing ranked combos, and custom `<provider> <model>` works on Enter!
        handle_slash_command(
            SlashCommand::Handoff(None),
            "/handoff",
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        let picker = state.picker.as_ref().expect("handoff picker opened");
        assert_eq!(picker.kind, PickerKind::Handoff);
        assert!(
            picker
                .filtered
                .iter()
                .any(|f| f.item.value == "pi:ai-router/claude-opus-5-5 medium")
        );

        // Type custom uncached combo `"claude claude-opus-4-6"` inside picker and press Enter.
        for ch in "claude claude-opus-4-6".chars() {
            handle_key_event(
                KeyEvent::from(KeyCode::Char(ch)),
                &config,
                &factory,
                &store,
                Path::new("/tmp"),
                &mut sid,
                &mut state,
                &mut runtime,
            )
            .await
            .unwrap();
        }
        assert_eq!(state.picker.as_ref().unwrap().filtered.len(), 0);
        let ansi = render_state_to_ansi(&mut state, 100, 24);
        assert!(ansi.contains("Press Enter to hand off to: claude claude-opus-4-6"));

        handle_key_event(
            KeyEvent::from(KeyCode::Enter),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();

        assert!(state.picker.is_none());
        assert_eq!(state.provider, "claude");
        assert_eq!(state.model.as_deref(), Some("claude-opus-4-6"));
        assert!(
            runtime
                .pending_handoff
                .as_deref()
                .unwrap()
                .contains("ORBIT-77")
        );

        // 3. `/model <provider>:<model>` from the unified catalog hands off across providers.
        runtime.pending_handoff = None;
        let starts_before = starts.lock().unwrap().len();
        handle_slash_command(
            SlashCommand::Model(Some("codex:gpt-5.4".to_owned())),
            "/model codex:gpt-5.4",
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        assert_eq!(sid, rec.id);
        assert_eq!(state.provider, "codex");
        assert_eq!(state.model.as_deref(), Some("gpt-5.4"));
        assert!(
            runtime
                .pending_handoff
                .as_deref()
                .unwrap()
                .contains("ORBIT-77")
        );
        let recorded = starts.lock().unwrap();
        assert!(
            recorded[starts_before..]
                .iter()
                .any(|(p, m, _, require)| p == "codex"
                    && m.as_deref() == Some("gpt-5.4")
                    && *require)
        );
    }

    #[test]
    fn model_picker_subtitle_reports_pending_and_failed_providers() {
        let mut failed = std::collections::BTreeSet::new();
        assert!(!model_picker_subtitle(0, &failed).contains("unavailable"));
        assert!(model_picker_subtitle(2, &failed).contains("discovering 2 provider(s)"));
        failed.insert("gemini".to_owned());
        assert!(model_picker_subtitle(0, &failed).ends_with("unavailable: gemini"));
    }

    #[test]
    fn split_provider_model_only_splits_configured_providers() {
        let config = Config::default();
        assert_eq!(
            split_provider_model(&config, "claude:opus"),
            Some(("claude", "opus"))
        );
        assert_eq!(split_provider_model(&config, "ai-router/gpt-6.1-sol"), None);
        assert_eq!(split_provider_model(&config, "qwen:7b"), None);
        assert_eq!(split_provider_model(&config, "auto:x"), None);
    }

    #[test]
    fn model_picker_items_strip_auto_prefix_and_mark_child_model_active() {
        let mut state = AppState::with_cwd(
            PathBuf::from("/tmp"),
            "auto".to_owned(),
            Some("pi:ai-router/gpt-6.1-sol".to_owned()),
            ApprovalMode::Ask,
            "sid".to_owned(),
        );
        state.cached_models = vec![ModelInfo {
            id: "ai-router/gpt-6.1-sol".to_owned(),
            name: "GPT-6.1 Sol".to_owned(),
            provider: Some("ai-router".to_owned()),
            context_window: None,
            supports_reasoning: None,
        }];
        state.provider_models.insert(
            "claude".to_owned(),
            vec![ModelInfo {
                id: "opus".to_owned(),
                name: "Opus".to_owned(),
                provider: None,
                context_window: None,
                supports_reasoning: None,
            }],
        );
        let health = |name: &str| loomd_core::ProviderHealth {
            name: name.to_owned(),
            driver: "x".to_owned(),
            binary: name.to_owned(),
            installed: true,
            resolved_path: None,
            description: None,
        };
        state.cached_providers = vec![health("pi"), health("claude"), health("auto")];
        let items = model_picker_items(&state);
        assert_eq!(items[0].value, "pi:ai-router/gpt-6.1-sol");
        assert!(items[0].is_active);
        assert!(items.iter().any(|i| i.value == "claude:opus"));
    }

    #[tokio::test]
    async fn pi_native_followup_is_restored_to_editor_on_escape() {
        let script = r#"
import json, sys

model = {'id': 'opus', 'provider': 'ai-router'}
followups = []
steering = []
order = []

def emit(x):
    print(json.dumps(x), flush=True)

for line in sys.stdin:
    m = json.loads(line)
    cmd = m['type']
    if cmd == 'get_state':
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True,
              'data': {'model': model, 'sessionId': 'tui-esc', 'thinkingLevel': 'medium'}})
    elif cmd == 'follow_up':
        followups.append(m['message'])
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {'disposition': 'queued'}})
    elif cmd == 'clear_queue':
        order.append('clear_queue')
        data = {'steering': list(steering), 'followUp': list(followups)}
        steering.clear()
        followups.clear()
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': data})
    elif cmd == 'abort':
        order.append('abort')
        assert order == ['clear_queue', 'abort'], order
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {}})
        emit({'type': 'agent_settled', 'aborted': True})
    else:
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {}})
"#;
        let mut config = Config::default();
        config.pi_compat.enabled = false;
        config.providers.get_mut("pi").unwrap().command =
            vec!["python3".into(), "-u".into(), "-c".into(), script.into()];
        let factory: Arc<dyn DriverFactory> = Arc::new(loomd_drivers::DefaultDriverFactory::default());
        let mut start_opts = SessionStartOptions::new(
            "pi".to_owned(),
            PathBuf::from("/tmp"),
            ApprovalMode::Yolo,
            None,
            None,
        );
        start_opts.emit_unsolicited_events = true;
        let pi_compat = PiCompatRegistry::load(&config.pi_compat, Path::new("/tmp"));
        let StartedSession {
            driver,
            events: events_rx,
            bridge,
            bridge_events: bridge_rx,
            kind,
        } = start_selected(&config, &factory, &pi_compat, start_opts)
            .await
            .unwrap();
        let store = SessionStore::open_in_memory().unwrap();
        let rec = store
            .create_session("test", "pi", Some("ai-router/opus"), "/tmp", None)
            .unwrap();
        let mut sid = rec.id.clone();
        let mut state = AppState::with_cwd(
            PathBuf::from("/tmp"),
            "pi".to_owned(),
            Some("ai-router/opus".to_owned()),
            ApprovalMode::Yolo,
            sid.clone(),
        );
        state.streaming = true;
        let mut runtime = ActiveRuntime {
            driver,
            driver_kind: kind,
            events_rx,
            models_rx: None,
            thinking_levels_rx: None,
            bash_rx: None,
            assistant_buf: String::new(),
            pending_handoff: None,
            pi_compat,
            bridge,
            bridge_rx,
            provider_commands: Vec::new(),
            bash_abort_tx: None,
            prompt_rx: None,
            herdr: HerdrReporter::noop(),
            turn_blocked_by_error: false,
            catalog: CatalogDiscovery::default(),
        };

        // Queue a follow-up natively via Alt+Enter while streaming.
        state.editor.set_text("preserve my follow-up".to_owned());
        handle_key_event(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        assert!(state.editor.is_empty());
        assert!(
            state.queued_followups.is_empty(),
            "native follow_up should not duplicate locally"
        );

        // Press Escape to abort streaming: Pi's clear_queue must return the follow-up into the editor.
        handle_key_event(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        assert_eq!(state.editor.text, "preserve my follow-up");
        let _ = runtime.driver.close().await;
    }

    #[tokio::test]
    async fn pi_tui_split_response_between_agent_end_and_settled_stays_streaming_until_settled() {
        let script = r#"
import json, sys

model = {'id': 'opus', 'provider': 'ai-router'}

def emit(x):
    print(json.dumps(x), flush=True)

for line in sys.stdin:
    m = json.loads(line)
    cmd = m['type']
    if cmd == 'get_state':
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True,
              'data': {'model': model, 'sessionId': 'tui-split', 'thinkingLevel': 'medium'}})
    elif cmd == 'prompt':
        if m['message'] == 'first':
            # Emit provisional agent_end BEFORE the disposition response, and hold
            # agent_settled until a steer arrives (proving the TUI stayed streaming).
            emit({'type': 'agent_start'})
            emit({'type': 'message_update', 'assistantMessageEvent': {'type': 'text_delta', 'delta': 'PART1'}})
            emit({'type': 'agent_end', 'messages': [{'role': 'assistant', 'stopReason': 'stop'}], 'willRetry': False})
            emit({'type': 'response', 'id': m['id'], 'command': 'prompt', 'success': True, 'data': {'disposition': 'started'}})
        else:
            emit({'type': 'response', 'id': m['id'], 'command': 'prompt', 'success': True, 'data': {'disposition': 'started'}})
            emit({'type': 'agent_start'})
            emit({'type': 'message_update', 'assistantMessageEvent': {'type': 'text_delta', 'delta': f"NEXT:{m['message']}"}})
            emit({'type': 'agent_end', 'messages': [{'role': 'assistant', 'stopReason': 'stop'}], 'willRetry': False})
            emit({'type': 'agent_settled', 'aborted': False})
    elif cmd == 'steer':
        emit({'type': 'response', 'id': m['id'], 'command': 'steer', 'success': True, 'data': {'disposition': 'queued'}})
        emit({'type': 'message_update', 'assistantMessageEvent': {'type': 'text_delta', 'delta': f"+STEER:{m['message']}"}})
        emit({'type': 'agent_settled', 'aborted': False})
    else:
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {}})
"#;
        let mut config = Config::default();
        config.pi_compat.enabled = false;
        config.providers.get_mut("pi").unwrap().command =
            vec!["python3".into(), "-u".into(), "-c".into(), script.into()];
        let factory: Arc<dyn DriverFactory> =
            Arc::new(loomd_drivers::DefaultDriverFactory::default());
        let mut start_opts = SessionStartOptions::new(
            "pi".to_owned(),
            PathBuf::from("/tmp"),
            ApprovalMode::Yolo,
            None,
            None,
        );
        start_opts.emit_unsolicited_events = true;
        let pi_compat = PiCompatRegistry::load(&config.pi_compat, Path::new("/tmp"));
        let StartedSession {
            driver,
            events: events_rx,
            bridge,
            bridge_events: bridge_rx,
            kind,
        } = start_selected(&config, &factory, &pi_compat, start_opts)
            .await
            .unwrap();
        let store = SessionStore::open_in_memory().unwrap();
        let rec = store
            .create_session("test", "pi", Some("ai-router/opus"), "/tmp", None)
            .unwrap();
        let mut sid = rec.id.clone();
        let mut state = AppState::with_cwd(
            PathBuf::from("/tmp"),
            "pi".to_owned(),
            Some("ai-router/opus".to_owned()),
            ApprovalMode::Yolo,
            sid.clone(),
        );
        let mut runtime = ActiveRuntime {
            driver,
            driver_kind: kind,
            events_rx,
            models_rx: None,
            thinking_levels_rx: None,
            bash_rx: None,
            assistant_buf: String::new(),
            pending_handoff: None,
            pi_compat,
            bridge,
            bridge_rx,
            provider_commands: Vec::new(),
            bash_abort_tx: None,
            prompt_rx: None,
            herdr: HerdrReporter::noop(),
            turn_blocked_by_error: false,
            catalog: CatalogDiscovery::default(),
        };

        submit_prompt_text(
            "first",
            "first",
            Path::new("/tmp"),
            &store,
            &sid,
            &mut state,
            &mut runtime,
        )
        .await;
        if let Some(rx) = runtime.prompt_rx.take() {
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(5), rx)
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap(),
                loomd_core::driver::PromptDispatch::Sent
            );
        }
        // Drain all events emitted up to the disposition response.
        tokio::time::sleep(Duration::from_millis(40)).await;
        while let Ok(evt) = runtime.events_rx.try_recv() {
            handle_runtime_event(
                evt,
                DialogOrigin::Driver,
                &mut state,
                &mut runtime,
                &store,
                &sid,
            );
        }
        assert!(
            state.streaming,
            "provisional agent_end before disposition response must not mark TUI idle"
        );
        assert_eq!(runtime.assistant_buf, "PART1");

        // Follow-up input before agent_settled must steer the active run rather than starting a new prompt.
        state.editor.set_text("finish-up".to_owned());
        handle_key_event(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();

        let mut saw_completed = false;
        while !saw_completed {
            let evt = tokio::time::timeout(Duration::from_secs(5), runtime.events_rx.recv())
                .await
                .unwrap()
                .unwrap();
            saw_completed = matches!(evt, RuntimeEvent::TurnCompleted { .. });
            handle_runtime_event(
                evt,
                DialogOrigin::Driver,
                &mut state,
                &mut runtime,
                &store,
                &sid,
            );
        }
        assert!(!state.streaming);
        assert_eq!(
            state.last_assistant_text(),
            Some("PART1+STEER:finish-up")
        );

        // Next turn after settlement runs normally.
        submit_prompt_text(
            "second",
            "second",
            Path::new("/tmp"),
            &store,
            &sid,
            &mut state,
            &mut runtime,
        )
        .await;
        if let Some(rx) = runtime.prompt_rx.take() {
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(5), rx)
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap(),
                loomd_core::driver::PromptDispatch::Sent
            );
        }
        let mut saw_second = false;
        while !saw_second {
            let evt = tokio::time::timeout(Duration::from_secs(5), runtime.events_rx.recv())
                .await
                .unwrap()
                .unwrap();
            saw_second = matches!(evt, RuntimeEvent::TurnCompleted { .. });
            handle_runtime_event(
                evt,
                DialogOrigin::Driver,
                &mut state,
                &mut runtime,
                &store,
                &sid,
            );
        }
        assert_eq!(state.last_assistant_text(), Some("NEXT:second"));
        let _ = runtime.driver.close().await;
    }

    #[tokio::test]
    async fn pi_tui_escape_cancels_pending_dispatch_before_send() {
        let bg_started = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let script = r#"
import json, socket, sys, threading, time

model = {'id': 'opus', 'provider': 'ai-router'}
bg_port = PORT

def emit(x):
    print(json.dumps(x), flush=True)

def start_bg():
    time.sleep(0.02)
    emit({'type': 'agent_start'})
    s = socket.create_connection(('127.0.0.1', bg_port))
    s.close()

for line in sys.stdin:
    m = json.loads(line)
    cmd = m['type']
    if cmd == 'get_state':
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True,
              'data': {'model': model, 'sessionId': 'tui-cancel-pending', 'thinkingLevel': 'medium'}})
        threading.Thread(target=start_bg, daemon=True).start()
    elif cmd == 'clear_queue':
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {'steering': [], 'followUp': []}})
    elif cmd == 'abort':
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {}})
        emit({'type': 'agent_end', 'messages': [{'role': 'assistant', 'stopReason': 'aborted'}]})
    elif cmd == 'prompt':
        raise AssertionError(f"cancelled prompt must never be sent: {m}")
    else:
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {}})
"#
        .replace("PORT", &bg_started.local_addr().unwrap().port().to_string());

        let mut config = Config::default();
        config.pi_compat.enabled = false;
        config.providers.get_mut("pi").unwrap().command =
            vec!["python3".into(), "-u".into(), "-c".into(), script];
        let factory: Arc<dyn DriverFactory> =
            Arc::new(loomd_drivers::DefaultDriverFactory::default());
        let mut start_opts = SessionStartOptions::new(
            "pi".to_owned(),
            PathBuf::from("/tmp"),
            ApprovalMode::Yolo,
            None,
            None,
        );
        start_opts.emit_unsolicited_events = true;
        let pi_compat = PiCompatRegistry::load(&config.pi_compat, Path::new("/tmp"));
        let StartedSession {
            driver,
            events: events_rx,
            bridge,
            bridge_events: bridge_rx,
            kind,
        } = start_selected(&config, &factory, &pi_compat, start_opts)
            .await
            .unwrap();
        let store = SessionStore::open_in_memory().unwrap();
        let rec = store
            .create_session("test", "pi", Some("ai-router/opus"), "/tmp", None)
            .unwrap();
        let mut sid = rec.id.clone();
        let mut state = AppState::with_cwd(
            PathBuf::from("/tmp"),
            "pi".to_owned(),
            Some("ai-router/opus".to_owned()),
            ApprovalMode::Yolo,
            sid.clone(),
        );
        let mut runtime = ActiveRuntime {
            driver,
            driver_kind: kind,
            events_rx,
            models_rx: None,
            thinking_levels_rx: None,
            bash_rx: None,
            assistant_buf: String::new(),
            pending_handoff: None,
            pi_compat,
            bridge,
            bridge_rx,
            provider_commands: Vec::new(),
            bash_abort_tx: None,
            prompt_rx: None,
            herdr: HerdrReporter::noop(),
            turn_blocked_by_error: false,
            catalog: CatalogDiscovery::default(),
        };

        // Wait for the legacy background run to start.
        let (_conn, _) = tokio::time::timeout(Duration::from_secs(5), bg_started.accept())
            .await
            .unwrap()
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;

        // Submit a prompt while the legacy background run is active; dispatch must pause waiting for idle.
        submit_prompt_text(
            "must-not-run",
            "must-not-run",
            Path::new("/tmp"),
            &store,
            &sid,
            &mut state,
            &mut runtime,
        )
        .await;
        assert!(
            runtime.prompt_rx.is_some(),
            "dispatch must wait asynchronously while legacy background work is running"
        );

        // Press Escape to cancel before the background run finishes.
        handle_key_event(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();

        let dispatch = tokio::time::timeout(Duration::from_secs(5), runtime.prompt_rx.take().unwrap())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(dispatch, loomd_core::driver::PromptDispatch::CancelledBeforeSend);

        // Give Pi a moment to verify the cancelled prompt was never written to stdin.
        tokio::time::sleep(Duration::from_millis(40)).await;
        let _ = runtime.driver.close().await;
    }

    #[tokio::test]
    async fn pi_tui_pending_prompt_stays_streaming_after_legacy_background_completes() {
        let bg_started = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let release_bg = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let steer_seen = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let script = r#"
import json, socket, sys, threading

model = {'id': 'opus', 'provider': 'ai-router'}
bg_port = BG_PORT
release_port = RELEASE_PORT
steer_port = STEER_PORT
prompt_count = 0

def emit(x):
    print(json.dumps(x), flush=True)

def run_bg():
    emit({'type': 'agent_start'})
    emit({'type': 'message_update', 'assistantMessageEvent': {'type': 'text_delta', 'delta': 'BG_OUTPUT'}})
    s = socket.create_connection(('127.0.0.1', bg_port))
    s.close()
    # Block until test releases the background run.
    s2 = socket.create_connection(('127.0.0.1', release_port))
    s2.recv(1)
    s2.close()
    emit({'type': 'agent_end', 'messages': [{'role': 'assistant', 'stopReason': 'stop'}]})

for line in sys.stdin:
    m = json.loads(line)
    cmd = m['type']
    if cmd == 'get_state':
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True,
              'data': {'model': model, 'sessionId': 'tui-bg-keep-streaming', 'thinkingLevel': 'medium'}})
        threading.Thread(target=run_bg, daemon=True).start()
    elif cmd == 'prompt':
        prompt_count += 1
        assert prompt_count == 1, f"unexpected second prompt while streaming: {m}"
        assert 'streamingBehavior' not in m, f"legacy prompt must wait for idle: {m}"
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {}})
        emit({'type': 'agent_start'})
        emit({'type': 'message_update', 'assistantMessageEvent': {'type': 'text_delta', 'delta': 'REQ_OPEN'}})
    elif cmd == 'steer':
        assert m.get('message') == 'steer-now', f"unexpected steer payload: {m}"
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {}})
        s = socket.create_connection(('127.0.0.1', steer_port))
        s.close()
    elif cmd == 'clear_queue':
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {'steering': [], 'followUp': []}})
    elif cmd == 'abort':
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {}})
        emit({'type': 'agent_end', 'messages': [{'role': 'assistant', 'stopReason': 'aborted'}]})
    else:
        emit({'type': 'response', 'id': m['id'], 'command': cmd, 'success': True, 'data': {}})
"#
        .replace("BG_PORT", &bg_started.local_addr().unwrap().port().to_string())
        .replace(
            "RELEASE_PORT",
            &release_bg.local_addr().unwrap().port().to_string(),
        )
        .replace(
            "STEER_PORT",
            &steer_seen.local_addr().unwrap().port().to_string(),
        );

        let mut config = Config::default();
        config.pi_compat.enabled = false;
        config.providers.get_mut("pi").unwrap().command =
            vec!["python3".into(), "-u".into(), "-c".into(), script];
        let factory: Arc<dyn DriverFactory> =
            Arc::new(loomd_drivers::DefaultDriverFactory::default());
        let mut start_opts = SessionStartOptions::new(
            "pi".to_owned(),
            PathBuf::from("/tmp"),
            ApprovalMode::Yolo,
            None,
            None,
        );
        start_opts.emit_unsolicited_events = true;
        let pi_compat = PiCompatRegistry::load(&config.pi_compat, Path::new("/tmp"));
        let StartedSession {
            driver,
            events: events_rx,
            bridge,
            bridge_events: bridge_rx,
            kind,
        } = start_selected(&config, &factory, &pi_compat, start_opts)
            .await
            .unwrap();
        let store = SessionStore::open_in_memory().unwrap();
        let rec = store
            .create_session("test", "pi", Some("ai-router/opus"), "/tmp", None)
            .unwrap();
        let mut sid = rec.id.clone();
        let mut state = AppState::with_cwd(
            PathBuf::from("/tmp"),
            "pi".to_owned(),
            Some("ai-router/opus".to_owned()),
            ApprovalMode::Yolo,
            sid.clone(),
        );
        let mut runtime = ActiveRuntime {
            driver,
            driver_kind: kind,
            events_rx,
            models_rx: None,
            thinking_levels_rx: None,
            bash_rx: None,
            assistant_buf: String::new(),
            pending_handoff: None,
            pi_compat,
            bridge,
            bridge_rx,
            provider_commands: Vec::new(),
            bash_abort_tx: None,
            prompt_rx: None,
            herdr: HerdrReporter::noop(),
            turn_blocked_by_error: false,
            catalog: CatalogDiscovery::default(),
        };

        // Wait for the legacy background run to start and hold it open.
        let (_conn, _) = tokio::time::timeout(Duration::from_secs(5), bg_started.accept())
            .await
            .unwrap()
            .unwrap();
        let (release_conn, _) = tokio::time::timeout(Duration::from_secs(5), release_bg.accept())
            .await
            .unwrap()
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;

        // Submit the user prompt while the legacy background run is active.
        submit_prompt_text(
            "user-request",
            "user-request",
            Path::new("/tmp"),
            &store,
            &sid,
            &mut state,
            &mut runtime,
        )
        .await;
        assert!(state.streaming);
        assert!(runtime.prompt_rx.is_some());

        // Let the legacy background run finish without pressing Escape.
        drop(release_conn);

        // Wait for the user prompt to be delivered once the background run finishes.
        let dispatch = tokio::time::timeout(Duration::from_secs(5), runtime.prompt_rx.take().unwrap())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(dispatch, loomd_core::driver::PromptDispatch::Sent);

        // Drain runtime events until the requested run's REQ_OPEN chunk arrives;
        // the preceding background run's completion must NOT have cleared `state.streaming`.
        let mut saw_req_open = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !saw_req_open {
            let evt = tokio::time::timeout_at(deadline, runtime.events_rx.recv())
                .await
                .unwrap()
                .unwrap();
            if let RuntimeEvent::TextDelta { text: ref d } = evt
                && d.contains("REQ_OPEN")
            {
                saw_req_open = true;
            }
            handle_runtime_event(evt, DialogOrigin::Driver, &mut state, &mut runtime, &store, &sid);
            assert!(
                state.streaming,
                "preceding background completion must not clear streaming for the requested run"
            );
        }

        // Pressing Enter must steer the open requested run rather than submitting a second prompt.
        state.editor.set_text("steer-now".to_owned());
        handle_key_event(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        let (_steer_conn, _) = tokio::time::timeout(Duration::from_secs(5), steer_seen.accept())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(state.queued_steering, vec!["steer-now".to_owned()]);
        assert!(state.streaming);

        // Pressing Escape must abort the open requested run and transition to idle.
        handle_key_event(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .unwrap();
        let abort_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while state.streaming {
            let evt = tokio::time::timeout_at(abort_deadline, runtime.events_rx.recv())
                .await
                .unwrap()
                .unwrap();
            handle_runtime_event(evt, DialogOrigin::Driver, &mut state, &mut runtime, &store, &sid);
        }
        assert!(!state.streaming);
        let _ = runtime.driver.close().await;
    }
}
