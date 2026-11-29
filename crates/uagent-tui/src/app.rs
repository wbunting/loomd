use std::path::Path;

use uagent_core::{ApprovalMode, ApprovalRequest, ToolCallStatus, UsageStats};

/// Single entry displayed in the TUI transcript.
#[derive(Debug, Clone)]
pub enum TranscriptItem {
    User {
        text: String,
    },
    Assistant {
        provider: String,
        model: Option<String>,
        thinking: String,
        text: String,
    },
    Tool {
        id: String,
        title: String,
        status: ToolCallStatus,
        preview: Option<String>,
    },
    System {
        text: String,
        is_error: bool,
    },
}

/// Parsed slash command from the TUI input bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashCommand {
    Help,
    Providers,
    SwitchProvider(String),
    Handoff(String),
    Model(Option<String>),
    Approval(Option<String>),
    Sessions,
    Resume(String),
    Clear,
    Quit,
    Unknown(String),
}

/// Parse `/command args` from user input.
#[must_use]
pub fn parse_slash_command(input: &str) -> Option<SlashCommand> {
    let trimmed = input.trim();
    let rest = trimmed.strip_prefix('/')?;
    let mut parts = rest.split_whitespace();
    let cmd = parts.next()?.to_ascii_lowercase();
    let arg = parts.collect::<Vec<_>>().join(" ");
    let opt_arg = if arg.is_empty() { None } else { Some(arg) };

    Some(match cmd.as_str() {
        "help" | "?" => SlashCommand::Help,
        "providers" | "list" => SlashCommand::Providers,
        "provider" | "switch" | "use" => match opt_arg {
            Some(name) => SlashCommand::SwitchProvider(name),
            None => SlashCommand::Providers,
        },
        "handoff" | "transfer" => match opt_arg {
            Some(name) => SlashCommand::Handoff(name),
            None => SlashCommand::Help,
        },
        "model" | "models" => SlashCommand::Model(opt_arg),
        "approval" | "mode" => SlashCommand::Approval(opt_arg),
        "sessions" | "history" => SlashCommand::Sessions,
        "resume" | "load" => match opt_arg {
            Some(id) => SlashCommand::Resume(id),
            None => SlashCommand::Sessions,
        },
        "clear" | "new" => SlashCommand::Clear,
        "quit" | "exit" | "q" => SlashCommand::Quit,
        other => SlashCommand::Unknown(other.to_owned()),
    })
}

/// Expand `@relative/file.rs` tokens into inline file context blocks when the file exists.
#[must_use]
pub fn expand_at_files(input: &str, cwd: &Path) -> String {
    let mut attached = Vec::new();
    for token in input.split_whitespace() {
        let Some(candidate) = token.strip_prefix('@') else {
            continue;
        };
        let cleaned =
            candidate.trim_matches(|c: char| matches!(c, ',' | '.' | ';' | ':' | ')' | ']'));
        if cleaned.is_empty() {
            continue;
        }
        let path = cwd.join(cleaned);
        if path.is_file()
            && let Ok(content) = std::fs::read_to_string(&path)
        {
            let truncated = if content.len() > 24_000 {
                let b = content.floor_char_boundary(24_000);
                format!("{}\n... [truncated]", &content[..b])
            } else {
                content
            };
            attached.push(format!("<file path=\"{cleaned}\">\n{truncated}\n</file>"));
        }
    }
    if attached.is_empty() {
        input.to_owned()
    } else {
        format!("{}\n\n{}", attached.join("\n\n"), input)
    }
}

/// In-memory UI state for the interactive Ratatui app.
pub struct AppState {
    pub provider: String,
    pub model: Option<String>,
    pub approval: ApprovalMode,
    pub session_id: String,
    pub items: Vec<TranscriptItem>,
    pub input: String,
    pub cursor: usize,
    pub history: Vec<String>,
    pub history_idx: Option<usize>,
    pub streaming: bool,
    pub scroll_from_bottom: u16,
    pub pending_approval: Option<ApprovalRequest>,
    pub approval_selected: usize,
    pub last_usage: Option<UsageStats>,
    pub spinner_tick: usize,
    pub status_hint: String,
}

impl AppState {
    #[must_use]
    pub fn new(
        provider: String,
        model: Option<String>,
        approval: ApprovalMode,
        session_id: String,
    ) -> Self {
        Self {
            provider,
            model,
            approval,
            session_id,
            items: vec![TranscriptItem::System {
                text: "Connected. Type a prompt, @file to attach context, or /help for commands."
                    .to_owned(),
                is_error: false,
            }],
            input: String::new(),
            cursor: 0,
            history: Vec::new(),
            history_idx: None,
            streaming: false,
            scroll_from_bottom: 0,
            pending_approval: None,
            approval_selected: 0,
            last_usage: None,
            spinner_tick: 0,
            status_hint: "Ready".to_owned(),
        }
    }

    pub fn insert_char(&mut self, c: char) {
        self.input.insert(self.cursor, c);
        self.cursor += c.len_utf8();
    }

    pub fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let prev = self.input[..self.cursor]
            .char_indices()
            .next_back()
            .map_or(0, |(idx, _)| idx);
        self.input.drain(prev..self.cursor);
        self.cursor = prev;
    }

    pub fn delete_forward(&mut self) {
        if self.cursor >= self.input.len() {
            return;
        }
        if let Some(ch) = self.input[self.cursor..].chars().next() {
            self.input.drain(self.cursor..self.cursor + ch.len_utf8());
        }
    }

    pub fn move_left(&mut self) {
        if self.cursor == 0 {
            return;
        }
        self.cursor = self.input[..self.cursor]
            .char_indices()
            .next_back()
            .map_or(0, |(idx, _)| idx);
    }

    pub fn move_right(&mut self) {
        if self.cursor >= self.input.len() {
            return;
        }
        if let Some(ch) = self.input[self.cursor..].chars().next() {
            self.cursor += ch.len_utf8();
        }
    }

    pub fn take_input(&mut self) -> String {
        let text = std::mem::take(&mut self.input);
        self.cursor = 0;
        self.history_idx = None;
        if !text.trim().is_empty() {
            self.history.push(text.clone());
        }
        text
    }

    pub fn history_up(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let next = match self.history_idx {
            None => self.history.len() - 1,
            Some(0) => 0,
            Some(i) => i - 1,
        };
        self.history_idx = Some(next);
        self.input = self.history[next].clone();
        self.cursor = self.input.len();
    }

    pub fn history_down(&mut self) {
        let Some(idx) = self.history_idx else {
            return;
        };
        if idx + 1 >= self.history.len() {
            self.history_idx = None;
            self.input.clear();
            self.cursor = 0;
        } else {
            let next = idx + 1;
            self.history_idx = Some(next);
            self.input = self.history[next].clone();
            self.cursor = self.input.len();
        }
    }

    pub fn ensure_assistant_entry(&mut self) -> &mut TranscriptItem {
        let needs_new = !matches!(self.items.last(), Some(TranscriptItem::Assistant { .. }));
        if needs_new {
            self.items.push(TranscriptItem::Assistant {
                provider: self.provider.clone(),
                model: self.model.clone(),
                thinking: String::new(),
                text: String::new(),
            });
        }
        self.items.last_mut().expect("just pushed assistant item")
    }

    pub fn append_text_delta(&mut self, delta: &str) {
        if let TranscriptItem::Assistant { text, .. } = self.ensure_assistant_entry() {
            text.push_str(delta);
        }
    }

    pub fn append_thinking_delta(&mut self, delta: &str) {
        if let TranscriptItem::Assistant { thinking, .. } = self.ensure_assistant_entry() {
            thinking.push_str(delta);
        }
    }

    pub fn upsert_tool(
        &mut self,
        id: &str,
        title: &str,
        status: ToolCallStatus,
        preview: Option<String>,
    ) {
        if let Some(TranscriptItem::Tool {
            title: existing_title,
            status: existing_status,
            preview: existing_preview,
            ..
        }) = self
            .items
            .iter_mut()
            .rev()
            .find(|item| matches!(item, TranscriptItem::Tool { id: tid, .. } if tid == id))
        {
            if title != "tool_result" {
                title.clone_into(existing_title);
            }
            *existing_status = status;
            if preview.is_some() {
                *existing_preview = preview;
            }
            return;
        }
        self.items.push(TranscriptItem::Tool {
            id: id.to_owned(),
            title: title.to_owned(),
            status,
            preview,
        });
    }

    pub fn push_system(&mut self, text: impl Into<String>, is_error: bool) {
        self.items.push(TranscriptItem::System {
            text: text.into(),
            is_error,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slash_command_parsing() {
        assert_eq!(parse_slash_command("/help"), Some(SlashCommand::Help));
        assert_eq!(
            parse_slash_command("/handoff codex"),
            Some(SlashCommand::Handoff("codex".to_owned()))
        );
        assert_eq!(
            parse_slash_command("/provider gemini"),
            Some(SlashCommand::SwitchProvider("gemini".to_owned()))
        );
        assert_eq!(
            parse_slash_command("/model gpt-6.1-sol"),
            Some(SlashCommand::Model(Some("gpt-6.1-sol".to_owned())))
        );
        assert_eq!(parse_slash_command("hello"), None);
    }

    #[test]
    fn expands_at_file_references() {
        let dir = std::env::temp_dir().join(format!("uagent-at-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("hello.txt"), "world-content").unwrap();
        let expanded = expand_at_files("Check @hello.txt please", &dir);
        assert!(expanded.contains("world-content"));
        assert!(expanded.contains("Check @hello.txt please"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
