//! Pi-style inline autocomplete menu (below the prompt) and interactive fzf selectors.

use std::path::Path;
use std::process::Command;

use loomd_core::{ApprovalMode, ModelInfo, ProviderHealth, SessionRecord};

use crate::app::looks_like_slash_path;
use crate::fuzzy::fuzzy_match;

/// Maximum rows shown in the inline autocomplete menu below the prompt.
pub const INLINE_MENU_MAX_VISIBLE: usize = 6;
/// Maximum rows shown in an interactive fzf selector panel (`/model`, `/provider`, etc.).
pub const PICKER_MAX_VISIBLE: usize = 10;

/// Definition of a built-in slash command shown in `/` autocomplete and `/help`.
#[derive(Debug, Clone, Copy)]
pub struct SlashCommandSpec {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub arg_hint: Option<&'static str>,
    pub description: &'static str,
    pub arg_kind: Option<SlashArgKind>,
}

/// Built-in slash command catalog in display order.
pub const SLASH_COMMANDS: &[SlashCommandSpec] = &[
    SlashCommandSpec {
        name: "model",
        aliases: &["models"],
        arg_hint: Some("[id]"),
        description: "Select or switch model (opens selector UI)",
        arg_kind: Some(SlashArgKind::Model),
    },
    SlashCommandSpec {
        name: "provider",
        aliases: &["switch", "use"],
        arg_hint: Some("[name]"),
        description: "Switch to a fresh session on provider (opens selector)",
        arg_kind: Some(SlashArgKind::Provider),
    },
    SlashCommandSpec {
        name: "handoff",
        aliases: &["transfer"],
        arg_hint: Some("[name]"),
        description: "Transfer conversation transcript to provider (opens selector)",
        arg_kind: Some(SlashArgKind::Handoff),
    },
    SlashCommandSpec {
        name: "approval",
        aliases: &["mode"],
        arg_hint: Some("[mode]"),
        description: "Set policy: ask | auto-edit | yolo | plan (opens selector)",
        arg_kind: Some(SlashArgKind::Approval),
    },
    SlashCommandSpec {
        name: "resume",
        aliases: &["load"],
        arg_hint: Some("[id]"),
        description: "Resume a saved session (opens selector)",
        arg_kind: Some(SlashArgKind::Resume),
    },
    SlashCommandSpec {
        name: "providers",
        aliases: &["list"],
        arg_hint: None,
        description: "List configured CLI providers & status",
        arg_kind: None,
    },
    SlashCommandSpec {
        name: "sessions",
        aliases: &["history"],
        arg_hint: None,
        description: "List saved SQLite sessions",
        arg_kind: None,
    },
    SlashCommandSpec {
        name: "clear",
        aliases: &["new"],
        arg_hint: None,
        description: "Start a fresh session",
        arg_kind: None,
    },
    SlashCommandSpec {
        name: "help",
        aliases: &["?"],
        arg_hint: None,
        description: "Show available commands",
        arg_kind: None,
    },
    SlashCommandSpec {
        name: "quit",
        aliases: &["exit", "q"],
        arg_hint: None,
        description: "Exit loomd",
        arg_kind: None,
    },
];

/// Argument domain for slash commands that offer inline argument completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlashArgKind {
    Provider,
    Handoff,
    Model,
    Approval,
    Resume,
}

/// Active autocomplete context detected from the current prompt input and cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutocompleteTrigger {
    /// Typing `/...` before any whitespace.
    SlashCommand { query: String },
    /// Typing `/<cmd> <arg_query>` where `<cmd>` has structured argument completions.
    SlashArg {
        cmd_name: String,
        kind: SlashArgKind,
        arg_start: usize,
        query: String,
    },
    /// Typing `@path...` anywhere in the prompt to attach a workspace file.
    AtFile {
        token_start: usize,
        token_end: usize,
        query: String,
    },
}

/// A single candidate item rendered in either the inline menu or an interactive picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuItem {
    /// Canonical value inserted or submitted when selected.
    pub value: String,
    /// Primary label displayed in the left column.
    pub label: String,
    /// Optional muted tag shown right after `label` (e.g. `[ai-router]`, `[installed]`).
    pub badge: Option<String>,
    /// Optional description shown in the right column.
    pub description: Option<String>,
    /// Optional detail line shown beneath the list in interactive picker mode.
    pub detail: Option<String>,
    /// Marks the currently active selection (`✓`).
    pub is_active: bool,
    /// Secondary searchable text (aliases, full IDs, human names) matched when `label` alone doesn't.
    pub extra_search: String,
    /// Whether tab-completing this slash command should append a trailing space.
    pub accepts_arg: bool,
}

/// A `MenuItem` paired with its fuzzy-match highlight positions on `label`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilteredItem {
    pub item: MenuItem,
    /// Matched character indices within `item.label` (may be empty if matched via `extra_search` or empty query).
    pub label_indices: Vec<usize>,
    pub score: i32,
}

/// Inline autocomplete dropdown state (rendered directly below the prompt input).
#[derive(Debug, Default, Clone)]
pub struct AutocompleteState {
    pub trigger: Option<AutocompleteTrigger>,
    pub items: Vec<FilteredItem>,
    pub selected: usize,
    pub scroll_offset: usize,
    /// True after user explicitly presses `Esc`; clears on next input edit.
    pub dismissed: bool,
    /// Snapshot of input text when dismissed so we only stay dismissed for that exact text.
    dismissed_for_input: String,
}

impl AutocompleteState {
    /// Whether the inline menu should be rendered and intercept navigation keys.
    #[must_use]
    pub fn is_visible(&self) -> bool {
        !self.dismissed && self.trigger.is_some() && !self.items.is_empty()
    }

    /// Dismiss the menu until the user edits the input.
    pub fn dismiss(&mut self, current_input: &str) {
        self.dismissed = true;
        current_input.clone_into(&mut self.dismissed_for_input);
    }

    /// Reset dismissal whenever input changes.
    pub fn on_input_changed(&mut self, current_input: &str) {
        if self.dismissed && self.dismissed_for_input != current_input {
            self.dismissed = false;
            self.dismissed_for_input.clear();
        }
    }

    /// Update filtered items. Resets selection to the top-ranked match whenever the
    /// trigger or query changes; preserves selection by value only on same-query refreshes
    /// (e.g. when background model catalog arrives).
    pub fn update(&mut self, trigger: Option<AutocompleteTrigger>, items: Vec<FilteredItem>) {
        let prev_value = self.selected_item().map(|f| f.item.value.clone());
        let same_query = self.trigger == trigger;

        self.trigger = trigger;
        self.items = items;

        if self.items.is_empty() {
            self.selected = 0;
            self.scroll_offset = 0;
            return;
        }

        if same_query
            && let Some(prev) = prev_value
            && let Some(idx) = self.items.iter().position(|f| f.item.value == prev)
        {
            self.selected = idx;
        } else {
            self.selected = 0;
            self.scroll_offset = 0;
        }
        self.ensure_visible(INLINE_MENU_MAX_VISIBLE);
    }

    pub fn move_up(&mut self) {
        if self.items.is_empty() {
            return;
        }
        self.selected = if self.selected == 0 {
            self.items.len() - 1
        } else {
            self.selected - 1
        };
        self.ensure_visible(INLINE_MENU_MAX_VISIBLE);
    }

    pub fn move_down(&mut self) {
        if self.items.is_empty() {
            return;
        }
        self.selected = (self.selected + 1) % self.items.len();
        self.ensure_visible(INLINE_MENU_MAX_VISIBLE);
    }

    #[must_use]
    pub fn selected_item(&self) -> Option<&FilteredItem> {
        self.items.get(self.selected)
    }

    pub fn ensure_visible(&mut self, max_visible: usize) {
        let vis = max_visible.max(1);
        if self.selected < self.scroll_offset {
            self.scroll_offset = self.selected;
        } else if self.selected >= self.scroll_offset + vis {
            self.scroll_offset = self.selected + 1 - vis;
        }
        let max_offset = self.items.len().saturating_sub(vis);
        if self.scroll_offset > max_offset {
            self.scroll_offset = max_offset;
        }
    }
}

/// Interactive Pi-style selector kind opened by bare `/model`, `/provider`, `/handoff`, etc.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickerKind {
    Model,
    Provider,
    Handoff,
    Approval,
    Resume,
}

/// Interactive fuzzy-filter selector panel rendered below the transcript (Pi style).
#[derive(Debug, Clone)]
pub struct PickerState {
    pub kind: PickerKind,
    pub title: String,
    pub subtitle: Option<String>,
    pub query: String,
    pub cursor: usize,
    all_items: Vec<MenuItem>,
    pub filtered: Vec<FilteredItem>,
    pub selected: usize,
    pub scroll_offset: usize,
}

impl PickerState {
    #[must_use]
    pub fn new(
        kind: PickerKind,
        title: impl Into<String>,
        subtitle: Option<String>,
        items: Vec<MenuItem>,
    ) -> Self {
        let initial_selected = items.iter().position(|i| i.is_active).unwrap_or(0);
        let mut picker = Self {
            kind,
            title: title.into(),
            subtitle,
            query: String::new(),
            cursor: 0,
            all_items: items,
            filtered: Vec::new(),
            selected: 0,
            scroll_offset: 0,
        };
        picker.refilter();
        if initial_selected < picker.filtered.len() {
            picker.selected = initial_selected;
            picker.ensure_visible(PICKER_MAX_VISIBLE);
        }
        picker
    }

    pub fn insert_char(&mut self, c: char) {
        self.query.insert(self.cursor, c);
        self.cursor += c.len_utf8();
        self.refilter();
    }

    pub fn insert_str(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.query.insert_str(self.cursor, text);
        self.cursor += text.len();
        self.refilter();
    }

    pub fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let prev = self.query[..self.cursor]
            .char_indices()
            .next_back()
            .map_or(0, |(idx, _)| idx);
        self.query.drain(prev..self.cursor);
        self.cursor = prev;
        self.refilter();
    }

    pub fn delete_forward(&mut self) {
        if self.cursor >= self.query.len() {
            return;
        }
        if let Some(ch) = self.query[self.cursor..].chars().next() {
            self.query.drain(self.cursor..self.cursor + ch.len_utf8());
            self.refilter();
        }
    }

    pub fn clear_query(&mut self) {
        self.query.clear();
        self.cursor = 0;
        self.refilter();
    }

    pub fn delete_word_back(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let before = &self.query[..self.cursor];
        let trimmed_len = before.trim_end().len();
        let new_cursor = before[..trimmed_len]
            .rfind(char::is_whitespace)
            .map_or(0, |idx| idx + 1);
        self.query.drain(new_cursor..self.cursor);
        self.cursor = new_cursor;
        self.refilter();
    }

    pub fn move_left(&mut self) {
        if self.cursor == 0 {
            return;
        }
        self.cursor = self.query[..self.cursor]
            .char_indices()
            .next_back()
            .map_or(0, |(idx, _)| idx);
    }

    pub fn move_right(&mut self) {
        if self.cursor >= self.query.len() {
            return;
        }
        if let Some(ch) = self.query[self.cursor..].chars().next() {
            self.cursor += ch.len_utf8();
        }
    }

    pub fn move_up(&mut self) {
        if self.filtered.is_empty() {
            return;
        }
        self.selected = if self.selected == 0 {
            self.filtered.len() - 1
        } else {
            self.selected - 1
        };
        self.ensure_visible(PICKER_MAX_VISIBLE);
    }

    pub fn move_down(&mut self) {
        if self.filtered.is_empty() {
            return;
        }
        self.selected = (self.selected + 1) % self.filtered.len();
        self.ensure_visible(PICKER_MAX_VISIBLE);
    }

    pub fn page_up(&mut self) {
        if self.filtered.is_empty() {
            return;
        }
        self.selected = self.selected.saturating_sub(PICKER_MAX_VISIBLE);
        self.ensure_visible(PICKER_MAX_VISIBLE);
    }

    pub fn page_down(&mut self) {
        if self.filtered.is_empty() {
            return;
        }
        self.selected = (self.selected + PICKER_MAX_VISIBLE).min(self.filtered.len() - 1);
        self.ensure_visible(PICKER_MAX_VISIBLE);
    }

    #[must_use]
    pub fn selected_item(&self) -> Option<&FilteredItem> {
        self.filtered.get(self.selected)
    }

    #[must_use]
    pub fn total_count(&self) -> usize {
        self.all_items.len()
    }

    fn refilter(&mut self) {
        self.filtered = filter_menu_items(&self.all_items, &self.query);
        self.selected = 0;
        self.scroll_offset = 0;
        self.ensure_visible(PICKER_MAX_VISIBLE);
    }

    pub fn ensure_visible(&mut self, max_visible: usize) {
        let vis = max_visible.max(1);
        if self.selected < self.scroll_offset {
            self.scroll_offset = self.selected;
        } else if self.selected >= self.scroll_offset + vis {
            self.scroll_offset = self.selected + 1 - vis;
        }
        let max_offset = self.filtered.len().saturating_sub(vis);
        if self.scroll_offset > max_offset {
            self.scroll_offset = max_offset;
        }
    }
}

/// Detect whether the current prompt input + cursor position should trigger an inline fzf menu.
#[must_use]
pub fn detect_trigger(input: &str, cursor: usize) -> Option<AutocompleteTrigger> {
    let cursor = cursor.min(input.len());
    let before = &input[..cursor];

    // 1. Slash command / slash command argument (first line only, when input begins with `/`).
    let leading_ws = input.len() - input.trim_start().len();
    if !before.contains('\n')
        && let Some(after_slash_all) = input[leading_ws..].strip_prefix('/')
        && cursor > leading_ws
    {
        let first_token = after_slash_all
            .split_whitespace()
            .next()
            .unwrap_or_default();
        if !looks_like_slash_path(first_token) {
            let slash_end = leading_ws + 1;
            let rel_cursor = cursor.saturating_sub(slash_end);
            let typed = &after_slash_all[..rel_cursor.min(after_slash_all.len())];

            if let Some(ws_offset) = typed.find(char::is_whitespace) {
                let cmd_token = &typed[..ws_offset];
                if let Some(kind) = slash_arg_kind(cmd_token) {
                    let after_cmd = &typed[ws_offset..];
                    let arg_ws = after_cmd.len() - after_cmd.trim_start().len();
                    let arg_start = slash_end + ws_offset + arg_ws;
                    let query = after_cmd[arg_ws..].to_owned();
                    return Some(AutocompleteTrigger::SlashArg {
                        cmd_name: cmd_token.to_owned(),
                        kind,
                        arg_start,
                        query,
                    });
                }
                // Commands without structured arg completion don't show slash menu after space,
                // fall through to check for `@file`.
            } else {
                return Some(AutocompleteTrigger::SlashCommand {
                    query: typed.to_owned(),
                });
            }
        }
    }

    // 2. `@file` reference at the current cursor token.
    // Find start of current whitespace-delimited token before cursor.
    let token_start = before.rfind(char::is_whitespace).map_or(0, |ws_idx| {
        ws_idx + before[ws_idx..].chars().next().map_or(1, char::len_utf8)
    });

    let token_before_cursor = &input[token_start..cursor];
    if let Some(query) = token_before_cursor.strip_prefix('@') {
        // Extend token_end to next whitespace (or end of input) so replacing replaces the whole token.
        let rest = &input[cursor..];
        let token_end = rest
            .find(char::is_whitespace)
            .map_or(input.len(), |off| cursor + off);
        return Some(AutocompleteTrigger::AtFile {
            token_start,
            token_end,
            query: query.to_owned(),
        });
    }

    None
}

/// Resolve whether a slash command token (or alias) supports argument completion.
#[must_use]
pub fn slash_arg_kind(cmd: &str) -> Option<SlashArgKind> {
    let lower = cmd.to_ascii_lowercase();
    SLASH_COMMANDS.iter().find_map(|spec| {
        if spec.name == lower || spec.aliases.contains(&lower.as_str()) {
            spec.arg_kind
        } else {
            None
        }
    })
}

/// Fuzzy-filter and rank a list of `MenuItem`s against `query`.
#[must_use]
pub fn filter_menu_items(items: &[MenuItem], query: &str) -> Vec<FilteredItem> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return items
            .iter()
            .cloned()
            .map(|item| FilteredItem {
                item,
                label_indices: Vec::new(),
                score: 0,
            })
            .collect();
    }

    let mut scored: Vec<(usize, FilteredItem)> = Vec::new();
    for (orig_idx, item) in items.iter().enumerate() {
        // Prefer matching directly against `label`; otherwise try combined search text.
        if let Some(m) = fuzzy_match(trimmed, &item.label) {
            scored.push((
                orig_idx,
                FilteredItem {
                    item: item.clone(),
                    label_indices: m.indices,
                    score: m.score + 200,
                },
            ));
            continue;
        }

        let mut combined = item.label.clone();
        if let Some(ref badge) = item.badge {
            combined.push(' ');
            combined.push_str(badge);
        }
        if !item.extra_search.is_empty() {
            combined.push(' ');
            combined.push_str(&item.extra_search);
        }

        if let Some(m) = fuzzy_match(trimmed, &combined) {
            let label_len = item.label.chars().count();
            let label_indices: Vec<usize> = m
                .indices
                .into_iter()
                .filter(|&idx| idx < label_len)
                .collect();
            scored.push((
                orig_idx,
                FilteredItem {
                    item: item.clone(),
                    label_indices,
                    score: m.score,
                },
            ));
        }
    }

    // Sort by descending score, preserving original order on ties.
    scored.sort_by(|a, b| b.1.score.cmp(&a.1.score).then_with(|| a.0.cmp(&b.0)));
    scored.into_iter().map(|(_, f)| f).collect()
}

/// Build `MenuItem`s for all built-in slash commands.
#[must_use]
pub fn slash_command_items() -> Vec<MenuItem> {
    SLASH_COMMANDS
        .iter()
        .map(|spec| {
            let desc = match spec.arg_hint {
                Some(hint) => format!("{hint} - {}", spec.description),
                None => spec.description.to_owned(),
            };
            MenuItem {
                value: spec.name.to_owned(),
                label: spec.name.to_owned(),
                badge: None,
                description: Some(desc),
                detail: None,
                is_active: false,
                extra_search: spec.aliases.join(" "),
                accepts_arg: spec.arg_kind.is_some(),
            }
        })
        .collect()
}

/// Build `MenuItem`s for provider selection (`/provider` and `/handoff`).
#[must_use]
pub fn provider_items(health: &[ProviderHealth], active_provider: &str) -> Vec<MenuItem> {
    let mut items: Vec<MenuItem> = health
        .iter()
        .map(|h| {
            let status = if h.installed { "installed" } else { "missing" };
            let detail = match &h.description {
                Some(d) => format!("{} · {} · {d}", h.driver, h.binary),
                None => format!("{} · {}", h.driver, h.binary),
            };
            MenuItem {
                value: h.name.clone(),
                label: h.name.clone(),
                badge: Some(format!("[{status}]")),
                description: Some(h.driver.clone()),
                detail: Some(detail),
                is_active: h.name == active_provider,
                extra_search: format!(
                    "{} {} {}",
                    h.driver,
                    h.binary,
                    h.description.as_deref().unwrap_or("")
                ),
                accepts_arg: false,
            }
        })
        .collect();

    // Put active provider first, then installed providers, then missing providers (alphabetical within groups).
    items.sort_by(|a, b| {
        b.is_active
            .cmp(&a.is_active)
            .then_with(|| {
                let a_inst = a.badge.as_deref() == Some("[installed]");
                let b_inst = b.badge.as_deref() == Some("[installed]");
                b_inst.cmp(&a_inst)
            })
            .then_with(|| a.label.cmp(&b.label))
    });
    items
}

/// Build `MenuItem`s for model selection (`/model`), matching Pi's `[provider]` + `Model Name:` display.
#[must_use]
pub fn model_items(models: &[ModelInfo], active_model: Option<&str>) -> Vec<MenuItem> {
    let mut items: Vec<MenuItem> = models
        .iter()
        .map(|m| {
            let (short_id, badge) = match &m.provider {
                Some(p) => {
                    let prefix = format!("{p}/");
                    let short = m.id.strip_prefix(&prefix).unwrap_or(&m.id).to_owned();
                    (short, Some(format!("[{p}]")))
                }
                None => match m.id.split_once('/') {
                    Some((p, rest)) => (rest.to_owned(), Some(format!("[{p}]"))),
                    None => (m.id.clone(), None),
                },
            };
            let is_active = active_model.is_some_and(|cur| cur == m.id || cur == short_id);
            let description = if m.name == m.id || m.name == short_id {
                None
            } else {
                Some(m.name.clone())
            };
            MenuItem {
                value: m.id.clone(),
                label: short_id,
                badge,
                description,
                detail: Some(format!("Model Name: {}", m.name)),
                is_active,
                extra_search: format!(
                    "{} {} {}",
                    m.id,
                    m.name,
                    m.provider.as_deref().unwrap_or("")
                ),
                accepts_arg: false,
            }
        })
        .collect();

    // Keep active model pinned at the top (just like Pi's model selector), preserving catalog order below.
    if let Some(pos) = items.iter().position(|i| i.is_active) {
        let active = items.remove(pos);
        items.insert(0, active);
    }
    items
}

/// Build `MenuItem`s for approval policy modes (`/approval`).
#[must_use]
pub fn approval_items(active: ApprovalMode) -> Vec<MenuItem> {
    let modes = [
        (
            ApprovalMode::Ask,
            "ask",
            "Prompt before running tools or mutating files",
        ),
        (
            ApprovalMode::AutoEdit,
            "auto-edit",
            "Auto-approve file edits; ask before shell commands",
        ),
        (
            ApprovalMode::Yolo,
            "yolo",
            "Auto-approve all tool calls without prompting",
        ),
        (
            ApprovalMode::Plan,
            "plan",
            "Read-only planning mode; deny mutating tools",
        ),
    ];
    modes
        .into_iter()
        .map(|(mode, name, desc)| MenuItem {
            value: name.to_owned(),
            label: name.to_owned(),
            badge: None,
            description: Some(desc.to_owned()),
            detail: Some(format!("Policy: {name} — {desc}")),
            is_active: mode == active,
            extra_search: desc.to_owned(),
            accepts_arg: false,
        })
        .collect()
}

/// Build `MenuItem`s for saved sessions (`/resume`).
#[must_use]
pub fn session_items(sessions: &[SessionRecord], active_session_id: &str) -> Vec<MenuItem> {
    sessions
        .iter()
        .map(|s| {
            let short_id = &s.id[..8.min(s.id.len())];
            let model_str = s.model.as_deref().unwrap_or("default");
            MenuItem {
                value: short_id.to_owned(),
                label: short_id.to_owned(),
                badge: Some(format!("[{}]", s.provider)),
                description: Some(s.title.clone()),
                detail: Some(format!(
                    "{} ({model_str}) · {} · updated {}",
                    s.provider,
                    s.cwd,
                    s.updated_at.format("%Y-%m-%d %H:%M")
                )),
                is_active: s.id == active_session_id,
                extra_search: format!("{} {} {} {}", s.id, s.provider, s.title, s.cwd),
                accepts_arg: false,
            }
        })
        .collect()
}

/// Build `MenuItem`s for workspace files (`@file` autocomplete).
#[must_use]
pub fn file_items(files: &[String]) -> Vec<MenuItem> {
    files
        .iter()
        .map(|path| MenuItem {
            value: path.clone(),
            label: path.clone(),
            badge: None,
            description: None,
            detail: None,
            is_active: false,
            extra_search: String::new(),
            accepts_arg: false,
        })
        .collect()
}

/// Collect relative workspace file paths for `@file` fuzzy completion.
/// Uses `git ls-files` when in a Git repository (respecting `.gitignore`),
/// falling back to a bounded pure-Rust directory walk otherwise.
#[must_use]
pub fn collect_workspace_files(cwd: &Path, limit: usize) -> Vec<String> {
    if let Ok(output) = Command::new("git")
        .args(["ls-files", "--cached", "--others", "--exclude-standard"])
        .current_dir(cwd)
        .output()
        && output.status.success()
    {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut files: Vec<String> = stdout
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .take(limit)
            .map(str::to_owned)
            .collect();
        files.sort();
        files.dedup();
        if !files.is_empty() {
            return files;
        }
    }

    let mut out = Vec::new();
    walk_dir_fallback(cwd, cwd, 0, 8, limit, &mut out);
    out.sort();
    out
}

fn walk_dir_fallback(
    root: &Path,
    dir: &Path,
    depth: usize,
    max_depth: usize,
    limit: usize,
    out: &mut Vec<String>,
) {
    if depth > max_depth || out.len() >= limit {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if out.len() >= limit {
            break;
        }
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();

        if path.is_dir() {
            if matches!(
                name_str.as_ref(),
                ".git"
                    | "target"
                    | "node_modules"
                    | "dist"
                    | "build"
                    | ".next"
                    | ".cache"
                    | ".venv"
                    | "__pycache__"
            ) {
                continue;
            }
            walk_dir_fallback(root, &path, depth + 1, max_depth, limit, out);
        } else if let Ok(rel) = path.strip_prefix(root) {
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_slash_command_and_arg_triggers() {
        assert_eq!(
            detect_trigger("/", 1),
            Some(AutocompleteTrigger::SlashCommand {
                query: String::new()
            })
        );
        assert_eq!(
            detect_trigger("/pro", 4),
            Some(AutocompleteTrigger::SlashCommand {
                query: "pro".to_owned()
            })
        );
        assert_eq!(
            detect_trigger("/provider co", 12),
            Some(AutocompleteTrigger::SlashArg {
                cmd_name: "provider".to_owned(),
                kind: SlashArgKind::Provider,
                arg_start: 10,
                query: "co".to_owned(),
            })
        );
        assert_eq!(
            detect_trigger("/model ", 7),
            Some(AutocompleteTrigger::SlashArg {
                cmd_name: "model".to_owned(),
                kind: SlashArgKind::Model,
                arg_start: 7,
                query: String::new(),
            })
        );
        assert_eq!(detect_trigger("/help foo", 9), None);
    }

    #[test]
    fn image_and_file_paths_do_not_trigger_slash_autocomplete() {
        let img = "/home/will/dl/screenshots/screenshot-2026-11-29_22-19-35-856666.png";
        assert_eq!(detect_trigger(img, img.len()), None);
        // Even with cursor moved inside the leading segment (`/ho|me/...`), it is still a path.
        assert_eq!(detect_trigger(img, 3), None);
        assert_eq!(detect_trigger("/screenshot.png", 15), None);
        // `@file` completion after a leading image path still triggers normally.
        let with_at = "/home/will/dl/screenshots/shot.png compare with @app";
        assert_eq!(
            detect_trigger(with_at, with_at.len()),
            Some(AutocompleteTrigger::AtFile {
                token_start: with_at.len() - 4,
                token_end: with_at.len(),
                query: "app".to_owned(),
            })
        );
    }

    #[test]
    fn detects_at_file_trigger_anywhere_in_prompt() {
        assert_eq!(
            detect_trigger("@app", 4),
            Some(AutocompleteTrigger::AtFile {
                token_start: 0,
                token_end: 4,
                query: "app".to_owned(),
            })
        );
        assert_eq!(
            detect_trigger("please inspect @crates/loomd-tui/src/app.rs now", 43),
            Some(AutocompleteTrigger::AtFile {
                token_start: 15,
                token_end: 43,
                query: "crates/loomd-tui/src/app.rs".to_owned(),
            })
        );
        assert_eq!(detect_trigger("email user@example.com", 22), None);
    }

    #[test]
    fn filters_slash_commands_with_fzf_ranking() {
        let items = slash_command_items();
        let filtered = filter_menu_items(&items, "pro");
        assert!(filtered.len() >= 2);
        assert_eq!(filtered[0].item.value, "provider");
        assert_eq!(filtered[1].item.value, "providers");

        // Description prose should not pollute slash command name/alias filtering.
        let mod_filtered = filter_menu_items(&items, "mod");
        assert_eq!(mod_filtered[0].item.value, "model");
        assert!(
            !mod_filtered.iter().any(|f| f.item.value == "provider"),
            "provider should not match /mod"
        );
    }

    #[test]
    fn changing_query_resets_selection_to_top_match() {
        let base = slash_command_items();
        let mut menu = AutocompleteState::default();
        menu.update(
            Some(AutocompleteTrigger::SlashCommand {
                query: "pro".to_owned(),
            }),
            filter_menu_items(&base, "pro"),
        );
        assert_eq!(
            menu.selected_item().map(|f| f.item.value.as_str()),
            Some("provider")
        );

        menu.update(
            Some(AutocompleteTrigger::SlashCommand {
                query: String::new(),
            }),
            filter_menu_items(&base, ""),
        );
        assert_eq!(menu.selected, 0);
        assert_eq!(
            menu.selected_item().map(|f| f.item.value.as_str()),
            Some("model")
        );
    }

    #[test]
    fn filters_models_by_short_id_provider_or_human_name() {
        let models = vec![
            ModelInfo {
                id: "ai-router/gpt-6.1-sol".to_owned(),
                name: "GPT 6.1 Sol".to_owned(),
                provider: Some("ai-router".to_owned()),
            },
            ModelInfo {
                id: "ai-router/claude-fable-5-1".to_owned(),
                name: "Claude Fable 5.1".to_owned(),
                provider: Some("ai-router".to_owned()),
            },
        ];
        let items = model_items(&models, Some("ai-router/gpt-6.1-sol"));
        assert!(items[0].is_active);
        assert_eq!(items[0].label, "gpt-6.1-sol");
        assert_eq!(items[0].badge.as_deref(), Some("[ai-router]"));

        let filtered = filter_menu_items(&items, "fable 5");
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].item.value, "ai-router/claude-fable-5-1");
    }

    #[test]
    fn autocomplete_navigation_wraps_and_scrolls() {
        let items = filter_menu_items(&slash_command_items(), "");
        let mut menu = AutocompleteState::default();
        menu.update(
            Some(AutocompleteTrigger::SlashCommand {
                query: String::new(),
            }),
            items,
        );
        assert_eq!(menu.selected, 0);
        menu.move_up();
        assert_eq!(menu.selected, menu.items.len() - 1);
        assert!(menu.scroll_offset > 0);
        menu.move_down();
        assert_eq!(menu.selected, 0);
        assert_eq!(menu.scroll_offset, 0);
    }
}
