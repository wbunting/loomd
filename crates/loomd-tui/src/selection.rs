use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;

/// How long the upper-right ` Copied! ` indicator remains visible after copying text.
pub const COPIED_BADGE_DURATION: Duration = Duration::from_millis(1800);

/// Maximum interval between consecutive clicks on the same cell for double/triple-click selection.
const MULTI_CLICK_WINDOW: Duration = Duration::from_millis(400);

/// Maximum byte length sent via OSC 52 so escape payloads stay within terminal limits.
const OSC52_MAX_BYTES: usize = 100_000;

/// Label displayed in the upper-right corner after text is copied.
pub const COPIED_BADGE_LABEL: &str = " Copied! ";

/// 0-based terminal screen coordinates (column, row).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenPos {
    pub col: u16,
    pub row: u16,
}

/// Active or completed mouse text selection bounded to a rectangular region.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextSelection {
    pub bounds: Rect,
    pub anchor: ScreenPos,
    pub focus: ScreenPos,
    pub dragging: bool,
    pub has_moved: bool,
}

impl TextSelection {
    /// Returns `true` when the selection should be visibly highlighted on screen.
    #[must_use]
    pub fn is_visible(&self) -> bool {
        self.has_moved || self.anchor != self.focus
    }

    /// Returns `(start, end)` normalized in reading order (`(row, col)`).
    #[must_use]
    pub fn ordered_range(&self) -> (ScreenPos, ScreenPos) {
        if (self.anchor.row, self.anchor.col) <= (self.focus.row, self.focus.col) {
            (self.anchor, self.focus)
        } else {
            (self.focus, self.anchor)
        }
    }

    /// Returns `true` if the given screen cell falls inside this visible selection.
    #[must_use]
    pub fn contains(&self, col: u16, row: u16) -> bool {
        if !self.is_visible() {
            return false;
        }
        if col < self.bounds.left()
            || col >= self.bounds.right()
            || row < self.bounds.top()
            || row >= self.bounds.bottom()
        {
            return false;
        }
        let (start, end) = self.ordered_range();
        if start.row == end.row {
            row == start.row && col >= start.col && col <= end.col
        } else if row == start.row {
            col >= start.col
        } else if row == end.row {
            col <= end.col
        } else {
            row > start.row && row < end.row
        }
    }
}

/// Recent left-click metadata used to detect double- and triple-click selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClickRecord {
    pub at: Instant,
    pub pos: ScreenPos,
    pub count: u8,
}

/// Snapshot of the last rendered frame (captured before selection highlight and `Copied!` overlay),
/// along with pane rectangles so drags inside bordered panels exclude box borders.
#[derive(Debug, Clone, Default)]
pub struct ScreenSnapshot {
    pub area: Rect,
    pub transcript_outer: Rect,
    pub transcript_inner: Rect,
    pub composer_outer: Option<Rect>,
    pub composer_inner: Option<Rect>,
    pub modal_outer: Option<Rect>,
    pub modal_inner: Option<Rect>,
    pub buffer: Buffer,
}

impl ScreenSnapshot {
    /// Resolve the selection clipping region for a mouse press at `(col, row)` and clamp the
    /// starting position into that region.
    #[must_use]
    pub fn resolve_bounds_and_pos(&self, col: u16, row: u16) -> Option<(Rect, ScreenPos)> {
        if self.area.width == 0 || self.area.height == 0 {
            return None;
        }

        if let (Some(outer), Some(inner)) = (self.modal_outer, self.modal_inner)
            && inner.width > 0
            && inner.height > 0
            && col >= outer.left()
            && col < outer.right()
            && row >= inner.top()
            && row < inner.bottom()
        {
            return Some((inner, clamp_pos(inner, col, row)));
        }

        if self.transcript_inner.width > 0
            && self.transcript_inner.height > 0
            && col >= self.transcript_outer.left()
            && col < self.transcript_outer.right()
            && row >= self.transcript_inner.top()
            && row < self.transcript_inner.bottom()
        {
            return Some((
                self.transcript_inner,
                clamp_pos(self.transcript_inner, col, row),
            ));
        }

        if let (Some(outer), Some(inner)) = (self.composer_outer, self.composer_inner)
            && inner.width > 0
            && inner.height > 0
            && col >= outer.left()
            && col < outer.right()
            && row >= inner.top()
            && row < inner.bottom()
        {
            return Some((inner, clamp_pos(inner, col, row)));
        }

        Some((self.area, clamp_pos(self.area, col, row)))
    }

    /// Compute the next click count (`1`, `2`, or `3`) for a press at `pos` and timestamp `now`.
    #[must_use]
    pub fn next_click_count(last: Option<ClickRecord>, pos: ScreenPos, now: Instant) -> u8 {
        match last {
            Some(prev)
                if prev.pos == pos && now.saturating_duration_since(prev.at) <= MULTI_CLICK_WINDOW =>
            {
                (prev.count % 3) + 1
            }
            _ => 1,
        }
    }

    /// Expand a screen position to word boundaries on its row within `bounds` (double-click).
    #[must_use]
    pub fn word_bounds_at(&self, bounds: Rect, pos: ScreenPos) -> (ScreenPos, ScreenPos) {
        let buf_area = *self.buffer.area();
        let min_x = bounds.left().max(buf_area.left());
        let max_x = bounds.right().min(buf_area.right());
        let min_y = bounds.top().max(buf_area.top());
        let max_y = bounds.bottom().min(buf_area.bottom());
        if min_x >= max_x || min_y >= max_y {
            return (pos, pos);
        }

        let y = pos.row.clamp(min_y, max_y - 1);
        let x = pos.col.clamp(min_x, max_x - 1);
        let target_class = symbol_word_class(self.buffer[(x, y)].symbol());

        let mut start_x = x;
        while start_x > min_x {
            let prev = start_x - 1;
            if symbol_word_class(self.buffer[(prev, y)].symbol()) != target_class {
                break;
            }
            start_x = prev;
        }

        let mut end_x = x;
        while end_x + 1 < max_x {
            let next = end_x + 1;
            if symbol_word_class(self.buffer[(next, y)].symbol()) != target_class {
                break;
            }
            end_x = next;
        }

        (
            ScreenPos {
                col: start_x,
                row: y,
            },
            ScreenPos { col: end_x, row: y },
        )
    }

    /// Extract the plain text covered by `sel` from the captured screen buffer.
    /// Trailing spaces on each row are trimmed while preserving leading indentation and interior
    /// blank lines.
    #[must_use]
    pub fn extract_text(&self, sel: &TextSelection) -> String {
        if !sel.is_visible() || self.area.width == 0 || self.area.height == 0 {
            return String::new();
        }
        let buf_area = *self.buffer.area();
        if buf_area.width == 0 || buf_area.height == 0 {
            return String::new();
        }

        let left_bound = sel.bounds.left().max(buf_area.left());
        let right_bound = sel.bounds.right().min(buf_area.right());
        let top_bound = sel.bounds.top().max(buf_area.top());
        let bottom_bound = sel.bounds.bottom().min(buf_area.bottom());
        if left_bound >= right_bound || top_bound >= bottom_bound {
            return String::new();
        }

        let (start, end) = sel.ordered_range();
        let row_start = start.row.clamp(top_bound, bottom_bound - 1);
        let row_end = end.row.clamp(top_bound, bottom_bound - 1);

        let mut extracted_lines = Vec::with_capacity(usize::from(row_end - row_start + 1));
        for y in row_start..=row_end {
            let mut x_from = if y == row_start {
                start.col.clamp(left_bound, right_bound - 1)
            } else {
                left_bound
            };
            let x_to = if y == row_end {
                end.col.clamp(left_bound, right_bound - 1)
            } else {
                right_bound - 1
            };

            // If selection begins on the trailing continuation cell of a wide character, snap left.
            if x_from > left_bound
                && Span::raw(self.buffer[(x_from - 1, y)].symbol()).width() > 1
            {
                x_from -= 1;
            }

            let mut line = String::new();
            let mut x = x_from;
            while x <= x_to {
                let sym = self.buffer[(x, y)].symbol();
                let w = Span::raw(sym).width();
                if sym.is_empty() {
                    line.push(' ');
                    x = x.saturating_add(1);
                } else {
                    line.push_str(sym);
                    x = x.saturating_add(w.max(1) as u16);
                }
            }
            extracted_lines.push(line.trim_end_matches(' ').to_owned());
        }

        extracted_lines.join("\n")
    }
}

/// Clamp `(col, row)` into the inclusive interior of `rect`.
#[must_use]
pub fn clamp_pos(rect: Rect, col: u16, row: u16) -> ScreenPos {
    let max_x = rect.right().saturating_sub(1).max(rect.left());
    let max_y = rect.bottom().saturating_sub(1).max(rect.top());
    ScreenPos {
        col: col.clamp(rect.left(), max_x),
        row: row.clamp(rect.top(), max_y),
    }
}

/// Apply reverse-video selection highlight across all cells covered by `sel`.
pub fn apply_selection_highlight(buf: &mut Buffer, sel: &TextSelection) {
    if !sel.is_visible() {
        return;
    }
    let buf_area = *buf.area();
    let left_bound = sel.bounds.left().max(buf_area.left());
    let right_bound = sel.bounds.right().min(buf_area.right());
    let top_bound = sel.bounds.top().max(buf_area.top());
    let bottom_bound = sel.bounds.bottom().min(buf_area.bottom());
    if left_bound >= right_bound || top_bound >= bottom_bound {
        return;
    }

    let (start, end) = sel.ordered_range();
    let row_start = start.row.clamp(top_bound, bottom_bound - 1);
    let row_end = end.row.clamp(top_bound, bottom_bound - 1);

    for y in row_start..=row_end {
        let x_from = if y == row_start {
            start.col.clamp(left_bound, right_bound - 1)
        } else {
            left_bound
        };
        let x_to = if y == row_end {
            end.col.clamp(left_bound, right_bound - 1)
        } else {
            right_bound - 1
        };

        for x in x_from..=x_to {
            let cell = &mut buf[(x, y)];
            if cell.modifier.contains(Modifier::REVERSED) {
                cell.modifier.remove(Modifier::REVERSED);
            } else {
                cell.modifier.insert(Modifier::REVERSED);
            }
        }
    }
}

/// Render the transient ` Copied! ` badge in the upper-right corner of the terminal frame.
pub fn render_copied_badge(buf: &mut Buffer, area: Rect, text_color: Color) {
    let badge_w = COPIED_BADGE_LABEL.len() as u16;
    if area.width < badge_w || area.height == 0 {
        return;
    }

    let start_x = area.right().saturating_sub(badge_w);
    let y = area.y;
    let style = Style::default()
        .fg(text_color)
        .bg(Color::Reset)
        .add_modifier(Modifier::REVERSED);

    for (offset, ch) in COPIED_BADGE_LABEL.chars().enumerate() {
        let x = start_x + offset as u16;
        let cell = &mut buf[(x, y)];
        cell.reset();
        cell.set_char(ch);
        cell.set_style(style);
    }
}

/// Copy `text` to the clipboard using both OSC 52 (for local/SSH/multiplexer terminals)
/// and a non-blocking background native clipboard command (`wl-copy`, `xclip`, `xsel`, `pbcopy`).
pub fn copy_to_clipboard(writer: &mut impl Write, text: &str) {
    if let Some(seq) = osc52_sequence(text) {
        let _ = writer.write_all(seq.as_bytes());
        let _ = writer.flush();
    }

    let owned = text.to_owned();
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn_blocking(move || {
            let _ = copy_via_native_command(&owned);
        });
    } else {
        let _ = copy_via_native_command(&owned);
    }
}

/// Build an OSC 52 clipboard write escape sequence, or `None` if `text` exceeds [`OSC52_MAX_BYTES`].
#[must_use]
pub fn osc52_sequence(text: &str) -> Option<String> {
    if text.len() > OSC52_MAX_BYTES {
        return None;
    }
    let encoded = encode_base64(text.as_bytes());
    Some(format!("\x1b]52;c;{encoded}\x07"))
}

/// Standard RFC 4648 Base64 encoder for OSC 52 clipboard payloads.
#[must_use]
pub fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;

        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Copy `text` via the platform's native clipboard CLI (`wl-copy`, `xclip`, `xsel`, `pbcopy`, `clip`).
/// Returns `true` if a command succeeded.
#[must_use]
pub fn copy_via_native_command(text: &str) -> bool {
    let candidates: &[(&str, &[&str])] = if cfg!(target_os = "macos") {
        &[("pbcopy", &[])]
    } else if cfg!(target_os = "windows") {
        &[("clip", &[])]
    } else if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        &[
            ("wl-copy", &[]),
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
        ]
    } else if std::env::var_os("DISPLAY").is_some() {
        &[
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
            ("wl-copy", &[]),
        ]
    } else {
        &[
            ("wl-copy", &[]),
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
        ]
    };

    for (cmd, args) in candidates {
        if run_clipboard_command(cmd, args, text) {
            return true;
        }
    }
    false
}

fn run_clipboard_command(cmd: &str, args: &[&str], text: &str) -> bool {
    let Ok(mut child) = Command::new(cmd)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };

    if let Some(mut stdin) = child.stdin.take()
        && stdin.write_all(text.as_bytes()).is_err()
    {
        let _ = child.kill();
        let _ = child.wait();
        return false;
    }

    child.wait().is_ok_and(|status| status.success())
}

fn symbol_word_class(sym: &str) -> u8 {
    let Some(ch) = sym.chars().next() else {
        return 0;
    };
    if ch.is_whitespace() {
        0
    } else if ch.is_alphanumeric()
        || matches!(ch, '_' | '-' | '.' | '/' | ':' | '@' | '+' | '~' | '#')
    {
        1
    } else {
        2
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buffer_from_lines(lines: &[&str], width: u16) -> Buffer {
        let height = lines.len() as u16;
        let mut buf = Buffer::empty(Rect::new(0, 0, width, height));
        for (y, line) in lines.iter().enumerate() {
            buf.set_string(0, y as u16, line, Style::default());
        }
        buf
    }

    #[test]
    fn base64_and_osc52_encoding() {
        assert_eq!(encode_base64(b""), "");
        assert_eq!(encode_base64(b"f"), "Zg==");
        assert_eq!(encode_base64(b"fo"), "Zm8=");
        assert_eq!(encode_base64(b"foo"), "Zm9v");
        assert_eq!(encode_base64(b"hello world"), "aGVsbG8gd29ybGQ=");
        assert_eq!(
            osc52_sequence("hello").as_deref(),
            Some("\x1b]52;c;aGVsbG8=\x07")
        );
        let huge = "a".repeat(OSC52_MAX_BYTES + 1);
        assert!(osc52_sequence(&huge).is_none());
    }

    #[test]
    fn extracts_multiline_text_and_trims_trailing_padding() {
        let buf = buffer_from_lines(
            &[
                "┌ Conversation ──────────┐",
                "│✓ New session started   │",
                "│                        │",
                "│hello                   │",
                "│Hey! What can I help?   │",
                "└────────────────────────┘",
            ],
            26,
        );
        let snap = ScreenSnapshot {
            area: Rect::new(0, 0, 26, 6),
            transcript_outer: Rect::new(0, 0, 26, 6),
            transcript_inner: Rect::new(1, 1, 24, 4),
            composer_outer: None,
            composer_inner: None,
            modal_outer: None,
            modal_inner: None,
            buffer: buf,
        };

        let sel = TextSelection {
            bounds: snap.transcript_inner,
            anchor: ScreenPos { col: 1, row: 1 },
            focus: ScreenPos { col: 24, row: 4 },
            dragging: false,
            has_moved: true,
        };
        assert_eq!(
            snap.extract_text(&sel),
            "✓ New session started\n\nhello\nHey! What can I help?"
        );

        // Reverse drag (bottom-right to top-left) produces identical text.
        let rev = TextSelection {
            anchor: sel.focus,
            focus: sel.anchor,
            ..sel
        };
        assert_eq!(snap.extract_text(&rev), snap.extract_text(&sel));
    }

    #[test]
    fn handles_wide_characters_without_spurious_spaces() {
        let buf = buffer_from_lines(&["  💭 thinking about rust"], 30);
        let snap = ScreenSnapshot {
            area: Rect::new(0, 0, 30, 1),
            transcript_outer: Rect::new(0, 0, 30, 1),
            transcript_inner: Rect::new(0, 0, 30, 1),
            composer_outer: None,
            composer_inner: None,
            modal_outer: None,
            modal_inner: None,
            buffer: buf,
        };
        let sel = TextSelection {
            bounds: snap.area,
            anchor: ScreenPos { col: 2, row: 0 },
            focus: ScreenPos { col: 28, row: 0 },
            dragging: false,
            has_moved: true,
        };
        assert_eq!(snap.extract_text(&sel), "💭 thinking about rust");
    }

    #[test]
    fn highlights_selected_cells_and_renders_copied_badge() {
        let mut buf = buffer_from_lines(&[" loomd pi   ● ready           ", "hello world"], 30);
        let sel = TextSelection {
            bounds: Rect::new(0, 1, 30, 1),
            anchor: ScreenPos { col: 0, row: 1 },
            focus: ScreenPos { col: 4, row: 1 },
            dragging: false,
            has_moved: true,
        };
        apply_selection_highlight(&mut buf, &sel);
        for x in 0..=4 {
            assert!(buf[(x, 1)].modifier.contains(Modifier::REVERSED));
        }
        assert!(!buf[(5, 1)].modifier.contains(Modifier::REVERSED));

        render_copied_badge(&mut buf, Rect::new(0, 0, 30, 2), Color::Reset);
        let top_row: String = (0..30).map(|x| buf[(x, 0)].symbol()).collect();
        assert!(top_row.ends_with(COPIED_BADGE_LABEL));
        for x in 21..30 {
            assert!(buf[(x, 0)].modifier.contains(Modifier::REVERSED));
        }
    }

    #[test]
    fn word_bounds_selects_identifiers_and_paths() {
        let buf = buffer_from_lines(&["check crates/loomd-tui/src/lib.rs please"], 42);
        let snap = ScreenSnapshot {
            area: Rect::new(0, 0, 42, 1),
            transcript_outer: Rect::new(0, 0, 42, 1),
            transcript_inner: Rect::new(0, 0, 42, 1),
            composer_outer: None,
            composer_inner: None,
            modal_outer: None,
            modal_inner: None,
            buffer: buf,
        };
        let (a, b) = snap.word_bounds_at(snap.area, ScreenPos { col: 15, row: 0 });
        let sel = TextSelection {
            bounds: snap.area,
            anchor: a,
            focus: b,
            dragging: false,
            has_moved: true,
        };
        assert_eq!(snap.extract_text(&sel), "crates/loomd-tui/src/lib.rs");
    }
}
