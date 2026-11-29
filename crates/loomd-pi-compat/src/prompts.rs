use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::frontmatter::parse_markdown_frontmatter;

/// A discovered Pi Markdown prompt template (`prompts/*.md`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PiPromptTemplate {
    pub name: String,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub argument_hint: Option<String>,
    pub path: PathBuf,
    pub source: String,
    #[serde(skip)]
    pub body: String,
}

impl PiPromptTemplate {
    #[must_use]
    pub fn from_file(path: &Path, source: &str) -> Option<Self> {
        let raw = std::fs::read_to_string(path).ok()?;
        let parsed = parse_markdown_frontmatter(&raw);
        let name = path.file_stem()?.to_str()?.trim().to_owned();
        if name.is_empty() {
            return None;
        }
        let description = parsed
            .frontmatter
            .get("description")
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                parsed
                    .body
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| format!("Prompt template /{name}"));

        let argument_hint = parsed
            .frontmatter
            .get("argument-hint")
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());

        Some(Self {
            name,
            description,
            argument_hint,
            path: path.to_path_buf(),
            source: source.to_owned(),
            body: parsed.body,
        })
    }

    /// Expand Pi prompt template substitutions against the raw argument string.
    ///
    /// Supports:
    /// - `$1`, `$2`, ... (1-indexed positional args)
    /// - `$@` and `$ARGUMENTS` (all args joined with spaces)
    /// - `${1:-default}`, `${@:-default}`
    /// - `${@:N}` and `${@:N:L}` (1-indexed slices)
    #[must_use]
    pub fn expand(&self, raw_args: &str) -> String {
        let args = split_shell_args(raw_args);
        expand_template_body(&self.body, &args)
    }
}

/// Shell-like argument tokenizer matching Pi's prompt-template quoting rules.
///
/// Quotes only begin quoting at the start of an argument so apostrophes inside words
/// like `doesn't` remain literal. Unclosed quotes are kept as literal text.
#[must_use]
pub fn split_shell_args(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }

        if chars[i] == '"' || chars[i] == '\'' {
            let quote = chars[i];
            let start_i = i;
            i += 1;
            let mut buf = String::new();
            let mut closed = false;
            while i < chars.len() {
                if chars[i] == '\\' && i + 1 < chars.len() && chars[i + 1] == quote {
                    buf.push(quote);
                    i += 2;
                    continue;
                }
                if chars[i] == quote {
                    closed = true;
                    i += 1;
                    break;
                }
                buf.push(chars[i]);
                i += 1;
            }
            if closed {
                out.push(buf);
                continue;
            }
            // Unclosed quote: rewind and treat as unquoted token until whitespace.
            i = start_i;
        }

        let mut token = String::new();
        while i < chars.len() && !chars[i].is_whitespace() {
            token.push(chars[i]);
            i += 1;
        }
        if !token.is_empty() {
            out.push(token);
        }
    }

    out
}

fn expand_template_body(body: &str, args: &[String]) -> String {
    let mut out = String::with_capacity(body.len());
    let chars: Vec<char> = body.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        if chars[i] != '$' {
            out.push(chars[i]);
            i += 1;
            continue;
        }

        // `${...}` forms
        if i + 1 < chars.len() && chars[i + 1] == '{' {
            if let Some(close_rel) = find_matching_brace(&chars[i + 2..]) {
                let expr: String = chars[i + 2..i + 2 + close_rel].iter().collect();
                if let Some(replaced) = eval_braced_expr(&expr, args) {
                    out.push_str(&replaced);
                    i += 2 + close_rel + 1;
                    continue;
                }
            }
            out.push('$');
            i += 1;
            continue;
        }

        // `$ARGUMENTS`
        if body_starts_with_at(&chars, i + 1, "ARGUMENTS")
            && !chars
                .get(i + 10)
                .is_some_and(|c| c.is_ascii_alphanumeric() || *c == '_')
        {
            out.push_str(&args.join(" "));
            i += 10;
            continue;
        }

        // `$@`
        if i + 1 < chars.len() && chars[i + 1] == '@' {
            out.push_str(&args.join(" "));
            i += 2;
            continue;
        }

        // `$1`, `$2`, ...
        if i + 1 < chars.len() && chars[i + 1].is_ascii_digit() {
            let mut j = i + 1;
            let mut num_str = String::new();
            while j < chars.len() && chars[j].is_ascii_digit() {
                num_str.push(chars[j]);
                j += 1;
            }
            if let Ok(idx) = num_str.parse::<usize>()
                && idx >= 1
            {
                if let Some(val) = args.get(idx - 1) {
                    out.push_str(val);
                }
                i = j;
                continue;
            }
        }

        out.push('$');
        i += 1;
    }

    out
}

fn body_starts_with_at(chars: &[char], start: usize, needle: &str) -> bool {
    let needle_chars: Vec<char> = needle.chars().collect();
    if start + needle_chars.len() > chars.len() {
        return false;
    }
    chars[start..start + needle_chars.len()] == needle_chars[..]
}

fn find_matching_brace(slice: &[char]) -> Option<usize> {
    let mut depth = 0usize;
    for (idx, &ch) in slice.iter().enumerate() {
        match ch {
            '{' => depth += 1,
            '}' => {
                if depth == 0 {
                    return Some(idx);
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    None
}

fn eval_braced_expr(expr: &str, args: &[String]) -> Option<String> {
    // `${@:-default}` or `${ARGUMENTS:-default}`
    if let Some(default) = expr
        .strip_prefix("@:-")
        .or_else(|| expr.strip_prefix("ARGUMENTS:-"))
    {
        return Some(if args.is_empty() {
            default.to_owned()
        } else {
            args.join(" ")
        });
    }

    // `${@:N}` or `${@:N:L}`
    if let Some(slice_spec) = expr.strip_prefix("@:") {
        let mut parts = slice_spec.split(':');
        let start_1 = parts.next()?.parse::<usize>().ok()?;
        let start_0 = start_1.saturating_sub(1);
        if start_0 >= args.len() {
            return Some(String::new());
        }
        if let Some(len_str) = parts.next() {
            let len = len_str.parse::<usize>().ok()?;
            let end = (start_0 + len).min(args.len());
            return Some(args[start_0..end].join(" "));
        }
        return Some(args[start_0..].join(" "));
    }

    // `${N:-default}`
    if let Some((lhs, default)) = expr.split_once(":-")
        && let Ok(idx) = lhs.parse::<usize>()
        && idx >= 1
    {
        return Some(
            args.get(idx - 1)
                .filter(|v| !v.is_empty())
                .cloned()
                .unwrap_or_else(|| default.to_owned()),
        );
    }

    // `${N}` or `${@}` or `${ARGUMENTS}`
    if expr == "@" || expr == "ARGUMENTS" {
        return Some(args.join(" "));
    }
    if let Ok(idx) = expr.parse::<usize>()
        && idx >= 1
    {
        return Some(args.get(idx - 1).cloned().unwrap_or_default());
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_all_pi_prompt_template_substitutions() {
        let tpl = PiPromptTemplate {
            name: "review".to_owned(),
            description: "Review".to_owned(),
            argument_hint: None,
            path: PathBuf::from("review.md"),
            source: "test".to_owned(),
            body: "First=$1 Rest=${@:2} Slice=${@:2:1} Default=${3:-fallback} All=${@:-none} Args=$ARGUMENTS".to_owned(),
        };

        let out = tpl.expand(r#""API compat" concurrency perf"#);
        assert_eq!(
            out,
            "First=API compat Rest=concurrency perf Slice=concurrency Default=perf All=API compat concurrency perf Args=API compat concurrency perf"
        );

        let empty = tpl.expand("");
        assert_eq!(
            empty,
            "First= Rest= Slice= Default=fallback All=none Args="
        );
    }

    #[test]
    fn keeps_apostrophes_and_escaped_quotes_intact() {
        let args = split_shell_args(r#"doesn't "the \"fast\" path" 'single quoted'"#);
        assert_eq!(args, vec!["doesn't", r#"the "fast" path"#, "single quoted"]);
    }
}
