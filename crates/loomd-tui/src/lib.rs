//! Interactive Ratatui + Crossterm TUI for `loomd`.

pub mod app;
pub mod editor;
pub mod fuzzy;
pub mod markdown;
pub mod menu;
pub mod selection;
pub mod theme;

use std::io::{self, Write};
use std::path::{Path, PathBuf};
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
    SessionStartOptions, SessionStore, SlashCommandInfo, StopReason, ToolCallStatus, UiDialogKind,
    UiDialogResponse, UiWidgetPlacement,
};
use loomd_drivers::check_providers_health;
use loomd_pi_compat::{
    BridgeAction, ExpandedInput, PiCompatRegistry, PiExtensionBridge, extension_tier_counts,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use ratatui::{Frame, Terminal};
use tokio::sync::{mpsc, oneshot};

use crate::app::{
    AppState, DialogOrigin, PendingUiDialog, SlashCommand, TranscriptItem, expand_at_files,
    parse_slash_command,
};
use crate::markdown::render_markdown_themed;
use crate::menu::{
    AutocompleteState, AutocompleteTrigger, FilteredItem, INLINE_MENU_MAX_VISIBLE,
    PICKER_MAX_VISIBLE, PickerKind, PickerState, approval_items, model_items, provider_items,
    session_items,
};
use crate::selection::{
    ScreenSnapshot, apply_selection_highlight, copy_to_clipboard, render_copied_badge,
};
use crate::theme::UiTheme;

/// Launch parameters for the interactive TUI.
#[derive(Debug, Clone)]
pub struct TuiLaunchOptions {
    pub provider: String,
    pub model: Option<String>,
    pub approval: ApprovalMode,
    pub cwd: PathBuf,
    pub resume_session_id: Option<String>,
    pub continue_latest: bool,
}

struct ActiveRuntime {
    driver: Arc<dyn DriverSession>,
    events_rx: mpsc::UnboundedReceiver<RuntimeEvent>,
    models_rx: Option<oneshot::Receiver<Vec<ModelInfo>>>,
    pending_handoff: Option<String>,
    assistant_buf: String,
    herdr: HerdrReporter,
    turn_blocked_by_error: bool,
    pi_compat: PiCompatRegistry,
    bridge: Option<Arc<PiExtensionBridge>>,
    bridge_rx: Option<mpsc::UnboundedReceiver<BridgeAction>>,
    provider_commands: Vec<SlashCommandInfo>,
    driver_kind: DriverKind,
}

fn spawn_model_prefetch(driver: Arc<dyn DriverSession>) -> oneshot::Receiver<Vec<ModelInfo>> {
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let models = driver.list_models().await.unwrap_or_default();
        let _ = tx.send(models);
    });
    rx
}

/// Run the interactive Ratatui TUI until the user exits.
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
    let provider_cfg = config.provider(&initial_provider)?.clone();
    let mut start_opts = SessionStartOptions::new(
        initial_provider.clone(),
        opts.cwd.clone(),
        opts.approval,
        initial_model.clone().or_else(|| provider_cfg.model.clone()),
        resume_native_id,
    );
    let bridge_pair = pi_compat
        .prepare_session(&config.pi_compat, provider_cfg.driver, &mut start_opts)
        .await;
    let (bridge, bridge_rx) = match bridge_pair {
        Some((b, rx)) => (Some(b), Some(rx)),
        None => (None, None),
    };

    let (driver, events_rx) = factory
        .start(&initial_provider, &provider_cfg, start_opts)
        .await?;
    let provider_commands = driver.list_commands().await.unwrap_or_default();
    if let Some(ref b) = bridge {
        b.notify_event("session_start", serde_json::json!({})).await;
    }

    let mut state = AppState::new(
        initial_provider.clone(),
        driver.current_model().or(initial_model),
        opts.approval,
        session_record.id.clone(),
    );
    state.cached_providers = check_providers_health(&config);

    if config.pi_compat.themes
        && let Some(pi_theme) = pi_compat.resolve_theme(&config.tui.theme)
    {
        state.theme_name.clone_from(&pi_theme.name);
        state.theme = UiTheme::from_pi_theme(pi_theme);
    }

    // Surface a compact summary of active Pi compatibility features when non-empty.
    if config.pi_compat.enabled {
        let mut notes = Vec::new();
        if !pi_compat.skills.is_empty() {
            notes.push(format!("{} skills", pi_compat.skills.len()));
        }
        if !pi_compat.prompts.is_empty() {
            notes.push(format!("{} prompts", pi_compat.prompts.len()));
        }
        if state.theme_name != "default" {
            notes.push(format!("theme:{}", state.theme_name));
        }
        if let Some(ref b) = bridge {
            if !b.commands.is_empty() {
                notes.push(format!("{} bridged cmds", b.commands.len()));
            }
            if !b.tools.is_empty() {
                notes.push(format!("{} MCP tools", b.tools.len()));
            }
        }
        if !notes.is_empty() {
            state.push_system(
                format!("Pi compat active: {} (/extensions for details)", notes.join(" · ")),
                false,
            );
        }
    }

    // Preload prior messages when resuming a saved session.
    if let Ok(prior) = store.get_messages(&session_record.id)
        && !prior.is_empty()
    {
        state.items.clear();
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
        state.push_system(
            format!(
                "Resumed session {}",
                &session_record.id[..8.min(session_record.id.len())]
            ),
            false,
        );
    }

    let herdr = HerdrReporter::from_env();
    let start_source = if resumed_existing {
        "resume"
    } else {
        "startup"
    };
    // Claim the pane with initial idle state first so Herdr accepts resume_argv on session reports.
    herdr.report_state(HerdrAgentState::Idle, Some(&session_record.id), None);
    herdr.report_session(&session_record.id, Some(start_source));
    herdr.report_metadata(&state.provider, state.model.as_deref());

    let models_rx = Some(spawn_model_prefetch(Arc::clone(&driver)));
    let mut runtime = ActiveRuntime {
        driver,
        events_rx,
        models_rx,
        pending_handoff: None,
        assistant_buf: String::new(),
        herdr,
        turn_blocked_by_error: false,
        pi_compat,
        bridge,
        bridge_rx,
        provider_commands,
        driver_kind: provider_cfg.driver,
    };

    // Enter terminal raw mode with RAII guard so terminal always restores cleanly.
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
                if state.streaming {
                    state.spinner_tick = state.spinner_tick.wrapping_add(1);
                }
                state.expire_copied_badge(Instant::now());
            }
            models_res = async {
                match runtime.models_rx.as_mut() {
                    Some(rx) => rx.await.ok(),
                    None => std::future::pending().await,
                }
            } => {
                runtime.models_rx = None;
                if let Some(models) = models_res {
                    state.cached_models = models;
                    state.models_loaded = true;
                    state.refresh_autocomplete(cwd, store);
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
                    if completed
                        && let Some(ref b) = runtime.bridge
                    {
                        b.notify_event("agent_end", serde_json::json!({})).await;
                    }
                } else {
                    let was_streaming = state.streaming;
                    state.streaming = false;
                    "Provider exited (use /provider <name> to reconnect)"
                        .clone_into(&mut state.status_hint);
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
                    Some(Ok(Event::Paste(text))) => {
                        handle_paste_event(&text, cwd, store, state);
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
            if state.scroll_from_bottom == 0 {
                state.clear_idle_selection();
            }
            runtime.assistant_buf.push_str(&text);
            state.append_text_delta(&text);
        }
        RuntimeEvent::ThinkingDelta { text } => {
            if state.scroll_from_bottom == 0 {
                state.clear_idle_selection();
            }
            state.append_thinking_delta(&text);
        }
        RuntimeEvent::ToolCall {
            id,
            title,
            status,
            input,
            output,
            ..
        } => {
            let preview = output.or_else(|| input.map(|v| v.to_string())).map(|s| {
                if s.len() > 120 {
                    let b = s.floor_char_boundary(120);
                    format!("{}...", &s[..b])
                } else {
                    s
                }
            });
            state.upsert_tool(&id, &title, status, preview);
        }
        RuntimeEvent::ApprovalRequested(req) => {
            let herdr_msg = format_approval_message(&req);
            state.approval_selected = 0;
            state.pending_approval = Some(req);
            "Approval required".clone_into(&mut state.status_hint);
            runtime.herdr.report_state(
                HerdrAgentState::Blocked,
                Some(session_id),
                Some(&herdr_msg),
            );
        }
        RuntimeEvent::Usage(usage_stats) => {
            state.last_usage = Some(usage_stats);
        }
        RuntimeEvent::RateLimit(rl) => {
            state.push_system(
                format!(
                    "Rate limit [{}]: {} {}",
                    rl.limit_type.as_deref().unwrap_or("quota"),
                    rl.status,
                    rl.message.as_deref().unwrap_or("")
                ),
                true,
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
            let is_err = level.eq_ignore_ascii_case("error");
            state.push_system(message, is_err);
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
            let sanitized: String = title
                .chars()
                .filter(|c| !c.is_control())
                .collect();
            let mut stdout = io::stdout();
            let _ = write!(stdout, "\x1b]0;{sanitized}\x07");
            let _ = stdout.flush();
        }
        RuntimeEvent::SetEditorText { text } => {
            state.input = text;
            state.cursor = state.input.len();
            state.composer_scroll = 0;
            state.preferred_col = None;
            state.history_idx = None;
        }
        RuntimeEvent::UiDialogRequested(req) => {
            let initial_text = req.prefill.clone().unwrap_or_default();
            state.pending_dialog = Some(PendingUiDialog {
                request: req,
                origin,
                selected: 0,
                text_input: initial_text,
            });
            "Extension dialog open".clone_into(&mut state.status_hint);
        }
        RuntimeEvent::Error { message, fatal } => {
            state.push_system(format!("Error: {message}"), true);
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
            if usage.is_some() {
                state.last_usage = usage;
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
            state.status_hint = format!("Ready ({stop_reason:?})");
            let keep_blocked = stop_reason == StopReason::Error && runtime.turn_blocked_by_error;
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

fn sanitize_paste(text: &str, multiline: bool) -> String {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let trimmed = normalized.trim_end_matches('\n');
    let mut out = String::with_capacity(trimmed.len());
    for ch in trimmed.chars() {
        if ch == '\n' && multiline {
            out.push(ch);
        } else if ch == '\n' || ch == '\t' {
            out.push(' ');
        } else if !ch.is_control() {
            out.push(ch);
        }
    }
    out
}

fn handle_paste_event(text: &str, cwd: &Path, store: &SessionStore, state: &mut AppState) {
    if state.pending_approval.is_some() {
        return;
    }
    if let Some(dlg) = state.pending_dialog.as_mut() {
        if matches!(dlg.request.kind, UiDialogKind::Input | UiDialogKind::Editor) {
            let cleaned = sanitize_paste(text, matches!(dlg.request.kind, UiDialogKind::Editor));
            dlg.text_input.push_str(&cleaned);
        }
        return;
    }
    let cleaned = sanitize_paste(text, state.picker.is_none());
    if cleaned.is_empty() {
        return;
    }
    if let Some(picker) = state.picker.as_mut() {
        picker.insert_str(&cleaned);
        return;
    }
    state.insert_str(&cleaned);
    state.refresh_autocomplete(cwd, store);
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

    // Extension UI dialog modal takes priority over composer input.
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
                _ => {}
            },
            UiDialogKind::Input | UiDialogKind::Editor => match key.code {
                KeyCode::Enter => {
                    response = Some(UiDialogResponse::Value {
                        value: dlg.text_input.clone(),
                    });
                }
                KeyCode::Esc => response = Some(UiDialogResponse::Cancelled),
                KeyCode::Backspace => {
                    dlg.text_input.pop();
                }
                KeyCode::Char(c)
                    if !key.modifiers.contains(KeyModifiers::CONTROL)
                        && !key.modifiers.contains(KeyModifiers::ALT) =>
                {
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
            "Ready".clone_into(&mut state.status_hint);
        } else {
            state.pending_dialog = Some(dlg);
        }
        return Ok(false);
    }

    // Modal approval prompt takes priority over composer input.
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
                state.status_hint.clear();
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
                state.status_hint.clear();
                runtime
                    .herdr
                    .report_state(HerdrAgentState::Working, Some(session_id), None);
            }
            KeyCode::Char('a' | 'A') => {
                let _ = runtime
                    .driver
                    .respond_approval(
                        &req.request_id,
                        ApprovalDecision::AllowSession { option_id: None },
                    )
                    .await;
                state.pending_approval = None;
                state.status_hint.clear();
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
                state.status_hint.clear();
                runtime
                    .herdr
                    .report_state(HerdrAgentState::Working, Some(session_id), None);
            }
            _ => {}
        }
        return Ok(false);
    }

    // Lazily populate provider health cache (e.g. in tests or before first autocomplete).
    if state.cached_providers.is_empty() {
        state.cached_providers = check_providers_health(config);
    }

    // Interactive Pi-style fzf selector (/model, /provider, /handoff, /approval, /resume).
    if state.picker.is_some() {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => {
                state.picker = None;
                "Ready".clone_into(&mut state.status_hint);
                return Ok(false);
            }
            KeyCode::Char('c') if ctrl => {
                state.picker = None;
                "Ready".clone_into(&mut state.status_hint);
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
            KeyCode::Enter => {
                let picked = state.picker.as_ref().and_then(|p| {
                    p.selected_item()
                        .map(|sel| (p.kind, sel.item.value.clone()))
                });
                if let Some((kind, value)) = picked {
                    state.picker = None;
                    "Ready".clone_into(&mut state.status_hint);
                    let cmd = match kind {
                        PickerKind::Model => SlashCommand::Model(Some(value)),
                        PickerKind::Provider => SlashCommand::SwitchProvider(Some(value)),
                        PickerKind::Handoff => SlashCommand::Handoff(Some(value)),
                        PickerKind::Approval => SlashCommand::Approval(Some(value)),
                        PickerKind::Resume => SlashCommand::Resume(Some(value)),
                    };
                    let raw_picked = match &cmd {
                        SlashCommand::Model(Some(v)) => format!("/model {v}"),
                        SlashCommand::SwitchProvider(Some(v)) => format!("/provider {v}"),
                        SlashCommand::Handoff(Some(v)) => format!("/handoff {v}"),
                        SlashCommand::Approval(Some(v)) => format!("/approval {v}"),
                        SlashCommand::Resume(Some(v)) => format!("/resume {v}"),
                        _ => String::new(),
                    };
                    return handle_slash_command(
                        cmd, &raw_picked, config, factory, store, cwd, session_id, state, runtime,
                    )
                    .await;
                }
            }
            KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                if let Some(p) = state.picker.as_mut() {
                    p.insert_char(c);
                }
            }
            _ => {}
        }
        return Ok(false);
    }

    // Ctrl+C interrupts active turn, or quits when idle.
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    if ctrl && key.code == KeyCode::Char('c') {
        if state.streaming {
            let _ = runtime.driver.interrupt().await;
            "Interrupting...".clone_into(&mut state.status_hint);
            return Ok(false);
        }
        return Ok(true);
    }
    if ctrl && key.code == KeyCode::Char('d') {
        return Ok(true);
    }

    // Inline fzf autocomplete menu navigation when visible below the prompt.
    if state.autocomplete.is_visible() {
        match key.code {
            KeyCode::Esc => {
                state.autocomplete.dismiss(&state.input);
                return Ok(false);
            }
            KeyCode::Up => {
                state.autocomplete.move_up();
                return Ok(false);
            }
            KeyCode::Down => {
                state.autocomplete.move_down();
                return Ok(false);
            }
            KeyCode::Char('p') if ctrl => {
                state.autocomplete.move_up();
                return Ok(false);
            }
            KeyCode::Char('n') if ctrl => {
                state.autocomplete.move_down();
                return Ok(false);
            }
            KeyCode::Tab => {
                state.accept_autocomplete_completion(cwd, store);
                return Ok(false);
            }
            KeyCode::Enter if !shift && !alt && !ctrl => {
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
                            let _ = state.take_input();
                            if state.history.last() != Some(&full_cmd) {
                                state.history.push(full_cmd.clone());
                            }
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
                            let _ = state.take_input();
                            if state.history.last() != Some(&full_cmd) {
                                state.history.push(full_cmd.clone());
                            }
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

    match key.code {
        KeyCode::PageUp => {
            state.scroll_from_bottom = state.scroll_from_bottom.saturating_add(8);
        }
        KeyCode::PageDown => {
            state.scroll_from_bottom = state.scroll_from_bottom.saturating_sub(8);
        }
        KeyCode::Up => {
            state.handle_up_arrow();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Down => {
            state.handle_down_arrow();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Left if ctrl || alt => {
            state.move_word_left();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Right if ctrl || alt => {
            state.move_word_right();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Left => {
            state.move_left();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Right => {
            state.move_right();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Home => {
            state.move_line_start();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::End => {
            state.move_line_end();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Char('a') if ctrl => {
            state.move_line_start();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Char('e') if ctrl => {
            state.move_line_end();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Char('b') if alt => {
            state.move_word_left();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Char('f') if alt => {
            state.move_word_right();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Char('k') if ctrl => {
            state.kill_to_line_end();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Backspace if alt => {
            state.delete_word_back();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Backspace => {
            state.backspace();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Delete => {
            state.delete_forward();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Char('u') if ctrl => {
            state.clear_input();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Char('w') if ctrl => {
            state.delete_word_back();
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Char('j') if ctrl => {
            state.insert_char('\n');
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Enter if shift || alt => {
            state.insert_char('\n');
            state.refresh_autocomplete(cwd, store);
        }
        KeyCode::Enter => {
            let raw = state.take_input();
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Ok(false);
            }
            state.scroll_from_bottom = 0;

            if let Some(cmd) = parse_slash_command(trimmed) {
                return handle_slash_command(
                    cmd, trimmed, config, factory, store, cwd, session_id, state, runtime,
                )
                .await;
            }

            submit_prompt_text(trimmed, trimmed, cwd, store, session_id, state, runtime).await;
        }
        KeyCode::Char(c) if !ctrl && !alt => {
            state.insert_char(c);
            state.refresh_autocomplete(cwd, store);
        }
        _ => {}
    }

    Ok(false)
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
        state.push_system("Turn in progress — press Ctrl+C to interrupt first.", false);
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
    if let Some(ctx) = bridge_ctx {
        sections.push(format!("<pi_extension_context>\n{ctx}\n</pi_extension_context>"));
    }
    sections.push(prompt_body);
    let effective = sections.join("\n\n");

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
    state.status_hint.clear();
    runtime.assistant_buf.clear();
    runtime.turn_blocked_by_error = false;
    runtime
        .herdr
        .report_state(HerdrAgentState::Working, Some(session_id), None);

    if let Some(ref b) = runtime.bridge {
        b.notify_event("agent_start", serde_json::json!({})).await;
    }

    if let Err(err) = runtime.driver.send_prompt(&effective).await {
        state.streaming = false;
        let err_msg = format!("Failed to send prompt: {err}");
        runtime.herdr.report_state(
            HerdrAgentState::Blocked,
            Some(session_id),
            Some(&format_error_message(&err_msg)),
        );
        state.push_system(err_msg, true);
    }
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
        SlashCommand::Help => {
            state.push_system(
                "Commands (type / for fuzzy menu, @ for fuzzy file attach):\n  /model [id]           Select or switch model (opens selector UI)\n  /provider [name]      Switch to a fresh session on provider (opens selector)\n  /handoff [name]       Transfer current transcript to provider (opens selector)\n  /approval [mode]      Set policy: ask | auto-edit | yolo | plan (opens selector)\n  /resume [id]          Resume a saved session (opens selector)\n  /theme [name]         List Pi themes or switch TUI theme (or 'default')\n  /extensions           List discovered Pi packages, skills, prompts, and extensions\n  /skill:<name> [args]  Invoke a Pi Agent Skill on any provider\n  /<prompt> [args]      Expand a Pi prompt template or bridged extension command\n  /providers            List configured CLI providers & status\n  /sessions             List saved SQLite sessions\n  /clear                Start a fresh session\n  /quit                 Exit loomd",
                false,
            );
        }
        SlashCommand::Providers => {
            let health = check_providers_health(config);
            state.cached_providers.clone_from(&health);
            let lines: Vec<String> = health
                .into_iter()
                .map(|h| {
                    let marker = if h.name == state.provider { "*" } else { " " };
                    let status = if h.installed { "installed" } else { "missing" };
                    format!("{marker} {:10} {:18} [{status}]", h.name, h.driver)
                })
                .collect();
            state.push_system(format!("Providers:\n{}", lines.join("\n")), false);
        }
        SlashCommand::SwitchProvider(None) => {
            let health = check_providers_health(config);
            state.cached_providers.clone_from(&health);
            let items = provider_items(&health, &state.provider);
            state.picker = Some(PickerState::new(
                PickerKind::Provider,
                "Select provider",
                Some("Switch to a fresh session on a configured provider".to_owned()),
                items,
            ));
            "Select provider".clone_into(&mut state.status_hint);
        }
        SlashCommand::SwitchProvider(Some(target)) => {
            if let Err(err) = switch_provider(
                config, factory, store, cwd, session_id, state, runtime, &target, false, "switch",
            )
            .await
            {
                state.push_system(format!("Switch failed: {err}"), true);
            }
        }
        SlashCommand::Handoff(None) => {
            let health = check_providers_health(config);
            state.cached_providers.clone_from(&health);
            let items = provider_items(&health, &state.provider);
            state.picker = Some(PickerState::new(
                PickerKind::Handoff,
                "Handoff conversation to provider",
                Some("Transfer current transcript context to the selected provider".to_owned()),
                items,
            ));
            "Select handoff target".clone_into(&mut state.status_hint);
        }
        SlashCommand::Handoff(Some(target)) => {
            if let Err(err) = switch_provider(
                config, factory, store, cwd, session_id, state, runtime, &target, true, "handoff",
            )
            .await
            {
                state.push_system(format!("Handoff failed: {err}"), true);
            }
        }
        SlashCommand::Model(None) => {
            let models = if state.models_loaded && !state.cached_models.is_empty() {
                state.cached_models.clone()
            } else {
                let fetched = runtime.driver.list_models().await.unwrap_or_default();
                state.cached_models.clone_from(&fetched);
                state.models_loaded = true;
                fetched
            };
            if models.is_empty() {
                state.push_system(
                    format!(
                        "Active model: {} (provider does not advertise catalog; use /model <id>)",
                        state.model.as_deref().unwrap_or("default")
                    ),
                    false,
                );
            } else {
                let items = model_items(&models, state.model.as_deref());
                state.picker = Some(PickerState::new(
                    PickerKind::Model,
                    format!("Select model ({})", state.provider),
                    Some("Only showing models from configured providers".to_owned()),
                    items,
                ));
                "Select model".clone_into(&mut state.status_hint);
            }
        }
        SlashCommand::Model(Some(model_id)) => match runtime.driver.set_model(&model_id).await {
            Ok(()) => {
                let effective_model = runtime
                    .driver
                    .current_model()
                    .unwrap_or_else(|| model_id.clone());
                state.model = Some(effective_model.clone());
                let _ = store.update_session_runtime(
                    session_id,
                    &state.provider,
                    Some(&effective_model),
                    None,
                );
                runtime
                    .herdr
                    .report_metadata(&state.provider, state.model.as_deref());
                state.push_system(format!("Switched model to {effective_model}"), false);
            }
            Err(err) => state.push_system(format!("Model switch failed: {err}"), true),
        },
        SlashCommand::Approval(None) => {
            let items = approval_items(state.approval);
            state.picker = Some(PickerState::new(
                PickerKind::Approval,
                "Select approval policy",
                Some(format!("Current approval mode: {}", state.approval)),
                items,
            ));
            "Select approval policy".clone_into(&mut state.status_hint);
        }
        SlashCommand::Approval(Some(raw)) => match raw.parse::<ApprovalMode>() {
            Ok(mode) => {
                state.approval = mode;
                state.push_system(
                    format!("Approval policy set to {mode} (applies to next provider spawn / live prompts)"),
                    false,
                );
            }
            Err(err) => state.push_system(err.to_string(), true),
        },
        SlashCommand::Sessions => {
            let list = store.list_sessions(10).unwrap_or_default();
            if list.is_empty() {
                state.push_system("No saved sessions.", false);
            } else {
                let lines: Vec<String> = list
                    .into_iter()
                    .map(|s| {
                        format!(
                            "  {}  {:10}  {}",
                            &s.id[..8.min(s.id.len())],
                            s.provider,
                            s.title
                        )
                    })
                    .collect();
                state.push_system(format!("Recent sessions:\n{}", lines.join("\n")), false);
            }
        }
        SlashCommand::Resume(None) => {
            let list = store.list_sessions(50).unwrap_or_default();
            if list.is_empty() {
                state.push_system("No saved sessions.", false);
            } else {
                let items = session_items(&list, session_id);
                state.cached_sessions = list;
                state.picker = Some(PickerState::new(
                    PickerKind::Resume,
                    "Resume saved session",
                    Some(format!("{} saved session(s)", items.len())),
                    items,
                ));
                "Resume session".clone_into(&mut state.status_hint);
            }
        }
        SlashCommand::Resume(Some(id_prefix)) => match store.get_session(&id_prefix)? {
            Some(rec) => {
                let provider_cfg = config.provider(&rec.provider)?.clone();
                if let Some(ref b) = runtime.bridge {
                    b.shutdown().await;
                }
                let _ = runtime.driver.close().await;
                let mut start_opts = SessionStartOptions::new(
                    rec.provider.clone(),
                    cwd.to_path_buf(),
                    state.approval,
                    rec.model.clone(),
                    rec.native_session_id.clone(),
                );
                let bridge_pair = runtime
                    .pi_compat
                    .prepare_session(&config.pi_compat, provider_cfg.driver, &mut start_opts)
                    .await;
                let (new_bridge, new_bridge_rx) = match bridge_pair {
                    Some((b, rx)) => (Some(b), Some(rx)),
                    None => (None, None),
                };
                let (new_driver, new_rx) = factory
                    .start(&rec.provider, &provider_cfg, start_opts)
                    .await?;
                let new_commands = new_driver.list_commands().await.unwrap_or_default();
                if let Some(ref b) = new_bridge {
                    b.notify_event("session_start", serde_json::json!({})).await;
                }
                session_id.clone_from(&rec.id);
                state.session_id.clone_from(&rec.id);
                state.provider.clone_from(&rec.provider);
                state.model = new_driver.current_model().or(rec.model);
                state.items.clear();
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
                runtime.driver = new_driver;
                runtime.events_rx = new_rx;
                runtime.bridge = new_bridge;
                runtime.bridge_rx = new_bridge_rx;
                runtime.provider_commands = new_commands;
                runtime.driver_kind = provider_cfg.driver;
                runtime.pending_handoff = None;
                runtime.turn_blocked_by_error = false;
                state.streaming = false;
                state.pending_approval = None;
                runtime.herdr.report_session(session_id, Some("resume"));
                runtime
                    .herdr
                    .report_metadata(&state.provider, state.model.as_deref());
                runtime
                    .herdr
                    .report_state(HerdrAgentState::Idle, Some(session_id), None);
                state.push_system(
                    format!("Resumed session {}", &rec.id[..8.min(rec.id.len())]),
                    false,
                );
            }
            None => state.push_system(format!("Session not found: {id_prefix}"), true),
        },
        SlashCommand::Theme(None) => {
            let names: Vec<String> = runtime
                .pi_compat
                .themes
                .iter()
                .map(|t| {
                    let marker = if t.name == state.theme_name { "*" } else { " " };
                    format!("{marker} {} ({})", t.name, t.source)
                })
                .collect();
            let list = if names.is_empty() {
                "  (no Pi themes discovered)".to_owned()
            } else {
                names.join("\n")
            };
            state.push_system(
                format!(
                    "Active theme: {}\nAvailable Pi themes (use /theme <name> or /theme default):\n{}",
                    state.theme_name, list
                ),
                false,
            );
        }
        SlashCommand::Theme(Some(requested)) => {
            if requested.eq_ignore_ascii_case("default") {
                "default".clone_into(&mut state.theme_name);
                state.theme = UiTheme::default();
                state.push_system("Switched TUI theme to default.", false);
            } else if let Some(pi_theme) = runtime.pi_compat.resolve_theme(&requested) {
                state.theme_name.clone_from(&pi_theme.name);
                state.theme = UiTheme::from_pi_theme(pi_theme);
                state.push_system(format!("Switched TUI theme to '{}'.", pi_theme.name), false);
            } else {
                state.push_system(
                    format!("Theme '{requested}' not found. Run /theme to list available Pi themes."),
                    true,
                );
            }
        }
        SlashCommand::Extensions => {
            let mut lines = Vec::new();
            let counts = extension_tier_counts(&runtime.pi_compat.extensions);
            lines.push(format!(
                "Pi compatibility ({}): {} packages, {} skills, {} prompts, {} themes, {} extensions",
                if config.pi_compat.enabled { "enabled" } else { "disabled" },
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
                    .take(12)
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
                for w in &b.warnings {
                    lines.push(format!("  [warn] {w}"));
                }
            } else if runtime.driver_kind == DriverKind::PiRpc
                && !runtime.provider_commands.is_empty()
            {
                let cmds: Vec<String> = runtime
                    .provider_commands
                    .iter()
                    .take(12)
                    .map(|c| format!("/{}", c.name))
                    .collect();
                lines.push(format!("  Native Pi commands: {}", cmds.join(", ")));
            }
            for ext in &runtime.pi_compat.extensions {
                lines.push(format!(
                    "  [{}] {} ({}) — {}",
                    ext.compatibility.as_str(),
                    ext.name,
                    ext.source,
                    ext.reason
                ));
            }
            state.push_system(lines.join("\n"), false);
        }
        SlashCommand::Clear => {
            let current = state.provider.clone();
            if let Err(err) = switch_provider(
                config, factory, store, cwd, session_id, state, runtime, &current, false, "new",
            )
            .await
            {
                state.push_system(format!("Reset failed: {err}"), true);
            } else {
                state.items.clear();
                state.push_system("Started a fresh session.", false);
            }
        }
        SlashCommand::Custom { name, args } => {
            let is_native_pi_cmd = runtime.driver_kind == DriverKind::PiRpc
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
                    ExpandedInput::Skill {
                        name: sname,
                        expanded,
                    } => {
                        state.push_system(format!("Expanded Pi skill '/skill:{sname}'"), false);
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
                    ExpandedInput::PromptTemplate {
                        name: pname,
                        expanded,
                    } => {
                        state.push_system(format!("Expanded Pi prompt '/{pname}'"), false);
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
                    state.push_system(format!("Command '/{name}' failed: {err}"), true);
                }
            } else if runtime.driver_kind == DriverKind::PiRpc {
                submit_prompt_text(raw_input, raw_input, cwd, store, session_id, state, runtime)
                    .await;
            } else {
                state.push_system(
                    format!("Unknown command '/{name}'. Try /help or /extensions."),
                    true,
                );
            }
        }
    }
    Ok(false)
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
    let provider_cfg = config.provider(target)?.clone();
    let handoff_ctx = if with_handoff {
        Some(store.build_handoff_context(session_id, 16_000)?)
    } else {
        None
    };

    if let Some(ref b) = runtime.bridge {
        b.shutdown().await;
    }
    let _ = runtime.driver.close().await;
    let mut start_opts = SessionStartOptions::new(
        target.to_owned(),
        cwd.to_path_buf(),
        state.approval,
        provider_cfg.model.clone(),
        None,
    );
    let bridge_pair = runtime
        .pi_compat
        .prepare_session(&config.pi_compat, provider_cfg.driver, &mut start_opts)
        .await;
    let (new_bridge, new_bridge_rx) = match bridge_pair {
        Some((b, rx)) => (Some(b), Some(rx)),
        None => (None, None),
    };
    let (new_driver, new_rx) = factory.start(target, &provider_cfg, start_opts).await?;
    let new_commands = new_driver.list_commands().await.unwrap_or_default();
    if let Some(ref b) = new_bridge {
        b.notify_event("session_start", serde_json::json!({})).await;
    }

    let new_model = new_driver.current_model();
    let new_native = new_driver.native_session_id();

    if with_handoff {
        let _ = store.update_session_runtime(
            session_id,
            target,
            new_model.as_deref(),
            new_native.as_deref(),
        );
    } else {
        let rec = store.create_session(
            "TUI session",
            target,
            new_model.as_deref(),
            &cwd.to_string_lossy(),
            new_native.as_deref(),
        )?;
        session_id.clone_from(&rec.id);
        state.session_id = rec.id;
    }

    target.clone_into(&mut state.provider);
    state.model = new_model;
    state.streaming = false;
    state.pending_approval = None;
    state.cached_models.clear();
    state.models_loaded = false;
    state.pending_dialog = None;
    state.status_badges.clear();
    state.above_widgets.clear();
    state.below_widgets.clear();
    runtime.models_rx = Some(spawn_model_prefetch(Arc::clone(&new_driver)));
    runtime.driver = new_driver;
    runtime.events_rx = new_rx;
    runtime.bridge = new_bridge;
    runtime.bridge_rx = new_bridge_rx;
    runtime.provider_commands = new_commands;
    runtime.driver_kind = provider_cfg.driver;
    runtime.pending_handoff = handoff_ctx;
    runtime.assistant_buf.clear();
    runtime.turn_blocked_by_error = false;
    runtime.herdr.report_session(session_id, Some(start_source));
    runtime
        .herdr
        .report_metadata(&state.provider, state.model.as_deref());
    runtime
        .herdr
        .report_state(HerdrAgentState::Idle, Some(session_id), None);

    if with_handoff {
        state.push_system(
            format!(
                "Handed off transcript to '{target}'. Your next prompt will include full context."
            ),
            false,
        );
    } else {
        state.push_system(format!("Switched to provider '{target}'."), false);
    }
    Ok(())
}

fn draw_ui(frame: &mut Frame<'_>, state: &mut AppState) {
    let area = frame.area();
    let badge_text_color = state.theme.text;

    let above_count: usize = state.above_widgets.values().map(Vec::len).sum();
    let below_count: usize = state.below_widgets.values().map(Vec::len).sum();
    let above_h = (above_count as u16).min(6);
    let below_h = if state.picker.is_some() || state.autocomplete.is_visible() {
        0
    } else {
        (below_count as u16).min(6)
    };

    let composer_layout = editor::layout_text(
        &state.input,
        state.cursor,
        editor::content_width(area.width),
    );

    // Compute dynamic vertical regions:
    // - Interactive picker replaces composer + autocomplete below the transcript (Pi style).
    // - Inline fzf autocomplete sits directly BELOW the prompt composer, above the footer (Pi style).
    // - Prompt composer expands dynamically as text wraps/grows up to Pi's max height, then scrolls.
    // - Pi extension above/below-editor widgets render cleanly around the composer.
    let (
        header_area,
        transcript_area,
        above_area,
        composer_area,
        composer_viewport,
        menu_area,
        below_area,
        picker_area,
        footer_area,
    ) = if let Some(ref picker) = state.picker {
        let max_picker = area.height.saturating_sub(6);
        let desired_items = picker.filtered.len().clamp(1, PICKER_MAX_VISIBLE) as u16;
        let has_detail = picker
            .selected_item()
            .and_then(|f| f.item.detail.as_ref())
            .is_some();
        // top rule + title + query + spacer + items + counter + spacer + optional detail + hint + bottom rule
        let chrome = 9 + u16::from(has_detail);
        let picker_h = (desired_items + chrome).min(max_picker).max(5);
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Min(4),
                Constraint::Length(picker_h),
                Constraint::Length(1),
            ])
            .split(area);
        (
            chunks[0],
            chunks[1],
            None,
            None,
            None,
            None,
            None,
            Some(chunks[2]),
            chunks[3],
        )
    } else if state.autocomplete.is_visible() {
        // Reserve header (1), footer (1), min transcript (4), and above widgets.
        let budget = area.height.saturating_sub(6 + above_h);
        if budget >= 5 {
            let max_rows =
                INLINE_MENU_MAX_VISIBLE.min(usize::from(budget.saturating_sub(4)));
            let visible_rows = state.autocomplete.items.len().min(max_rows);
            let menu_h = visible_rows as u16 + 1; // rows + "(i/N)" counter line
            let composer_budget = budget.saturating_sub(menu_h).max(3);
            let max_vis = editor::max_visible_lines(area.height, composer_budget);
            let vp = editor::compute_viewport(&composer_layout, state.composer_scroll, max_vis);
            let composer_h = (vp.visible_lines as u16 + 2).min(composer_budget);
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(1),
                    Constraint::Min(4),
                    Constraint::Length(above_h),
                    Constraint::Length(composer_h),
                    Constraint::Length(menu_h),
                    Constraint::Length(1),
                ])
                .split(area);
            (
                chunks[0],
                chunks[1],
                (above_h > 0).then_some(chunks[2]),
                Some(chunks[3]),
                Some(vp),
                Some(chunks[4]),
                None,
                None,
                chunks[5],
            )
        } else {
            let composer_budget = budget.max(3);
            let max_vis = editor::max_visible_lines(area.height, composer_budget);
            let vp = editor::compute_viewport(&composer_layout, state.composer_scroll, max_vis);
            let composer_h = (vp.visible_lines as u16 + 2).min(composer_budget);
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(1),
                    Constraint::Min(4),
                    Constraint::Length(above_h),
                    Constraint::Length(composer_h),
                    Constraint::Length(1),
                ])
                .split(area);
            (
                chunks[0],
                chunks[1],
                (above_h > 0).then_some(chunks[2]),
                Some(chunks[3]),
                Some(vp),
                None,
                None,
                None,
                chunks[4],
            )
        }
    } else {
        let composer_budget = area.height.saturating_sub(6 + above_h + below_h).max(3);
        let max_vis = editor::max_visible_lines(area.height, composer_budget);
        let vp = editor::compute_viewport(&composer_layout, state.composer_scroll, max_vis);
        let composer_h = (vp.visible_lines as u16 + 2).min(composer_budget);
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Min(4),
                Constraint::Length(above_h),
                Constraint::Length(composer_h),
                Constraint::Length(below_h),
                Constraint::Length(1),
            ])
            .split(area);
        (
            chunks[0],
            chunks[1],
            (above_h > 0).then_some(chunks[2]),
            Some(chunks[3]),
            Some(vp),
            None,
            (below_h > 0).then_some(chunks[4]),
            None,
            chunks[5],
        )
    };

    if let (Some(c_area), Some(vp)) = (composer_area, composer_viewport) {
        state.composer_width = c_area.width;
        state.composer_scroll = vp.scroll_offset;
    }

    let t = &state.theme;
    let above_lines: Vec<Line<'static>> = state
        .above_widgets
        .values()
        .flatten()
        .map(|l| Line::from(Span::styled(format!("  {l}"), Style::default().fg(t.muted))))
        .collect();
    let below_lines: Vec<Line<'static>> = state
        .below_widgets
        .values()
        .flatten()
        .map(|l| Line::from(Span::styled(format!("  {l}"), Style::default().fg(t.muted))))
        .collect();

    // 1. Header Bar
    let short_sid = &state.session_id[..8.min(state.session_id.len())];
    let header = Line::from(vec![
        Span::styled(
            " loomd ",
            Style::default()
                .fg(t.badge_fg)
                .bg(t.badge_bg)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(
            state.provider.clone(),
            Style::default()
                .fg(t.success)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(" ({})", state.model.as_deref().unwrap_or("default")),
            Style::default().fg(t.muted),
        ),
        Span::raw("  │  "),
        Span::styled(
            format!("policy:{}", state.approval),
            Style::default().fg(t.warning),
        ),
        Span::raw("  │  "),
        Span::styled(
            format!("sid:{short_sid}"),
            Style::default().fg(t.dim),
        ),
        Span::styled(
            if state.streaming { "" } else { "   ● ready " },
            Style::default().fg(t.success),
        ),
    ]);
    frame.render_widget(Paragraph::new(header), header_area);

    // 2. Transcript Area
    let mut lines: Vec<Line<'static>> = Vec::new();
    for item in &state.items {
        match item {
            TranscriptItem::User { text } => {
                let mut user_lines = text.split('\n');
                let first = user_lines.next().unwrap_or("");
                lines.push(Line::from(vec![
                    Span::styled(
                        "You › ",
                        Style::default()
                            .fg(t.accent)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(first.to_owned(), Style::default().fg(t.text)),
                ]));
                for cont in user_lines {
                    lines.push(Line::from(vec![
                        Span::raw("      "),
                        Span::styled(cont.to_owned(), Style::default().fg(t.text)),
                    ]));
                }
                lines.push(Line::from(""));
            }
            TranscriptItem::Assistant {
                provider,
                model,
                thinking,
                text,
            } => {
                let label = match model {
                    Some(m) => format!("{provider} ({m})"),
                    None => provider.clone(),
                };
                lines.push(Line::from(Span::styled(
                    format!("{label} ›"),
                    Style::default()
                        .fg(t.success)
                        .add_modifier(Modifier::BOLD),
                )));
                if !thinking.trim().is_empty() {
                    let compact = thinking.trim().replace('\n', " ");
                    let preview = if compact.len() > 140 {
                        let b = compact.floor_char_boundary(140);
                        format!("{}…", &compact[..b])
                    } else {
                        compact
                    };
                    lines.push(Line::from(Span::styled(
                        format!("  💭 {preview}"),
                        Style::default()
                            .fg(t.thinking)
                            .add_modifier(Modifier::ITALIC),
                    )));
                }
                if !text.is_empty() {
                    lines.extend(render_markdown_themed(text, t));
                }
                lines.push(Line::from(""));
            }
            TranscriptItem::Tool {
                title,
                status,
                preview,
                ..
            } => {
                let (tag, color) = match status {
                    ToolCallStatus::Pending | ToolCallStatus::InProgress => ("RUN", t.warning),
                    ToolCallStatus::Completed => ("OK ", t.success),
                    ToolCallStatus::Failed => ("ERR", t.error),
                };
                let mut spans = vec![
                    Span::styled(
                        format!("  [{tag}] "),
                        Style::default().fg(color).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(title.clone(), Style::default().fg(t.tool_title)),
                ];
                if let Some(p) = preview {
                    spans.push(Span::styled(
                        format!("  {p}"),
                        Style::default().fg(t.dim),
                    ));
                }
                lines.push(Line::from(spans));
            }
            TranscriptItem::System { text, is_error } => {
                let color = if *is_error { t.error } else { t.dim };
                for l in text.lines() {
                    lines.push(Line::from(Span::styled(
                        format!("  {l}"),
                        Style::default().fg(color),
                    )));
                }
                lines.push(Line::from(""));
            }
        }
    }

    let inner_width = usize::from(transcript_area.width.saturating_sub(2)).max(1);
    let inner_height = usize::from(transcript_area.height.saturating_sub(2));
    let total_lines: usize = lines
        .iter()
        .map(|l| l.width().max(1).div_ceil(inner_width))
        .sum();
    let max_scroll = total_lines.saturating_sub(inner_height);
    let scroll_y = max_scroll.saturating_sub(usize::from(state.scroll_from_bottom));

    let transcript = Paragraph::new(lines)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(t.border_muted))
                .title(if state.scroll_from_bottom > 0 {
                    format!(" Conversation [scrolled +{}] ", state.scroll_from_bottom)
                } else {
                    " Conversation ".to_owned()
                }),
        )
        .wrap(Wrap { trim: false })
        .scroll((scroll_y as u16, 0));
    frame.render_widget(transcript, transcript_area);

    // 2b. Optional Above-Editor Extension Widgets
    if let Some(a_area) = above_area {
        frame.render_widget(Paragraph::new(above_lines), a_area);
    }

    // 3. Input Composer + Inline Autocomplete OR Interactive Picker
    if let Some(p_area) = picker_area
        && let Some(ref picker) = state.picker
    {
        render_picker(
            frame,
            p_area,
            picker,
            state.pending_approval.is_none() && state.pending_dialog.is_none(),
        );
    } else if let (Some(c_area), Some(vp)) = (composer_area, composer_viewport) {
        let working_badge = state.streaming.then(|| {
            const FRAMES: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
            format!(" {} Working ", FRAMES[state.spinner_tick % FRAMES.len()])
        });
        editor::render_composer(
            frame,
            c_area,
            &state.input,
            &composer_layout,
            vp,
            t,
            working_badge.as_deref(),
            state.pending_approval.is_none() && state.pending_dialog.is_none(),
        );

        if let Some(m_area) = menu_area {
            render_inline_autocomplete(frame, m_area, &state.autocomplete);
        }
    }

    // 3b. Optional Below-Editor Extension Widgets
    if let Some(b_area) = below_area {
        frame.render_widget(Paragraph::new(below_lines), b_area);
    }

    // 4. Footer Bar (with key hints + Pi extension status badges)
    let usage_str = match &state.last_usage {
        Some(u) => format!(
            "in:{} out:{}{}",
            u.input_tokens.unwrap_or(0),
            u.output_tokens.unwrap_or(0),
            u.cost_usd.map(|c| format!(" ${c:.4}")).unwrap_or_default()
        ),
        None => String::new(),
    };
    let key_hints = if state.picker.is_some() {
        "↑/↓ select · type to filter · Enter confirm · Esc cancel"
    } else if state.autocomplete.is_visible() {
        match state.autocomplete.trigger {
            Some(AutocompleteTrigger::AtFile { .. }) => {
                "↑/↓ select · Tab/Enter attach · Esc dismiss"
            }
            _ => "↑/↓ select · Tab complete · Enter run · Esc dismiss",
        }
    } else {
        "Enter send · Shift+Enter newline · / commands · @ file · PgUp/PgDn scroll · Ctrl+C stop/quit"
    };
    let mut footer_spans = Vec::new();
    if !state.status_hint.is_empty() {
        footer_spans.push(Span::styled(
            format!(" {} ", state.status_hint),
            Style::default().fg(t.muted),
        ));
        footer_spans.push(Span::raw("  │  "));
    }
    footer_spans.push(Span::styled(key_hints, Style::default().fg(t.dim)));
    for badge in state.status_badges.values() {
        footer_spans.push(Span::raw("  │  "));
        footer_spans.push(Span::styled(badge.clone(), Style::default().fg(t.accent)));
    }
    if !usage_str.is_empty() {
        footer_spans.push(Span::styled(
            format!("  │  {usage_str}"),
            Style::default().fg(t.accent),
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(footer_spans)), footer_area);

    // 5. Approval Modal Overlay
    let mut modal_outer: Option<Rect> = None;
    if let Some(ref req) = state.pending_approval {
        let popup = centered_rect(72, 46, area);
        modal_outer = Some(popup);
        frame.render_widget(Clear, popup);

        let mut modal_lines = vec![
            Line::from(Span::styled(
                req.title.clone(),
                Style::default()
                    .fg(t.warning)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from(""),
        ];
        if let Some(ref detail) = req.detail {
            let clipped = if detail.len() > 260 {
                let b = detail.floor_char_boundary(260);
                format!("{}...", &detail[..b])
            } else {
                detail.clone()
            };
            modal_lines.push(Line::from(Span::styled(
                clipped,
                Style::default().fg(t.muted),
            )));
            modal_lines.push(Line::from(""));
        }
        for (idx, opt) in req.options.iter().enumerate() {
            let selected = idx == state.approval_selected;
            let prefix = if selected { "▸ " } else { "  " };
            let style = if selected {
                Style::default()
                    .fg(Color::Black)
                    .bg(t.selected_bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(t.text)
            };
            modal_lines.push(Line::from(Span::styled(
                format!("{prefix}{}", opt.label),
                style,
            )));
        }
        modal_lines.push(Line::from(""));
        modal_lines.push(Line::from(Span::styled(
            "Keys: [↑/↓] select · [Enter] confirm · [y] allow · [a] session · [n/Esc] deny",
            Style::default().fg(t.dim),
        )));

        let modal = Paragraph::new(modal_lines)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(t.warning))
                    .title(" Tool Approval Required "),
            )
            .wrap(Wrap { trim: false });
        frame.render_widget(modal, popup);
    } else if let Some(ref dlg) = state.pending_dialog {
        // 6. Pi Extension UI Dialog Modal Overlay (select / confirm / input / editor)
        let popup = centered_rect(72, 46, area);
        modal_outer = Some(popup);
        frame.render_widget(Clear, popup);

        let mut modal_lines = vec![
            Line::from(Span::styled(
                dlg.request.title.clone(),
                Style::default()
                    .fg(t.accent)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from(""),
        ];
        if let Some(ref message) = dlg.request.message {
            modal_lines.push(Line::from(Span::styled(
                message.clone(),
                Style::default().fg(t.muted),
            )));
            modal_lines.push(Line::from(""));
        }

        match dlg.request.kind {
            UiDialogKind::Confirm => {
                for (idx, label) in ["Confirm", "Cancel"].iter().enumerate() {
                    let selected = idx == dlg.selected;
                    let prefix = if selected { "▸ " } else { "  " };
                    let style = if selected {
                        Style::default()
                            .fg(Color::Black)
                            .bg(t.selected_bg)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(t.text)
                    };
                    modal_lines.push(Line::from(Span::styled(
                        format!("{prefix}{label}"),
                        style,
                    )));
                }
                modal_lines.push(Line::from(""));
                modal_lines.push(Line::from(Span::styled(
                    "Keys: [y] confirm · [n/Esc] cancel · [Enter] submit",
                    Style::default().fg(t.dim),
                )));
            }
            UiDialogKind::Select => {
                for (idx, opt) in dlg.request.options.iter().enumerate() {
                    let selected = idx == dlg.selected;
                    let prefix = if selected { "▸ " } else { "  " };
                    let style = if selected {
                        Style::default()
                            .fg(Color::Black)
                            .bg(t.selected_bg)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(t.text)
                    };
                    modal_lines.push(Line::from(Span::styled(
                        format!("{prefix}{opt}"),
                        style,
                    )));
                }
                modal_lines.push(Line::from(""));
                modal_lines.push(Line::from(Span::styled(
                    "Keys: [↑/↓] select · [Enter] choose · [Esc] cancel",
                    Style::default().fg(t.dim),
                )));
            }
            UiDialogKind::Input | UiDialogKind::Editor => {
                let shown = if dlg.text_input.is_empty() {
                    dlg.request
                        .placeholder
                        .as_deref()
                        .unwrap_or("(type a value...)")
                        .to_owned()
                } else {
                    format!("{}▏", dlg.text_input)
                };
                modal_lines.push(Line::from(Span::styled(
                    format!("> {shown}"),
                    Style::default().fg(t.text),
                )));
                modal_lines.push(Line::from(""));
                modal_lines.push(Line::from(Span::styled(
                    "Keys: type text · [Enter] submit · [Esc] cancel",
                    Style::default().fg(t.dim),
                )));
            }
        }

        let modal = Paragraph::new(modal_lines)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(t.accent))
                    .title(" Extension Prompt "),
            )
            .wrap(Wrap { trim: false });
        frame.render_widget(modal, popup);
    }

    // 7. Snapshot clean rendered screen for click-and-drag text extraction, then apply overlays.
    let bordered = Block::default().borders(Borders::ALL);
    state.screen = ScreenSnapshot {
        area,
        transcript_outer: transcript_area,
        transcript_inner: bordered.inner(transcript_area),
        composer_outer: composer_area,
        composer_inner: composer_area.map(|r| bordered.inner(r)),
        modal_outer,
        modal_inner: modal_outer.map(|r| bordered.inner(r)),
        buffer: frame.buffer_mut().clone(),
    };

    if let Some(sel) = state.selection {
        apply_selection_highlight(frame.buffer_mut(), &sel);
    }
    if state.is_copied_badge_visible(Instant::now()) {
        render_copied_badge(frame.buffer_mut(), area, badge_text_color);
    }
}

/// Render the Pi-style flat inline fzf autocomplete list directly below the prompt input.
fn render_inline_autocomplete(frame: &mut Frame<'_>, area: Rect, menu: &AutocompleteState) {
    if area.height == 0 || area.width == 0 || menu.items.is_empty() {
        return;
    }

    let max_rows = usize::from(area.height.saturating_sub(1)).max(1);
    let visible_rows = menu.items.len().min(max_rows);
    let scroll = clamp_scroll(
        menu.selected,
        menu.scroll_offset,
        visible_rows,
        menu.items.len(),
    );
    let slice = &menu.items[scroll..(scroll + visible_rows).min(menu.items.len())];

    let total_w = usize::from(area.width);
    let has_any_desc = slice.iter().any(|f| f.item.description.is_some());
    let max_left = slice
        .iter()
        .map(|f| {
            let badge_w = f.item.badge.as_ref().map_or(0, |b| b.chars().count() + 1);
            f.item.label.chars().count() + badge_w
        })
        .max()
        .unwrap_or(10);
    let col_width = if has_any_desc {
        (max_left + 3).clamp(16, (total_w / 2).clamp(16, 36))
    } else {
        total_w.saturating_sub(3)
    };

    let mut lines: Vec<Line<'static>> = Vec::with_capacity(visible_rows + 1);
    for (offset, filtered) in slice.iter().enumerate() {
        let abs_idx = scroll + offset;
        let is_selected = abs_idx == menu.selected;
        lines.push(build_inline_item_line(
            filtered,
            is_selected,
            col_width,
            total_w,
        ));
    }

    if area.height > visible_rows as u16 {
        lines.push(Line::from(Span::styled(
            format!("  ({}/{})", menu.selected + 1, menu.items.len()),
            Style::default().fg(Color::DarkGray),
        )));
    }

    frame.render_widget(Paragraph::new(lines), area);
}

fn build_inline_item_line(
    filtered: &FilteredItem,
    is_selected: bool,
    col_width: usize,
    total_w: usize,
) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let prefix = if is_selected {
        Span::styled(
            "→ ",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )
    } else if filtered.item.is_active {
        Span::styled("✓ ", Style::default().fg(Color::Green))
    } else {
        Span::raw("  ")
    };
    spans.push(prefix);

    let (base_style, match_style) = if is_selected {
        (
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
            Style::default()
                .fg(Color::LightYellow)
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
        )
    } else {
        (
            Style::default().fg(Color::White),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )
    };

    let max_label_len = if filtered.item.description.is_some() {
        col_width.saturating_sub(2).max(4)
    } else {
        total_w.saturating_sub(3).max(4)
    };
    let (label_spans, label_len) = highlighted_label_spans(
        &filtered.item.label,
        &filtered.label_indices,
        max_label_len,
        base_style,
        match_style,
    );
    spans.extend(label_spans);

    let mut used = 2 + label_len;
    if let Some(ref badge) = filtered.item.badge
        && used + 1 + badge.chars().count() < total_w
    {
        spans.push(Span::styled(
            format!(" {badge}"),
            Style::default().fg(Color::DarkGray),
        ));
        used += 1 + badge.chars().count();
    }

    if let Some(ref desc) = filtered.item.description {
        let target_col = 2 + col_width;
        let pad = target_col.saturating_sub(used).max(2);
        if used + pad < total_w {
            spans.push(Span::raw(" ".repeat(pad)));
            used += pad;
            let rem = total_w.saturating_sub(used);
            if rem > 0 {
                let desc_text = truncate_chars(desc, rem);
                let desc_style = if is_selected {
                    Style::default().fg(Color::Gray)
                } else {
                    Style::default().fg(Color::DarkGray)
                };
                spans.push(Span::styled(desc_text, desc_style));
            }
        }
    }

    Line::from(spans)
}

/// Render the Pi-style interactive fzf selector panel (`/model`, `/provider`, etc.).
fn render_picker(frame: &mut Frame<'_>, area: Rect, picker: &PickerState, show_cursor: bool) {
    if area.height < 4 || area.width < 8 {
        return;
    }

    let total_w = usize::from(area.width);
    let rule = "─".repeat(total_w);
    let selected_detail = picker
        .selected_item()
        .and_then(|f| f.item.detail.as_deref());

    // Reserve lines for chrome: top rule, title, query, spacer, counter, hint, bottom rule (+ optional detail + spacer).
    let show_detail = selected_detail.is_some() && area.height >= 9;
    let show_bottom_spacer = area.height >= 10;
    let chrome: u16 = 7 + u16::from(show_detail) + u16::from(show_bottom_spacer);
    let max_item_rows = usize::from(area.height.saturating_sub(chrome)).max(1);

    let mut lines: Vec<Line<'static>> = Vec::with_capacity(usize::from(area.height));

    // Top rule
    lines.push(Line::from(Span::styled(
        rule.clone(),
        Style::default().fg(Color::Cyan),
    )));

    // Header / subtitle line
    let header_text = match &picker.subtitle {
        Some(sub) => format!(" {} · {sub}", picker.title),
        None => format!(" {}", picker.title),
    };
    lines.push(Line::from(Span::styled(
        truncate_chars(&header_text, total_w),
        Style::default().fg(Color::Yellow),
    )));

    // Search query line (`> query`)
    let query_line_y = area.y + 2;
    lines.push(Line::from(vec![
        Span::styled(
            " > ",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(picker.query.clone(), Style::default().fg(Color::White)),
    ]));

    // Spacer
    lines.push(Line::from(""));

    // Filtered items
    if picker.filtered.is_empty() {
        lines.push(Line::from(Span::styled(
            "    No matches",
            Style::default().fg(Color::DarkGray),
        )));
    } else {
        let visible_rows = picker.filtered.len().min(max_item_rows);
        let scroll = clamp_scroll(
            picker.selected,
            picker.scroll_offset,
            visible_rows,
            picker.filtered.len(),
        );
        let slice = &picker.filtered[scroll..(scroll + visible_rows).min(picker.filtered.len())];

        for (offset, filtered) in slice.iter().enumerate() {
            let abs_idx = scroll + offset;
            let is_selected = abs_idx == picker.selected;
            let mut spans: Vec<Span<'static>> = Vec::new();

            // 4-column Pi-style gutter: "→ " or "  ", followed by "✓ " or "  "
            if is_selected {
                spans.push(Span::styled(
                    "→ ",
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ));
            } else {
                spans.push(Span::raw("  "));
            }
            if filtered.item.is_active {
                spans.push(Span::styled("✓ ", Style::default().fg(Color::Green)));
            } else {
                spans.push(Span::raw("  "));
            }

            let (base_style, match_style) = if is_selected {
                (
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                    Style::default()
                        .fg(Color::LightYellow)
                        .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
                )
            } else {
                (
                    Style::default().fg(Color::White),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                )
            };

            let max_label = total_w.saturating_sub(6).max(4);
            let (label_spans, label_len) = highlighted_label_spans(
                &filtered.item.label,
                &filtered.label_indices,
                max_label,
                base_style,
                match_style,
            );
            spans.extend(label_spans);

            let mut used = 4 + label_len;
            if let Some(ref badge) = filtered.item.badge {
                let badge_len = 1 + badge.chars().count();
                if used + badge_len <= total_w {
                    spans.push(Span::styled(
                        format!(" {badge}"),
                        Style::default().fg(Color::DarkGray),
                    ));
                    used += badge_len;
                }
            }
            if filtered.item.is_active && used + 9 <= total_w {
                spans.push(Span::styled(
                    " · active",
                    Style::default().fg(Color::DarkGray),
                ));
                used += 9;
            }
            if picker.kind != PickerKind::Model
                && let Some(ref desc) = filtered.item.description
                && used + 4 < total_w
            {
                let rem = total_w.saturating_sub(used + 2);
                spans.push(Span::styled(
                    format!("  {}", truncate_chars(desc, rem)),
                    Style::default().fg(Color::DarkGray),
                ));
            }

            lines.push(Line::from(spans));
        }
    }

    // Counter line: "  (5/77)"
    let counter = if picker.filtered.is_empty() {
        format!("  (0/{})", picker.total_count())
    } else if picker.filtered.len() == picker.total_count() {
        format!("  ({}/{})", picker.selected + 1, picker.filtered.len())
    } else {
        format!(
            "  ({}/{} of {})",
            picker.selected + 1,
            picker.filtered.len(),
            picker.total_count()
        )
    };
    lines.push(Line::from(Span::styled(
        counter,
        Style::default().fg(Color::DarkGray),
    )));

    if show_bottom_spacer {
        lines.push(Line::from(""));
    }

    if show_detail && let Some(detail) = selected_detail {
        lines.push(Line::from(Span::styled(
            truncate_chars(&format!(" {detail}"), total_w),
            Style::default().fg(Color::Gray),
        )));
    }

    lines.push(Line::from(Span::styled(
        truncate_chars(" Enter to select · ↑/↓ navigate · Esc to cancel", total_w),
        Style::default().fg(Color::DarkGray),
    )));

    lines.push(Line::from(Span::styled(
        rule,
        Style::default().fg(Color::DarkGray),
    )));

    frame.render_widget(Paragraph::new(lines), area);

    if show_cursor && area.width >= 4 {
        let cursor_x = area.x + 3 + picker.query[..picker.cursor].chars().count() as u16;
        let max_x = area.x + area.width.saturating_sub(1);
        frame.set_cursor_position((cursor_x.min(max_x), query_line_y));
    }
}

fn clamp_scroll(selected: usize, current_offset: usize, visible: usize, total: usize) -> usize {
    let vis = visible.max(1);
    let mut offset = current_offset;
    if selected < offset {
        offset = selected;
    } else if selected >= offset + vis {
        offset = selected + 1 - vis;
    }
    offset.min(total.saturating_sub(vis))
}

fn highlighted_label_spans(
    text: &str,
    indices: &[usize],
    max_chars: usize,
    base_style: Style,
    match_style: Style,
) -> (Vec<Span<'static>>, usize) {
    let chars: Vec<char> = text.chars().collect();
    let truncated = chars.len() > max_chars;
    let take_len = if truncated {
        max_chars.saturating_sub(1)
    } else {
        chars.len()
    };

    let mut spans = Vec::new();
    let mut buf = String::new();
    let mut buf_matched = false;
    let mut match_ptr = 0;

    for (ci, &ch) in chars.iter().take(take_len).enumerate() {
        while match_ptr < indices.len() && indices[match_ptr] < ci {
            match_ptr += 1;
        }
        let is_matched = match_ptr < indices.len() && indices[match_ptr] == ci;
        if !buf.is_empty() && is_matched != buf_matched {
            let style = if buf_matched { match_style } else { base_style };
            spans.push(Span::styled(std::mem::take(&mut buf), style));
        }
        buf_matched = is_matched;
        buf.push(ch);
    }

    if !buf.is_empty() {
        let style = if buf_matched { match_style } else { base_style };
        spans.push(Span::styled(buf, style));
    }
    if truncated && max_chars > 0 {
        spans.push(Span::styled("…", base_style));
        return (spans, take_len + 1);
    }
    (spans, take_len)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_owned();
    }
    if max_chars == 1 {
        return "…".to_owned();
    }
    let mut out: String = text.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vertical[1])[1]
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
        // Expected RPCs:
        // 1. prompt submit -> working
        // 2. approval requested -> blocked
        // 3. approval answered ('y') -> working
        // 4. turn completed -> idle
        // 5. /provider codex -> report_session (switch)
        // 6. /provider codex -> report_metadata
        // 7. /provider codex -> idle
        // 8. /handoff claude -> report_session (handoff)
        // 9. /handoff claude -> report_metadata
        // 10. /handoff claude -> idle
        // 11. release_and_shutdown -> release_agent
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
            driver: Arc::new(StubSession {
                provider: "pi".to_owned(),
                model: Some("stub-model".to_owned()),
            }),
            events_rx: rx,
            models_rx: None,
            pending_handoff: None,
            assistant_buf: String::new(),
            herdr: HerdrReporter::from_config(HerdrConfig::new(&sock_path, "w1:p9")),
            turn_blocked_by_error: false,
            pi_compat: PiCompatRegistry::default(),
            bridge: None,
            bridge_rx: None,
            provider_commands: Vec::new(),
            driver_kind: DriverKind::PiRpc,
        };

        // 1. Submit prompt via Enter
        state.input = "hello world".to_owned();
        state.cursor = state.input.len();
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

        assert_eq!(msgs[0]["method"], "pane.report_agent");
        assert_eq!(msgs[0]["params"]["state"], "working");
        assert_eq!(msgs[0]["params"]["agent_session_id"], original_sid);

        assert_eq!(msgs[1]["method"], "pane.report_agent");
        assert_eq!(msgs[1]["params"]["state"], "blocked");
        assert!(
            msgs[1]["params"]["message"]
                .as_str()
                .unwrap_or("")
                .contains("Run shell command")
        );

        assert_eq!(msgs[2]["method"], "pane.report_agent");
        assert_eq!(msgs[2]["params"]["state"], "working");

        assert_eq!(msgs[3]["method"], "pane.report_agent");
        assert_eq!(msgs[3]["params"]["state"], "idle");

        assert_eq!(msgs[4]["method"], "pane.report_agent_session");
        assert_eq!(msgs[4]["params"]["agent_session_id"], switched_sid);
        assert_eq!(msgs[4]["params"]["session_start_source"], "switch");

        assert_eq!(msgs[5]["method"], "pane.report_metadata");
        assert_eq!(msgs[5]["params"]["display_agent"], "loomd (codex)");

        assert_eq!(msgs[6]["method"], "pane.report_agent");
        assert_eq!(msgs[6]["params"]["state"], "idle");

        assert_eq!(msgs[7]["method"], "pane.report_agent_session");
        assert_eq!(msgs[7]["params"]["agent_session_id"], switched_sid);
        assert_eq!(msgs[7]["params"]["session_start_source"], "handoff");

        assert_eq!(msgs[8]["method"], "pane.report_metadata");
        assert_eq!(msgs[8]["params"]["display_agent"], "loomd (claude)");

        assert_eq!(msgs[9]["method"], "pane.report_agent");
        assert_eq!(msgs[9]["params"]["state"], "idle");

        assert_eq!(msgs[10]["method"], "pane.release_agent");

        let _ = std::fs::remove_file(&sock_path);
    }

    #[tokio::test]
    async fn fatal_and_rate_limit_errors_report_blocked_and_survive_error_turn_completion() {
        let sock_path = short_test_socket_path("ua-err");
        // Expected RPCs:
        // 1. blocking rate limit -> blocked
        // 2. fatal error -> blocked (TurnCompleted(Error) immediately after must NOT overwrite with idle)
        // 3. normal TurnCompleted(EndTurn) -> idle
        // 4. release_agent
        let server = spawn_mock_herdr_server(&sock_path, 4);

        let store = SessionStore::open_in_memory().expect("in-memory store");
        let rec = store
            .create_session("Test", "claude", None, "/tmp", None)
            .expect("create session");
        let (_tx, rx) = mpsc::unbounded_channel();
        let mut state = AppState::new("claude".to_owned(), None, ApprovalMode::Ask, rec.id.clone());
        let mut runtime = ActiveRuntime {
            driver: Arc::new(StubSession {
                provider: "claude".to_owned(),
                model: None,
            }),
            events_rx: rx,
            models_rx: None,
            pending_handoff: None,
            assistant_buf: String::new(),
            herdr: HerdrReporter::from_config(HerdrConfig::new(&sock_path, "w1:p2")),
            turn_blocked_by_error: false,
            pi_compat: PiCompatRegistry::default(),
            bridge: None,
            bridge_rx: None,
            provider_commands: Vec::new(),
            driver_kind: DriverKind::ClaudeStreamJson,
        };

        // Non-blocking warning must NOT emit blocked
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

        // 1. Blocking rate limit -> blocked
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

        // 2. Fatal error -> blocked, followed by TurnCompleted(Error) which stays blocked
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

        // 3. Subsequent normal completion -> idle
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

        // 4. Release
        runtime.herdr.release_and_shutdown().await;

        let msgs = server.await.expect("server join");
        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[0]["params"]["state"], "blocked");
        assert!(
            msgs[0]["params"]["message"]
                .as_str()
                .unwrap_or("")
                .contains("Rate limit")
        );
        assert_eq!(msgs[1]["params"]["state"], "blocked");
        assert_eq!(
            msgs[1]["params"]["message"],
            "ACP process exited during turn"
        );
        assert_eq!(msgs[2]["params"]["state"], "idle");
        assert_eq!(msgs[3]["method"], "pane.release_agent");

        let _ = std::fs::remove_file(&sock_path);
    }
}

#[cfg(test)]
mod pi_menu_ux_tests {
    use super::*;
    use async_trait::async_trait;
    use loomd_core::{DriverCapabilities, ProviderConfig};
    use ratatui::backend::TestBackend;
    use tokio::sync::Mutex;

    struct ModelStubSession {
        provider: String,
        model: Mutex<Option<String>>,
        models: Vec<ModelInfo>,
        sent_prompts: Arc<Mutex<Vec<String>>>,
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

        fn capabilities(&self) -> DriverCapabilities {
            DriverCapabilities::default()
        }

        async fn send_prompt(&self, prompt: &str) -> Result<()> {
            self.sent_prompts.lock().await.push(prompt.to_owned());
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
                    models: Vec::new(),
                    sent_prompts: Arc::new(Mutex::new(Vec::new())),
                }),
                rx,
            ))
        }
    }

    fn make_test_harness(
        models: Vec<ModelInfo>,
    ) -> (
        Config,
        Arc<dyn DriverFactory>,
        SessionStore,
        String,
        AppState,
        ActiveRuntime,
    ) {
        let config = Config::default();
        let factory: Arc<dyn DriverFactory> = Arc::new(StubFactory);
        let store = SessionStore::open_in_memory().expect("in-memory store");
        let rec = store
            .create_session("Test", "pi", Some("ai-router/gpt-6.1-sol"), "/tmp", None)
            .expect("create session");
        let session_id = rec.id.clone();
        let (_tx, rx) = mpsc::unbounded_channel();
        let mut state = AppState::new(
            "pi".to_owned(),
            Some("ai-router/gpt-6.1-sol".to_owned()),
            ApprovalMode::Ask,
            session_id.clone(),
        );
        state.cached_providers = check_providers_health(&config);
        state.cached_models.clone_from(&models);
        state.models_loaded = true;
        let runtime = ActiveRuntime {
            driver: Arc::new(ModelStubSession {
                provider: "pi".to_owned(),
                model: Mutex::new(Some("ai-router/gpt-6.1-sol".to_owned())),
                models,
                sent_prompts: Arc::new(Mutex::new(Vec::new())),
            }),
            events_rx: rx,
            models_rx: None,
            pending_handoff: None,
            assistant_buf: String::new(),
            herdr: HerdrReporter::noop(),
            turn_blocked_by_error: false,
            pi_compat: PiCompatRegistry::default(),
            bridge: None,
            bridge_rx: None,
            provider_commands: Vec::new(),
            driver_kind: DriverKind::PiRpc,
        };
        (config, factory, store, session_id, state, runtime)
    }

    fn render_to_lines(state: &mut AppState, width: u16, height: u16) -> Vec<String> {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("test terminal");
        terminal
            .draw(|frame| draw_ui(frame, state))
            .expect("draw ui");
        let buf = terminal.backend().buffer();
        (0..height)
            .map(|y| (0..width).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect()
    }

    fn render_with_cursor(
        state: &mut AppState,
        width: u16,
        height: u16,
    ) -> (Vec<String>, (u16, u16)) {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("test terminal");
        terminal
            .draw(|frame| draw_ui(frame, state))
            .expect("draw ui");
        let cursor_pos = terminal.get_cursor_position().expect("cursor pos");
        let buf = terminal.backend().buffer();
        let lines = (0..height)
            .map(|y| (0..width).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect();
        (lines, (cursor_pos.x, cursor_pos.y))
    }

    #[allow(clippy::too_many_arguments)]
    async fn type_str(
        text: &str,
        config: &Config,
        factory: &Arc<dyn DriverFactory>,
        store: &SessionStore,
        cwd: &Path,
        session_id: &mut String,
        state: &mut AppState,
        runtime: &mut ActiveRuntime,
    ) {
        for ch in text.chars() {
            handle_key_event(
                KeyEvent::from(KeyCode::Char(ch)),
                config,
                factory,
                store,
                cwd,
                session_id,
                state,
                runtime,
            )
            .await
            .expect("key char");
        }
    }

    #[tokio::test]
    async fn active_turn_shows_working_only_in_prompt_border() {
        let (_, _, store, id, mut state, mut runtime) = make_test_harness(vec![]);
        submit_prompt_text(
            "hello",
            "hello",
            Path::new("."),
            &store,
            &id,
            &mut state,
            &mut runtime,
        )
        .await;
        let lines = render_to_lines(&mut state, 120, 20);
        let screen = lines.join("\n");
        assert!(lines.iter().any(|line| line.starts_with("─ ⠋ Working ─")));
        assert_eq!(screen.matches("Working").count(), 1);
        assert!(!screen.to_lowercase().contains("streaming"));
        assert!(lines.last().unwrap().starts_with("Enter send"));
    }

    #[tokio::test]
    async fn slash_menu_renders_below_prompt_and_fuzzy_filters() {
        let (config, factory, store, mut sid, mut state, mut runtime) =
            make_test_harness(Vec::new());

        type_str(
            "/",
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await;
        assert!(state.autocomplete.is_visible());

        let lines = render_to_lines(&mut state, 100, 24);
        let prompt_content_row = lines
            .iter()
            .position(|l| l.trim() == "/")
            .expect("prompt content row visible");
        let prompt_row = prompt_content_row.saturating_sub(1);
        assert!(
            lines[prompt_row].starts_with("───"),
            "Pi-style horizontal top border above prompt"
        );
        assert!(
            lines[prompt_content_row + 1].starts_with("───"),
            "Pi-style horizontal bottom border below prompt"
        );
        let menu_row = lines
            .iter()
            .position(|l| l.contains("→ model"))
            .expect("inline slash menu visible");
        let counter_row = lines
            .iter()
            .position(|l| l.contains("(1/"))
            .expect("pi-style item counter visible");
        let footer_row = lines.len() - 1;

        assert!(
            menu_row > prompt_row + 2,
            "inline menu must render BELOW the prompt box (prompt={prompt_row}, menu={menu_row})"
        );
        assert!(
            counter_row > menu_row && counter_row < footer_row,
            "counter must sit below items and above footer"
        );

        // Typing "pro" narrows to provider / providers and Tab opens inline provider list.
        type_str(
            "pro",
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await;
        assert_eq!(
            state
                .autocomplete
                .selected_item()
                .map(|f| f.item.value.as_str()),
            Some("provider")
        );

        handle_key_event(
            KeyEvent::from(KeyCode::Tab),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .expect("tab complete");
        assert_eq!(state.input, "/provider ");
        assert!(state.autocomplete.is_visible());
        assert!(matches!(
            state.autocomplete.trigger,
            Some(AutocompleteTrigger::SlashArg { .. })
        ));
    }

    #[tokio::test]
    async fn model_picker_opens_filters_and_switches_model() {
        let models = vec![
            ModelInfo {
                id: "ai-router/gpt-6.1-sol".to_owned(),
                name: "GPT 6.1 Sol".to_owned(),
                provider: Some("ai-router".to_owned()),
            },
            ModelInfo {
                id: "ai-router/claude-fable-5-1".to_owned(),
                name: "Claude Fable 5.1".to_owned(),
                provider: Some("ai-router".to_owned()),
            },
            ModelInfo {
                id: "ai-router/claude-opus-5-5".to_owned(),
                name: "Claude Opus 5.5".to_owned(),
                provider: Some("ai-router".to_owned()),
            },
        ];
        let (config, factory, store, mut sid, mut state, mut runtime) = make_test_harness(models);

        // Type `/mod` and hit Enter -> executes `/model` and opens Pi-style model selector!
        type_str(
            "/mod",
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await;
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
        .expect("open model picker");

        assert!(state.picker.is_some());
        let lines = render_to_lines(&mut state, 96, 26);
        let joined = lines.join("\n");
        assert!(joined.contains("Select model (pi)"));
        assert!(joined.contains("✓ gpt-6.1-sol [ai-router]"));
        assert!(joined.contains("Model Name: GPT 6.1 Sol"));

        // Fuzzy filter for "fable" and press Enter to switch model.
        type_str(
            "fable",
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await;
        let filtered_lines = render_to_lines(&mut state, 96, 26).join("\n");
        assert!(filtered_lines.contains("claude-fable-5-1 [ai-router]"));
        assert!(filtered_lines.contains("Model Name: Claude Fable 5.1"));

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
        .expect("select model");

        assert!(state.picker.is_none());
        assert_eq!(state.model.as_deref(), Some("ai-router/claude-fable-5-1"));
        assert_eq!(
            runtime.driver.current_model().as_deref(),
            Some("ai-router/claude-fable-5-1")
        );
    }

    #[tokio::test]
    async fn at_file_inline_menu_attaches_without_submitting_prompt() {
        let dir = std::env::temp_dir().join(format!("loomd-at-menu-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("src")).expect("mkdir");
        std::fs::write(dir.join("src/fuzzy.rs"), "// fuzzy").expect("write");
        std::fs::write(dir.join("README.md"), "# readme").expect("write");

        let (config, factory, store, mut sid, mut state, mut runtime) =
            make_test_harness(Vec::new());

        type_str(
            "check @fuz",
            &config,
            &factory,
            &store,
            &dir,
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await;
        assert!(state.autocomplete.is_visible());
        assert_eq!(
            state
                .autocomplete
                .selected_item()
                .map(|f| f.item.value.as_str()),
            Some("src/fuzzy.rs")
        );

        // Enter attaches `@src/fuzzy.rs ` and keeps the prompt editable (does not start streaming).
        handle_key_event(
            KeyEvent::from(KeyCode::Enter),
            &config,
            &factory,
            &store,
            &dir,
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .expect("attach file");

        assert!(!state.streaming);
        assert_eq!(state.input, "check @src/fuzzy.rs ");
        assert!(!state.autocomplete.is_visible());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn esc_dismisses_inline_menu_and_cancels_picker() {
        let (config, factory, store, mut sid, mut state, mut runtime) =
            make_test_harness(Vec::new());

        type_str(
            "/",
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await;
        assert!(state.autocomplete.is_visible());

        handle_key_event(
            KeyEvent::from(KeyCode::Esc),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .expect("esc dismiss");
        assert!(!state.autocomplete.is_visible());
        assert_eq!(state.input, "/");

        // Open approval picker and cancel with Esc.
        handle_slash_command(
            SlashCommand::Approval(None),
            "/approval",
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .expect("open approval picker");
        assert!(state.picker.is_some());

        handle_key_event(
            KeyEvent::from(KeyCode::Esc),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .expect("esc cancel picker");
        assert!(state.picker.is_none());
    }

    #[tokio::test]
    async fn composer_auto_expands_caps_at_max_and_shows_more_indicators() {
        let (config, factory, store, mut sid, mut state, mut runtime) =
            make_test_harness(Vec::new());

        // 1. Short input renders a 1-line composer (3 rows including top/bottom rules).
        type_str(
            "hello",
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await;
        let (short_lines, short_cursor) = render_with_cursor(&mut state, 60, 24);
        let short_top = short_lines
            .iter()
            .position(|l| l.starts_with("───"))
            .expect("top border");
        let short_bottom = short_lines
            .iter()
            .rposition(|l| l.starts_with("───"))
            .expect("bottom border");
        assert_eq!(short_bottom - short_top, 2, "1 content row + 2 border rows");
        assert_eq!(short_cursor, (6, short_top as u16 + 1)); // 1 pad + 5 chars ("hello")

        // 2. Long wrapped prompt expands smoothly without horizontal clipping.
        state.clear_input();
        let long_path = "/home/will/dl/screenshots/screenshot-2026-11-29_22-17-07-349592.png that is a tailnet service on this machine";
        handle_paste_event(long_path, Path::new("/tmp"), &store, &mut state);
        let wrapped_lines = render_to_lines(&mut state, 50, 24);
        let wrap_top = wrapped_lines
            .iter()
            .position(|l| l.starts_with("───"))
            .expect("wrap top");
        let wrap_bottom = wrapped_lines
            .iter()
            .rposition(|l| l.starts_with("───"))
            .expect("wrap bottom");
        assert!(
            wrap_bottom - wrap_top >= 4,
            "long path should expand to at least 3 content lines"
        );
        let joined_wrap: String = wrapped_lines[wrap_top + 1..wrap_bottom]
            .iter()
            .map(|l| l.trim())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(joined_wrap.contains("tailnet service on this machine"));

        // 3. Overflowing prompt caps at Pi's max visible lines (floor(24 * 0.30) = 7) and shows `↑ 5 more`.
        state.clear_input();
        let twelve_lines = (1..=12)
            .map(|i| format!("prompt line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        handle_paste_event(&twelve_lines, Path::new("/tmp"), &store, &mut state);
        let (overflow_lines, overflow_cursor) = render_with_cursor(&mut state, 60, 24);
        let top_idx = overflow_lines
            .iter()
            .position(|l| l.contains("↑ 5 more"))
            .expect("top border should show ↑ 5 more");
        let bottom_idx = overflow_lines
            .iter()
            .rposition(|l| l.starts_with("───"))
            .expect("bottom border");
        assert_eq!(bottom_idx - top_idx, 8, "7 visible lines + 2 border rows");
        assert!(
            overflow_lines[top_idx + 1].contains("prompt line 6"),
            "first visible line should be line 6"
        );
        assert!(
            overflow_lines[bottom_idx - 1].contains("prompt line 12"),
            "last visible line should be line 12"
        );
        assert!(
            !overflow_lines[bottom_idx].contains("↓ "),
            "no ↓ indicator when scrolled to bottom"
        );
        assert_eq!(overflow_cursor.1, (bottom_idx - 1) as u16);

        // 4. Moving cursor Up scrolls upward and reveals both `↑` and `↓` indicators.
        for _ in 0..8 {
            handle_key_event(
                KeyEvent::from(KeyCode::Up),
                &config,
                &factory,
                &store,
                Path::new("/tmp"),
                &mut sid,
                &mut state,
                &mut runtime,
            )
            .await
            .expect("up arrow");
        }
        let scrolled_mid = render_to_lines(&mut state, 60, 24);
        let mid_top = scrolled_mid
            .iter()
            .position(|l| l.contains("↑ 3 more"))
            .expect("scrolled up should show ↑ 3 more");
        let mid_bottom = scrolled_mid
            .iter()
            .position(|l| l.contains("↓ 2 more"))
            .expect("scrolled up should show ↓ 2 more");
        assert_eq!(mid_bottom - mid_top, 8);
        assert!(scrolled_mid[mid_top + 1].contains("prompt line 4"));

        // 5. Moving to the very top clears `↑` and shows `↓ 5 more` on bottom border.
        for _ in 0..5 {
            handle_key_event(
                KeyEvent::from(KeyCode::Up),
                &config,
                &factory,
                &store,
                Path::new("/tmp"),
                &mut sid,
                &mut state,
                &mut runtime,
            )
            .await
            .expect("up to top");
        }
        let scrolled_top = render_to_lines(&mut state, 60, 24);
        assert!(
            !scrolled_top.iter().any(|l| l.contains("↑ ")),
            "no ↑ indicator at top"
        );
        assert!(
            scrolled_top.iter().any(|l| l.contains("↓ 5 more")),
            "bottom border should show ↓ 5 more at top"
        );
        assert!(
            state.input.starts_with("prompt line 1"),
            "pressing Up at row 0 of unsent draft must not wipe prompt with history"
        );
    }

    #[tokio::test]
    async fn shift_enter_and_ctrl_j_insert_newlines_and_submit_shrinks_composer() {
        let (config, factory, store, mut sid, mut state, mut runtime) =
            make_test_harness(Vec::new());

        type_str(
            "first line",
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await;
        handle_key_event(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .expect("shift+enter newline");
        type_str(
            "second line",
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await;
        handle_key_event(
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
        .expect("ctrl+j newline");
        type_str(
            "third line",
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await;

        assert!(!state.streaming);
        assert_eq!(state.input, "first line\nsecond line\nthird line");

        let expanded = render_to_lines(&mut state, 60, 24);
        let top = expanded
            .iter()
            .position(|l| l.starts_with("───"))
            .expect("top");
        let bottom = expanded
            .iter()
            .rposition(|l| l.starts_with("───"))
            .expect("bottom");
        assert_eq!(bottom - top, 4, "3 content rows + 2 border rows");

        // Plain Enter submits and shrinks composer back to 1 content line.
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
        .expect("submit");
        assert!(state.streaming);
        assert_eq!(state.input, "");

        let after_submit = render_to_lines(&mut state, 60, 24);
        let joined = after_submit.join("\n");
        assert!(joined.contains("You › first line"));
        assert!(joined.contains("      second line"));
        assert!(joined.contains("      third line"));
        let top2 = after_submit
            .iter()
            .position(|l| l.starts_with("─ ⠋ Working ─"))
            .expect("top2 with Working badge");
        let bottom2 = after_submit
            .iter()
            .rposition(|l| l.starts_with("───"))
            .expect("bottom2");
        assert_eq!(bottom2 - top2, 2, "shrunk back to 1 content row + 2 borders");

        // Pressing Up on empty input recalls the multiline prompt from history.
        handle_key_event(
            KeyEvent::from(KeyCode::Up),
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await
        .expect("history up");
        assert_eq!(state.input, "first line\nsecond line\nthird line");
    }

    #[tokio::test]
    async fn pasted_or_typed_image_path_submits_as_prompt_never_as_command() {
        let img_path = "/home/will/dl/screenshots/screenshot-2026-11-29_22-19-35-856666.png";
        for driver_kind in [DriverKind::ClaudeStreamJson, DriverKind::PiRpc] {
            let (config, factory, store, mut sid, mut state, mut runtime) =
                make_test_harness(Vec::new());
            let sent = Arc::new(Mutex::new(Vec::new()));
            runtime.driver = Arc::new(ModelStubSession {
                provider: "test".to_owned(),
                model: Mutex::new(None),
                models: Vec::new(),
                sent_prompts: Arc::clone(&sent),
            });
            runtime.driver_kind = driver_kind;

            // 1. Bracketed paste with trailing newline inserts path cleanly without submitting or opening slash menu.
            handle_paste_event(
                &format!("{img_path}\n"),
                Path::new("/tmp"),
                &store,
                &mut state,
            );
            assert_eq!(state.input, img_path);
            assert!(!state.streaming);
            assert!(!state.autocomplete.is_visible());

            // Pressing Enter submits the image path as a prompt, NOT an unknown slash command.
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
            .expect("submit pasted image path");

            assert!(state.streaming);
            assert_eq!(sent.lock().await.as_slice(), &[img_path.to_owned()]);
            assert!(
                !state.items.iter().any(|item| matches!(
                    item,
                    TranscriptItem::System { text, is_error: true } if text.contains("Unknown command")
                )),
                "image path must never emit Unknown command error (driver={driver_kind:?})"
            );

            // 2. Typing a single-segment root image path + prompt text also submits as a prompt.
            state.streaming = false;
            type_str(
                "/screenshot.png explain this",
                &config,
                &factory,
                &store,
                Path::new("/tmp"),
                &mut sid,
                &mut state,
                &mut runtime,
            )
            .await;
            assert!(!state.autocomplete.is_visible());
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
            .expect("submit typed image path");

            assert!(state.streaming);
            assert_eq!(
                sent.lock().await.last().map(String::as_str),
                Some("/screenshot.png explain this")
            );
        }
    }

    #[tokio::test]
    async fn genuine_unknown_slash_command_still_reports_error_on_non_pi_drivers() {
        let (config, factory, store, mut sid, mut state, mut runtime) =
            make_test_harness(Vec::new());
        let sent = Arc::new(Mutex::new(Vec::new()));
        runtime.driver = Arc::new(ModelStubSession {
            provider: "claude".to_owned(),
            model: Mutex::new(None),
            models: Vec::new(),
            sent_prompts: Arc::clone(&sent),
        });
        runtime.driver_kind = DriverKind::ClaudeStreamJson;

        type_str(
            "/notarealcommand",
            &config,
            &factory,
            &store,
            Path::new("/tmp"),
            &mut sid,
            &mut state,
            &mut runtime,
        )
        .await;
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
        .expect("submit unknown command");

        assert!(!state.streaming);
        assert!(sent.lock().await.is_empty());
        assert!(state.items.iter().any(|item| matches!(
            item,
            TranscriptItem::System { text, is_error: true } if text.contains("Unknown command '/notarealcommand'")
        )));
    }
}

#[cfg(test)]
mod mouse_selection_tests {
    use super::*;
    use crate::selection::{COPIED_BADGE_DURATION, COPIED_BADGE_LABEL};
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;

    fn render_buffer(state: &mut AppState, width: u16, height: u16) -> Buffer {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("test terminal");
        terminal
            .draw(|frame| draw_ui(frame, state))
            .expect("draw ui");
        terminal.backend().buffer().clone()
    }

    fn mouse_event(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    fn sample_state() -> AppState {
        let mut state = AppState::new(
            "pi".to_owned(),
            Some("ai-router/gpt-6.1-sol".to_owned()),
            ApprovalMode::Ask,
            "12345678-session".to_owned(),
        );
        state.items = vec![
            TranscriptItem::System {
                text: "✓ New session started".to_owned(),
                is_error: false,
            },
            TranscriptItem::User {
                text: "hello".to_owned(),
            },
            TranscriptItem::Assistant {
                provider: "pi".to_owned(),
                model: None,
                thinking: String::new(),
                text: "Hey! What can I help with?".to_owned(),
            },
        ];
        state
    }

    #[test]
    fn drag_select_highlights_copies_without_borders_and_shows_copied_badge() {
        let mut state = sample_state();
        let initial = render_buffer(&mut state, 80, 20);
        let rows: Vec<String> = (0..20)
            .map(|y| (0..80).map(|x| initial[(x, y)].symbol()).collect())
            .collect();

        let user_row = rows
            .iter()
            .position(|r| r.contains("You › hello"))
            .expect("user message row") as u16;
        let reply_row = rows
            .iter()
            .position(|r| r.contains("Hey! What can I help with?"))
            .expect("assistant reply row") as u16;
        assert!(reply_row > user_row);

        let now = Instant::now();
        // Start drag on the far-left Conversation border (col 0) and drag past right edge.
        assert_eq!(
            handle_mouse_event(
                mouse_event(MouseEventKind::Down(MouseButton::Left), 0, user_row),
                &mut state,
                now,
            ),
            None
        );
        assert_eq!(
            handle_mouse_event(
                mouse_event(MouseEventKind::Drag(MouseButton::Left), 79, reply_row),
                &mut state,
                now,
            ),
            None
        );

        // During drag, selected inner cells are reversed, borders are NOT reversed, and no badge yet.
        let mid_drag = render_buffer(&mut state, 80, 20);
        assert!(!mid_drag[(0, user_row)].modifier.contains(Modifier::REVERSED));
        assert!(mid_drag[(1, user_row)].modifier.contains(Modifier::REVERSED));
        assert!(mid_drag[(78, user_row)].modifier.contains(Modifier::REVERSED));
        assert!(!mid_drag[(79, user_row)].modifier.contains(Modifier::REVERSED));
        assert!(mid_drag[(1, reply_row)].modifier.contains(Modifier::REVERSED));
        let top_mid: String = (0..80).map(|x| mid_drag[(x, 0)].symbol()).collect();
        assert!(!top_mid.contains("Copied!"));

        // Releasing mouse copies the highlighted text (excluding box borders) and shows ` Copied! `.
        let copied = handle_mouse_event(
            mouse_event(MouseEventKind::Up(MouseButton::Left), 79, reply_row),
            &mut state,
            now,
        )
        .expect("drag release should copy text");
        assert!(copied.contains("You › hello"));
        assert!(copied.contains("Hey! What can I help with?"));
        assert!(!copied.contains('│'));

        let after_copy = render_buffer(&mut state, 80, 20);
        let top_after: String = (0..80).map(|x| after_copy[(x, 0)].symbol()).collect();
        assert!(
            top_after.ends_with(COPIED_BADGE_LABEL),
            "expected upper-right Copied! badge, got top row: {top_after:?}"
        );
        // Selection highlight remains visible alongside the Copied! badge.
        assert!(after_copy[(1, user_row)].modifier.contains(Modifier::REVERSED));
        assert!(after_copy[(79, 0)].modifier.contains(Modifier::REVERSED));

        // After duration elapses, ` Copied! ` expires automatically.
        state.expire_copied_badge(now + COPIED_BADGE_DURATION + Duration::from_millis(1));
        let after_expire = render_buffer(&mut state, 80, 20);
        let top_expired: String = (0..80).map(|x| after_expire[(x, 0)].symbol()).collect();
        assert!(!top_expired.contains("Copied!"));

        // Plain click clears the previous selection without copying.
        assert_eq!(
            handle_mouse_event(
                mouse_event(MouseEventKind::Down(MouseButton::Left), 10, user_row),
                &mut state,
                now + Duration::from_secs(3),
            ),
            None
        );
        assert_eq!(
            handle_mouse_event(
                mouse_event(MouseEventKind::Up(MouseButton::Left), 10, user_row),
                &mut state,
                now + Duration::from_secs(3),
            ),
            None
        );
        assert!(state.selection.is_none());
    }

    #[test]
    fn blank_drag_does_not_copy_or_show_badge() {
        let mut state = sample_state();
        let _ = render_buffer(&mut state, 80, 20);
        let blank_row = state.screen.transcript_inner.bottom() - 1;
        let now = Instant::now();

        handle_mouse_event(
            mouse_event(MouseEventKind::Down(MouseButton::Left), 5, blank_row),
            &mut state,
            now,
        );
        handle_mouse_event(
            mouse_event(MouseEventKind::Drag(MouseButton::Left), 30, blank_row),
            &mut state,
            now,
        );
        let copied = handle_mouse_event(
            mouse_event(MouseEventKind::Up(MouseButton::Left), 30, blank_row),
            &mut state,
            now,
        );
        assert_eq!(copied, None);
        assert!(state.copied_badge_until.is_none());
        assert!(state.selection.is_none());
    }

    #[test]
    fn double_click_copies_word_and_triple_click_copies_line() {
        let mut state = sample_state();
        let buf = render_buffer(&mut state, 80, 20);
        let rows: Vec<String> = (0..20)
            .map(|y| (0..80).map(|x| buf[(x, y)].symbol()).collect())
            .collect();
        let reply_row = rows
            .iter()
            .position(|r| r.contains("Hey! What can I help with?"))
            .expect("reply row") as u16;
        let help_col = rows[usize::from(reply_row)]
            .find("help")
            .expect("help word") as u16;

        let t0 = Instant::now();
        // 1st click (plain)
        handle_mouse_event(
            mouse_event(MouseEventKind::Down(MouseButton::Left), help_col, reply_row),
            &mut state,
            t0,
        );
        assert_eq!(
            handle_mouse_event(
                mouse_event(MouseEventKind::Up(MouseButton::Left), help_col, reply_row),
                &mut state,
                t0 + Duration::from_millis(20),
            ),
            None
        );

        // 2nd click (double-click) -> copies "help"
        let t1 = t0 + Duration::from_millis(120);
        handle_mouse_event(
            mouse_event(MouseEventKind::Down(MouseButton::Left), help_col, reply_row),
            &mut state,
            t1,
        );
        let word = handle_mouse_event(
            mouse_event(MouseEventKind::Up(MouseButton::Left), help_col, reply_row),
            &mut state,
            t1 + Duration::from_millis(20),
        );
        assert_eq!(word.as_deref(), Some("help"));

        // 3rd click (triple-click) -> copies full line
        let t2 = t1 + Duration::from_millis(120);
        handle_mouse_event(
            mouse_event(MouseEventKind::Down(MouseButton::Left), help_col, reply_row),
            &mut state,
            t2,
        );
        let line = handle_mouse_event(
            mouse_event(MouseEventKind::Up(MouseButton::Left), help_col, reply_row),
            &mut state,
            t2 + Duration::from_millis(20),
        );
        assert_eq!(line.as_deref(), Some("Hey! What can I help with?"));
    }

    #[test]
    fn scroll_clears_idle_selection() {
        let mut state = sample_state();
        let buf = render_buffer(&mut state, 80, 20);
        let rows: Vec<String> = (0..20)
            .map(|y| (0..80).map(|x| buf[(x, y)].symbol()).collect())
            .collect();
        let reply_row = rows
            .iter()
            .position(|r| r.contains("Hey! What can I help with?"))
            .expect("reply row") as u16;

        let now = Instant::now();
        handle_mouse_event(
            mouse_event(MouseEventKind::Down(MouseButton::Left), 1, reply_row),
            &mut state,
            now,
        );
        handle_mouse_event(
            mouse_event(MouseEventKind::Drag(MouseButton::Left), 10, reply_row),
            &mut state,
            now,
        );
        assert!(
            handle_mouse_event(
                mouse_event(MouseEventKind::Up(MouseButton::Left), 10, reply_row),
                &mut state,
                now,
            )
            .is_some()
        );
        assert!(state.selection.is_some());

        handle_mouse_event(
            mouse_event(MouseEventKind::ScrollUp, 10, reply_row),
            &mut state,
            now,
        );
        assert!(state.selection.is_none());
        assert_eq!(state.scroll_from_bottom, 3);
    }
}
