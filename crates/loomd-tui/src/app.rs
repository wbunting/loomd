use std::collections::BTreeMap;
use std::path::Path;
use std::time::Instant;

use loomd_core::{
    ApprovalMode, ApprovalRequest, ModelInfo, ProviderHealth, SessionRecord, SessionStore,
    ToolCallStatus, UiDialogRequest, UsageStats,
};

use crate::editor;
use crate::menu::{
    AutocompleteState, AutocompleteTrigger, PickerState, SlashArgKind, approval_items,
    collect_workspace_files, detect_trigger, file_items, filter_menu_items, model_items,
    provider_items, session_items, slash_command_items,
};
use crate::selection::{
    COPIED_BADGE_DURATION, ClickRecord, ScreenPos, ScreenSnapshot, TextSelection, clamp_pos,
};
use crate::theme::UiTheme;

/// Which component originated an active extension UI dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogOrigin {
    Driver,
    PiBridge,
}

/// Active interactive modal for a Pi RPC or bridged extension UI dialog.
#[derive(Debug, Clone)]
pub struct PendingUiDialog {
    pub request: UiDialogRequest,
    pub origin: DialogOrigin,
    pub selected: usize,
    pub text_input: String,
}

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
    SwitchProvider(Option<String>),
    Handoff(Option<String>),
    Model(Option<String>),
    Approval(Option<String>),
    Sessions,
    Resume(Option<String>),
    Theme(Option<String>),
    Extensions,
    Clear,
    Quit,
    /// Unrecognized built-in slash command (may match a Pi prompt template, `/skill:...`,
    /// bridged extension command, or native Pi RPC command).
    Custom {
        name: String,
        args: String,
    },
}

/// Returns `true` when `token` matches a built-in `loomd` slash command name or alias.
#[must_use]
fn is_builtin_slash_command(token: &str) -> bool {
    matches!(
        token.to_ascii_lowercase().as_str(),
        "help"
            | "?"
            | "providers"
            | "list"
            | "provider"
            | "switch"
            | "use"
            | "handoff"
            | "transfer"
            | "model"
            | "models"
            | "approval"
            | "mode"
            | "sessions"
            | "history"
            | "resume"
            | "load"
            | "theme"
            | "themes"
            | "extensions"
            | "ext"
            | "skills"
            | "prompts"
            | "clear"
            | "new"
            | "quit"
            | "exit"
            | "q"
    )
}

/// Returns `true` when `token` ends with a common image file extension (case-insensitive).
#[must_use]
fn has_image_extension(token: &str) -> bool {
    let cleaned = token.trim_end_matches(|c: char| {
        matches!(c, ',' | '.' | ';' | ':' | ')' | ']' | '}' | '"' | '\'')
    });
    let Some((_, ext)) = cleaned.rsplit_once('.') else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "webp"
            | "bmp"
            | "svg"
            | "tif"
            | "tiff"
            | "ico"
            | "heic"
            | "heif"
            | "avif"
            | "jxl"
            | "ppm"
            | "pgm"
            | "pbm"
    )
}

/// Returns `true` when the leading token after `/` looks like a filesystem or image path
/// (e.g. `/home/will/dl/screenshots/shot.png`, `/tmp/foo.txt`, `/screenshot.png`, `//comment`)
/// rather than a slash command name.
#[must_use]
pub fn looks_like_slash_path(token_after_slash: &str) -> bool {
    if token_after_slash.is_empty() {
        return false;
    }
    if token_after_slash.contains('/') || token_after_slash.contains('\\') {
        return true;
    }
    if has_image_extension(token_after_slash) {
        return true;
    }
    if is_builtin_slash_command(token_after_slash) {
        return false;
    }
    let candidate = format!("/{token_after_slash}");
    Path::new(&candidate).is_file()
}

/// Parse `/command args` from user input.
#[must_use]
pub fn parse_slash_command(input: &str) -> Option<SlashCommand> {
    let trimmed = input.trim();
    let rest = trimmed.strip_prefix('/')?;
    let (raw_cmd, raw_args) = match rest.split_once(char::is_whitespace) {
        Some((c, a)) => (c, a.trim()),
        None => (rest, ""),
    };
    if raw_cmd.is_empty() || looks_like_slash_path(raw_cmd) {
        return None;
    }
    let cmd = raw_cmd.to_ascii_lowercase();
    let opt_arg = if raw_args.is_empty() {
        None
    } else {
        Some(raw_args.to_owned())
    };

    Some(match cmd.as_str() {
        "help" | "?" => SlashCommand::Help,
        "providers" | "list" => SlashCommand::Providers,
        "provider" | "switch" | "use" => SlashCommand::SwitchProvider(opt_arg),
        "handoff" | "transfer" => SlashCommand::Handoff(opt_arg),
        "model" | "models" => SlashCommand::Model(opt_arg),
        "approval" | "mode" => SlashCommand::Approval(opt_arg),
        "sessions" | "history" => SlashCommand::Sessions,
        "resume" | "load" => SlashCommand::Resume(opt_arg),
        "theme" | "themes" => SlashCommand::Theme(opt_arg),
        "extensions" | "ext" | "skills" | "prompts" => SlashCommand::Extensions,
        "clear" | "new" => SlashCommand::Clear,
        "quit" | "exit" | "q" => SlashCommand::Quit,
        _ => SlashCommand::Custom {
            name: raw_cmd.to_owned(),
            args: raw_args.to_owned(),
        },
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
    pub composer_scroll: usize,
    pub composer_width: u16,
    pub preferred_col: Option<usize>,
    pub history: Vec<String>,
    pub history_idx: Option<usize>,
    pub streaming: bool,
    pub scroll_from_bottom: u16,
    pub pending_approval: Option<ApprovalRequest>,
    pub approval_selected: usize,
    pub pending_dialog: Option<PendingUiDialog>,
    pub status_badges: BTreeMap<String, String>,
    pub above_widgets: BTreeMap<String, Vec<String>>,
    pub below_widgets: BTreeMap<String, Vec<String>>,
    pub theme_name: String,
    pub theme: UiTheme,
    pub last_usage: Option<UsageStats>,
    pub spinner_tick: usize,
    pub status_hint: String,
    pub autocomplete: AutocompleteState,
    pub picker: Option<PickerState>,
    pub cached_models: Vec<ModelInfo>,
    pub models_loaded: bool,
    pub cached_providers: Vec<ProviderHealth>,
    pub cached_files: Vec<String>,
    pub files_loaded: bool,
    pub cached_sessions: Vec<SessionRecord>,
    pub screen: ScreenSnapshot,
    pub selection: Option<TextSelection>,
    pub last_click: Option<ClickRecord>,
    pub copied_badge_until: Option<Instant>,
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
                text: "Connected. Type a prompt, @file to attach context, or / for commands."
                    .to_owned(),
                is_error: false,
            }],
            input: String::new(),
            cursor: 0,
            composer_scroll: 0,
            composer_width: 0,
            preferred_col: None,
            history: Vec::new(),
            history_idx: None,
            streaming: false,
            scroll_from_bottom: 0,
            pending_approval: None,
            approval_selected: 0,
            pending_dialog: None,
            status_badges: BTreeMap::new(),
            above_widgets: BTreeMap::new(),
            below_widgets: BTreeMap::new(),
            theme_name: "default".to_owned(),
            theme: UiTheme::default(),
            last_usage: None,
            spinner_tick: 0,
            status_hint: "Ready".to_owned(),
            autocomplete: AutocompleteState::default(),
            picker: None,
            cached_models: Vec::new(),
            models_loaded: false,
            cached_providers: Vec::new(),
            cached_files: Vec::new(),
            files_loaded: false,
            cached_sessions: Vec::new(),
            screen: ScreenSnapshot::default(),
            selection: None,
            last_click: None,
            copied_badge_until: None,
        }
    }

    /// Start a left-button click/drag (or double-/triple-click) text selection at `(col, row)`.
    pub fn begin_selection(&mut self, col: u16, row: u16, now: Instant) {
        let Some((bounds, pos)) = self.screen.resolve_bounds_and_pos(col, row) else {
            self.selection = None;
            return;
        };
        let count = ScreenSnapshot::next_click_count(self.last_click, pos, now);
        self.last_click = Some(ClickRecord { at: now, pos, count });

        let selection = match count {
            2 => {
                let (anchor, focus) = self.screen.word_bounds_at(bounds, pos);
                TextSelection {
                    bounds,
                    anchor,
                    focus,
                    dragging: true,
                    has_moved: true,
                }
            }
            3 => TextSelection {
                bounds,
                anchor: ScreenPos {
                    col: bounds.left(),
                    row: pos.row,
                },
                focus: ScreenPos {
                    col: bounds.right().saturating_sub(1).max(bounds.left()),
                    row: pos.row,
                },
                dragging: true,
                has_moved: true,
            },
            _ => TextSelection {
                bounds,
                anchor: pos,
                focus: pos,
                dragging: true,
                has_moved: false,
            },
        };
        self.selection = Some(selection);
    }

    /// Extend the active drag selection to `(col, row)`.
    pub fn update_selection(&mut self, col: u16, row: u16) {
        let Some(sel) = self.selection.as_mut() else {
            return;
        };
        if !sel.dragging {
            return;
        }
        let pos = clamp_pos(sel.bounds, col, row);
        if self.last_click.is_some_and(|c| c.count > 1 && c.pos == pos) {
            return;
        }
        if pos != sel.anchor {
            sel.has_moved = true;
        }
        sel.focus = pos;
    }

    /// Finalize an active drag selection on mouse release.
    /// Returns the non-empty selected text to copy and arms the ` Copied! ` badge, or `None` for
    /// a plain click / blank drag.
    pub fn finish_selection(&mut self, col: u16, row: u16, now: Instant) -> Option<String> {
        let mut sel = self.selection?;
        if !sel.dragging {
            return None;
        }
        let pos = clamp_pos(sel.bounds, col, row);
        let is_unmoved_multiclick = self.last_click.is_some_and(|c| c.count > 1 && c.pos == pos);
        if !is_unmoved_multiclick {
            if pos != sel.anchor {
                sel.has_moved = true;
            }
            sel.focus = pos;
        }
        sel.dragging = false;

        if !sel.is_visible() {
            self.selection = None;
            return None;
        }

        let text = self.screen.extract_text(&sel);
        if text.trim().is_empty() {
            self.selection = None;
            return None;
        }

        self.selection = Some(sel);
        self.copied_badge_until = Some(now + COPIED_BADGE_DURATION);
        Some(text)
    }

    /// Clear any selection highlight.
    pub fn clear_selection(&mut self) {
        self.selection = None;
    }

    /// Clear a completed selection highlight (leaving an in-progress drag intact).
    pub fn clear_idle_selection(&mut self) {
        if self.selection.as_ref().is_some_and(|s| !s.dragging) {
            self.selection = None;
        }
    }

    /// Clear the ` Copied! ` badge once its display duration has elapsed.
    pub fn expire_copied_badge(&mut self, now: Instant) {
        if self.copied_badge_until.is_some_and(|until| now >= until) {
            self.copied_badge_until = None;
        }
    }

    /// Returns `true` while the upper-right ` Copied! ` badge should be rendered.
    #[must_use]
    pub fn is_copied_badge_visible(&self, now: Instant) -> bool {
        self.copied_badge_until.is_some_and(|until| now < until)
    }

    #[must_use]
    pub fn composer_content_width(&self) -> usize {
        let width = if self.composer_width > 0 {
            self.composer_width
        } else {
            80
        };
        editor::content_width(width)
    }

    pub fn insert_char(&mut self, c: char) {
        self.input.insert(self.cursor, c);
        self.cursor += c.len_utf8();
        self.preferred_col = None;
        self.history_idx = None;
        self.autocomplete.on_input_changed(&self.input);
    }

    pub fn insert_str(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.input.insert_str(self.cursor, text);
        self.cursor += text.len();
        self.preferred_col = None;
        self.history_idx = None;
        self.autocomplete.on_input_changed(&self.input);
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
        self.preferred_col = None;
        self.history_idx = None;
        self.autocomplete.on_input_changed(&self.input);
    }

    pub fn delete_forward(&mut self) {
        if self.cursor >= self.input.len() {
            return;
        }
        if let Some(ch) = self.input[self.cursor..].chars().next() {
            self.input.drain(self.cursor..self.cursor + ch.len_utf8());
            self.preferred_col = None;
            self.history_idx = None;
            self.autocomplete.on_input_changed(&self.input);
        }
    }

    pub fn clear_input(&mut self) {
        self.input.clear();
        self.cursor = 0;
        self.composer_scroll = 0;
        self.preferred_col = None;
        self.history_idx = None;
        self.autocomplete.on_input_changed(&self.input);
    }

    pub fn kill_to_line_end(&mut self) {
        if self.cursor >= self.input.len() {
            return;
        }
        let rest = &self.input[self.cursor..];
        let end = match rest.find('\n') {
            Some(0) => self.cursor + 1,
            Some(off) => self.cursor + off,
            None => self.input.len(),
        };
        self.input.drain(self.cursor..end);
        self.preferred_col = None;
        self.history_idx = None;
        self.autocomplete.on_input_changed(&self.input);
    }

    pub fn delete_word_back(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let before = &self.input[..self.cursor];
        let trimmed_len = before.trim_end().len();
        let new_cursor = before[..trimmed_len]
            .rfind(char::is_whitespace)
            .map_or(0, |idx| {
                idx + before[idx..].chars().next().map_or(1, char::len_utf8)
            });
        self.input.drain(new_cursor..self.cursor);
        self.cursor = new_cursor;
        self.preferred_col = None;
        self.history_idx = None;
        self.autocomplete.on_input_changed(&self.input);
    }

    pub fn move_left(&mut self) {
        if self.cursor == 0 {
            return;
        }
        self.cursor = self.input[..self.cursor]
            .char_indices()
            .next_back()
            .map_or(0, |(idx, _)| idx);
        self.preferred_col = None;
    }

    pub fn move_right(&mut self) {
        if self.cursor >= self.input.len() {
            return;
        }
        if let Some(ch) = self.input[self.cursor..].chars().next() {
            self.cursor += ch.len_utf8();
        }
        self.preferred_col = None;
    }

    pub fn move_word_left(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let before = &self.input[..self.cursor];
        let trimmed_len = before.trim_end().len();
        self.cursor = before[..trimmed_len]
            .rfind(char::is_whitespace)
            .map_or(0, |idx| {
                idx + before[idx..].chars().next().map_or(1, char::len_utf8)
            });
        self.preferred_col = None;
    }

    pub fn move_word_right(&mut self) {
        if self.cursor >= self.input.len() {
            return;
        }
        let rest = &self.input[self.cursor..];
        let mut iter = rest.char_indices().peekable();
        // Skip current non-whitespace word (if any), then skip following whitespace.
        while let Some(&(_, ch)) = iter.peek() {
            if ch.is_whitespace() {
                break;
            }
            iter.next();
        }
        while let Some(&(_, ch)) = iter.peek() {
            if !ch.is_whitespace() {
                break;
            }
            iter.next();
        }
        self.cursor = match iter.peek() {
            Some(&(off, _)) => self.cursor + off,
            None => self.input.len(),
        };
        self.preferred_col = None;
    }

    pub fn move_line_start(&mut self) {
        let before = &self.input[..self.cursor.min(self.input.len())];
        self.cursor = before.rfind('\n').map_or(0, |idx| idx + 1);
        self.preferred_col = None;
    }

    pub fn move_line_end(&mut self) {
        let cur = self.cursor.min(self.input.len());
        self.cursor = self.input[cur..]
            .find('\n')
            .map_or(self.input.len(), |off| cur + off);
        self.preferred_col = None;
    }

    /// Move cursor up one wrapped visual line inside the prompt composer.
    /// Returns `true` if the cursor moved within the prompt, or `false` if already on row 0.
    pub fn move_cursor_up(&mut self) -> bool {
        let layout = editor::layout_text(&self.input, self.cursor, self.composer_content_width());
        if layout.cursor_row == 0 {
            return false;
        }
        let target_col = self.preferred_col.unwrap_or(layout.cursor_col);
        self.preferred_col = Some(target_col);
        let prev_line = &layout.lines[layout.cursor_row - 1];
        self.cursor = editor::byte_offset_for_col(&self.input, prev_line, target_col);
        true
    }

    /// Move cursor down one wrapped visual line inside the prompt composer.
    /// Returns `true` if the cursor moved within the prompt, or `false` if already on the last row.
    pub fn move_cursor_down(&mut self) -> bool {
        let layout = editor::layout_text(&self.input, self.cursor, self.composer_content_width());
        if layout.cursor_row + 1 >= layout.lines.len() {
            return false;
        }
        let target_col = self.preferred_col.unwrap_or(layout.cursor_col);
        self.preferred_col = Some(target_col);
        let next_line = &layout.lines[layout.cursor_row + 1];
        self.cursor = editor::byte_offset_for_col(&self.input, next_line, target_col);
        true
    }

    /// Handle Up arrow in the prompt composer: move up visual lines first, then browse history
    /// when empty or already navigating history (matching Pi's `Editor`).
    pub fn handle_up_arrow(&mut self) {
        if self.move_cursor_up() {
            return;
        }
        if self.input.is_empty() || self.history_idx.is_some() {
            self.history_up();
        }
    }

    /// Handle Down arrow in the prompt composer: move down visual lines first, then step
    /// forward in history when browsing history (matching Pi's `Editor`).
    pub fn handle_down_arrow(&mut self) {
        if self.move_cursor_down() {
            return;
        }
        if self.history_idx.is_some() {
            self.history_down();
        }
    }

    pub fn take_input(&mut self) -> String {
        let text = std::mem::take(&mut self.input);
        self.cursor = 0;
        self.composer_scroll = 0;
        self.preferred_col = None;
        self.history_idx = None;
        self.autocomplete = AutocompleteState::default();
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
        self.composer_scroll = 0;
        self.preferred_col = None;
        self.autocomplete.on_input_changed(&self.input);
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
        self.composer_scroll = 0;
        self.preferred_col = None;
        self.autocomplete.on_input_changed(&self.input);
    }

    /// Recompute the inline autocomplete menu below the prompt from current input & cursor.
    pub fn refresh_autocomplete(&mut self, cwd: &Path, store: &SessionStore) {
        self.autocomplete.on_input_changed(&self.input);
        if self.autocomplete.dismissed {
            return;
        }

        let trigger = detect_trigger(&self.input, self.cursor);
        let Some(trig) = trigger else {
            self.autocomplete.update(None, Vec::new());
            return;
        };

        let items = match &trig {
            AutocompleteTrigger::SlashCommand { query } => {
                filter_menu_items(&slash_command_items(), query)
            }
            AutocompleteTrigger::SlashArg { kind, query, .. } => match kind {
                SlashArgKind::Provider | SlashArgKind::Handoff => {
                    let base = provider_items(&self.cached_providers, &self.provider);
                    filter_menu_items(&base, query)
                }
                SlashArgKind::Model => {
                    let base = model_items(&self.cached_models, self.model.as_deref());
                    filter_menu_items(&base, query)
                }
                SlashArgKind::Approval => {
                    let base = approval_items(self.approval);
                    filter_menu_items(&base, query)
                }
                SlashArgKind::Resume => {
                    self.cached_sessions = store.list_sessions(50).unwrap_or_default();
                    let base = session_items(&self.cached_sessions, &self.session_id);
                    filter_menu_items(&base, query)
                }
            },
            AutocompleteTrigger::AtFile { query, .. } => {
                if !self.files_loaded {
                    self.cached_files = collect_workspace_files(cwd, 4_000);
                    self.files_loaded = true;
                }
                let base = file_items(&self.cached_files);
                filter_menu_items(&base, query)
            }
        };

        self.autocomplete.update(Some(trig), items);
    }

    /// Apply the currently highlighted inline autocomplete suggestion into `self.input` (Tab behavior).
    /// Returns `true` if the input was updated.
    pub fn accept_autocomplete_completion(&mut self, cwd: &Path, store: &SessionStore) -> bool {
        let Some(trigger) = self.autocomplete.trigger.clone() else {
            return false;
        };
        let Some(selected) = self.autocomplete.selected_item().cloned() else {
            return false;
        };

        self.preferred_col = None;
        self.history_idx = None;
        match trigger {
            AutocompleteTrigger::SlashCommand { .. } => {
                let mut completed = format!("/{}", selected.item.value);
                if selected.item.accepts_arg {
                    completed.push(' ');
                }
                self.input = completed;
                self.cursor = self.input.len();
                self.autocomplete.on_input_changed(&self.input);
                if selected.item.accepts_arg {
                    self.refresh_autocomplete(cwd, store);
                } else {
                    self.autocomplete.dismiss(&self.input);
                }
                true
            }
            AutocompleteTrigger::SlashArg { arg_start, .. } => {
                let prefix = self.input[..arg_start.min(self.input.len())].to_owned();
                self.input = format!("{prefix}{}", selected.item.value);
                self.cursor = self.input.len();
                self.autocomplete.dismiss(&self.input);
                true
            }
            AutocompleteTrigger::AtFile {
                token_start,
                token_end,
                ..
            } => {
                let start = token_start.min(self.input.len());
                let end = token_end.min(self.input.len());
                let replacement = format!("@{} ", selected.item.value);
                self.input.replace_range(start..end, &replacement);
                self.cursor = start + replacement.len();
                self.autocomplete.on_input_changed(&self.input);
                self.refresh_autocomplete(cwd, store);
                true
            }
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
            Some(SlashCommand::Handoff(Some("codex".to_owned())))
        );
        assert_eq!(
            parse_slash_command("/handoff"),
            Some(SlashCommand::Handoff(None))
        );
        assert_eq!(
            parse_slash_command("/provider gemini"),
            Some(SlashCommand::SwitchProvider(Some("gemini".to_owned())))
        );
        assert_eq!(
            parse_slash_command("/provider"),
            Some(SlashCommand::SwitchProvider(None))
        );
        assert_eq!(
            parse_slash_command("/model gpt-6.1-sol"),
            Some(SlashCommand::Model(Some("gpt-6.1-sol".to_owned())))
        );
        assert_eq!(
            parse_slash_command("/resume"),
            Some(SlashCommand::Resume(None))
        );
        assert_eq!(
            parse_slash_command("/theme opencode"),
            Some(SlashCommand::Theme(Some("opencode".to_owned())))
        );
        assert_eq!(
            parse_slash_command("/extensions"),
            Some(SlashCommand::Extensions)
        );
        assert_eq!(
            parse_slash_command("/skill:pdf-tools extract report.pdf"),
            Some(SlashCommand::Custom {
                name: "skill:pdf-tools".to_owned(),
                args: "extract report.pdf".to_owned(),
            })
        );
        assert_eq!(
            parse_slash_command("/htmlbin report.html --constrain-width"),
            Some(SlashCommand::Custom {
                name: "htmlbin".to_owned(),
                args: "report.html --constrain-width".to_owned(),
            })
        );
        assert_eq!(parse_slash_command("hello"), None);
    }

    #[test]
    fn image_and_file_paths_do_not_parse_as_slash_commands() {
        assert_eq!(
            parse_slash_command("/home/will/dl/screenshots/screenshot-2026-11-29_22-19-35-856666.png"),
            None
        );
        assert_eq!(
            parse_slash_command(
                "/home/will/dl/screenshots/screenshot-2026-11-29_22-19-35-856666.png what is this?"
            ),
            None
        );
        assert_eq!(
            parse_slash_command("/home/will/my screenshots/diagram.webp"),
            None
        );
        assert_eq!(
            parse_slash_command(r"/home/will/my\ screenshots/diagram.png"),
            None
        );
        assert_eq!(parse_slash_command("/screenshot.png"), None);
        assert_eq!(parse_slash_command("/PHOTO.JPEG describe this"), None);
        assert_eq!(parse_slash_command("/etc/hosts"), None);
        assert_eq!(parse_slash_command("// not a command"), None);
    }

    #[test]
    fn expands_at_file_references() {
        let dir = std::env::temp_dir().join(format!("loomd-at-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("hello.txt"), "world-content").unwrap();
        let expanded = expand_at_files("Check @hello.txt please", &dir);
        assert!(expanded.contains("world-content"));
        assert!(expanded.contains("Check @hello.txt please"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
