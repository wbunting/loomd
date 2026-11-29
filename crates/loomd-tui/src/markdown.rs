use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::theme::UiTheme;

/// Render Markdown text into styled Ratatui lines using the default theme.
#[must_use]
pub fn render_markdown(input: &str) -> Vec<Line<'static>> {
    render_markdown_themed(input, &UiTheme::default())
}

/// Render Markdown text into styled Ratatui lines using the active `UiTheme`.
#[must_use]
pub fn render_markdown_themed(input: &str, theme: &UiTheme) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let mut in_code_block = false;

    for raw_line in input.lines() {
        let trimmed = raw_line.trim_start();
        if trimmed.starts_with("```") {
            in_code_block = !in_code_block;
            let lang = trimmed.trim_start_matches('`').trim();
            let fence_label = if in_code_block {
                if lang.is_empty() {
                    "─── code ───".to_owned()
                } else {
                    format!("─── {lang} ───")
                }
            } else {
                "────────────".to_owned()
            };
            lines.push(Line::from(Span::styled(
                fence_label,
                Style::default().fg(theme.md_code_fence),
            )));
            continue;
        }

        if in_code_block {
            lines.push(Line::from(vec![
                Span::styled("│ ", Style::default().fg(theme.md_code_fence)),
                Span::styled(raw_line.to_owned(), Style::default().fg(theme.md_code_block)),
            ]));
            continue;
        }

        if let Some(heading) = trimmed.strip_prefix("### ") {
            lines.push(Line::from(Span::styled(
                heading.to_owned(),
                Style::default()
                    .fg(theme.md_heading_3)
                    .add_modifier(Modifier::BOLD),
            )));
            continue;
        }
        if let Some(heading) = trimmed.strip_prefix("## ") {
            lines.push(Line::from(Span::styled(
                heading.to_owned(),
                Style::default()
                    .fg(theme.md_heading_2)
                    .add_modifier(Modifier::BOLD),
            )));
            continue;
        }
        if let Some(heading) = trimmed.strip_prefix("# ") {
            lines.push(Line::from(Span::styled(
                heading.to_owned(),
                Style::default()
                    .fg(theme.md_heading_1)
                    .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
            )));
            continue;
        }

        if let Some(item) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            let mut spans = vec![Span::styled("  • ", Style::default().fg(theme.md_list_bullet))];
            spans.extend(parse_inline_spans(item, theme));
            lines.push(Line::from(spans));
            continue;
        }

        lines.push(Line::from(parse_inline_spans(raw_line, theme)));
    }

    if lines.is_empty() {
        lines.push(Line::from(""));
    }
    lines
}

fn parse_inline_spans(text: &str, theme: &UiTheme) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut buf = String::new();
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        // Inline code: `...`
        if chars[i] == '`'
            && let Some(end) = chars[i + 1..].iter().position(|&c| c == '`')
        {
            if !buf.is_empty() {
                spans.push(Span::styled(
                    std::mem::take(&mut buf),
                    Style::default().fg(theme.text),
                ));
            }
            let code: String = chars[i + 1..=i + end].iter().collect();
            spans.push(Span::styled(
                code,
                Style::default().fg(theme.md_code_fg).bg(theme.md_code_bg),
            ));
            i += end + 2;
            continue;
        }

        // Bold: **...**
        if i + 1 < chars.len()
            && chars[i] == '*'
            && chars[i + 1] == '*'
            && let Some(end) = find_double_star(&chars[i + 2..])
        {
            if !buf.is_empty() {
                spans.push(Span::styled(
                    std::mem::take(&mut buf),
                    Style::default().fg(theme.text),
                ));
            }
            let bold: String = chars[i + 2..i + 2 + end].iter().collect();
            spans.push(Span::styled(
                bold,
                Style::default()
                    .fg(theme.text)
                    .add_modifier(Modifier::BOLD),
            ));
            i += end + 4;
            continue;
        }

        buf.push(chars[i]);
        i += 1;
    }

    if !buf.is_empty() {
        spans.push(Span::styled(buf, Style::default().fg(theme.text)));
    }
    spans
}

fn find_double_star(slice: &[char]) -> Option<usize> {
    (0..slice.len().saturating_sub(1)).find(|&idx| slice[idx] == '*' && slice[idx + 1] == '*')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_headers_lists_and_code_blocks() {
        let md = "# Title\n- item with `code` and **bold**\n```rust\nfn main() {}\n```";
        let rendered = render_markdown(md);
        assert!(rendered.len() >= 5);
    }
}
