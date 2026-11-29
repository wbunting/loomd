use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

/// Render Markdown text into styled Ratatui lines for crisp terminal display.
#[must_use]
pub fn render_markdown(input: &str) -> Vec<Line<'static>> {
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
                Style::default().fg(Color::DarkGray),
            )));
            continue;
        }

        if in_code_block {
            lines.push(Line::from(vec![
                Span::styled("│ ", Style::default().fg(Color::DarkGray)),
                Span::styled(raw_line.to_owned(), Style::default().fg(Color::Cyan)),
            ]));
            continue;
        }

        if let Some(heading) = trimmed.strip_prefix("### ") {
            lines.push(Line::from(Span::styled(
                heading.to_owned(),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )));
            continue;
        }
        if let Some(heading) = trimmed.strip_prefix("## ") {
            lines.push(Line::from(Span::styled(
                heading.to_owned(),
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            )));
            continue;
        }
        if let Some(heading) = trimmed.strip_prefix("# ") {
            lines.push(Line::from(Span::styled(
                heading.to_owned(),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
            )));
            continue;
        }

        if let Some(item) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            let mut spans = vec![Span::styled("  • ", Style::default().fg(Color::Cyan))];
            spans.extend(parse_inline_spans(item));
            lines.push(Line::from(spans));
            continue;
        }

        lines.push(Line::from(parse_inline_spans(raw_line)));
    }

    if lines.is_empty() {
        lines.push(Line::from(""));
    }
    lines
}

fn parse_inline_spans(text: &str) -> Vec<Span<'static>> {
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
                spans.push(Span::raw(std::mem::take(&mut buf)));
            }
            let code: String = chars[i + 1..=i + end].iter().collect();
            spans.push(Span::styled(
                code,
                Style::default()
                    .fg(Color::Yellow)
                    .bg(Color::Rgb(35, 38, 46)),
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
                spans.push(Span::raw(std::mem::take(&mut buf)));
            }
            let bold: String = chars[i + 2..i + 2 + end].iter().collect();
            spans.push(Span::styled(
                bold,
                Style::default().add_modifier(Modifier::BOLD),
            ));
            i += end + 4;
            continue;
        }

        buf.push(chars[i]);
        i += 1;
    }

    if !buf.is_empty() {
        spans.push(Span::raw(buf));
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
