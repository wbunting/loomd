use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use loomd_core::{
    ApprovalMode, ApprovalRequest, ModelInfo, ProviderHealth, RankedProvider, SessionRecord,
    SessionStore, ThinkingLevel, ToolCallStatus, UiDialogRequest, UsageStats,
};
use serde_json::Value;

use crate::editor::PiEditor;
use crate::menu::{
    AutocompleteState, AutocompleteTrigger, INLINE_MENU_MAX_VISIBLE, MenuItem, PickerState,
    SlashArgKind, collect_workspace_files, detect_trigger, file_items, filter_menu_items,
    handoff_items, model_items, session_items, slash_command_items, theme_items, thinking_items,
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

/// Active interactive inline dialog for a Pi RPC or bridged extension UI request.
#[derive(Debug, Clone)]
pub struct PendingUiDialog {
    pub request: UiDialogRequest,
    pub origin: DialogOrigin,
    pub selected: usize,
    pub text_input: String,
}

/// Severity/tone for system lines in the transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeLevel {
    Info,
    Warning,
    Error,
    Muted,
}

/// Single entry displayed in the Pi-style borderless transcript.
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
        kind: Option<String>,
        status: ToolCallStatus,
        input: Option<Value>,
        output: Option<String>,
    },
    Bash {
        command: String,
        output: String,
        exit_code: Option<i32>,
        excluded_from_context: bool,
    },
    HotkeysTable,
    System {
        text: String,
        level: NoticeLevel,
    },
}

/// Parsed slash command from the editor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashCommand {
    Settings,
    Hotkeys,
    Providers,
    SwitchProvider(Option<String>),
    Handoff(Option<String>),
    Model(Option<String>),
    Thinking(Option<String>),
    Approval(Option<String>),
    NewSession,
    Resume(Option<String>),
    Name(Option<String>),
    SessionInfo,
    Compact(Option<String>),
    Copy,
    Mcp,
    Skills,
    Theme(Option<String>),
    Reload,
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
        "settings" => SlashCommand::Settings,
        "hotkeys" | "help" | "?" => SlashCommand::Hotkeys,
        "providers" | "list" => SlashCommand::Providers,
        "provider" | "switch" | "use" => SlashCommand::SwitchProvider(opt_arg),
        "handoff" | "transfer" => SlashCommand::Handoff(opt_arg),
        "model" | "models" => SlashCommand::Model(opt_arg),
        "thinking" => SlashCommand::Thinking(opt_arg),
        "approval" | "mode" => SlashCommand::Approval(opt_arg),
        "new" | "clear" => SlashCommand::NewSession,
        "resume" | "load" => SlashCommand::Resume(opt_arg),
        "name" => SlashCommand::Name(opt_arg),
        "session" | "sessions" | "history" => SlashCommand::SessionInfo,
        "compact" => SlashCommand::Compact(opt_arg),
        "copy" => SlashCommand::Copy,
        "mcp" => SlashCommand::Mcp,
        "skills" | "extensions" | "ext" | "prompts" => SlashCommand::Skills,
        "theme" | "themes" => SlashCommand::Theme(opt_arg),
        "reload" => SlashCommand::Reload,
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

/// Detect the active Git branch for `cwd` (displayed in Pi's footer: `/path (branch)`).
#[must_use]
pub fn detect_git_branch(cwd: &Path) -> Option<String> {
    let out = Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(cwd)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let branch = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if branch.is_empty() {
        None
    } else {
        Some(branch)
    }
}

/// Cumulative token/cost telemetry rendered in Pi's footer.
#[derive(Debug, Default, Clone)]
pub struct SessionTelemetry {
    pub total_input: u64,
    pub total_output: u64,
    pub total_cache_read: u64,
    pub total_cache_write: u64,
    pub total_cost_usd: f64,
    pub last_context_tokens: u64,
    pub context_window: Option<u64>,
    pub has_usage: bool,
}

impl SessionTelemetry {
    pub fn record(&mut self, stats: &UsageStats) {
        self.has_usage = true;
        if let Some(i) = stats.input_tokens {
            self.total_input = self.total_input.saturating_add(i);
        }
        if let Some(o) = stats.output_tokens {
            self.total_output = self.total_output.saturating_add(o);
        }
        if let Some(cr) = stats.cache_read_tokens {
            self.total_cache_read = self.total_cache_read.saturating_add(cr);
        }
        if let Some(cw) = stats.cache_write_tokens {
            self.total_cache_write = self.total_cache_write.saturating_add(cw);
        }
        if let Some(c) = stats.cost_usd {
            self.total_cost_usd += c;
        }
        if let Some(ctx) = stats.context_tokens {
            self.last_context_tokens = ctx;
        } else if let Some(i) = stats.input_tokens {
            self.last_context_tokens =
                i + stats.cache_read_tokens.unwrap_or(0) + stats.cache_write_tokens.unwrap_or(0);
        }
        if let Some(win) = stats.context_window {
            self.context_window = Some(win);
        }
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

/// Summary of active Pi compatibility & MCP resources for the startup banner & `/mcp`.
#[derive(Debug, Default, Clone)]
pub struct ResourceSummary {
    pub skill_names: Vec<String>,
    pub prompt_names: Vec<String>,
    pub extension_names: Vec<String>,
    pub mcp_servers: Vec<(String, Vec<String>)>, // (server_name, tool_names)
    pub theme_entries: Vec<(String, String)>,    // (theme_name, source)
}

/// In-memory UI state for the interactive Pi-fidelity TUI.
pub struct AppState {
    pub cwd: PathBuf,
    pub git_branch: Option<String>,
    pub provider: String,
    pub model: Option<String>,
    pub thinking_level: ThinkingLevel,
    pub available_thinking_levels: Vec<ThinkingLevel>,
    pub approval: ApprovalMode,
    pub session_id: String,
    pub session_name: Option<String>,

    // Display preferences (mirroring Pi settings.json)
    pub hide_thinking: bool,
    pub expand_tools: bool,
    pub quiet_startup: bool,
    pub show_startup_details: bool,
    pub auto_compact: bool,
    pub editor_padding_x: usize,
    pub autocomplete_max_items: usize,

    // Transcript & editor
    pub items: Vec<TranscriptItem>,
    pub editor: PiEditor,
    pub streaming: bool,
    pub running_bash: bool,
    pub scroll_from_bottom: u16,

    // Queued messages (Pi steer & follow-up) and pending `!` bash context
    pub queued_steering: Vec<String>,
    pub queued_followups: Vec<String>,
    pub pending_bash_context: Vec<(String, String)>,

    // Inline modals / dialogs / widgets
    pub pending_approval: Option<ApprovalRequest>,
    pub approval_selected: usize,
    pub pending_dialog: Option<PendingUiDialog>,
    pub status_badges: BTreeMap<String, String>,
    pub above_widgets: BTreeMap<String, Vec<String>>,
    pub below_widgets: BTreeMap<String, Vec<String>>,

    // Theme & telemetry
    pub theme_name: String,
    pub theme: UiTheme,
    pub telemetry: SessionTelemetry,
    pub spinner_tick: usize,
    pub transient_notice: Option<String>,
    pub ctrl_c_armed_at: Option<Instant>,

    // Autocomplete, selectors, caches
    pub autocomplete: AutocompleteState,
    pub picker: Option<PickerState>,
    pub cached_models: Vec<ModelInfo>,
    pub models_loaded: bool,
    pub provider_models: BTreeMap<String, Vec<ModelInfo>>,
    pub ranked_providers: Vec<RankedProvider>,
    pub cached_providers: Vec<ProviderHealth>,
    pub cached_files: Vec<String>,
    pub files_loaded: bool,
    pub cached_sessions: Vec<SessionRecord>,
    pub dynamic_commands: Vec<MenuItem>,
    pub resources: ResourceSummary,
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
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Self::with_cwd(cwd, provider, model, approval, session_id)
    }

    #[must_use]
    pub fn with_cwd(
        cwd: PathBuf,
        provider: String,
        model: Option<String>,
        approval: ApprovalMode,
        session_id: String,
    ) -> Self {
        let git_branch = detect_git_branch(&cwd);
        Self {
            cwd,
            git_branch,
            provider,
            model,
            thinking_level: ThinkingLevel::Medium,
            available_thinking_levels: ThinkingLevel::standard().to_vec(),
            approval,
            session_id,
            session_name: None,
            hide_thinking: false,
            expand_tools: false,
            quiet_startup: false,
            show_startup_details: false,
            auto_compact: true,
            editor_padding_x: 2,
            autocomplete_max_items: INLINE_MENU_MAX_VISIBLE,
            items: Vec::new(),
            editor: PiEditor::default(),
            streaming: false,
            running_bash: false,
            scroll_from_bottom: 0,
            queued_steering: Vec::new(),
            queued_followups: Vec::new(),
            pending_bash_context: Vec::new(),
            pending_approval: None,
            approval_selected: 0,
            pending_dialog: None,
            status_badges: BTreeMap::new(),
            above_widgets: BTreeMap::new(),
            below_widgets: BTreeMap::new(),
            theme_name: "dark".to_owned(),
            theme: UiTheme::dark(),
            telemetry: SessionTelemetry::default(),
            spinner_tick: 0,
            transient_notice: None,
            ctrl_c_armed_at: None,
            autocomplete: AutocompleteState::default(),
            picker: None,
            cached_models: Vec::new(),
            models_loaded: false,
            provider_models: BTreeMap::new(),
            ranked_providers: Vec::new(),
            cached_providers: Vec::new(),
            cached_files: Vec::new(),
            files_loaded: false,
            cached_sessions: Vec::new(),
            dynamic_commands: Vec::new(),
            resources: ResourceSummary::default(),
            screen: ScreenSnapshot::default(),
            selection: None,
            last_click: None,
            copied_badge_until: None,
        }
    }

    pub fn set_notice(&mut self, msg: impl Into<String>) {
        self.transient_notice = Some(msg.into());
    }

    pub fn clear_notice(&mut self) {
        self.transient_notice = None;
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

    /// Recompute the inline autocomplete menu directly below the editor.
    pub fn refresh_autocomplete(&mut self, cwd: &Path, store: &SessionStore) {
        self.autocomplete.on_input_changed(&self.editor.text);
        if self.autocomplete.dismissed {
            return;
        }

        let trigger = detect_trigger(&self.editor.text, self.editor.cursor);
        let Some(trig) = trigger else {
            self.autocomplete
                .update(None, Vec::new(), self.autocomplete_max_items);
            return;
        };

        let items = match &trig {
            AutocompleteTrigger::SlashCommand { query } => {
                let all = slash_command_items(&self.dynamic_commands);
                filter_menu_items(&all, query)
            }
            AutocompleteTrigger::SlashArg { kind, query, .. } => match kind {
                SlashArgKind::Provider | SlashArgKind::Handoff => {
                    let base = handoff_items(
                        &self.cached_providers,
                        &self.ranked_providers,
                        &self.provider_models,
                        &self.provider,
                        self.model.as_deref(),
                        self.thinking_level,
                    );
                    filter_menu_items(&base, query)
                }
                SlashArgKind::Model => {
                    let base = model_items(&self.cached_models, self.model.as_deref());
                    filter_menu_items(&base, query)
                }
                SlashArgKind::Thinking => {
                    let base =
                        thinking_items(&self.available_thinking_levels, self.thinking_level);
                    filter_menu_items(&base, query)
                }
                SlashArgKind::Theme => {
                    let base = theme_items(&self.resources.theme_entries, &self.theme_name);
                    filter_menu_items(&base, query)
                }
                SlashArgKind::Resume => {
                    self.cached_sessions = store.list_sessions(50).unwrap_or_default();
                    let base = session_items(&self.cached_sessions, &self.session_id, None);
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

        self.autocomplete
            .update(Some(trig), items, self.autocomplete_max_items);
    }

    /// Apply the currently highlighted inline autocomplete suggestion into the editor (`Tab` behavior).
    pub fn accept_autocomplete_completion(&mut self, cwd: &Path, store: &SessionStore) -> bool {
        let Some(trigger) = self.autocomplete.trigger.clone() else {
            return false;
        };
        let Some(selected) = self.autocomplete.selected_item().cloned() else {
            return false;
        };

        match trigger {
            AutocompleteTrigger::SlashCommand { .. } => {
                let mut completed = format!("/{}", selected.item.value);
                if selected.item.accepts_arg {
                    completed.push(' ');
                }
                self.editor.set_text(completed);
                self.autocomplete.on_input_changed(&self.editor.text);
                if selected.item.accepts_arg {
                    self.refresh_autocomplete(cwd, store);
                } else {
                    self.autocomplete.dismiss(&self.editor.text);
                }
                true
            }
            AutocompleteTrigger::SlashArg { arg_start, .. } => {
                let prefix =
                    self.editor.text[..arg_start.min(self.editor.text.len())].to_owned();
                self.editor
                    .set_text(format!("{prefix}{}", selected.item.value));
                self.autocomplete.dismiss(&self.editor.text);
                true
            }
            AutocompleteTrigger::AtFile {
                token_start,
                token_end,
                ..
            } => {
                let start = token_start.min(self.editor.text.len());
                let end = token_end.min(self.editor.text.len());
                let is_dir = selected.item.value.ends_with('/');
                let replacement = if is_dir {
                    format!("@{}", selected.item.value)
                } else {
                    format!("@{} ", selected.item.value)
                };
                self.editor.text.replace_range(start..end, &replacement);
                self.editor.cursor = start + replacement.len();
                self.autocomplete.on_input_changed(&self.editor.text);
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
        kind: Option<String>,
        status: ToolCallStatus,
        input: Option<Value>,
        output: Option<String>,
    ) {
        if let Some(TranscriptItem::Tool {
            title: existing_title,
            kind: existing_kind,
            status: existing_status,
            input: existing_input,
            output: existing_output,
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
            if kind.is_some() {
                *existing_kind = kind;
            }
            *existing_status = status;
            if input.is_some() {
                *existing_input = input;
            }
            if output.is_some() {
                *existing_output = output;
            }
            return;
        }
        self.items.push(TranscriptItem::Tool {
            id: id.to_owned(),
            title: title.to_owned(),
            kind,
            status,
            input,
            output,
        });
    }

    pub fn push_system(&mut self, text: impl Into<String>, is_error: bool) {
        self.items.push(TranscriptItem::System {
            text: text.into(),
            level: if is_error {
                NoticeLevel::Error
            } else {
                NoticeLevel::Muted
            },
        });
    }

    pub fn push_notice(&mut self, text: impl Into<String>, level: NoticeLevel) {
        self.items.push(TranscriptItem::System {
            text: text.into(),
            level,
        });
    }

    /// Return the latest non-empty assistant response text (for `/copy` and `Ctrl+X`).
    #[must_use]
    pub fn last_assistant_text(&self) -> Option<&str> {
        self.items.iter().rev().find_map(|item| match item {
            TranscriptItem::Assistant { text, .. } if !text.trim().is_empty() => {
                Some(text.as_str())
            }
            _ => None,
        })
    }

    /// Update active context window from the currently selected model in `cached_models`.
    pub fn sync_context_window_from_models(&mut self) {
        if let Some(ref active) = self.model
            && let Some(info) = self.cached_models.iter().find(|m| {
                m.id == *active || m.id.ends_with(&format!("/{active}"))
            })
            && let Some(cw) = info.context_window
        {
            self.telemetry.context_window = Some(cw);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slash_command_parsing() {
        assert_eq!(parse_slash_command("/hotkeys"), Some(SlashCommand::Hotkeys));
        assert_eq!(parse_slash_command("/help"), Some(SlashCommand::Hotkeys));
        assert_eq!(
            parse_slash_command("/settings"),
            Some(SlashCommand::Settings)
        );
        assert_eq!(
            parse_slash_command("/thinking high"),
            Some(SlashCommand::Thinking(Some("high".to_owned())))
        );
        assert_eq!(
            parse_slash_command("/handoff codex"),
            Some(SlashCommand::Handoff(Some("codex".to_owned())))
        );
        assert_eq!(
            parse_slash_command("/provider gemini"),
            Some(SlashCommand::SwitchProvider(Some("gemini".to_owned())))
        );
        assert_eq!(
            parse_slash_command("/model gpt-6.1-sol"),
            Some(SlashCommand::Model(Some("gpt-6.1-sol".to_owned())))
        );
        assert_eq!(
            parse_slash_command("/compact focus on tests"),
            Some(SlashCommand::Compact(Some("focus on tests".to_owned())))
        );
        assert_eq!(parse_slash_command("/mcp"), Some(SlashCommand::Mcp));
        assert_eq!(parse_slash_command("/skills"), Some(SlashCommand::Skills));
        assert_eq!(parse_slash_command("/reload"), Some(SlashCommand::Reload));
        assert_eq!(parse_slash_command("/copy"), Some(SlashCommand::Copy));
        assert_eq!(
            parse_slash_command("/name refactor-tui"),
            Some(SlashCommand::Name(Some("refactor-tui".to_owned())))
        );
        assert_eq!(
            parse_slash_command("/skill:pdf-tools extract report.pdf"),
            Some(SlashCommand::Custom {
                name: "skill:pdf-tools".to_owned(),
                args: "extract report.pdf".to_owned(),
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
