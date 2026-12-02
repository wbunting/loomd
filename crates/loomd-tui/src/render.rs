//! Pi-fidelity borderless Ratatui renderer.
//!
//! Faithfully reproduces Pi's vertical document aesthetic:
//! - No top header bar or outer box borders around the transcript or editor
//! - Full-width tinted panels for user messages (`userMessageBg`) and tool calls (`toolPendingBg`/`toolSuccessBg`/`toolErrorBg`)
//! - Collapsible thinking blocks (`Ctrl+T`) and tool outputs (`Ctrl+O`)
//! - Multiline editor framed solely by top & bottom horizontal rules colored by thinking level (or `bashMode` on `!`)
//! - Inline autocomplete directly below the editor's bottom rule
//! - Inline rule-bounded interactive selectors (`/model`, `/thinking`, `/provider`, `/resume`, `/settings`, `/theme`, `/mcp`)
//! - Clean 2-line Pi footer: `<cwd> (<branch>)` + left token telemetry / right `(<provider>) <model> • <thinking>`

use std::path::Path;
use std::time::Instant;

use loomd_core::{ApprovalRequest, ToolCallStatus, UiDialogKind};
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use serde_json::Value;

use crate::app::{AppState, NoticeLevel, PendingUiDialog, TranscriptItem};
use crate::markdown::{render_markdown_themed, render_table};
use crate::menu::{
    AutocompleteState, FilteredItem, PICKER_MAX_VISIBLE, PickerKind, PickerState,
    format_token_count,
};
use crate::selection::{
    ScreenSnapshot, apply_selection_highlight, render_copied_badge,
};
use crate::theme::UiTheme;

/// Render the full Pi-fidelity TUI frame.
pub fn draw_ui(frame: &mut Frame<'_>, state: &mut AppState) {
    let area = frame.area();
    if area.height < 5 || area.width < 12 {
        return;
    }
    let t = &state.theme;
    let total_w = usize::from(area.width);

    // 1. Extension widgets above/below editor (parse ANSI SGR into real Ratatui spans so column widths stay exact!)
    let above_lines: Vec<Line<'static>> = state
        .above_widgets
        .values()
        .flatten()
        .map(|l| {
            let mut spans = vec![Span::raw(" ")];
            spans.extend(parse_ansi_spans(l, t.muted));
            Line::from(spans)
        })
        .collect();
    let below_lines: Vec<Line<'static>> = state
        .below_widgets
        .values()
        .flatten()
        .map(|l| {
            let mut spans = vec![Span::raw(" ")];
            spans.extend(parse_ansi_spans(l, t.muted));
            Line::from(spans)
        })
        .collect();

    // Streaming / queued / transient notice lines directly above the editor
    let mut pre_editor_lines: Vec<Line<'static>> = Vec::new();
    if state.streaming || state.running_bash {
        let spinner_frames = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
        let frame_ch = spinner_frames[state.spinner_tick % spinner_frames.len()];
        let label = if state.running_bash {
            "Running command..."
        } else {
            "Working..."
        };
        pre_editor_lines.push(Line::from(vec![
            Span::styled(format!(" {frame_ch} "), Style::default().fg(t.accent)),
            Span::styled(label, Style::default().fg(t.muted)),
            Span::styled(" (esc to interrupt)", Style::default().fg(t.dim)),
        ]));
    }
    for msg in &state.queued_steering {
        pre_editor_lines.push(Line::from(vec![
            Span::styled(" Steering: ", Style::default().fg(t.warning)),
            Span::styled(
                truncate_chars(msg, total_w.saturating_sub(14)),
                Style::default().fg(t.muted),
            ),
        ]));
    }
    for msg in &state.queued_followups {
        pre_editor_lines.push(Line::from(vec![
            Span::styled(" Follow-up: ", Style::default().fg(t.accent)),
            Span::styled(
                truncate_chars(msg, total_w.saturating_sub(15)),
                Style::default().fg(t.muted),
            ),
        ]));
    }
    if !state.queued_steering.is_empty() || !state.queued_followups.is_empty() {
        pre_editor_lines.push(Line::from(Span::styled(
            "   alt+up to edit queued messages",
            Style::default().fg(t.dim),
        )));
    }
    if let Some(ref notice) = state.transient_notice {
        pre_editor_lines.push(Line::from(Span::styled(
            format!(" {notice}"),
            Style::default().fg(t.dim),
        )));
    }
    pre_editor_lines.extend(above_lines);

    // Footer height: 2 standard Pi lines + 1 optional line if extension status badges exist.
    let has_status_badges = !state.status_badges.is_empty();
    let footer_h: u16 = 2 + u16::from(has_status_badges);

    // Compute interactive bottom panel height (inline dialog, inline approval, inline selector, or multiline editor + autocomplete)
    let has_inline_approval = state.pending_approval.is_some();
    let has_inline_dialog = state.pending_dialog.is_some();
    let has_picker = state.picker.is_some();

    let pad_x = state.editor_padding_x.min(6);
    let editor_content_w = total_w.saturating_sub(pad_x * 2).max(1);
    let (editor_rows, cursor_row, cursor_col) = state.editor.visual_lines(editor_content_w);
    let visible_editor_rows = editor_rows.len().clamp(1, 8) as u16;
    let editor_h = visible_editor_rows + 2; // top rule + text lines + bottom rule

    let pre_h = (pre_editor_lines.len() as u16).min(6);

    let (transcript_area, pre_area, main_panel_area, menu_area, below_area, footer_area) =
        if let Some(ref req) = state.pending_approval {
            let panel_h = approval_panel_height(req, area.height);
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Min(3),
                    Constraint::Length(panel_h),
                    Constraint::Length(footer_h),
                ])
                .split(area);
            (chunks[0], None, chunks[1], None, None, chunks[2])
        } else if let Some(ref dlg) = state.pending_dialog {
            let panel_h = dialog_panel_height(dlg, area.height);
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Min(3),
                    Constraint::Length(panel_h),
                    Constraint::Length(footer_h),
                ])
                .split(area);
            (chunks[0], None, chunks[1], None, None, chunks[2])
        } else if let Some(ref picker) = state.picker {
            let max_picker = area.height.saturating_sub(footer_h + 3);
            let panel_h = picker_panel_height(picker, max_picker);
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Min(3),
                    Constraint::Length(panel_h),
                    Constraint::Length(footer_h),
                ])
                .split(area);
            (chunks[0], None, chunks[1], None, None, chunks[2])
        } else if state.autocomplete.is_visible() {
            let avail_menu = area
                .height
                .saturating_sub(footer_h + editor_h + pre_h + 3);
            let max_rows = state
                .autocomplete_max_items
                .min(usize::from(avail_menu.saturating_sub(1)));
            let vis_rows = if avail_menu >= 2 {
                state.autocomplete.items.len().min(max_rows)
            } else {
                0
            };
            let menu_h = if vis_rows > 0 {
                vis_rows as u16 + 1
            } else {
                0
            };
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Min(3),
                    Constraint::Length(pre_h),
                    Constraint::Length(editor_h),
                    Constraint::Length(menu_h),
                    Constraint::Length(footer_h),
                ])
                .split(area);
            (
                chunks[0],
                (pre_h > 0).then_some(chunks[1]),
                chunks[2],
                (menu_h > 0).then_some(chunks[3]),
                None,
                chunks[4],
            )
        } else {
            let below_h = (below_lines.len() as u16).min(5);
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Min(3),
                    Constraint::Length(pre_h),
                    Constraint::Length(editor_h),
                    Constraint::Length(below_h),
                    Constraint::Length(footer_h),
                ])
                .split(area);
            (
                chunks[0],
                (pre_h > 0).then_some(chunks[1]),
                chunks[2],
                None,
                (below_h > 0).then_some(chunks[3]),
                chunks[4],
            )
        };

    // 2. Render Borderless Transcript (top-aligned when short, scrolled to bottom when tall — just like Pi!)
    render_transcript(frame, transcript_area, state);

    // 3. Render Pre-Editor Status / Widgets
    if let Some(p_area) = pre_area {
        frame.render_widget(Paragraph::new(pre_editor_lines), p_area);
    }

    // 4. Render Main Bottom Panel (Inline Approval, Extension Dialog, Selector, or Multiline Pi Editor)
    if has_inline_approval
        && let Some(ref req) = state.pending_approval
    {
        render_inline_approval(frame, main_panel_area, req, state.approval_selected, t);
    } else if has_inline_dialog
        && let Some(ref dlg) = state.pending_dialog
    {
        render_inline_dialog(frame, main_panel_area, dlg, t);
    } else if has_picker
        && let Some(ref picker) = state.picker
    {
        render_picker(frame, main_panel_area, picker, t);
    } else {
        render_editor(
            frame,
            main_panel_area,
            state,
            &editor_rows,
            cursor_row,
            cursor_col,
            pad_x,
        );
        if let Some(m_area) = menu_area {
            render_inline_autocomplete(frame, m_area, &state.autocomplete, pad_x, t);
        }
    }

    // 5. Render Below-Editor Extension Widgets
    if let Some(b_area) = below_area {
        frame.render_widget(Paragraph::new(below_lines), b_area);
    }

    // 6. Render Pi 2-Line Footer (+ optional status badge line)
    render_footer(frame, footer_area, state);

    // 7. Snapshot clean rendered screen for click-and-drag text extraction, then apply overlays.
    let badge_text_color = state.theme.text;
    let has_composer = !has_inline_approval && !has_inline_dialog && !has_picker;
    state.screen = ScreenSnapshot {
        area,
        transcript_outer: transcript_area,
        transcript_inner: transcript_area,
        composer_outer: has_composer.then_some(main_panel_area),
        composer_inner: has_composer.then_some(main_panel_area),
        modal_outer: None,
        modal_inner: None,
        buffer: frame.buffer_mut().clone(),
    };

    if let Some(sel) = state.selection {
        apply_selection_highlight(frame.buffer_mut(), &sel);
    }
    if state.is_copied_badge_visible(Instant::now()) {
        render_copied_badge(frame.buffer_mut(), area, badge_text_color);
    }
}

/// Build and render the borderless Pi transcript viewport.
fn render_transcript(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let t = &state.theme;
    let width = usize::from(area.width);
    let mut lines: Vec<Line<'static>> = Vec::new();

    if state.items.is_empty() && !state.quiet_startup {
        lines.extend(build_startup_banner(state, width));
    } else if !state.items.is_empty() {
        // Subtle 1-line top breathing room matching Pi's transcript layout.
        lines.push(Line::from(""));
    }

    for item in &state.items {
        match item {
            TranscriptItem::User { text } => {
                lines.extend(render_user_block(text, width, t));
                lines.push(Line::from(""));
            }
            TranscriptItem::Assistant {
                thinking, text, ..
            } => {
                if !thinking.trim().is_empty() {
                    if state.hide_thinking {
                        lines.push(Line::from(Span::styled(
                            " Thinking...",
                            Style::default()
                                .fg(t.thinking_text)
                                .add_modifier(Modifier::ITALIC),
                        )));
                        lines.push(Line::from(""));
                    } else {
                        for raw in thinking.trim().lines() {
                            for wrapped in wrap_plain(raw, width.saturating_sub(2).max(1)) {
                                lines.push(Line::from(Span::styled(
                                    format!(" {wrapped}"),
                                    Style::default()
                                        .fg(t.thinking_text)
                                        .add_modifier(Modifier::ITALIC),
                                )));
                            }
                        }
                        lines.push(Line::from(""));
                    }
                }
                if !text.is_empty() {
                    let md_lines = render_markdown_themed(text, t);
                    lines.extend(wrap_styled_lines(md_lines, width));
                    lines.push(Line::from(""));
                }
            }
            TranscriptItem::Tool {
                title,
                kind,
                status,
                input,
                output,
                ..
            } => {
                lines.extend(render_tool_block(
                    title,
                    kind.as_deref(),
                    *status,
                    input.as_ref(),
                    output.as_deref(),
                    state.expand_tools,
                    width,
                    t,
                ));
                lines.push(Line::from(""));
            }
            TranscriptItem::Bash {
                command,
                output,
                exit_code,
                excluded_from_context,
            } => {
                lines.extend(render_bash_block(
                    command,
                    output,
                    *exit_code,
                    *excluded_from_context,
                    width,
                    t,
                ));
                lines.push(Line::from(""));
            }
            TranscriptItem::HotkeysTable => {
                lines.extend(render_hotkeys_table(t));
                lines.push(Line::from(""));
            }
            TranscriptItem::System { text, level } => {
                let color = match level {
                    NoticeLevel::Error => t.error,
                    NoticeLevel::Warning => t.warning,
                    NoticeLevel::Info => t.text,
                    NoticeLevel::Muted => t.muted,
                };
                for raw in text.lines() {
                    for wrapped in wrap_plain(raw, width.saturating_sub(2).max(1)) {
                        lines.push(Line::from(Span::styled(
                            format!(" {wrapped}"),
                            Style::default().fg(color),
                        )));
                    }
                }
                lines.push(Line::from(""));
            }
        }
    }

    let total_lines = lines.len();
    let view_h = usize::from(area.height);
    let max_scroll = total_lines.saturating_sub(view_h);
    let scroll_y = max_scroll.saturating_sub(usize::from(state.scroll_from_bottom));

    // If scrolled up, render a subtle Pi-style scroll indicator on the top-right corner.
    let visible: Vec<Line<'static>> = lines
        .into_iter()
        .skip(scroll_y)
        .take(view_h)
        .collect();
    frame.render_widget(Paragraph::new(visible), area);

    if state.scroll_from_bottom > 0 && area.width >= 24 {
        let badge = format!(" ↑ {} lines (Ctrl+End) ", state.scroll_from_bottom);
        let bw = badge.chars().count() as u16;
        if bw < area.width {
            let badge_rect = Rect::new(area.x + area.width - bw, area.y, bw, 1);
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    badge,
                    Style::default().fg(t.muted).bg(t.selected_bg),
                ))),
                badge_rect,
            );
        }
    }
}

/// Amber of the shuttle cursor in `assets/logo.svg`.
const LOGO_AMBER: Color = Color::Rgb(0xF5, 0x9E, 0x0B);
/// Slate of the warp rails in `assets/logo.svg`.
const LOGO_RAIL: Color = Color::Rgb(0x64, 0x74, 0x8B);

/// The loomd mark from `assets/logo.svg` in half-block pixels (4 × 7):
/// a platinum shuttle chevron, one warp rail, and the amber cursor woven over it.
fn logo_rows(text: Color) -> [Vec<Span<'static>>; 2] {
    let chevron = Style::default().fg(text);
    let rail = Style::default().fg(LOGO_RAIL);
    let amber = Style::default().fg(LOGO_AMBER);
    [
        vec![
            Span::raw(" "),
            Span::styled("▀▀▄▄", chevron),
            Span::raw(" "),
            Span::styled("█", rail),
            Span::raw(" "),
        ],
        vec![
            Span::raw(" "),
            Span::styled("▄▄▀▀", chevron),
            Span::styled("▄", amber),
            Span::styled("▀", rail.bg(LOGO_AMBER)),
            Span::styled("▄", amber),
        ],
    ]
}

/// Build the compact startup banner (loomd mark + version + shortcuts + loaded resources).
fn build_startup_banner(state: &AppState, width: usize) -> Vec<Line<'static>> {
    let t = &state.theme;
    let ver = env!("CARGO_PKG_VERSION");
    let [mut logo_top, mut logo_bottom] = logo_rows(t.text);
    logo_top.push(Span::styled(format!("  loomd v{ver}"), Style::default().fg(t.dim)));
    logo_bottom.push(Span::styled(
        truncate_chars(
            "  escape interrupt · ctrl+c/ctrl+d clear/exit · / commands · ! bash · ctrl+o more",
            width.saturating_sub(8),
        ),
        Style::default().fg(t.muted),
    ));
    let mut lines = vec![
        Line::from(""),
        Line::from(logo_top),
        Line::from(logo_bottom),
        Line::from(Span::styled(
            " Press ctrl+o to show full startup help and loaded resources.",
            Style::default().fg(t.dim),
        )),
        Line::from(""),
    ];

    if !state.resources.skill_names.is_empty() {
        lines.push(Line::from(Span::styled(
            "[Skills]",
            Style::default().fg(t.warning),
        )));
        let joined = state.resources.skill_names.join(", ");
        for wrapped in wrap_plain(&joined, width.saturating_sub(3).max(1)) {
            lines.push(Line::from(Span::styled(
                format!("  {wrapped}"),
                Style::default().fg(t.muted),
            )));
        }
        lines.push(Line::from(""));
    }

    if state.show_startup_details {
        if !state.resources.prompt_names.is_empty() {
            lines.push(Line::from(Span::styled(
                "[Prompt Templates]",
                Style::default().fg(t.warning),
            )));
            let joined = state
                .resources
                .prompt_names
                .iter()
                .map(|p| format!("/{p}"))
                .collect::<Vec<_>>()
                .join(", ");
            for wrapped in wrap_plain(&joined, width.saturating_sub(3).max(1)) {
                lines.push(Line::from(Span::styled(
                    format!("  {wrapped}"),
                    Style::default().fg(t.muted),
                )));
            }
            lines.push(Line::from(""));
        }

        if !state.resources.mcp_servers.is_empty() {
            lines.push(Line::from(Span::styled(
                "[MCP Bridges]",
                Style::default().fg(t.warning),
            )));
            for (srv, tools) in &state.resources.mcp_servers {
                lines.push(Line::from(Span::styled(
                    format!("  {srv}: {} tool(s)", tools.len()),
                    Style::default().fg(t.muted),
                )));
            }
            lines.push(Line::from(""));
        }

        if !state.cached_providers.is_empty() {
            lines.push(Line::from(Span::styled(
                "[Providers]",
                Style::default().fg(t.warning),
            )));
            let ready: Vec<&str> = state
                .cached_providers
                .iter()
                .filter(|p| p.installed)
                .map(|p| p.name.as_str())
                .collect();
            lines.push(Line::from(Span::styled(
                format!(
                    "  active: {} · installed: {} (/provider to switch, /handoff to transfer)",
                    state.provider,
                    ready.join(", ")
                ),
                Style::default().fg(t.muted),
            )));
            lines.push(Line::from(""));
        }

        lines.extend(render_hotkeys_table(t));
        lines.push(Line::from(""));
    }

    lines
}

/// Render a full-width tinted user message block matching Pi (`userMessageBg` + 1-line top/bottom pad).
fn render_user_block(text: &str, width: usize, t: &UiTheme) -> Vec<Line<'static>> {
    let bg = t.user_message_bg;
    let fg = t.user_message_text;
    let style = Style::default().fg(fg).bg(bg);
    let mut out = Vec::new();
    out.push(padded_bg_line("", width, style));
    let content_w = width.saturating_sub(2).max(1);
    for raw in text.lines() {
        for wrapped in wrap_plain(raw, content_w) {
            out.push(padded_bg_line(&format!(" {wrapped}"), width, style));
        }
    }
    if text.is_empty() {
        out.push(padded_bg_line(" ", width, style));
    }
    out.push(padded_bg_line("", width, style));
    out
}

/// Render a Pi-style full-width tinted tool call card (`toolPendingBg` / `toolSuccessBg` / `toolErrorBg`).
#[allow(clippy::too_many_arguments)]
fn render_tool_block(
    title: &str,
    kind: Option<&str>,
    status: ToolCallStatus,
    input: Option<&Value>,
    output: Option<&str>,
    expanded: bool,
    width: usize,
    t: &UiTheme,
) -> Vec<Line<'static>> {
    let bg = match status {
        ToolCallStatus::Pending | ToolCallStatus::InProgress => t.tool_pending_bg,
        ToolCallStatus::Completed => t.tool_success_bg,
        ToolCallStatus::Failed => t.tool_error_bg,
    };
    let bg_style = Style::default().bg(bg);
    let content_w = width.saturating_sub(2).max(1);

    let (header_spans, is_read_tool) = format_tool_header(title, kind, input, bg, t);
    let mut out = Vec::new();
    out.push(padded_bg_line("", width, bg_style));
    out.push(padded_bg_spans(header_spans, width, bg));

    if let Some(raw_out) = output
        && !raw_out.trim().is_empty()
    {
        let all_lines: Vec<&str> = raw_out.lines().collect();
        let is_error = status == ToolCallStatus::Failed;

        // Match Pi's default collapsed behavior:
        // - `read`: hidden when collapsed (just shows header like `read Cargo.toml:1-10`), full when expanded (`Ctrl+O`)
        // - `bash` / errors / other tools: up to 5 preview lines when collapsed, full when expanded (`Ctrl+O`)
        let max_preview = if expanded {
            all_lines.len()
        } else if is_read_tool && !is_error {
            0
        } else {
            5
        };

        if max_preview > 0 {
            out.push(padded_bg_line("", width, bg_style));
            let shown = all_lines.len().min(max_preview);
            for line in &all_lines[..shown] {
                let line_fg = if is_error {
                    t.error
                } else if line.starts_with('+') && !line.starts_with("+++") {
                    t.tool_diff_added
                } else if line.starts_with('-') && !line.starts_with("---") {
                    t.tool_diff_removed
                } else {
                    t.tool_output
                };
                for wrapped in wrap_plain(line, content_w) {
                    out.push(padded_bg_line(
                        &format!(" {wrapped}"),
                        width,
                        Style::default().fg(line_fg).bg(bg),
                    ));
                }
            }
            if all_lines.len() > shown {
                let remaining = all_lines.len() - shown;
                out.push(padded_bg_line(
                    &format!(" ... ({remaining} more lines, ctrl+o to expand)"),
                    width,
                    Style::default().fg(t.dim).bg(bg),
                ));
            }
        } else if !all_lines.is_empty() && !expanded {
            // Subtle hint only if large, keeping Pi's ultra-clean read card
            if all_lines.len() > 20 {
                out.push(padded_bg_line(
                    &format!(" ({} lines · ctrl+o to expand)", all_lines.len()),
                    width,
                    Style::default().fg(t.dim).bg(bg),
                ));
            }
        }
    }

    out.push(padded_bg_line("", width, bg_style));
    out
}

/// Format Pi-style tool call header spans (`read path:1-10`, `$ cmd`, `edit path`, `write path`, or generic).
fn format_tool_header(
    title: &str,
    kind: Option<&str>,
    input: Option<&Value>,
    bg: Color,
    t: &UiTheme,
) -> (Vec<Span<'static>>, bool) {
    let tool_key = kind.unwrap_or(title).to_ascii_lowercase();
    let title_style = Style::default()
        .fg(t.tool_title)
        .bg(bg)
        .add_modifier(Modifier::BOLD);
    let arg_style = Style::default().fg(t.muted).bg(bg);
    let accent_style = Style::default().fg(t.accent).bg(bg);

    match tool_key.as_str() {
        "bash" | "commandexecution" | "shell" | "run_command" => {
            let cmd = input
                .and_then(|v| {
                    v.get("command")
                        .or_else(|| v.get("cmd"))
                        .and_then(Value::as_str)
                })
                .unwrap_or(title);
            let single = cmd.lines().next().unwrap_or(cmd);
            (
                vec![Span::styled(format!(" $ {single}"), title_style)],
                false,
            )
        }
        "read" | "read_file" => {
            let path = input
                .and_then(|v| {
                    v.get("path")
                        .or_else(|| v.get("file_path"))
                        .and_then(Value::as_str)
                })
                .unwrap_or("");
            let range = match (
                input.and_then(|v| v.get("offset").and_then(Value::as_u64)),
                input.and_then(|v| v.get("limit").and_then(Value::as_u64)),
            ) {
                (Some(off), Some(lim)) => format!(":{}-{}", off, off + lim.saturating_sub(1)),
                (Some(off), None) => format!(":{off}-"),
                _ => String::new(),
            };
            let mut spans = vec![Span::styled(" read ", title_style)];
            if !path.is_empty() {
                spans.push(Span::styled(path.to_owned(), arg_style));
            }
            if !range.is_empty() {
                spans.push(Span::styled(range, Style::default().fg(t.warning).bg(bg)));
            }
            (spans, true)
        }
        "edit" | "edit_file" | "write" | "write_file" | "filechange" => {
            let verb = if tool_key.starts_with("write") {
                "write"
            } else {
                "edit"
            };
            let path = input
                .and_then(|v| {
                    v.get("path")
                        .or_else(|| v.get("file_path"))
                        .and_then(Value::as_str)
                })
                .unwrap_or("");
            let mut spans = vec![Span::styled(format!(" {verb} "), title_style)];
            if !path.is_empty() {
                spans.push(Span::styled(path.to_owned(), accent_style));
            } else if title != verb {
                spans.push(Span::styled(title.to_owned(), arg_style));
            }
            (spans, false)
        }
        _ => {
            let mut spans = vec![Span::styled(format!(" {title}"), title_style)];
            if let Some(arg_summary) = compact_tool_args(input) {
                spans.push(Span::styled(format!(" {arg_summary}"), arg_style));
            }
            (spans, false)
        }
    }
}

fn compact_tool_args(input: Option<&Value>) -> Option<String> {
    let obj = input?.as_object()?;
    if obj.is_empty() {
        return None;
    }
    let parts: Vec<String> = obj
        .iter()
        .take(3)
        .filter_map(|(k, v)| match v {
            Value::String(s) => {
                let short = truncate_chars(s.lines().next().unwrap_or(""), 48);
                Some(format!("{k}={short}"))
            }
            Value::Number(n) => Some(format!("{k}={n}")),
            Value::Bool(b) => Some(format!("{k}={b}")),
            _ => None,
        })
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" "))
    }
}

/// Render Pi's `!` / `!!` local bash execution block (top/bottom `bashMode` rules + bold `$ cmd` + muted output).
fn render_bash_block(
    command: &str,
    output: &str,
    exit_code: Option<i32>,
    excluded: bool,
    width: usize,
    t: &UiTheme,
) -> Vec<Line<'static>> {
    let rule = "─".repeat(width);
    let rule_style = Style::default().fg(t.bash_mode);
    let mut out = Vec::new();
    out.push(Line::from(Span::styled(rule.clone(), rule_style)));

    let mut hdr = vec![Span::styled(
        format!(" $ {command}"),
        Style::default()
            .fg(t.bash_mode)
            .add_modifier(Modifier::BOLD),
    )];
    if excluded {
        hdr.push(Span::styled(
            "  (excluded from context)",
            Style::default().fg(t.dim),
        ));
    }
    if let Some(code) = exit_code
        && code != 0
    {
        hdr.push(Span::styled(
            format!("  [exit {code}]"),
            Style::default().fg(t.error),
        ));
    }
    out.push(Line::from(hdr));

    if !output.trim().is_empty() {
        out.push(Line::from(""));
        let content_w = width.saturating_sub(2).max(1);
        for raw in output.lines().take(200) {
            for wrapped in wrap_plain(raw, content_w) {
                out.push(Line::from(Span::styled(
                    format!(" {wrapped}"),
                    Style::default().fg(t.muted),
                )));
            }
        }
    }

    out.push(Line::from(""));
    out.push(Line::from(Span::styled(rule, rule_style)));
    out
}

/// Render Pi's boxed `/hotkeys` reference table.
fn render_hotkeys_table(t: &UiTheme) -> Vec<Line<'static>> {
    let rows: Vec<Vec<String>> = [
        ("Key", "Action"),
        ("Enter", "Submit prompt (or steer while streaming)"),
        ("Shift+Enter / Ctrl+J", "Insert newline"),
        ("Escape", "Abort streaming or running bash command"),
        ("Ctrl+C", "Clear editor (first) / exit (second)"),
        ("Ctrl+D", "Exit (when editor is empty)"),
        ("Shift+Tab", "Cycle thinking level"),
        ("Ctrl+P / Shift+Ctrl+P", "Cycle models"),
        ("Ctrl+L", "Open model selector"),
        ("Ctrl+O", "Toggle tool output expansion"),
        ("Ctrl+T", "Toggle thinking block visibility"),
        ("Ctrl+G", "Edit message in external editor"),
        ("Ctrl+X", "Copy last assistant message"),
        ("Alt+Enter", "Queue follow-up message while streaming"),
        ("Alt+Up", "Restore queued messages to editor"),
        ("PgUp / PgDn", "Scroll transcript (Ctrl+End for bottom)"),
        ("/", "Slash commands (/provider, /handoff, /mcp, /skills, ...)"),
        ("@", "Fuzzy-attach workspace files"),
        ("!", "Run bash command (included in next prompt)"),
        ("!!", "Run bash command (excluded from context)"),
    ]
    .into_iter()
    .map(|(k, v)| vec![k.to_owned(), v.to_owned()])
    .collect();
    render_table(&rows, t)
}

/// Render Pi's horizontal-rule multiline editor (NO box borders, NO title, rule color = thinking level or bashMode).
fn render_editor(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &AppState,
    visual_rows: &[String],
    cursor_row: usize,
    cursor_col: usize,
    pad_x: usize,
) {
    if area.height < 3 || area.width < 4 {
        return;
    }
    let t = &state.theme;
    let total_w = usize::from(area.width);
    let rule = "─".repeat(total_w);
    let border_color = if state.editor.is_bash_mode() {
        t.bash_mode
    } else {
        t.thinking_border_color(state.thinking_level)
    };
    let rule_style = Style::default().fg(border_color);

    let max_text_rows = usize::from(area.height.saturating_sub(2)).max(1);
    let scroll_row = if cursor_row >= max_text_rows {
        cursor_row + 1 - max_text_rows
    } else {
        0
    };
    let visible_slice = &visual_rows[scroll_row..(scroll_row + max_text_rows).min(visual_rows.len())];
    let left_pad = " ".repeat(pad_x);

    let mut lines: Vec<Line<'static>> = Vec::with_capacity(usize::from(area.height));
    lines.push(Line::from(Span::styled(rule.clone(), rule_style)));

    for (idx, row) in visible_slice.iter().enumerate() {
        let abs_row = scroll_row + idx;
        if abs_row == cursor_row {
            // Render Pi's crisp reverse-video fake block cursor right inside the editor line
            let chars: Vec<char> = row.chars().collect();
            let c = cursor_col.min(chars.len());
            let before: String = chars[..c].iter().collect();
            let cursor_ch: String = chars
                .get(c)
                .map_or_else(|| " ".to_owned(), ToString::to_string);
            let after: String = if c < chars.len() {
                chars[c + 1..].iter().collect()
            } else {
                String::new()
            };
            lines.push(Line::from(vec![
                Span::raw(left_pad.clone()),
                Span::styled(before, Style::default().fg(t.text)),
                Span::styled(
                    cursor_ch,
                    Style::default()
                        .fg(t.text)
                        .add_modifier(Modifier::REVERSED),
                ),
                Span::styled(after, Style::default().fg(t.text)),
            ]));
        } else {
            lines.push(Line::from(vec![
                Span::raw(left_pad.clone()),
                Span::styled(row.clone(), Style::default().fg(t.text)),
            ]));
        }
    }

    lines.push(Line::from(Span::styled(rule, rule_style)));
    frame.render_widget(Paragraph::new(lines), area);
}

/// Render Pi's flat inline autocomplete dropdown directly below the editor's bottom rule.
fn render_inline_autocomplete(
    frame: &mut Frame<'_>,
    area: Rect,
    menu: &AutocompleteState,
    pad_x: usize,
    t: &UiTheme,
) {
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
    let indent = " ".repeat(pad_x);
    let indent_w = pad_x;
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
        (max_left + 4).clamp(24, (total_w / 2).clamp(24, 38))
    } else {
        total_w.saturating_sub(indent_w + 3)
    };

    let mut lines: Vec<Line<'static>> = Vec::with_capacity(visible_rows + 1);
    for (offset, filtered) in slice.iter().enumerate() {
        let abs_idx = scroll + offset;
        let is_selected = abs_idx == menu.selected;
        lines.push(build_inline_item_line(
            filtered,
            is_selected,
            &indent,
            indent_w,
            col_width,
            total_w,
            t,
        ));
    }

    if area.height > visible_rows as u16 {
        lines.push(Line::from(Span::styled(
            format!("{indent}  ({}/{})", menu.selected + 1, menu.items.len()),
            Style::default().fg(t.dim),
        )));
    }

    frame.render_widget(Paragraph::new(lines), area);
}

fn build_inline_item_line(
    filtered: &FilteredItem,
    is_selected: bool,
    indent: &str,
    indent_w: usize,
    col_width: usize,
    total_w: usize,
    t: &UiTheme,
) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = vec![Span::raw(indent.to_owned())];
    let prefix = if is_selected {
        Span::styled("→ ", Style::default().fg(t.accent))
    } else if filtered.item.is_active {
        Span::styled("✓ ", Style::default().fg(t.success))
    } else {
        Span::raw("  ")
    };
    spans.push(prefix);

    let (base_style, match_style) = if is_selected {
        (
            Style::default().fg(t.accent),
            Style::default()
                .fg(t.accent)
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
        )
    } else {
        (
            Style::default().fg(t.text),
            Style::default()
                .fg(t.accent)
                .add_modifier(Modifier::BOLD),
        )
    };

    let max_label_len = if filtered.item.description.is_some() {
        col_width.saturating_sub(2).max(4)
    } else {
        total_w.saturating_sub(indent_w + 3).max(4)
    };
    let (label_spans, label_len) = highlighted_label_spans(
        &filtered.item.label,
        &filtered.label_indices,
        max_label_len,
        base_style,
        match_style,
    );
    spans.extend(label_spans);

    let mut used = indent_w + 2 + label_len;
    if let Some(ref badge) = filtered.item.badge
        && used + 1 + badge.chars().count() < total_w
    {
        spans.push(Span::styled(
            format!(" {badge}"),
            Style::default().fg(t.dim),
        ));
        used += 1 + badge.chars().count();
    }

    if let Some(ref desc) = filtered.item.description {
        let target_col = indent_w + 2 + col_width;
        let pad = target_col.saturating_sub(used).max(2);
        if used + pad < total_w {
            spans.push(Span::raw(" ".repeat(pad)));
            used += pad;
            let rem = total_w.saturating_sub(used);
            if rem > 0 {
                let desc_text = truncate_chars(desc, rem);
                let desc_style = if is_selected {
                    Style::default().fg(t.accent)
                } else {
                    Style::default().fg(t.muted)
                };
                spans.push(Span::styled(desc_text, desc_style));
            }
        }
    }

    Line::from(spans)
}

/// Compute the exact height needed by `render_picker` so the bottom rule sits flush above the footer.
fn picker_panel_height(picker: &PickerState, max_height: u16) -> u16 {
    let desired_items = picker.filtered.len().clamp(1, PICKER_MAX_VISIBLE) as u16;
    let has_subtitle = picker.subtitle.is_some();
    let has_detail = picker
        .selected_item()
        .and_then(|f| f.item.detail.as_ref())
        .is_some();
    // Exact rows rendered by `render_picker`:
    // top_rule(1) + title(1) + [subtitle(1)] + query(1) + blank(1)
    // + items(N) + counter(1) + [blank(1) + detail(1)] + hint(1) + bottom_rule(1)
    let base_chrome = 7 + u16::from(has_subtitle);
    let detail_chrome = if has_detail { 2 } else { 0 };
    let desired = base_chrome + desired_items + detail_chrome;
    desired.min(max_height).max(6)
}

/// Render Pi's inline horizontal-rule selector panel (`/model`, `/thinking`, `/provider`, `/resume`, `/settings`, `/theme`, `/mcp`).
fn render_picker(frame: &mut Frame<'_>, area: Rect, picker: &PickerState, t: &UiTheme) {
    if area.height < 5 || area.width < 8 {
        return;
    }

    let total_w = usize::from(area.width);
    let rule = "─".repeat(total_w);
    let selected_detail = picker
        .selected_item()
        .and_then(|f| f.item.detail.as_deref());

    let show_subtitle = picker.subtitle.is_some();
    let base_chrome: u16 = 7 + u16::from(show_subtitle);
    let show_detail = selected_detail.is_some() && area.height >= base_chrome + 3;
    let chrome: u16 = base_chrome + if show_detail { 2 } else { 0 };
    let max_item_rows = usize::from(area.height.saturating_sub(chrome)).max(1);

    let mut lines: Vec<Line<'static>> = Vec::with_capacity(usize::from(area.height));

    // Top horizontal rule
    lines.push(Line::from(Span::styled(
        rule.clone(),
        Style::default().fg(t.border),
    )));

    // Header line (with scope indicator on the right for `/resume`, matching Pi!)
    if picker.kind == PickerKind::Resume {
        let scope_label = if picker.scope_all {
            "○ Current Folder | ◉ All"
        } else {
            "◉ Current Folder | ○ All"
        };
        let left = format!(" {}", picker.title);
        let pad = total_w
            .saturating_sub(left.chars().count() + scope_label.chars().count() + 1)
            .max(2);
        lines.push(Line::from(vec![
            Span::styled(
                left,
                Style::default().fg(t.text).add_modifier(Modifier::BOLD),
            ),
            Span::raw(" ".repeat(pad)),
            Span::styled(scope_label, Style::default().fg(t.accent)),
        ]));
    } else {
        lines.push(Line::from(Span::styled(
            truncate_chars(&format!(" {}", picker.title), total_w),
            Style::default().fg(t.text).add_modifier(Modifier::BOLD),
        )));
    }

    if let Some(ref sub) = picker.subtitle {
        lines.push(Line::from(Span::styled(
            truncate_chars(&format!(" {sub}"), total_w),
            Style::default().fg(t.muted),
        )));
    }

    // Search query / inline rename line (`> query`)
    if let Some((_, ref rename_buf)) = picker.renaming {
        lines.push(Line::from(vec![
            Span::styled(" Rename: ", Style::default().fg(t.accent)),
            Span::styled(rename_buf.clone(), Style::default().fg(t.text)),
            Span::styled(
                " ",
                Style::default()
                    .fg(t.text)
                    .add_modifier(Modifier::REVERSED),
            ),
        ]));
    } else {
        let qchars: Vec<char> = picker.query.chars().collect();
        let c = picker.query[..picker.cursor.min(picker.query.len())]
            .chars()
            .count()
            .min(qchars.len());
        let before: String = qchars[..c].iter().collect();
        let cur_ch: String = qchars
            .get(c)
            .map_or_else(|| " ".to_owned(), ToString::to_string);
        let after: String = if c < qchars.len() {
            qchars[c + 1..].iter().collect()
        } else {
            String::new()
        };
        lines.push(Line::from(vec![
            Span::styled("> ", Style::default().fg(t.muted)),
            Span::styled(before, Style::default().fg(t.text)),
            Span::styled(
                cur_ch,
                Style::default()
                    .fg(t.text)
                    .add_modifier(Modifier::REVERSED),
            ),
            Span::styled(after, Style::default().fg(t.text)),
        ]));
    }

    lines.push(Line::from(""));

    // Items
    if picker.filtered.is_empty() {
        let custom_query = picker.query.trim();
        let (empty_msg, empty_style) = if picker.kind == PickerKind::Resume && !picker.scope_all {
            (
                "  No sessions in current folder. Press Tab to view all.".to_owned(),
                Style::default().fg(t.dim),
            )
        } else if picker.kind == PickerKind::Handoff && !custom_query.is_empty() {
            (
                format!("  Press Enter to hand off to: {custom_query}"),
                Style::default().fg(t.accent),
            )
        } else if picker.kind == PickerKind::Provider && !custom_query.is_empty() {
            (
                format!("  Press Enter to switch to: {custom_query}"),
                Style::default().fg(t.accent),
            )
        } else {
            ("  No matches".to_owned(), Style::default().fg(t.dim))
        };
        lines.push(Line::from(Span::styled(empty_msg, empty_style)));
    } else {
        let visible_rows = picker.filtered.len().min(max_item_rows);
        let scroll = clamp_scroll(
            picker.selected,
            picker.scroll_offset,
            visible_rows,
            picker.filtered.len(),
        );
        let slice = &picker.filtered[scroll..(scroll + visible_rows).min(picker.filtered.len())];

        let max_left_col = slice
            .iter()
            .map(|f| {
                let badge_w = f.item.badge.as_ref().map_or(0, |b| b.chars().count() + 1);
                f.item.label.chars().count() + badge_w
            })
            .max()
            .unwrap_or(14)
            .clamp(10, 36);

        for (offset, filtered) in slice.iter().enumerate() {
            let abs_idx = scroll + offset;
            let is_selected = abs_idx == picker.selected;
            let mut spans: Vec<Span<'static>> = Vec::new();

            if picker.kind == PickerKind::Settings || picker.kind == PickerKind::Mcp {
                if is_selected {
                    spans.push(Span::styled("→ ", Style::default().fg(t.accent)));
                } else {
                    spans.push(Span::raw("  "));
                }
            } else {
                if is_selected {
                    spans.push(Span::styled("→ ", Style::default().fg(t.accent)));
                } else {
                    spans.push(Span::raw("  "));
                }
                if filtered.item.is_active {
                    spans.push(Span::styled("✓ ", Style::default().fg(t.success)));
                } else {
                    spans.push(Span::raw("  "));
                }
            }

            let gutter_w = if picker.kind == PickerKind::Settings || picker.kind == PickerKind::Mcp {
                2
            } else {
                4
            };

            let (base_style, match_style) = if is_selected {
                (
                    Style::default().fg(t.accent),
                    Style::default()
                        .fg(t.accent)
                        .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
                )
            } else {
                (
                    Style::default().fg(t.text),
                    Style::default()
                        .fg(t.accent)
                        .add_modifier(Modifier::BOLD),
                )
            };

            let max_label = total_w.saturating_sub(gutter_w + 2).max(4);
            let (label_spans, label_len) = highlighted_label_spans(
                &filtered.item.label,
                &filtered.label_indices,
                max_label,
                base_style,
                match_style,
            );
            spans.extend(label_spans);
            let mut used = gutter_w + label_len;

            if let Some(ref badge) = filtered.item.badge {
                let badge_len = 1 + badge.chars().count();
                if used + badge_len <= total_w {
                    spans.push(Span::styled(
                        format!(" {badge}"),
                        Style::default().fg(t.dim),
                    ));
                    used += badge_len;
                }
            }
            if filtered.item.is_active
                && picker.kind == PickerKind::Model
                && used + 10 <= total_w
            {
                spans.push(Span::styled(" · active", Style::default().fg(t.dim)));
                used += 9;
            }

            if picker.kind != PickerKind::Model
                && let Some(ref desc) = filtered.item.description
            {
                let target_col = gutter_w + max_left_col + 3;
                let pad = target_col.saturating_sub(used).max(2);
                if used + pad < total_w {
                    spans.push(Span::raw(" ".repeat(pad)));
                    used += pad;
                    let rem = total_w.saturating_sub(used);
                    let desc_style = if picker.kind == PickerKind::Settings && is_selected {
                        Style::default().fg(t.accent)
                    } else {
                        Style::default().fg(t.muted)
                    };
                    let desc_shown = truncate_chars(desc, rem);
                    let desc_len = desc_shown.chars().count();
                    spans.push(Span::styled(desc_shown, desc_style));
                    used += desc_len;
                }
                // On `/thinking`, place ` · active` cleanly AFTER description (exact Pi layout!).
                if filtered.item.is_active
                    && picker.kind == PickerKind::Thinking
                    && used + 9 <= total_w
                {
                    spans.push(Span::styled(" · active", Style::default().fg(t.dim)));
                }
            }

            lines.push(Line::from(spans));
        }
    }

    // Counter line `  (1/77)`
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
    lines.push(Line::from(Span::styled(counter, Style::default().fg(t.dim))));

    if show_detail && let Some(detail) = selected_detail {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            truncate_chars(&format!("  {detail}"), total_w),
            Style::default().fg(t.muted),
        )));
    }

    lines.push(Line::from(Span::styled(
        truncate_chars(&format!("  {}", picker.hint), total_w),
        Style::default().fg(t.dim),
    )));

    lines.push(Line::from(Span::styled(
        rule,
        Style::default().fg(t.border),
    )));

    frame.render_widget(Paragraph::new(lines), area);
}

fn approval_panel_height(req: &ApprovalRequest, total_h: u16) -> u16 {
    let detail_rows = u16::from(req.detail.is_some()) * 2;
    let opt_rows = req.options.len().max(1) as u16;
    let desired = 6 + detail_rows + opt_rows;
    desired.min(total_h.saturating_sub(6)).max(6)
}

/// Render tool approval prompts in Pi's clean inline horizontal-rule selector style (no loud popup box!).
fn render_inline_approval(
    frame: &mut Frame<'_>,
    area: Rect,
    req: &ApprovalRequest,
    selected: usize,
    t: &UiTheme,
) {
    let total_w = usize::from(area.width);
    let rule = "─".repeat(total_w);
    let mut lines = vec![
        Line::from(Span::styled(rule.clone(), Style::default().fg(t.warning))),
        Line::from(Span::styled(
            truncate_chars(&format!(" {}", req.title), total_w),
            Style::default()
                .fg(t.warning)
                .add_modifier(Modifier::BOLD),
        )),
    ];

    if let Some(ref detail) = req.detail {
        let single = detail.replace('\n', " ");
        lines.push(Line::from(Span::styled(
            truncate_chars(&format!(" {single}"), total_w),
            Style::default().fg(t.muted),
        )));
    }
    lines.push(Line::from(""));

    for (idx, opt) in req.options.iter().enumerate() {
        let is_sel = idx == selected;
        let prefix = if is_sel { "→ " } else { "  " };
        let style = if is_sel {
            Style::default().fg(t.accent).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(t.text)
        };
        lines.push(Line::from(Span::styled(
            format!(" {prefix}{}", opt.label),
            style,
        )));
    }

    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        " ↑/↓ select · Enter confirm · Escape cancel",
        Style::default().fg(t.dim),
    )));
    lines.push(Line::from(Span::styled(rule, Style::default().fg(t.warning))));
    frame.render_widget(Paragraph::new(lines), area);
}

fn dialog_panel_height(dlg: &PendingUiDialog, total_h: u16) -> u16 {
    let msg_rows = u16::from(dlg.request.message.is_some());
    let body_rows = match dlg.request.kind {
        UiDialogKind::Confirm | UiDialogKind::Input | UiDialogKind::Editor => 2,
        UiDialogKind::Select => dlg.request.options.len().clamp(1, 8) as u16,
    };
    let desired = 6 + msg_rows + body_rows;
    desired.min(total_h.saturating_sub(6)).max(6)
}

/// Render Pi extension `ctx.ui.select/confirm/input/editor` dialogs inline between horizontal rules (exact Pi style).
fn render_inline_dialog(frame: &mut Frame<'_>, area: Rect, dlg: &PendingUiDialog, t: &UiTheme) {
    let total_w = usize::from(area.width);
    let rule = "─".repeat(total_w);
    let mut lines = vec![
        Line::from(Span::styled(rule.clone(), Style::default().fg(t.border_accent))),
        Line::from(Span::styled(
            truncate_chars(&format!(" {}", dlg.request.title), total_w),
            Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
        )),
    ];

    if let Some(ref message) = dlg.request.message {
        lines.push(Line::from(Span::styled(
            truncate_chars(&format!(" {message}"), total_w),
            Style::default().fg(t.muted),
        )));
    }
    lines.push(Line::from(""));

    match dlg.request.kind {
        UiDialogKind::Confirm => {
            for (idx, label) in ["Confirm", "Cancel"].iter().enumerate() {
                let is_sel = idx == dlg.selected;
                let prefix = if is_sel { "→ " } else { "  " };
                let style = if is_sel {
                    Style::default().fg(t.accent).add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(t.text)
                };
                lines.push(Line::from(Span::styled(format!(" {prefix}{label}"), style)));
            }
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                " Enter confirm · y/n · Escape cancel",
                Style::default().fg(t.dim),
            )));
        }
        UiDialogKind::Select => {
            for (idx, opt) in dlg.request.options.iter().take(8).enumerate() {
                let is_sel = idx == dlg.selected;
                let prefix = if is_sel { "→ " } else { "  " };
                let style = if is_sel {
                    Style::default().fg(t.accent).add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(t.text)
                };
                lines.push(Line::from(Span::styled(format!(" {prefix}{opt}"), style)));
            }
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                " ↑/↓ select · Enter choose · Escape cancel",
                Style::default().fg(t.dim),
            )));
        }
        UiDialogKind::Input | UiDialogKind::Editor => {
            let shown = if dlg.text_input.is_empty() {
                dlg.request
                    .placeholder
                    .as_deref()
                    .unwrap_or("")
                    .to_owned()
            } else {
                dlg.text_input.clone()
            };
            lines.push(Line::from(vec![
                Span::styled(" > ", Style::default().fg(t.accent)),
                Span::styled(
                    shown,
                    Style::default().fg(if dlg.text_input.is_empty() {
                        t.dim
                    } else {
                        t.text
                    }),
                ),
                Span::styled(
                    " ",
                    Style::default()
                        .fg(t.text)
                        .add_modifier(Modifier::REVERSED),
                ),
            ]));
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                " Enter submit · Escape cancel",
                Style::default().fg(t.dim),
            )));
        }
    }

    lines.push(Line::from(Span::styled(
        rule,
        Style::default().fg(t.border_accent),
    )));
    frame.render_widget(Paragraph::new(lines), area);
}

/// Render Pi's exact 2-line footer (+ optional 3rd line for extension status badges):
/// Line 1: `/path/to/cwd (git-branch)` [+ ` · session-name`]
/// Line 2: `↑26k ↓560 R20k $0.029 2.9%/872k (auto)`   ...   `(provider) model • thinking`
fn render_footer(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let t = &state.theme;
    let total_w = usize::from(area.width);
    let dim_style = Style::default().fg(t.dim);

    // Line 1: `<cwd> (<branch>)`
    let cwd_display = format_cwd_display(&state.cwd);
    let mut header_line = match &state.git_branch {
        Some(b) => format!("{cwd_display} ({b})"),
        None => cwd_display,
    };
    if let Some(ref name) = state.session_name
        && !name.is_empty()
    {
        header_line.push_str(" · ");
        header_line.push_str(name);
    }
    let first_line = Line::from(Span::styled(truncate_chars(&header_line, total_w), dim_style));

    // Line 2: left = token/cost/context stats, right = `(<provider>) <model> • <thinking>`
    let left_stats = format_footer_stats(state);
    let right_model = format_footer_model(state);

    let left_w = left_stats.chars().count();
    let right_w = right_model.chars().count();
    let second_line = if left_w + right_w + 2 <= total_w {
        let gap = total_w - left_w - right_w;
        Line::from(vec![
            Span::styled(left_stats, dim_style),
            Span::raw(" ".repeat(gap)),
            Span::styled(right_model, dim_style),
        ])
    } else if right_w < total_w {
        let max_left = total_w.saturating_sub(right_w + 2);
        Line::from(vec![
            Span::styled(truncate_chars(&left_stats, max_left), dim_style),
            Span::raw("  "),
            Span::styled(right_model, dim_style),
        ])
    } else {
        Line::from(Span::styled(truncate_chars(&right_model, total_w), dim_style))
    };

    let mut lines = vec![first_line, second_line];

    // Optional line 3: extension status badges (parse ANSI SGR into styled Ratatui spans so column widths never drift)
    if !state.status_badges.is_empty() && area.height >= 3 {
        let mut spans = vec![Span::raw(" ")];
        for (i, badge) in state.status_badges.values().enumerate() {
            if i > 0 {
                spans.push(Span::raw("  "));
            }
            spans.extend(parse_ansi_spans(badge, t.success));
        }
        lines.push(Line::from(spans));
    }

    frame.render_widget(Paragraph::new(lines), area);
}

fn format_cwd_display(cwd: &Path) -> String {
    let full = cwd.to_string_lossy();
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
        && let Some(rest) = full.strip_prefix(&home)
    {
        return format!("~{rest}");
    }
    full.into_owned()
}

fn format_footer_stats(state: &AppState) -> String {
    let tel = &state.telemetry;
    let mut parts: Vec<String> = Vec::new();
    if tel.has_usage {
        if tel.total_input > 0 {
            parts.push(format!("↑{}", format_token_count(tel.total_input)));
        }
        if tel.total_output > 0 {
            parts.push(format!("↓{}", format_token_count(tel.total_output)));
        }
        if tel.total_cache_read > 0 {
            parts.push(format!("R{}", format_token_count(tel.total_cache_read)));
            let denom = tel.total_input + tel.total_cache_read;
            if denom > 0 {
                let hit_pct = (tel.total_cache_read as f64 / denom as f64) * 100.0;
                parts.push(format!("CH{hit_pct:.1}%"));
            }
        }
        if tel.total_cost_usd > 0.0 {
            parts.push(format!("${:.3}", tel.total_cost_usd));
        }
    }

    let auto_tag = if state.auto_compact { " (auto)" } else { "" };
    if let Some(win) = tel.context_window
        && win > 0
    {
        let pct = (tel.last_context_tokens as f64 / win as f64) * 100.0;
        parts.push(format!("{pct:.1}%/{}{auto_tag}", format_token_count(win)));
    } else if !tel.has_usage {
        parts.push(format!("0.0%{auto_tag}"));
    }

    parts.join(" ")
}

fn format_footer_model(state: &AppState) -> String {
    let (display_provider, display_model): (String, &str) = match state.model.as_deref() {
        Some(m) if state.provider == "auto" => match m.split_once(':') {
            Some((child_prov, child_model)) => {
                let short_model = child_model
                    .split_once('/')
                    .map_or(child_model, |(_, id)| id);
                (format!("auto:{child_prov}"), short_model)
            }
            None => (state.provider.clone(), m),
        },
        Some(m) => match m.split_once('/') {
            Some((sub_prov, model_id)) => {
                // When running on the native `pi` driver, show Pi's own model provider e.g. `(ai-router) gpt-6.1-sol`.
                // When running on another harness (claude/codex/gemini/etc.), show the harness name e.g. `(claude) sonnet`.
                if state.provider == "pi" {
                    (sub_prov.to_owned(), model_id)
                } else {
                    (state.provider.clone(), model_id)
                }
            }
            None => (state.provider.clone(), m),
        },
        None => (state.provider.clone(), "default"),
    };

    if state.thinking_level == loomd_core::ThinkingLevel::Off {
        format!("({display_provider}) {display_model}")
    } else {
        format!(
            "({display_provider}) {display_model} • {}",
            state.thinking_level.as_str()
        )
    }
}

/// Pad a full-width background line to `width` columns so tinted blocks span edge-to-edge like Pi.
fn padded_bg_line(text: &str, width: usize, style: Style) -> Line<'static> {
    let char_w = text.chars().count();
    let padded = if char_w < width {
        format!("{text}{}", " ".repeat(width - char_w))
    } else {
        truncate_chars(text, width)
    };
    Line::from(Span::styled(padded, style))
}

fn padded_bg_spans(mut spans: Vec<Span<'static>>, width: usize, bg: Color) -> Line<'static> {
    let used: usize = spans.iter().map(|s| s.content.chars().count()).sum();
    if used < width {
        spans.push(Span::styled(
            " ".repeat(width - used),
            Style::default().bg(bg),
        ));
    }
    Line::from(spans)
}

fn wrap_plain(text: &str, max_width: usize) -> Vec<String> {
    let w = max_width.max(1);
    if text.is_empty() {
        return vec![String::new()];
    }
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= w {
        return vec![text.to_owned()];
    }
    let mut out = Vec::new();
    let mut start = 0;
    while start < chars.len() {
        let end = (start + w).min(chars.len());
        if end < chars.len() {
            // Try word boundary within last third
            let mut break_at = end;
            for idx in (start + (w / 2)..end).rev() {
                if chars[idx].is_whitespace() {
                    break_at = idx;
                    break;
                }
            }
            out.push(chars[start..break_at].iter().collect());
            start = if break_at < end {
                break_at + 1
            } else {
                break_at
            };
        } else {
            out.push(chars[start..end].iter().collect());
            break;
        }
    }
    out
}

fn wrap_styled_lines(input: Vec<Line<'static>>, width: usize) -> Vec<Line<'static>> {
    let w = width.max(1);
    let mut out = Vec::with_capacity(input.len());
    for line in input {
        if line.width() <= w {
            out.push(line);
            continue;
        }
        // Simple character-safe wrap preserving span styles
        let mut cur_spans: Vec<Span<'static>> = Vec::new();
        let mut cur_len = 0usize;
        for span in line.spans {
            let style = span.style;
            let mut chunk = String::new();
            for ch in span.content.chars() {
                if cur_len >= w {
                    if !chunk.is_empty() {
                        cur_spans.push(Span::styled(std::mem::take(&mut chunk), style));
                    }
                    out.push(Line::from(std::mem::take(&mut cur_spans)));
                    cur_spans.push(Span::raw(" "));
                    cur_len = 1;
                }
                chunk.push(ch);
                cur_len += 1;
            }
            if !chunk.is_empty() {
                cur_spans.push(Span::styled(chunk, style));
            }
        }
        if !cur_spans.is_empty() {
            out.push(Line::from(cur_spans));
        }
    }
    out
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

/// Parse an ANSI SGR-styled string (such as Pi extension `setStatus` or `setWidget` output)
/// into proper Ratatui `Span`s so extension colors render faithfully without corrupting terminal widths.
fn parse_ansi_spans(input: &str, default_fg: Color) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut buf = String::new();
    let mut style = Style::default().fg(default_fg);
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            // Find CSI terminator (0x40..=0x7E)
            let mut j = i + 2;
            while j < bytes.len() && !(0x40..=0x7e).contains(&bytes[j]) {
                j += 1;
            }
            if j < bytes.len() {
                if !buf.is_empty() {
                    spans.push(Span::styled(std::mem::take(&mut buf), style));
                }
                if bytes[j] == b'm' {
                    let params = &input[i + 2..j];
                    apply_sgr_params(params, &mut style, default_fg);
                }
                i = j + 1;
                continue;
            }
        }
        if let Some(ch) = input[i..].chars().next() {
            if !ch.is_control() {
                buf.push(ch);
            }
            i += ch.len_utf8();
        } else {
            break;
        }
    }

    if !buf.is_empty() {
        spans.push(Span::styled(buf, style));
    }
    spans
}

fn apply_sgr_params(params: &str, style: &mut Style, default_fg: Color) {
    let codes: Vec<u16> = if params.is_empty() {
        vec![0]
    } else {
        params
            .split(';')
            .map(|p| p.parse::<u16>().unwrap_or(0))
            .collect()
    };
    let mut idx = 0;
    while idx < codes.len() {
        match codes[idx] {
            0 => *style = Style::default().fg(default_fg),
            1 => *style = style.add_modifier(Modifier::BOLD),
            2 => *style = style.add_modifier(Modifier::DIM),
            3 => *style = style.add_modifier(Modifier::ITALIC),
            4 => *style = style.add_modifier(Modifier::UNDERLINED),
            7 => *style = style.add_modifier(Modifier::REVERSED),
            22 => *style = style.remove_modifier(Modifier::BOLD | Modifier::DIM),
            23 => *style = style.remove_modifier(Modifier::ITALIC),
            24 => *style = style.remove_modifier(Modifier::UNDERLINED),
            27 => *style = style.remove_modifier(Modifier::REVERSED),
            30 => *style = style.fg(Color::Black),
            31 => *style = style.fg(Color::Red),
            32 => *style = style.fg(Color::Green),
            33 => *style = style.fg(Color::Yellow),
            34 => *style = style.fg(Color::Blue),
            35 => *style = style.fg(Color::Magenta),
            36 => *style = style.fg(Color::Cyan),
            37 => *style = style.fg(Color::Gray),
            39 => *style = style.fg(default_fg),
            90 => *style = style.fg(Color::DarkGray),
            91 => *style = style.fg(Color::LightRed),
            92 => *style = style.fg(Color::LightGreen),
            93 => *style = style.fg(Color::LightYellow),
            94 => *style = style.fg(Color::LightBlue),
            95 => *style = style.fg(Color::LightMagenta),
            96 => *style = style.fg(Color::LightCyan),
            97 => *style = style.fg(Color::White),
            38 if idx + 2 < codes.len() && codes[idx + 1] == 5 => {
                *style = style.fg(Color::Indexed(codes[idx + 2] as u8));
                idx += 2;
            }
            38 if idx + 4 < codes.len() && codes[idx + 1] == 2 => {
                *style = style.fg(Color::Rgb(
                    codes[idx + 2] as u8,
                    codes[idx + 3] as u8,
                    codes[idx + 4] as u8,
                ));
                idx += 4;
            }
            48 if idx + 2 < codes.len() && codes[idx + 1] == 5 => {
                *style = style.bg(Color::Indexed(codes[idx + 2] as u8));
                idx += 2;
            }
            48 if idx + 4 < codes.len() && codes[idx + 1] == 2 => {
                *style = style.bg(Color::Rgb(
                    codes[idx + 2] as u8,
                    codes[idx + 3] as u8,
                    codes[idx + 4] as u8,
                ));
                idx += 4;
            }
            49 => *style = style.bg(Color::Reset),
            _ => {}
        }
        idx += 1;
    }
}
