//! Pi-fidelity terminal Markdown renderer supporting headings, inline styles,
//! lists, code blocks with lightweight syntax highlighting, blockquotes, rules, and tables.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::theme::UiTheme;

/// Render Markdown text into styled Ratatui lines using the default Pi dark theme.
#[must_use]
pub fn render_markdown(input: &str) -> Vec<Line<'static>> {
    render_markdown_themed(input, &UiTheme::default())
}

/// Render Markdown text into styled Ratatui lines matching Pi's visual aesthetic.
#[must_use]
pub fn render_markdown_themed(input: &str, theme: &UiTheme) -> Vec<Line<'static>> {
    let raw_lines: Vec<&str> = input.lines().collect();
    let mut lines = Vec::new();
    let mut in_code_block = false;
    let mut code_lang = String::new();
    let mut i = 0usize;

    while i < raw_lines.len() {
        let raw_line = raw_lines[i];
        let trimmed = raw_line.trim_start();

        // Fenced code blocks (` ```lang ... ``` `)
        if trimmed.starts_with("```") {
            if in_code_block {
                in_code_block = false;
                code_lang.clear();
                lines.push(Line::from(Span::styled(
                    " ```".to_owned(),
                    Style::default().fg(theme.md_code_block_border),
                )));
            } else {
                in_code_block = true;
                trimmed.trim_start_matches('`').trim().clone_into(&mut code_lang);
                let fence = if code_lang.is_empty() {
                    " ```".to_owned()
                } else {
                    format!(" ```{code_lang}")
                };
                lines.push(Line::from(Span::styled(
                    fence,
                    Style::default().fg(theme.md_code_block_border),
                )));
            }
            i += 1;
            continue;
        }

        if in_code_block {
            lines.push(highlight_code_line(raw_line, &code_lang, theme));
            i += 1;
            continue;
        }

        // Markdown tables: `| a | b |` followed by `|---|---|`
        if trimmed.starts_with('|')
            && i + 1 < raw_lines.len()
            && is_table_separator(raw_lines[i + 1])
        {
            let mut table_rows: Vec<Vec<String>> = Vec::new();
            table_rows.push(parse_table_row(raw_line));
            i += 2; // skip separator
            while i < raw_lines.len() && raw_lines[i].trim_start().starts_with('|') {
                table_rows.push(parse_table_row(raw_lines[i]));
                i += 1;
            }
            lines.extend(render_table(&table_rows, theme));
            continue;
        }

        // Horizontal rule
        if is_horizontal_rule(trimmed) {
            lines.push(Line::from(Span::styled(
                " ────────────────────────────────────────",
                Style::default().fg(theme.md_hr),
            )));
            i += 1;
            continue;
        }

        // Headings (Pi uses mdHeading, bold + underline for H1/H2, bold for H3+)
        if let Some(heading) = trimmed.strip_prefix("#### ") {
            lines.push(Line::from(Span::styled(
                format!(" {heading}"),
                Style::default()
                    .fg(theme.md_heading)
                    .add_modifier(Modifier::BOLD),
            )));
            i += 1;
            continue;
        }
        if let Some(heading) = trimmed.strip_prefix("### ") {
            lines.push(Line::from(Span::styled(
                format!(" {heading}"),
                Style::default()
                    .fg(theme.md_heading)
                    .add_modifier(Modifier::BOLD),
            )));
            i += 1;
            continue;
        }
        if let Some(heading) = trimmed.strip_prefix("## ") {
            lines.push(Line::from(Span::styled(
                format!(" {heading}"),
                Style::default()
                    .fg(theme.md_heading)
                    .add_modifier(Modifier::BOLD),
            )));
            i += 1;
            continue;
        }
        if let Some(heading) = trimmed.strip_prefix("# ") {
            lines.push(Line::from(Span::styled(
                format!(" {heading}"),
                Style::default()
                    .fg(theme.md_heading)
                    .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
            )));
            i += 1;
            continue;
        }

        // Blockquotes (`> ...`)
        if let Some(quote) = trimmed.strip_prefix("> ").or_else(|| trimmed.strip_prefix('>')) {
            let mut spans = vec![Span::styled(
                " │ ",
                Style::default().fg(theme.md_quote_border),
            )];
            spans.push(Span::styled(
                quote.to_owned(),
                Style::default()
                    .fg(theme.md_quote)
                    .add_modifier(Modifier::ITALIC),
            ));
            lines.push(Line::from(spans));
            i += 1;
            continue;
        }

        // Unordered lists (`- ` or `* `), preserving nested indentation
        let indent_len = raw_line.len() - trimmed.len();
        if let Some(item) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            let pad = " ".repeat(indent_len + 1);
            let mut spans = vec![
                Span::raw(pad),
                Span::styled("- ", Style::default().fg(theme.md_list_bullet)),
            ];
            spans.extend(parse_inline_spans(item, theme));
            lines.push(Line::from(spans));
            i += 1;
            continue;
        }

        // Ordered lists (`1. `, `2. `, ...)
        if let Some((num_prefix, item)) = split_ordered_list_item(trimmed) {
            let pad = " ".repeat(indent_len + 1);
            let mut spans = vec![
                Span::raw(pad),
                Span::styled(
                    format!("{num_prefix} "),
                    Style::default().fg(theme.md_list_bullet),
                ),
            ];
            spans.extend(parse_inline_spans(item, theme));
            lines.push(Line::from(spans));
            i += 1;
            continue;
        }

        // Blank line
        if trimmed.is_empty() {
            lines.push(Line::from(""));
            i += 1;
            continue;
        }

        // Normal paragraph line (1-space left margin matching Pi's outputPadding: 1)
        let mut spans = vec![Span::raw(" ")];
        spans.extend(parse_inline_spans(raw_line, theme));
        lines.push(Line::from(spans));
        i += 1;
    }

    if lines.is_empty() {
        lines.push(Line::from(""));
    }
    lines
}

/// Render a clean box-drawn table matching Pi's `/hotkeys` and Markdown tables.
#[must_use]
pub fn render_table(rows: &[Vec<String>], theme: &UiTheme) -> Vec<Line<'static>> {
    if rows.is_empty() {
        return Vec::new();
    }
    let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
    if cols == 0 {
        return Vec::new();
    }
    let mut widths = vec![0usize; cols];
    for row in rows {
        for (c, cell) in row.iter().enumerate() {
            widths[c] = widths[c].max(cell.chars().count());
        }
    }

    let border_style = Style::default().fg(theme.border_muted);
    let make_rule = |left: &str, mid: &str, right: &str| -> Line<'static> {
        let mut s = String::from(" ");
        s.push_str(left);
        for (c, &w) in widths.iter().enumerate() {
            if c > 0 {
                s.push_str(mid);
            }
            s.push_str(&"─".repeat(w + 2));
        }
        s.push_str(right);
        Line::from(Span::styled(s, border_style))
    };

    let mut out = Vec::new();
    out.push(make_rule("┌", "┬", "┐"));
    for (r_idx, row) in rows.iter().enumerate() {
        let mut spans: Vec<Span<'static>> = vec![
            Span::raw(" "),
            Span::styled("│", border_style),
        ];
        for (c, &w) in widths.iter().enumerate() {
            let cell = row.get(c).map_or("", String::as_str);
            let pad = w.saturating_sub(cell.chars().count());
            let cell_style = if r_idx == 0 {
                Style::default()
                    .fg(theme.text)
                    .add_modifier(Modifier::BOLD)
            } else if c == 0 {
                Style::default().fg(theme.accent)
            } else {
                Style::default().fg(theme.text)
            };
            spans.push(Span::styled(format!(" {cell}{} ", " ".repeat(pad)), cell_style));
            spans.push(Span::styled("│", border_style));
        }
        out.push(Line::from(spans));
        if r_idx + 1 < rows.len() {
            out.push(make_rule("├", "┼", "┤"));
        }
    }
    out.push(make_rule("└", "┴", "┘"));
    out
}

fn is_horizontal_rule(trimmed: &str) -> bool {
    let bytes = trimmed.as_bytes();
    if bytes.len() < 3 {
        return false;
    }
    let ch = bytes[0];
    if !matches!(ch, b'-' | b'*' | b'_') {
        return false;
    }
    trimmed
        .bytes()
        .all(|b| b == ch || b == b' ')
        && trimmed.bytes().filter(|&b| b == ch).count() >= 3
}

fn is_table_separator(line: &str) -> bool {
    let t = line.trim();
    if !t.starts_with('|') {
        return false;
    }
    t.chars()
        .all(|c| matches!(c, '|' | '-' | ':' | ' ' | '\t'))
        && t.contains('-')
}

fn parse_table_row(line: &str) -> Vec<String> {
    let t = line.trim().trim_matches('|');
    t.split('|').map(|cell| cell.trim().to_owned()).collect()
}

fn split_ordered_list_item(trimmed: &str) -> Option<(&str, &str)> {
    let dot_idx = trimmed.find(". ")?;
    let num = &trimmed[..dot_idx];
    if num.is_empty() || num.len() > 4 || !num.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((&trimmed[..=dot_idx], &trimmed[dot_idx + 2..]))
}

/// Lightweight keyword/comment/string syntax highlighting inside code blocks (2-space indented like Pi).
fn highlight_code_line(raw: &str, _lang: &str, theme: &UiTheme) -> Line<'static> {
    let trimmed = raw.trim_start();
    if trimmed.starts_with("//") || trimmed.starts_with("# ") || trimmed == "#" || trimmed.starts_with("-- ") {
        return Line::from(Span::styled(
            format!("   {raw}"),
            Style::default().fg(theme.syntax_comment),
        ));
    }

    let mut spans = vec![Span::raw("   ")];
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        // String literal ("..." or '...')
        if chars[i] == '"' || chars[i] == '\'' {
            let quote = chars[i];
            let start = i;
            i += 1;
            while i < chars.len() {
                if chars[i] == '\\' && i + 1 < chars.len() {
                    i += 2;
                    continue;
                }
                if chars[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            let s: String = chars[start..i].iter().collect();
            spans.push(Span::styled(s, Style::default().fg(theme.syntax_string)));
            continue;
        }

        // Line comment (`//`)
        if chars[i] == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
            let rest: String = chars[i..].iter().collect();
            spans.push(Span::styled(rest, Style::default().fg(theme.syntax_comment)));
            break;
        }

        // Identifier or keyword
        if chars[i].is_ascii_alphabetic() || chars[i] == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            let color = if is_keyword(&word) {
                theme.syntax_keyword
            } else if i < chars.len() && (chars[i] == '(' || chars[i] == '!') {
                theme.syntax_function
            } else if word.chars().next().is_some_and(char::is_uppercase) {
                theme.syntax_type
            } else {
                theme.md_code_block
            };
            spans.push(Span::styled(word, Style::default().fg(color)));
            continue;
        }

        // Number literal
        if chars[i].is_ascii_digit() {
            let start = i;
            while i < chars.len()
                && (chars[i].is_ascii_alphanumeric() || chars[i] == '.' || chars[i] == '_')
            {
                i += 1;
            }
            let num: String = chars[start..i].iter().collect();
            spans.push(Span::styled(num, Style::default().fg(theme.syntax_number)));
            continue;
        }

        // Punctuation / whitespace
        let start = i;
        while i < chars.len()
            && !chars[i].is_ascii_alphanumeric()
            && chars[i] != '_'
            && chars[i] != '"'
            && chars[i] != '\''
            && !(chars[i] == '/' && i + 1 < chars.len() && chars[i + 1] == '/')
        {
            i += 1;
        }
        let chunk: String = chars[start..i].iter().collect();
        spans.push(Span::styled(chunk, Style::default().fg(theme.syntax_punctuation)));
    }

    Line::from(spans)
}

fn is_keyword(w: &str) -> bool {
    matches!(
        w,
        "fn" | "let"
            | "mut"
            | "pub"
            | "struct"
            | "enum"
            | "impl"
            | "trait"
            | "use"
            | "mod"
            | "if"
            | "else"
            | "match"
            | "for"
            | "while"
            | "loop"
            | "return"
            | "async"
            | "await"
            | "const"
            | "static"
            | "type"
            | "where"
            | "true"
            | "false"
            | "function"
            | "export"
            | "import"
            | "from"
            | "class"
            | "def"
            | "self"
            | "None"
            | "Some"
            | "Ok"
            | "Err"
    )
}

fn parse_inline_spans(text: &str, theme: &UiTheme) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut buf = String::new();
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        // Inline code: `...` (Pi style: clean mdCode foreground, no blocky background box)
        if chars[i] == '`'
            && let Some(end) = chars[i + 1..].iter().position(|&c| c == '`')
        {
            flush_text(&mut buf, &mut spans, theme.text);
            let code: String = chars[i + 1..=i + end].iter().collect();
            spans.push(Span::styled(code, Style::default().fg(theme.md_code)));
            i += end + 2;
            continue;
        }

        // Markdown link: [label](url)
        if chars[i] == '['
            && let Some((label, url, total_consumed)) = parse_md_link(&chars[i..])
        {
            flush_text(&mut buf, &mut spans, theme.text);
            spans.push(Span::styled(
                label,
                Style::default()
                    .fg(theme.md_link)
                    .add_modifier(Modifier::UNDERLINED),
            ));
            if !url.is_empty() {
                spans.push(Span::styled(
                    format!(" ({url})"),
                    Style::default().fg(theme.md_link_url),
                ));
            }
            i += total_consumed;
            continue;
        }

        // Bold: **...**
        if i + 1 < chars.len()
            && chars[i] == '*'
            && chars[i + 1] == '*'
            && let Some(end) = find_double(&chars[i + 2..], '*')
        {
            flush_text(&mut buf, &mut spans, theme.text);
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

        // Italic: *...* (single asterisk, not whitespace immediately after)
        if chars[i] == '*'
            && i + 1 < chars.len()
            && !chars[i + 1].is_whitespace()
            && let Some(end) = chars[i + 1..].iter().position(|&c| c == '*')
            && end > 0
        {
            flush_text(&mut buf, &mut spans, theme.text);
            let italic: String = chars[i + 1..=i + end].iter().collect();
            spans.push(Span::styled(
                italic,
                Style::default()
                    .fg(theme.text)
                    .add_modifier(Modifier::ITALIC),
            ));
            i += end + 2;
            continue;
        }

        buf.push(chars[i]);
        i += 1;
    }

    flush_text(&mut buf, &mut spans, theme.text);
    spans
}

fn flush_text(buf: &mut String, spans: &mut Vec<Span<'static>>, fg: ratatui::style::Color) {
    if !buf.is_empty() {
        spans.push(Span::styled(std::mem::take(buf), Style::default().fg(fg)));
    }
}

fn find_double(slice: &[char], ch: char) -> Option<usize> {
    (0..slice.len().saturating_sub(1)).find(|&idx| slice[idx] == ch && slice[idx + 1] == ch)
}

fn parse_md_link(slice: &[char]) -> Option<(String, String, usize)> {
    let close_bracket = slice[1..].iter().position(|&c| c == ']')? + 1;
    if close_bracket + 1 >= slice.len() || slice[close_bracket + 1] != '(' {
        return None;
    }
    let close_paren = slice[close_bracket + 2..].iter().position(|&c| c == ')')? + close_bracket + 2;
    let label: String = slice[1..close_bracket].iter().collect();
    let url: String = slice[close_bracket + 2..close_paren].iter().collect();
    Some((label, url, close_paren + 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_headers_lists_tables_and_code_blocks() {
        let md = "## Workspace Summary\n- **Cargo**: `1.86.0`\n\n| Key | Action |\n|---|---|\n| Ctrl+L | Model |\n\n```rust\nfn main() {\n    println!(\"hi\");\n}\n```";
        let rendered = render_markdown(md);
        assert!(rendered.len() >= 10);
    }
}
