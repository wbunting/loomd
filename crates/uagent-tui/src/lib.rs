//! Interactive Ratatui + Crossterm TUI for `uagent`.

pub mod app;
pub mod markdown;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crossterm::event::{
    DisableMouseCapture, EnableMouseCapture, Event, EventStream, KeyCode, KeyEvent, KeyModifiers,
    MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use futures::StreamExt;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use ratatui::{Frame, Terminal};
use tokio::sync::mpsc;
use uagent_core::{
    ApprovalDecision, ApprovalMode, ApprovalOptionKind, Config, DriverFactory, DriverSession,
    Result, RuntimeEvent, SessionStartOptions, SessionStore, ToolCallStatus,
};
use uagent_drivers::check_providers_health;

use crate::app::{AppState, SlashCommand, TranscriptItem, expand_at_files, parse_slash_command};
use crate::markdown::render_markdown;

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
    pending_handoff: Option<String>,
    assistant_buf: String,
}

/// Run the interactive Ratatui TUI until the user exits.
pub async fn run_tui(
    config: Config,
    factory: Arc<dyn DriverFactory>,
    opts: TuiLaunchOptions,
) -> Result<()> {
    let store = SessionStore::open(&config.store_path())?;

    // Resolve initial session (resume, continue, or create fresh)
    let (mut session_record, initial_provider, initial_model, resume_native_id) =
        if let Some(ref sid) = opts.resume_session_id {
            let rec = store
                .get_session(sid)?
                .ok_or_else(|| uagent_core::CoreError::SessionNotFound(sid.clone()))?;
            let p = rec.provider.clone();
            let m = opts.model.clone().or_else(|| rec.model.clone());
            let n = rec.native_session_id.clone();
            (rec, p, m, n)
        } else if opts.continue_latest {
            let cwd_str = opts.cwd.to_string_lossy().into_owned();
            if let Some(rec) = store.latest_session(Some(&cwd_str))? {
                let p = rec.provider.clone();
                let m = opts.model.clone().or_else(|| rec.model.clone());
                let n = rec.native_session_id.clone();
                (rec, p, m, n)
            } else {
                let rec = store.create_session(
                    "TUI session",
                    &opts.provider,
                    opts.model.as_deref(),
                    &cwd_str,
                    None,
                )?;
                (rec, opts.provider.clone(), opts.model.clone(), None)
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
            (rec, opts.provider.clone(), opts.model.clone(), None)
        };

    let provider_cfg = config.provider(&initial_provider)?.clone();
    let (driver, events_rx) = factory
        .start(
            &initial_provider,
            &provider_cfg,
            SessionStartOptions {
                provider_name: initial_provider.clone(),
                cwd: opts.cwd.clone(),
                approval: opts.approval,
                model: initial_model.clone().or_else(|| provider_cfg.model.clone()),
                resume_native_id,
            },
        )
        .await?;

    let mut state = AppState::new(
        initial_provider.clone(),
        driver.current_model().or(initial_model),
        opts.approval,
        session_record.id.clone(),
    );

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

    let mut runtime = ActiveRuntime {
        driver,
        events_rx,
        pending_handoff: None,
        assistant_buf: String::new(),
    };

    // Enter terminal raw mode with RAII guard so terminal always restores cleanly.
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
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

    let _ = runtime.driver.close().await;
    let _ = disable_raw_mode();
    let _ = execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    );
    let _ = terminal.show_cursor();

    run_result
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
            }
            maybe_evt = runtime.events_rx.recv() => {
                if let Some(evt) = maybe_evt {
                    handle_runtime_event(evt, state, runtime, store, session_id);
                } else {
                    state.streaming = false;
                    "Provider exited (use /provider <name> to reconnect)"
                        .clone_into(&mut state.status_hint);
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
                    Some(Ok(Event::Mouse(mouse))) => match mouse.kind {
                        MouseEventKind::ScrollUp => {
                            state.scroll_from_bottom = state.scroll_from_bottom.saturating_add(3);
                        }
                        MouseEventKind::ScrollDown => {
                            state.scroll_from_bottom = state.scroll_from_bottom.saturating_sub(3);
                        }
                        _ => {}
                    },
                    Some(Err(err)) => return Err(err.into()),
                    None => break,
                    _ => {}
                }
            }
        }
    }

    Ok(())
}

fn handle_runtime_event(
    event: RuntimeEvent,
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
            state.approval_selected = 0;
            state.pending_approval = Some(req);
            "Approval required".clone_into(&mut state.status_hint);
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
        }
        RuntimeEvent::Notice { message, .. } => {
            state.push_system(message, false);
        }
        RuntimeEvent::Error { message, .. } => {
            state.push_system(format!("Error: {message}"), true);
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
                "Streaming...".clone_into(&mut state.status_hint);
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
            }
            _ => {}
        }
        return Ok(false);
    }

    // Ctrl+C interrupts active turn, or quits when idle.
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        if state.streaming {
            let _ = runtime.driver.interrupt().await;
            "Interrupting...".clone_into(&mut state.status_hint);
            return Ok(false);
        }
        return Ok(true);
    }
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('d') {
        return Ok(true);
    }

    match key.code {
        KeyCode::PageUp => {
            state.scroll_from_bottom = state.scroll_from_bottom.saturating_add(8);
        }
        KeyCode::PageDown => {
            state.scroll_from_bottom = state.scroll_from_bottom.saturating_sub(8);
        }
        KeyCode::Up => state.history_up(),
        KeyCode::Down => state.history_down(),
        KeyCode::Left => state.move_left(),
        KeyCode::Right => state.move_right(),
        KeyCode::Home => state.cursor = 0,
        KeyCode::End => state.cursor = state.input.len(),
        KeyCode::Backspace => state.backspace(),
        KeyCode::Delete => state.delete_forward(),
        KeyCode::Enter => {
            let raw = state.take_input();
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Ok(false);
            }
            state.scroll_from_bottom = 0;

            if let Some(cmd) = parse_slash_command(trimmed) {
                return handle_slash_command(
                    cmd, config, factory, store, cwd, session_id, state, runtime,
                )
                .await;
            }

            if state.streaming {
                state.push_system("Turn in progress — press Ctrl+C to interrupt first.", false);
                return Ok(false);
            }

            let expanded = expand_at_files(trimmed, cwd);
            let effective = match runtime.pending_handoff.take() {
                Some(handoff) => format!("{handoff}\n\n{expanded}"),
                None => expanded,
            };

            state.items.push(TranscriptItem::User {
                text: trimmed.to_owned(),
            });
            let _ = store.append_message(
                session_id,
                "user",
                trimmed,
                &state.provider,
                state.model.as_deref(),
            );

            state.streaming = true;
            "Streaming...".clone_into(&mut state.status_hint);
            runtime.assistant_buf.clear();

            if let Err(err) = runtime.driver.send_prompt(&effective).await {
                state.streaming = false;
                state.push_system(format!("Failed to send prompt: {err}"), true);
            }
        }
        KeyCode::Char(c)
            if !key.modifiers.contains(KeyModifiers::CONTROL)
                && !key.modifiers.contains(KeyModifiers::ALT) =>
        {
            state.insert_char(c);
        }
        _ => {}
    }

    Ok(false)
}

#[allow(clippy::too_many_arguments)]
async fn handle_slash_command(
    cmd: SlashCommand,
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
                "Commands:\n  /providers            List configured CLI providers & status\n  /provider <name>      Switch to a fresh session on <name>\n  /handoff <name>       Transfer current conversation transcript to <name>\n  /model [id]           Show available models or switch model\n  /approval <mode>      Set policy: ask | auto-edit | yolo | plan\n  /sessions             List saved SQLite sessions\n  /resume <id>          Resume a saved session by ID prefix\n  /clear                Start a fresh session\n  /quit                 Exit uagent",
                false,
            );
        }
        SlashCommand::Providers => {
            let health = check_providers_health(config);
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
        SlashCommand::SwitchProvider(target) => {
            if let Err(err) = switch_provider(
                config, factory, store, cwd, session_id, state, runtime, &target, false,
            )
            .await
            {
                state.push_system(format!("Switch failed: {err}"), true);
            }
        }
        SlashCommand::Handoff(target) => {
            if let Err(err) = switch_provider(
                config, factory, store, cwd, session_id, state, runtime, &target, true,
            )
            .await
            {
                state.push_system(format!("Handoff failed: {err}"), true);
            }
        }
        SlashCommand::Model(None) => {
            let models = runtime.driver.list_models().await.unwrap_or_default();
            if models.is_empty() {
                state.push_system(
                    format!(
                        "Active model: {} (provider does not advertise catalog; use /model <id>)",
                        state.model.as_deref().unwrap_or("default")
                    ),
                    false,
                );
            } else {
                let preview: Vec<String> = models
                    .iter()
                    .take(15)
                    .map(|m| format!("  {} ({})", m.id, m.name))
                    .collect();
                state.push_system(
                    format!(
                        "Active model: {}\nAvailable ({} total):\n{}",
                        state.model.as_deref().unwrap_or("default"),
                        models.len(),
                        preview.join("\n")
                    ),
                    false,
                );
            }
        }
        SlashCommand::Model(Some(model_id)) => match runtime.driver.set_model(&model_id).await {
            Ok(()) => {
                state.model = Some(model_id.clone());
                let _ = store.update_session_runtime(
                    session_id,
                    &state.provider,
                    Some(&model_id),
                    None,
                );
                state.push_system(format!("Switched model to {model_id}"), false);
            }
            Err(err) => state.push_system(format!("Model switch failed: {err}"), true),
        },
        SlashCommand::Approval(None) => {
            state.push_system(format!("Current approval mode: {}", state.approval), false);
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
        SlashCommand::Resume(id_prefix) => match store.get_session(&id_prefix)? {
            Some(rec) => {
                let provider_cfg = config.provider(&rec.provider)?.clone();
                let _ = runtime.driver.close().await;
                let (new_driver, new_rx) = factory
                    .start(
                        &rec.provider,
                        &provider_cfg,
                        SessionStartOptions {
                            provider_name: rec.provider.clone(),
                            cwd: cwd.to_path_buf(),
                            approval: state.approval,
                            model: rec.model.clone(),
                            resume_native_id: rec.native_session_id.clone(),
                        },
                    )
                    .await?;
                session_id.clone_from(&rec.id);
                state.session_id.clone_from(&rec.id);
                state.provider.clone_from(&rec.provider);
                state.model = new_driver.current_model().or(rec.model);
                state.items.clear();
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
                runtime.driver = new_driver;
                runtime.events_rx = new_rx;
                runtime.pending_handoff = None;
                state.push_system(
                    format!("Resumed session {}", &rec.id[..8.min(rec.id.len())]),
                    false,
                );
            }
            None => state.push_system(format!("Session not found: {id_prefix}"), true),
        },
        SlashCommand::Clear => {
            let current = state.provider.clone();
            if let Err(err) = switch_provider(
                config, factory, store, cwd, session_id, state, runtime, &current, false,
            )
            .await
            {
                state.push_system(format!("Reset failed: {err}"), true);
            } else {
                state.items.clear();
                state.push_system("Started a fresh session.", false);
            }
        }
        SlashCommand::Unknown(other) => {
            state.push_system(format!("Unknown command '/{other}'. Try /help."), true);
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
) -> Result<()> {
    let provider_cfg = config.provider(target)?.clone();
    let handoff_ctx = if with_handoff {
        Some(store.build_handoff_context(session_id, 16_000)?)
    } else {
        None
    };

    let _ = runtime.driver.close().await;
    let (new_driver, new_rx) = factory
        .start(
            target,
            &provider_cfg,
            SessionStartOptions {
                provider_name: target.to_owned(),
                cwd: cwd.to_path_buf(),
                approval: state.approval,
                model: provider_cfg.model.clone(),
                resume_native_id: None,
            },
        )
        .await?;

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
    runtime.driver = new_driver;
    runtime.events_rx = new_rx;
    runtime.pending_handoff = handoff_ctx;
    runtime.assistant_buf.clear();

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

fn draw_ui(frame: &mut Frame<'_>, state: &AppState) {
    let area = frame.area();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(5),
            Constraint::Length(3),
            Constraint::Length(1),
        ])
        .split(area);

    // 1. Header Bar
    let spinner_frames = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    let status_badge = if state.streaming {
        format!(
            " {} streaming ",
            spinner_frames[state.spinner_tick % spinner_frames.len()]
        )
    } else {
        " ● ready ".to_owned()
    };
    let short_sid = &state.session_id[..8.min(state.session_id.len())];
    let header = Line::from(vec![
        Span::styled(
            " uagent ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(
            state.provider.clone(),
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(" ({})", state.model.as_deref().unwrap_or("default")),
            Style::default().fg(Color::Gray),
        ),
        Span::raw("  │  "),
        Span::styled(
            format!("policy:{}", state.approval),
            Style::default().fg(Color::Yellow),
        ),
        Span::raw("  │  "),
        Span::styled(
            format!("sid:{short_sid}"),
            Style::default().fg(Color::DarkGray),
        ),
        Span::raw("  "),
        Span::styled(
            status_badge,
            if state.streaming {
                Style::default().fg(Color::Black).bg(Color::Yellow)
            } else {
                Style::default().fg(Color::Green)
            },
        ),
    ]);
    frame.render_widget(Paragraph::new(header), chunks[0]);

    // 2. Transcript Area
    let mut lines: Vec<Line<'static>> = Vec::new();
    for item in &state.items {
        match item {
            TranscriptItem::User { text } => {
                lines.push(Line::from(vec![
                    Span::styled(
                        "You › ",
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::raw(text.clone()),
                ]));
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
                        .fg(Color::Green)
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
                            .fg(Color::DarkGray)
                            .add_modifier(Modifier::ITALIC),
                    )));
                }
                if !text.is_empty() {
                    lines.extend(render_markdown(text));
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
                    ToolCallStatus::Pending | ToolCallStatus::InProgress => ("RUN", Color::Yellow),
                    ToolCallStatus::Completed => ("OK ", Color::Green),
                    ToolCallStatus::Failed => ("ERR", Color::Red),
                };
                let mut spans = vec![
                    Span::styled(
                        format!("  [{tag}] "),
                        Style::default().fg(color).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(title.clone(), Style::default().fg(Color::White)),
                ];
                if let Some(p) = preview {
                    spans.push(Span::styled(
                        format!("  {p}"),
                        Style::default().fg(Color::DarkGray),
                    ));
                }
                lines.push(Line::from(spans));
            }
            TranscriptItem::System { text, is_error } => {
                let color = if *is_error {
                    Color::Red
                } else {
                    Color::DarkGray
                };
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

    let inner_width = usize::from(chunks[1].width.saturating_sub(2)).max(1);
    let inner_height = usize::from(chunks[1].height.saturating_sub(2));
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
                .border_style(Style::default().fg(Color::DarkGray))
                .title(if state.scroll_from_bottom > 0 {
                    format!(" Conversation [scrolled +{}] ", state.scroll_from_bottom)
                } else {
                    " Conversation ".to_owned()
                }),
        )
        .wrap(Wrap { trim: false })
        .scroll((scroll_y as u16, 0));
    frame.render_widget(transcript, chunks[1]);

    // 3. Input Composer
    let composer = Paragraph::new(state.input.as_str()).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan))
            .title(" Prompt (/help · /provider · /handoff · @file) "),
    );
    frame.render_widget(composer, chunks[2]);

    if state.pending_approval.is_none() {
        let cursor_x = chunks[2].x + 1 + state.input[..state.cursor].chars().count() as u16;
        let cursor_y = chunks[2].y + 1;
        frame.set_cursor_position((cursor_x.min(chunks[2].x + chunks[2].width - 2), cursor_y));
    }

    // 4. Footer Bar
    let usage_str = match &state.last_usage {
        Some(u) => format!(
            "in:{} out:{}{}",
            u.input_tokens.unwrap_or(0),
            u.output_tokens.unwrap_or(0),
            u.cost_usd.map(|c| format!(" ${c:.4}")).unwrap_or_default()
        ),
        None => String::new(),
    };
    let footer = Line::from(vec![
        Span::styled(
            format!(" {} ", state.status_hint),
            Style::default().fg(Color::Gray),
        ),
        Span::raw("  │  "),
        Span::styled(
            "Enter send · PgUp/PgDn scroll · Ctrl+C stop/quit",
            Style::default().fg(Color::DarkGray),
        ),
        if usage_str.is_empty() {
            Span::raw("")
        } else {
            Span::styled(
                format!("  │  {usage_str}"),
                Style::default().fg(Color::Cyan),
            )
        },
    ]);
    frame.render_widget(Paragraph::new(footer), chunks[3]);

    // 5. Approval Modal Overlay
    if let Some(ref req) = state.pending_approval {
        let popup = centered_rect(72, 46, area);
        frame.render_widget(Clear, popup);

        let mut modal_lines = vec![
            Line::from(Span::styled(
                req.title.clone(),
                Style::default()
                    .fg(Color::Yellow)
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
                Style::default().fg(Color::Gray),
            )));
            modal_lines.push(Line::from(""));
        }
        for (idx, opt) in req.options.iter().enumerate() {
            let selected = idx == state.approval_selected;
            let prefix = if selected { "▸ " } else { "  " };
            let style = if selected {
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Yellow)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::White)
            };
            modal_lines.push(Line::from(Span::styled(
                format!("{prefix}{}", opt.label),
                style,
            )));
        }
        modal_lines.push(Line::from(""));
        modal_lines.push(Line::from(Span::styled(
            "Keys: [↑/↓] select · [Enter] confirm · [y] allow · [a] session · [n/Esc] deny",
            Style::default().fg(Color::DarkGray),
        )));

        let modal = Paragraph::new(modal_lines)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::Yellow))
                    .title(" Tool Approval Required "),
            )
            .wrap(Wrap { trim: false });
        frame.render_widget(modal, popup);
    }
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
