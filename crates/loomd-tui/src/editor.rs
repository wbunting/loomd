//! Pi-style auto-expanding, scrollable multiline prompt editor layout & rendering.

use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use crate::theme::UiTheme;

/// Horizontal padding inside the editor on both left and right edges (matches Pi's `paddingX = 1`).
pub const EDITOR_PADDING_X: usize = 1;
/// Minimum cap for visible editor lines when computing Pi's 30%-of-terminal ceiling.
pub const EDITOR_MIN_MAX_VISIBLE_LINES: usize = 5;
/// Tab display width in terminal cells.
const TAB_WIDTH: usize = 4;

/// A single wrapped visual line inside the prompt composer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisualLine {
    /// Start byte offset in the source input string.
    pub byte_start: usize,
    /// End byte offset in the source input string (exclusive; excludes trailing `'\n'`).
    pub byte_end: usize,
    /// Display width in terminal columns.
    pub display_width: usize,
    /// True if this is the final visual line of its logical (`'\n'`-delimited) line.
    pub is_last_in_logical_line: bool,
}

/// Complete visual layout of the prompt input for a given content width.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorLayout {
    pub lines: Vec<VisualLine>,
    pub cursor_row: usize,
    pub cursor_col: usize,
    pub content_width: usize,
}

/// Computed scroll window for rendering the prompt composer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EditorViewport {
    /// Index of the first visible visual line.
    pub scroll_offset: usize,
    /// Number of visible text rows (between `1` and `max_visible_lines`).
    pub visible_lines: usize,
    /// Number of visual lines scrolled off above the viewport.
    pub lines_above: usize,
    /// Number of visual lines scrolled off below the viewport.
    pub lines_below: usize,
}

/// Display width of a single character in terminal cells, matching Ratatui's own width rules.
#[must_use]
pub fn char_display_width(c: char) -> usize {
    if c == '\t' {
        return TAB_WIDTH;
    }
    let mut buf = [0u8; 4];
    let s: &str = c.encode_utf8(&mut buf);
    Span::raw(s).width()
}

/// Display width of a string slice in terminal cells (with tabs expanded to `TAB_WIDTH` spaces).
#[must_use]
pub fn str_display_width(s: &str) -> usize {
    s.chars().map(char_display_width).sum()
}

/// Compute usable text column width inside a composer area of `area_width` cells.
#[must_use]
pub fn content_width(area_width: u16) -> usize {
    usize::from(area_width)
        .saturating_sub(EDITOR_PADDING_X * 2)
        .max(1)
}

/// Compute Pi's maximum visible text lines for the composer:
/// `max(5, floor(terminal_height * 0.30))`, clamped to `available_height - 2` (for top/bottom borders).
#[must_use]
pub fn max_visible_lines(terminal_height: u16, available_height: u16) -> usize {
    let pi_cap = (usize::from(terminal_height) * 30 / 100).max(EDITOR_MIN_MAX_VISIBLE_LINES);
    let max_fit = usize::from(available_height.saturating_sub(2)).max(1);
    pi_cap.min(max_fit)
}

/// Word-wrap (with character-level fallback for overlong unbroken tokens like paths/URLs)
/// a prompt string into visual lines and map the byte `cursor` to `(cursor_row, cursor_col)`.
#[must_use]
pub fn layout_text(input: &str, cursor: usize, content_width: usize) -> EditorLayout {
    let width = content_width.max(1);
    let clamped_cursor = input.floor_char_boundary(cursor.min(input.len()));

    let mut lines: Vec<VisualLine> = Vec::new();
    let mut log_start = 0;
    for (idx, ch) in input.char_indices() {
        if ch == '\n' {
            wrap_logical_line(input, log_start, idx, width, &mut lines);
            log_start = idx + 1;
        }
    }
    wrap_logical_line(input, log_start, input.len(), width, &mut lines);

    if lines.is_empty() {
        lines.push(VisualLine {
            byte_start: 0,
            byte_end: 0,
            display_width: 0,
            is_last_in_logical_line: true,
        });
    }

    let (cursor_row, cursor_col) = locate_cursor(input, clamped_cursor, &lines);

    EditorLayout {
        lines,
        cursor_row,
        cursor_col,
        content_width: width,
    }
}

fn wrap_logical_line(
    input: &str,
    log_start: usize,
    log_end: usize,
    max_width: usize,
    out: &mut Vec<VisualLine>,
) {
    if log_start == log_end {
        out.push(VisualLine {
            byte_start: log_start,
            byte_end: log_end,
            display_width: 0,
            is_last_in_logical_line: true,
        });
        return;
    }

    let slice = &input[log_start..log_end];
    let mut cur_start = log_start;
    let mut cur_end = log_start;
    let mut cur_width = 0usize;

    let mut pos = 0usize;
    while pos < slice.len() {
        let first_ch = slice[pos..].chars().next().expect("non-empty remainder");
        let is_ws = first_ch.is_whitespace();
        let mut tok_rel_end = pos + first_ch.len_utf8();
        for (off, ch) in slice[tok_rel_end..].char_indices() {
            if ch.is_whitespace() != is_ws {
                break;
            }
            tok_rel_end = pos + first_ch.len_utf8() + off + ch.len_utf8();
        }

        let tok_start = log_start + pos;
        let tok_end = log_start + tok_rel_end;
        let tok_str = &input[tok_start..tok_end];

        if is_ws {
            for (rel_idx, ch) in tok_str.char_indices() {
                let abs_idx = tok_start + rel_idx;
                let w = char_display_width(ch);
                if cur_width > 0 && cur_width + w > max_width {
                    out.push(VisualLine {
                        byte_start: cur_start,
                        byte_end: cur_end,
                        display_width: cur_width,
                        is_last_in_logical_line: false,
                    });
                    cur_start = abs_idx;
                    cur_width = 0;
                }
                cur_end = abs_idx + ch.len_utf8();
                cur_width += w;
            }
        } else {
            let word_width = str_display_width(tok_str);
            if cur_width + word_width <= max_width {
                cur_end = tok_end;
                cur_width += word_width;
            } else if word_width <= max_width {
                if cur_width > 0 {
                    out.push(VisualLine {
                        byte_start: cur_start,
                        byte_end: cur_end,
                        display_width: cur_width,
                        is_last_in_logical_line: false,
                    });
                    cur_start = tok_start;
                }
                cur_end = tok_end;
                cur_width = word_width;
            } else {
                // Overlong token (e.g. long file path or URL): start on a clean line if current
                // line already has content so typing doesn't jump backwards, then hard-wrap chars.
                if cur_width > 0 {
                    out.push(VisualLine {
                        byte_start: cur_start,
                        byte_end: cur_end,
                        display_width: cur_width,
                        is_last_in_logical_line: false,
                    });
                    cur_start = tok_start;
                    cur_end = tok_start;
                    cur_width = 0;
                }
                for (rel_idx, ch) in tok_str.char_indices() {
                    let abs_idx = tok_start + rel_idx;
                    let w = char_display_width(ch);
                    if cur_width > 0 && cur_width + w > max_width {
                        out.push(VisualLine {
                            byte_start: cur_start,
                            byte_end: cur_end,
                            display_width: cur_width,
                            is_last_in_logical_line: false,
                        });
                        cur_start = abs_idx;
                        cur_width = 0;
                    }
                    cur_end = abs_idx + ch.len_utf8();
                    cur_width += w;
                }
            }
        }

        pos = tok_rel_end;
    }

    out.push(VisualLine {
        byte_start: cur_start,
        byte_end: cur_end,
        display_width: cur_width,
        is_last_in_logical_line: true,
    });
}

fn locate_cursor(input: &str, cursor: usize, lines: &[VisualLine]) -> (usize, usize) {
    for (row, vl) in lines.iter().enumerate() {
        let owns = if vl.is_last_in_logical_line {
            cursor >= vl.byte_start && cursor <= vl.byte_end
        } else {
            cursor >= vl.byte_start && cursor < vl.byte_end
        };
        if owns {
            let col = str_display_width(&input[vl.byte_start..cursor]);
            return (row, col);
        }
    }
    let last_idx = lines.len().saturating_sub(1);
    let col = lines.get(last_idx).map_or(0, |vl| vl.display_width);
    (last_idx, col)
}

/// Find the byte offset in `vl` closest to `target_col` display columns.
/// For non-final wrapped lines, caps at the last character start so the cursor stays on `vl`
/// rather than landing on the start of the following wrapped line.
#[must_use]
pub fn byte_offset_for_col(input: &str, vl: &VisualLine, target_col: usize) -> usize {
    let slice = &input[vl.byte_start..vl.byte_end];
    if slice.is_empty() {
        return vl.byte_start;
    }

    let mut width = 0usize;
    let mut last_char_start = vl.byte_start;
    for (rel_idx, ch) in slice.char_indices() {
        let abs_idx = vl.byte_start + rel_idx;
        if width >= target_col {
            return abs_idx;
        }
        last_char_start = abs_idx;
        width += char_display_width(ch);
    }

    if vl.is_last_in_logical_line {
        vl.byte_end
    } else {
        last_char_start
    }
}

/// Compute the visible viewport slice and overflow counts (`lines_above` / `lines_below`),
/// keeping the active cursor row inside the visible window.
#[must_use]
pub fn compute_viewport(
    layout: &EditorLayout,
    current_scroll: usize,
    max_visible: usize,
) -> EditorViewport {
    let total = layout.lines.len().max(1);
    let visible_lines = total.min(max_visible.max(1)).max(1);

    let mut scroll = current_scroll;
    if layout.cursor_row < scroll {
        scroll = layout.cursor_row;
    } else if layout.cursor_row >= scroll + visible_lines {
        scroll = layout.cursor_row + 1 - visible_lines;
    }

    let max_scroll = total.saturating_sub(visible_lines);
    scroll = scroll.min(max_scroll);

    let lines_above = scroll;
    let lines_below = total.saturating_sub(scroll + visible_lines);

    EditorViewport {
        scroll_offset: scroll,
        visible_lines,
        lines_above,
        lines_below,
    }
}

/// Build a Pi-style full-width horizontal rule (`───...───`) with an optional left-aligned
/// badge (e.g. ` ⠋ Working `) and/or centered overflow indicator (e.g. ` ↑ 5 more ` or ` ↓ 3 more `).
#[must_use]
pub fn build_horizontal_border_with_badge(
    width: usize,
    left_badge: Option<&str>,
    indicator: Option<&str>,
    border_style: Style,
    indicator_style: Style,
) -> Line<'static> {
    if width == 0 {
        return Line::from("");
    }
    let Some(badge) = left_badge else {
        return build_horizontal_border(width, indicator, border_style, indicator_style);
    };

    let badge_w = str_display_width(badge);
    let prefix_w = usize::from(width > badge_w);
    if width <= prefix_w + badge_w {
        let clipped: String = badge.trim().chars().take(width).collect();
        return Line::from(Span::styled(clipped, indicator_style));
    }

    let mut spans = Vec::with_capacity(5);
    if prefix_w > 0 {
        spans.push(Span::styled("─".repeat(prefix_w), border_style));
    }
    spans.push(Span::styled(badge.to_owned(), indicator_style));
    let used = prefix_w + badge_w;
    let remaining_w = width - used;

    if let Some(label) = indicator {
        let label_w = str_display_width(label);
        if remaining_w >= label_w + 2 {
            let ideal_start = width.saturating_sub(label_w) / 2;
            let gap_before = ideal_start
                .saturating_sub(used)
                .max(1)
                .min(remaining_w - label_w - 1);
            let gap_after = remaining_w - gap_before - label_w;
            spans.push(Span::styled("─".repeat(gap_before), border_style));
            spans.push(Span::styled(label.to_owned(), indicator_style));
            spans.push(Span::styled("─".repeat(gap_after), border_style));
            return Line::from(spans);
        }
    }

    spans.push(Span::styled("─".repeat(remaining_w), border_style));
    Line::from(spans)
}

/// Build a Pi-style full-width horizontal rule (`───...───`) with an optional centered
/// overflow indicator (e.g. ` ↑ 5 more ` or ` ↓ 3 more `).
#[must_use]
pub fn build_horizontal_border(
    width: usize,
    indicator: Option<&str>,
    border_style: Style,
    indicator_style: Style,
) -> Line<'static> {
    if width == 0 {
        return Line::from("");
    }
    let Some(label) = indicator else {
        return Line::from(Span::styled("─".repeat(width), border_style));
    };

    let label_w = str_display_width(label);
    if width <= label_w {
        let trimmed = label.trim();
        let clipped: String = trimmed.chars().take(width).collect();
        return Line::from(Span::styled(clipped, indicator_style));
    }

    let remaining = width - label_w;
    let left_len = remaining / 2;
    let right_len = remaining - left_len;

    let mut spans = Vec::with_capacity(3);
    if left_len > 0 {
        spans.push(Span::styled("─".repeat(left_len), border_style));
    }
    spans.push(Span::styled(label.to_owned(), indicator_style));
    if right_len > 0 {
        spans.push(Span::styled("─".repeat(right_len), border_style));
    }
    Line::from(spans)
}

/// Render the Pi-style chat composer (top/bottom horizontal rules with optional `Working`
/// badge and `↑ N more` / `↓ N more` overflow indicators, padded wrapped lines, and cursor).
#[allow(clippy::too_many_arguments)]
pub fn render_composer(
    frame: &mut Frame<'_>,
    area: Rect,
    input: &str,
    layout: &EditorLayout,
    viewport: EditorViewport,
    theme: &UiTheme,
    top_badge: Option<&str>,
    show_cursor: bool,
) {
    if area.height == 0 || area.width == 0 {
        return;
    }

    let width = usize::from(area.width);
    let border_style = Style::default().fg(theme.border);
    let indicator_style = Style::default().fg(theme.border);
    let text_style = Style::default().fg(theme.text);

    let mut lines: Vec<Line<'static>> = Vec::with_capacity(usize::from(area.height));

    // Top border with optional left-aligned working badge and centered `↑ N more` indicator.
    let top_label = (viewport.lines_above > 0).then(|| format!(" ↑ {} more ", viewport.lines_above));
    lines.push(build_horizontal_border_with_badge(
        width,
        top_badge,
        top_label.as_deref(),
        border_style,
        indicator_style,
    ));

    // Visible content lines.
    let content_rows = usize::from(area.height.saturating_sub(2));
    let pad_x = EDITOR_PADDING_X.min(width.saturating_sub(1));
    let left_pad = " ".repeat(pad_x);

    for row_idx in 0..content_rows {
        if let Some(vl) = layout.lines.get(viewport.scroll_offset + row_idx) {
            let raw = &input[vl.byte_start..vl.byte_end];
            let rendered = if raw.contains('\t') {
                raw.replace('\t', "    ")
            } else {
                raw.to_owned()
            };
            lines.push(Line::from(vec![
                Span::raw(left_pad.clone()),
                Span::styled(rendered, text_style),
            ]));
        } else {
            lines.push(Line::from(""));
        }
    }

    // Bottom border with optional `↓ N more` indicator.
    if area.height >= 2 {
        let bottom_label =
            (viewport.lines_below > 0).then(|| format!(" ↓ {} more ", viewport.lines_below));
        lines.push(build_horizontal_border(
            width,
            bottom_label.as_deref(),
            border_style,
            indicator_style,
        ));
    }

    frame.render_widget(Paragraph::new(lines), area);

    if show_cursor && area.height >= 3 && area.width >= 2 {
        let rel_row = layout.cursor_row.saturating_sub(viewport.scroll_offset);
        if rel_row < content_rows {
            let cursor_x = (area.x + pad_x as u16 + layout.cursor_col as u16)
                .min(area.x + area.width.saturating_sub(1));
            let cursor_y = area.y + 1 + rel_row as u16;
            frame.set_cursor_position((cursor_x, cursor_y));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_input_has_single_visual_line_and_origin_cursor() {
        let layout = layout_text("", 0, 40);
        assert_eq!(layout.lines.len(), 1);
        assert_eq!(layout.cursor_row, 0);
        assert_eq!(layout.cursor_col, 0);
    }

    #[test]
    fn wraps_long_path_and_words_without_clipping() {
        let input = "/home/will/dl/screenshots/screenshot-2026-11-29_22-17-07-349592.png that is a tailnet service on this host";
        let layout = layout_text(input, input.len(), 40);
        assert!(layout.lines.len() >= 3);
        for vl in &layout.lines {
            assert!(vl.display_width <= 40, "line exceeded width: {vl:?}");
        }
        // Reconstructing text from visual lines preserves every byte.
        let rejoined: String = layout
            .lines
            .iter()
            .map(|vl| &input[vl.byte_start..vl.byte_end])
            .collect();
        assert_eq!(rejoined, input);
        assert_eq!(layout.cursor_row, layout.lines.len() - 1);
    }

    #[test]
    fn maps_cursor_across_explicit_newlines_and_wrapped_lines() {
        let input = "hello world\nsecond line\n";
        let layout = layout_text(input, input.len(), 8);
        // "hello " (0..6), "world" (6..11), "second " (12..19), "line" (19..23), "" (24..24)
        assert_eq!(layout.lines.len(), 5);
        assert_eq!(layout.cursor_row, 4);
        assert_eq!(layout.cursor_col, 0);

        // Cursor right at start of "world" belongs to row 1 col 0, not end of row 0.
        let at_world = layout_text(input, 6, 8);
        assert_eq!((at_world.cursor_row, at_world.cursor_col), (1, 0));

        // Cursor right before '\n' belongs to row 1 col 5.
        let end_world = layout_text(input, 11, 8);
        assert_eq!((end_world.cursor_row, end_world.cursor_col), (1, 5));
    }

    #[test]
    fn viewport_expands_up_to_max_and_tracks_above_and_below_counts() {
        let input = (1..=12)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");

        // Cursor at end (row 11) with max 7 visible lines -> 5 hidden above, 0 below.
        let layout_end = layout_text(&input, input.len(), 40);
        let vp_end = compute_viewport(&layout_end, 0, 7);
        assert_eq!(vp_end.visible_lines, 7);
        assert_eq!(vp_end.scroll_offset, 5);
        assert_eq!(vp_end.lines_above, 5);
        assert_eq!(vp_end.lines_below, 0);

        // Cursor moves up to row 3 -> scrolls up so 3 above, 2 below.
        let pos_line4 = input.find("line 4").unwrap();
        let layout_mid = layout_text(&input, pos_line4, 40);
        let vp_mid = compute_viewport(&layout_mid, vp_end.scroll_offset, 7);
        assert_eq!(vp_mid.scroll_offset, 3);
        assert_eq!(vp_mid.lines_above, 3);
        assert_eq!(vp_mid.lines_below, 2);

        // Cursor at start (row 0) -> 0 above, 5 below.
        let layout_top = layout_text(&input, 0, 40);
        let vp_top = compute_viewport(&layout_top, vp_mid.scroll_offset, 7);
        assert_eq!(vp_top.scroll_offset, 0);
        assert_eq!(vp_top.lines_above, 0);
        assert_eq!(vp_top.lines_below, 5);
    }

    #[test]
    fn horizontal_border_centers_more_indicator_to_exact_width() {
        let line = build_horizontal_border(30, Some(" ↑ 5 more "), Style::default(), Style::default());
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(str_display_width(&text), 30);
        assert_eq!(text, "────────── ↑ 5 more ──────────");
    }

    #[test]
    fn byte_offset_for_col_stays_on_wrapped_line() {
        let input = "hello world";
        let layout = layout_text(input, 0, 8);
        assert_eq!(layout.lines.len(), 2);
        // Requesting col 99 on wrapped row 0 ("hello ") must stay within row 0 (< byte 6).
        let off = byte_offset_for_col(input, &layout.lines[0], 99);
        assert!(off < layout.lines[0].byte_end);
        let check = layout_text(input, off, 8);
        assert_eq!(check.cursor_row, 0);
    }
}
