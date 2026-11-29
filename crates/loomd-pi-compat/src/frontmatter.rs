use std::collections::BTreeMap;

/// Parsed YAML-like frontmatter and body from a Markdown file (`SKILL.md` or prompt template).
#[derive(Debug, Clone, Default)]
pub struct ParsedMarkdown {
    pub frontmatter: BTreeMap<String, String>,
    pub body: String,
}

/// Split optional leading `---` YAML frontmatter from a Markdown document.
///
/// Supports single-line `key: value`, quoted strings, and simple YAML block lists
/// (collected as comma-separated values). Never panics on malformed frontmatter.
#[must_use]
pub fn parse_markdown_frontmatter(raw: &str) -> ParsedMarkdown {
    let normalized = raw.replace("\r\n", "\n");
    let stripped = normalized.strip_prefix('\u{feff}').unwrap_or(&normalized);

    let Some(rest) = stripped.strip_prefix("---\n") else {
        return ParsedMarkdown {
            frontmatter: BTreeMap::new(),
            body: stripped.to_owned(),
        };
    };

    let mut fm_lines = Vec::new();
    let mut body_start_idx = None;
    let mut offset = 0;

    for line in rest.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed == "---" || trimmed == "..." {
            body_start_idx = Some(offset + line.len());
            break;
        }
        fm_lines.push(line.trim_end_matches('\n'));
        offset += line.len();
    }

    let Some(body_idx) = body_start_idx else {
        return ParsedMarkdown {
            frontmatter: BTreeMap::new(),
            body: stripped.to_owned(),
        };
    };

    let mut map = BTreeMap::new();
    let mut current_key: Option<String> = None;
    let mut block_scalar: Option<(String, bool, Vec<String>)> = None; // (key, fold, lines)

    for line in fm_lines {
        if let Some((ref key, fold, ref mut buf)) = block_scalar {
            let is_indented = line.starts_with(' ') || line.starts_with('\t');
            let is_blank = line.trim().is_empty();
            if is_indented || is_blank {
                buf.push(line.trim().to_owned());
                continue;
            }
            let joined = join_block_scalar(buf, fold);
            map.insert(key.clone(), joined);
            block_scalar = None;
        }

        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(item) = trimmed.strip_prefix("- ")
            && let Some(ref key) = current_key
        {
            let val = unquote(item.trim());
            map.entry(key.clone())
                .and_modify(|existing: &mut String| {
                    if !existing.is_empty() {
                        existing.push(',');
                    }
                    existing.push_str(&val);
                })
                .or_insert(val);
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let raw_val = v.trim();
            if !key.is_empty() {
                if matches!(raw_val, ">" | ">-" | ">+" | "|" | "|-" | "|+") {
                    let fold = raw_val.starts_with('>');
                    block_scalar = Some((key.clone(), fold, Vec::new()));
                    current_key = Some(key);
                    continue;
                }
                let val = unquote(raw_val);
                if val.is_empty() {
                    map.entry(key.clone()).or_default();
                } else {
                    map.insert(key.clone(), val);
                }
                current_key = Some(key);
            }
        }
    }

    if let Some((key, fold, buf)) = block_scalar {
        map.insert(key, join_block_scalar(&buf, fold));
    }

    let body = rest[body_idx..].trim_start_matches('\n').to_owned();
    ParsedMarkdown {
        frontmatter: map,
        body,
    }
}

fn join_block_scalar(lines: &[String], fold: bool) -> String {
    let trimmed_end = lines
        .iter()
        .rposition(|l| !l.is_empty())
        .map_or(0, |idx| idx + 1);
    let slice = &lines[..trimmed_end];
    if fold {
        let mut out = String::new();
        for line in slice {
            if line.is_empty() {
                out.push('\n');
            } else {
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push(' ');
                }
                out.push_str(line);
            }
        }
        out.trim().to_owned()
    } else {
        slice.join("\n").trim().to_owned()
    }
}

fn unquote(val: &str) -> String {
    if val.len() >= 2
        && ((val.starts_with('"') && val.ends_with('"'))
            || (val.starts_with('\'') && val.ends_with('\'')))
    {
        let inner = &val[1..val.len() - 1];
        if val.starts_with('"') {
            inner
                .replace("\\\"", "\"")
                .replace("\\n", "\n")
                .replace("\\\\", "\\")
        } else {
            inner.replace("''", "'")
        }
    } else {
        val.to_owned()
    }
}

/// Simple glob matcher supporting `*` (non-slash), `**` (any path segments), and `?` (single non-slash char).
#[must_use]
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let pat = pattern.trim_start_matches("./");
    let input = text.trim_start_matches("./");
    glob_match_bytes(pat.as_bytes(), input.as_bytes())
}

fn glob_match_bytes(pat: &[u8], txt: &[u8]) -> bool {
    let (mut pat_idx, mut txt_idx) = (0usize, 0usize);
    let mut star_pat: Option<usize> = None;
    let mut star_txt = 0usize;
    let mut star_crosses_slash = false;

    while txt_idx < txt.len() {
        if pat_idx + 1 < pat.len() && pat[pat_idx] == b'*' && pat[pat_idx + 1] == b'*' {
            let mut next_pat = pat_idx + 2;
            if next_pat < pat.len() && pat[next_pat] == b'/' {
                // `**/` can match zero or more directories.
                if glob_match_bytes(&pat[next_pat + 1..], &txt[txt_idx..]) {
                    return true;
                }
                next_pat = pat_idx + 2;
            }
            star_pat = Some(next_pat);
            star_txt = txt_idx;
            star_crosses_slash = true;
            pat_idx = next_pat;
        } else if pat_idx < pat.len() && pat[pat_idx] == b'*' {
            star_pat = Some(pat_idx + 1);
            star_txt = txt_idx;
            star_crosses_slash = false;
            pat_idx += 1;
        } else if pat_idx < pat.len()
            && (pat[pat_idx] == txt[txt_idx] || (pat[pat_idx] == b'?' && txt[txt_idx] != b'/'))
        {
            pat_idx += 1;
            txt_idx += 1;
        } else if let Some(sp) = star_pat {
            if !star_crosses_slash && txt[star_txt] == b'/' {
                return false;
            }
            star_txt += 1;
            txt_idx = star_txt;
            pat_idx = sp;
        } else {
            return false;
        }
    }

    while pat_idx < pat.len() {
        if pat[pat_idx] == b'*' {
            pat_idx += 1;
        } else {
            break;
        }
    }
    pat_idx == pat.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_frontmatter_and_body() {
        let doc = "---\nname: pdf-tools\ndescription: \"Handle PDF: extract\"\ndisable-model-invocation: true\n---\n\n# Body\nHello";
        let parsed = parse_markdown_frontmatter(doc);
        assert_eq!(parsed.frontmatter.get("name").map(String::as_str), Some("pdf-tools"));
        assert_eq!(
            parsed.frontmatter.get("description").map(String::as_str),
            Some("Handle PDF: extract")
        );
        assert_eq!(
            parsed.frontmatter.get("disable-model-invocation").map(String::as_str),
            Some("true")
        );
        assert!(parsed.body.starts_with("# Body"));
    }

    #[test]
    fn parses_folded_and_literal_yaml_block_scalars() {
        let doc = "---\nname: demo\ndescription: >-\n  First line of\n  folded description.\nnotes: |\n  line1\n  line2\n---\nBody text";
        let parsed = parse_markdown_frontmatter(doc);
        assert_eq!(
            parsed.frontmatter.get("description").map(String::as_str),
            Some("First line of folded description.")
        );
        assert_eq!(
            parsed.frontmatter.get("notes").map(String::as_str),
            Some("line1\nline2")
        );
        assert_eq!(parsed.body, "Body text");
    }

    #[test]
    fn glob_matching_handles_single_and_double_stars() {
        assert!(glob_match("extensions/*.ts", "extensions/foo.ts"));
        assert!(!glob_match("extensions/*.ts", "extensions/sub/foo.ts"));
        assert!(glob_match("extensions/**/*.ts", "extensions/sub/foo.ts"));
        assert!(glob_match("extensions/**/*.ts", "extensions/foo.ts"));
        assert!(glob_match("./prompts/*.md", "prompts/htmlbin.md"));
    }
}
