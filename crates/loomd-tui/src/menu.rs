//! Pi-style inline autocomplete menu (below the editor) and interactive fzf selectors.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::process::Command;

use loomd_core::{
    ApprovalMode, ModelInfo, ProviderHealth, ProviderTarget, RankedProvider, SessionRecord,
    ThinkingLevel,
};

use crate::app::looks_like_slash_path;
use crate::fuzzy::fuzzy_match;

/// Default maximum rows shown in the inline autocomplete menu below the editor (matches Pi's default 5).
pub const INLINE_MENU_MAX_VISIBLE: usize = 5;
/// Maximum rows shown in an interactive fzf selector panel (`/model`, `/provider`, `/settings`, etc.).
pub const PICKER_MAX_VISIBLE: usize = 10;

/// Definition of a built-in slash command shown in `/` autocomplete.
#[derive(Debug, Clone, Copy)]
pub struct SlashCommandSpec {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub arg_hint: Option<&'static str>,
    pub description: &'static str,
    pub arg_kind: Option<SlashArgKind>,
}

/// Built-in slash command catalog matching Pi's command surface plus loomd's
/// multi-provider (`/provider`, `/handoff`, `/providers`) and MCP/skills commands.
pub const SLASH_COMMANDS: &[SlashCommandSpec] = &[
    SlashCommandSpec {
        name: "settings",
        aliases: &[],
        arg_hint: None,
        description: "Open settings menu",
        arg_kind: None,
    },
    SlashCommandSpec {
        name: "model",
        aliases: &["models"],
        arg_hint: Some("<provider/model>"),
        description: "Select model (opens selector UI)",
        arg_kind: Some(SlashArgKind::Model),
    },
    SlashCommandSpec {
        name: "thinking",
        aliases: &[],
        arg_hint: Some("<level>"),
        description: "Set thinking level",
        arg_kind: Some(SlashArgKind::Thinking),
    },
    SlashCommandSpec {
        name: "provider",
        aliases: &["switch", "use"],
        arg_hint: Some("<provider[:model]>"),
        description: "Switch provider or provider:model (starts fresh session)",
        arg_kind: Some(SlashArgKind::Provider),
    },
    SlashCommandSpec {
        name: "handoff",
        aliases: &["transfer"],
        arg_hint: Some("<provider[:model]>"),
        description: "Transfer conversation context to a provider or provider:model",
        arg_kind: Some(SlashArgKind::Handoff),
    },
    SlashCommandSpec {
        name: "new",
        aliases: &["clear"],
        arg_hint: None,
        description: "Start a new session",
        arg_kind: None,
    },
    SlashCommandSpec {
        name: "resume",
        aliases: &["load"],
        arg_hint: Some("[id]"),
        description: "Resume another session",
        arg_kind: Some(SlashArgKind::Resume),
    },
    SlashCommandSpec {
        name: "name",
        aliases: &[],
        arg_hint: Some("[name]"),
        description: "Set or show session display name",
        arg_kind: None,
    },
    SlashCommandSpec {
        name: "session",
        aliases: &["sessions", "history"],
        arg_hint: None,
        description: "Show current session info and statistics",
        arg_kind: None,
    },
    SlashCommandSpec {
        name: "compact",
        aliases: &[],
        arg_hint: Some("[instructions]"),
        description: "Compact conversation context",
        arg_kind: None,
    },
    SlashCommandSpec {
        name: "copy",
        aliases: &[],
        arg_hint: None,
        description: "Copy last assistant message to clipboard",
        arg_kind: None,
    },
    SlashCommandSpec {
        name: "mcp",
        aliases: &[],
        arg_hint: None,
        description: "Inspect injected MCP servers & bridged tools",
        arg_kind: None,
    },
    SlashCommandSpec {
        name: "skills",
        aliases: &["extensions", "ext", "prompts"],
        arg_hint: None,
        description: "Inspect Pi skills, prompts, themes & extensions",
        arg_kind: None,
    },
    SlashCommandSpec {
        name: "theme",
        aliases: &["themes"],
        arg_hint: Some("[name]"),
        description: "Select TUI theme",
        arg_kind: Some(SlashArgKind::Theme),
    },
    SlashCommandSpec {
        name: "providers",
        aliases: &["list"],
        arg_hint: None,
        description: "List configured CLI providers & status",
        arg_kind: None,
    },
    SlashCommandSpec {
        name: "reload",
        aliases: &[],
        arg_hint: None,
        description: "Reload extensions, skills, prompts, and themes",
        arg_kind: None,
    },
    SlashCommandSpec {
        name: "hotkeys",
        aliases: &["help", "?"],
        arg_hint: None,
        description: "Show active keyboard shortcuts",
        arg_kind: None,
    },
    SlashCommandSpec {
        name: "quit",
        aliases: &["exit", "q"],
        arg_hint: None,
        description: "Quit loomd",
        arg_kind: None,
    },
];

/// Argument domain for slash commands that offer inline argument completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlashArgKind {
    Provider,
    Handoff,
    Model,
    Thinking,
    Theme,
    Resume,
}

/// Active autocomplete context detected from the current editor text & cursor.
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
    /// Typing `@path...` anywhere in the editor to attach a workspace file.
    AtFile {
        token_start: usize,
        token_end: usize,
        query: String,
    },
}

/// A single candidate item rendered in either the inline menu or an interactive selector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuItem {
    /// Canonical value inserted or submitted when selected.
    pub value: String,
    /// Primary label displayed in the left column.
    pub label: String,
    /// Optional muted tag shown right after `label` (e.g. `[ai-router]`, `[installed]`).
    pub badge: Option<String>,
    /// Optional description shown in the right column (or right-aligned value in `/settings`).
    pub description: Option<String>,
    /// Optional detail line shown beneath the list in interactive selector mode.
    pub detail: Option<String>,
    /// Marks the currently active selection (`✓`).
    pub is_active: bool,
    /// Secondary searchable text (aliases, full IDs, human names).
    pub extra_search: String,
    /// Whether tab-completing this slash command should append a trailing space.
    pub accepts_arg: bool,
}

/// A `MenuItem` paired with its fuzzy-match highlight positions on `label`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilteredItem {
    pub item: MenuItem,
    pub label_indices: Vec<usize>,
    pub score: i32,
}

/// Inline autocomplete dropdown state (rendered directly below the editor's bottom rule).
#[derive(Debug, Default, Clone)]
pub struct AutocompleteState {
    pub trigger: Option<AutocompleteTrigger>,
    pub items: Vec<FilteredItem>,
    pub selected: usize,
    pub scroll_offset: usize,
    pub dismissed: bool,
    dismissed_for_input: String,
}

impl AutocompleteState {
    #[must_use]
    pub fn is_visible(&self) -> bool {
        !self.dismissed && self.trigger.is_some() && !self.items.is_empty()
    }

    pub fn dismiss(&mut self, current_input: &str) {
        self.dismissed = true;
        current_input.clone_into(&mut self.dismissed_for_input);
    }

    pub fn on_input_changed(&mut self, current_input: &str) {
        if self.dismissed && self.dismissed_for_input != current_input {
            self.dismissed = false;
            self.dismissed_for_input.clear();
        }
    }

    pub fn update(
        &mut self,
        trigger: Option<AutocompleteTrigger>,
        items: Vec<FilteredItem>,
        max_visible: usize,
    ) {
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
        self.ensure_visible(max_visible);
    }

    pub fn move_up(&mut self, max_visible: usize) {
        if self.items.is_empty() {
            return;
        }
        self.selected = if self.selected == 0 {
            self.items.len() - 1
        } else {
            self.selected - 1
        };
        self.ensure_visible(max_visible);
    }

    pub fn move_down(&mut self, max_visible: usize) {
        if self.items.is_empty() {
            return;
        }
        self.selected = (self.selected + 1) % self.items.len();
        self.ensure_visible(max_visible);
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

/// Interactive Pi-style selector kind opened by `/model` (`Ctrl+L`), `/thinking`, `/provider`, `/resume`, `/settings`, etc.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickerKind {
    Model,
    Thinking,
    Provider,
    Handoff,
    Resume,
    Theme,
    Settings,
    Mcp,
}

/// Interactive fuzzy-filter selector panel rendered inline between horizontal rules (Pi style).
#[derive(Debug, Clone)]
pub struct PickerState {
    pub kind: PickerKind,
    pub title: String,
    pub subtitle: Option<String>,
    pub hint: String,
    pub query: String,
    pub cursor: usize,
    all_items: Vec<MenuItem>,
    pub filtered: Vec<FilteredItem>,
    pub selected: usize,
    pub scroll_offset: usize,
    /// For `/resume`: whether showing all folders (`true`) or current folder only (`false`).
    pub scope_all: bool,
    /// Inline rename buffer active inside `/resume` (`Ctrl+R`).
    pub renaming: Option<(String, String)>,
}

impl PickerState {
    #[must_use]
    pub fn new(
        kind: PickerKind,
        title: impl Into<String>,
        subtitle: Option<String>,
        items: Vec<MenuItem>,
    ) -> Self {
        let hint = match kind {
            PickerKind::Model | PickerKind::Thinking => {
                "Enter to select · Escape/Ctrl+C to cancel".to_owned()
            }
            PickerKind::Settings => {
                "Type to search · Enter/Space to change · Escape/Ctrl+C to cancel".to_owned()
            }
            PickerKind::Resume => {
                "Tab scope · Ctrl+R rename · Ctrl+D delete · Enter resume · Esc cancel".to_owned()
            }
            PickerKind::Mcp => {
                "↑/↓ inspect · Escape/Ctrl+C to close".to_owned()
            }
            PickerKind::Provider | PickerKind::Handoff => {
                "Enter to select · Type <provider> <model> for custom · Escape/Ctrl+C to cancel"
                    .to_owned()
            }
            PickerKind::Theme => {
                "Enter to select · ↑/↓ navigate · Escape/Ctrl+C to cancel".to_owned()
            }
        };
        let initial_selected = items.iter().position(|i| i.is_active).unwrap_or(0);
        let mut picker = Self {
            kind,
            title: title.into(),
            subtitle,
            hint,
            query: String::new(),
            cursor: 0,
            all_items: items,
            filtered: Vec::new(),
            selected: 0,
            scroll_offset: 0,
            scope_all: false,
            renaming: None,
        };
        picker.refilter();
        if initial_selected < picker.filtered.len() {
            picker.selected = initial_selected;
            picker.ensure_visible(PICKER_MAX_VISIBLE);
        }
        picker
    }

    pub fn replace_items(&mut self, items: Vec<MenuItem>, preserve_selected_value: Option<&str>) {
        self.all_items = items;
        self.refilter();
        if let Some(val) = preserve_selected_value
            && let Some(pos) = self.filtered.iter().position(|f| f.item.value == val)
        {
            self.selected = pos;
            self.ensure_visible(PICKER_MAX_VISIBLE);
        }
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

/// Detect whether the current editor text + cursor position should trigger an inline fzf menu.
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
    let token_start = before.rfind(char::is_whitespace).map_or(0, |ws_idx| {
        ws_idx + before[ws_idx..].chars().next().map_or(1, char::len_utf8)
    });

    let token_before_cursor = &input[token_start..cursor];
    if let Some(query) = token_before_cursor.strip_prefix('@') {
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

/// Resolve whether a slash command token (or alias) supports inline argument completion.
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
        if let Some(ref desc) = item.description {
            combined.push(' ');
            combined.push_str(desc);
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

    scored.sort_by(|a, b| b.1.score.cmp(&a.1.score).then_with(|| a.0.cmp(&b.0)));
    scored.into_iter().map(|(_, f)| f).collect()
}

/// Build `MenuItem`s for all built-in slash commands plus dynamic Pi skills, prompt templates, and extension commands.
#[must_use]
pub fn slash_command_items(dynamic_commands: &[MenuItem]) -> Vec<MenuItem> {
    let mut items: Vec<MenuItem> = SLASH_COMMANDS
        .iter()
        .map(|spec| {
            let desc = match spec.arg_hint {
                Some(hint) => format!("{hint} — {}", spec.description),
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
        .collect();

    for dyn_item in dynamic_commands {
        if !items.iter().any(|existing| existing.value == dyn_item.value) {
            items.push(dyn_item.clone());
        }
    }
    items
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

/// Build `MenuItem`s for provider and provider+model(+effort) selection (`/handoff` and `/provider`).
///
/// Includes:
/// 1. Configured `defaults.ranking` combos that specify a model or effort
/// 2. All configured providers (including `auto` when a ranking is present)
/// 3. Cached / previously discovered `(provider, model)` combos from `provider_models`
#[must_use]
pub fn handoff_items(
    health: &[ProviderHealth],
    ranking: &[RankedProvider],
    provider_models: &BTreeMap<String, Vec<ModelInfo>>,
    active_provider: &str,
    active_model: Option<&str>,
    active_thinking: ThinkingLevel,
) -> Vec<MenuItem> {
    let health_map: BTreeMap<&str, &ProviderHealth> =
        health.iter().map(|h| (h.name.as_str(), h)).collect();

    // Resolve concrete active (provider, model) even when running in `auto` mode (`"pi:ai-router/..."`).
    let (active_concrete_provider, active_concrete_model) = if active_provider == "auto" {
        match active_model {
            Some(raw) => match raw.split_once(':') {
                Some((p, m)) => (Some(p), Some(m)),
                None => (Some(raw), None),
            },
            None => (None, None),
        }
    } else {
        (Some(active_provider), active_model)
    };

    let model_matches = |candidate: &str, active: Option<&str>| -> bool {
        let Some(cur) = active else {
            return false;
        };
        if cur == candidate {
            return true;
        }
        candidate
            .split_once('/')
            .is_some_and(|(_, short)| cur == short)
            || cur
                .split_once('/')
                .is_some_and(|(_, short)| candidate == short)
    };

    let mut ranked_items = Vec::new();
    let mut ranked_provider_models: HashSet<(String, String)> = HashSet::new();
    let mut any_combo_active = false;

    for (idx, entry) in ranking.iter().enumerate() {
        if entry.model.is_none() && entry.effort.is_none() {
            continue;
        }
        let Some(h) = health_map.get(entry.provider.as_str()) else {
            continue;
        };
        let target = ProviderTarget {
            provider: entry.provider.clone(),
            model: entry.model.clone(),
            effort: entry.effort.clone(),
        };
        let value = target.canonical_arg();
        let label = match (&entry.model, &entry.effort) {
            (Some(m), Some(e)) => format!("{}:{m} [{e}]", entry.provider),
            (Some(m), None) => format!("{}:{m}", entry.provider),
            (None, Some(e)) => format!("{} [{e}]", entry.provider),
            (None, None) => entry.provider.clone(),
        };
        let matched_model = entry.model.as_deref().and_then(|mid| {
            provider_models
                .get(&entry.provider)
                .and_then(|list| list.iter().find(|m| m.id == mid))
        });
        let badge = if h.installed {
            format!("[ranked #{}]", idx + 1)
        } else {
            format!("[ranked #{} · missing]", idx + 1)
        };
        let description = match (matched_model, entry.model.as_deref()) {
            (Some(info), Some(mid)) if info.name != mid => Some(info.name.clone()),
            _ => Some(h.driver.clone()),
        };
        let mut detail_parts = vec![h.driver.clone(), h.name.clone()];
        if let Some(ref m) = entry.model {
            if let Some(info) = matched_model {
                match info.context_window {
                    Some(cw) => detail_parts.push(format!("{} ({})", info.name, format_token_count(cw))),
                    None => detail_parts.push(info.name.clone()),
                }
            } else {
                detail_parts.push(m.clone());
            }
        }
        if let Some(ref e) = entry.effort {
            detail_parts.push(format!("effort: {e}"));
        }
        let is_active = active_concrete_provider == Some(entry.provider.as_str())
            && entry
                .model
                .as_deref()
                .is_none_or(|m| model_matches(m, active_concrete_model))
            && entry
                .effort
                .as_deref()
                .is_none_or(|e| e == active_thinking.as_str());
        if is_active {
            any_combo_active = true;
        }
        if let Some(ref m) = entry.model {
            ranked_provider_models.insert((entry.provider.clone(), m.clone()));
        }
        ranked_items.push(MenuItem {
            value,
            label,
            badge: Some(badge),
            description,
            detail: Some(detail_parts.join(" · ")),
            is_active,
            extra_search: format!(
                "{} {} {} {} {} ranked #{}",
                entry.provider,
                entry.model.as_deref().unwrap_or(""),
                entry.effort.as_deref().unwrap_or(""),
                matched_model.map_or("", |m| m.name.as_str()),
                h.driver,
                idx + 1,
            ),
            accepts_arg: false,
        });
    }

    let mut cached_combo_items = Vec::new();
    let mut provider_order: Vec<&ProviderHealth> = health
        .iter()
        .filter(|h| h.name != "auto")
        .collect();
    provider_order.sort_by(|a, b| {
        let a_active = active_concrete_provider == Some(a.name.as_str());
        let b_active = active_concrete_provider == Some(b.name.as_str());
        b_active
            .cmp(&a_active)
            .then_with(|| b.installed.cmp(&a.installed))
            .then_with(|| a.name.cmp(&b.name))
    });

    for h in provider_order {
        let Some(models) = provider_models.get(&h.name) else {
            continue;
        };
        for m in models {
            if ranked_provider_models.contains(&(h.name.clone(), m.id.clone())) {
                continue;
            }
            let value = format!("{}:{}", h.name, m.id);
            let is_active = active_concrete_provider == Some(h.name.as_str())
                && model_matches(&m.id, active_concrete_model);
            if is_active {
                any_combo_active = true;
            }
            let badge = if h.installed {
                format!("[{}]", h.name)
            } else {
                format!("[{} · missing]", h.name)
            };
            let description = if m.name == m.id {
                Some(h.driver.clone())
            } else {
                Some(m.name.clone())
            };
            let detail = match m.context_window {
                Some(cw) => format!(
                    "{} · {} · {} ({})",
                    h.driver,
                    h.name,
                    m.name,
                    format_token_count(cw)
                ),
                None => format!("{} · {} · {}", h.driver, h.name, m.name),
            };
            cached_combo_items.push(MenuItem {
                value: value.clone(),
                label: value,
                badge: Some(badge),
                description,
                detail: Some(detail),
                is_active,
                extra_search: format!(
                    "{} {} {} {} {}",
                    h.name,
                    m.id,
                    m.name,
                    m.provider.as_deref().unwrap_or(""),
                    h.driver
                ),
                accepts_arg: false,
            });
        }
    }

    let mut base_providers = provider_items(health, active_provider);
    if any_combo_active {
        for item in &mut base_providers {
            item.is_active = false;
        }
    }

    let mut out = Vec::with_capacity(
        ranked_items.len() + base_providers.len() + cached_combo_items.len(),
    );
    out.extend(ranked_items);
    out.extend(base_providers);
    out.extend(cached_combo_items);
    out
}

/// Build `MenuItem`s for model selection (`/model` / `Ctrl+L`), matching Pi's `[provider]` + `Model Name:` display.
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
            let detail = match m.context_window {
                Some(cw) => format!("Model Name: {}  ({})", m.name, format_token_count(cw)),
                None => format!("Model Name: {}", m.name),
            };
            MenuItem {
                value: m.id.clone(),
                label: short_id,
                badge,
                description: if m.name == m.id {
                    None
                } else {
                    Some(m.name.clone())
                },
                detail: Some(detail),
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

    if let Some(pos) = items.iter().position(|i| i.is_active) {
        let active = items.remove(pos);
        items.insert(0, active);
    }
    items
}

struct ProviderLabel<'a> {
    name: &'a str,
    driver: &'a str,
}

/// Build the unified `/model` (`Ctrl+L`) catalog across every installed provider.
///
/// Each item's value is `<loomd-provider>:<model-id>`. Models of the active
/// concrete provider come first (the active model at the very top); models of
/// other providers follow, grouped by provider name. Selecting a model on a
/// different provider performs a context-preserving handoff.
#[must_use]
pub fn all_model_items(
    health: &[ProviderHealth],
    provider_models: &BTreeMap<String, Vec<ModelInfo>>,
    active_provider: Option<&str>,
    active_model: Option<&str>,
) -> Vec<MenuItem> {
    // (provider name, driver label) for every installed provider, plus the
    // active provider even if health checks could not resolve its binary.
    let mut providers: Vec<(&str, &str)> = health
        .iter()
        .filter(|h| h.name != "auto" && (h.installed || active_provider == Some(&h.name)))
        .map(|h| (h.name.as_str(), h.driver.as_str()))
        .collect();
    if let Some(active) = active_provider
        && active != "auto"
        && !providers.iter().any(|(n, _)| *n == active)
    {
        providers.push((active, ""));
    }
    providers.sort_by(|a, b| {
        let a_active = active_provider == Some(a.0);
        let b_active = active_provider == Some(b.0);
        b_active.cmp(&a_active).then_with(|| a.0.cmp(b.0))
    });

    let mut items = Vec::new();
    let mut active_idx = None;
    for (name, driver) in providers {
        let Some(models) = provider_models.get(name) else {
            continue;
        };
        let h = ProviderLabel { name, driver };
        for m in models {
            let (short_id, nested) = match &m.provider {
                Some(p) => (
                    m.id.strip_prefix(&format!("{p}/"))
                        .unwrap_or(&m.id)
                        .to_owned(),
                    Some(p.clone()),
                ),
                None => match m.id.split_once('/') {
                    Some((p, rest)) => (rest.to_owned(), Some(p.to_owned())),
                    None => (m.id.clone(), None),
                },
            };
            let badge = match nested.as_deref() {
                Some(n) if n != h.name => format!("[{} · {n}]", h.name),
                _ => format!("[{}]", h.name),
            };
            let is_active = active_provider == Some(h.name)
                && active_model.is_some_and(|cur| cur == m.id || cur == short_id);
            if is_active && active_idx.is_none() {
                active_idx = Some(items.len());
            }
            let mut detail = if h.driver.is_empty() {
                format!("Model Name: {}", m.name)
            } else {
                format!("{} · Model Name: {}", h.driver, m.name)
            };
            if let Some(cw) = m.context_window {
                detail = format!("{detail}  ({})", format_token_count(cw));
            }
            items.push(MenuItem {
                value: format!("{}:{}", h.name, m.id),
                label: short_id,
                badge: Some(badge),
                description: (m.name != m.id).then(|| m.name.clone()),
                detail: Some(detail),
                is_active,
                extra_search: format!(
                    "{}:{} {} {} {} {}",
                    h.name,
                    m.id,
                    h.name,
                    m.name,
                    nested.as_deref().unwrap_or(""),
                    h.driver
                ),
                accepts_arg: false,
            });
        }
    }
    if let Some(pos) = active_idx {
        let active = items.remove(pos);
        items.insert(0, active);
    }
    items
}

/// Build `MenuItem`s for Pi's `/thinking` selector.
#[must_use]
pub fn thinking_items(levels: &[ThinkingLevel], active: ThinkingLevel) -> Vec<MenuItem> {
    levels
        .iter()
        .map(|&lvl| MenuItem {
            value: lvl.as_str().to_owned(),
            label: lvl.as_str().to_owned(),
            badge: None,
            description: Some(lvl.description().to_owned()),
            detail: None,
            is_active: lvl == active,
            extra_search: lvl.description().to_owned(),
            accepts_arg: false,
        })
        .collect()
}

/// Build `MenuItem`s for Pi's `/theme` selector.
#[must_use]
pub fn theme_items(discovered: &[(String, String)], active_theme: &str) -> Vec<MenuItem> {
    let mut items = vec![
        MenuItem {
            value: "dark".to_owned(),
            label: "dark".to_owned(),
            badge: Some("[builtin]".to_owned()),
            description: Some("Pi default dark theme".to_owned()),
            detail: Some("Built-in Pi dark theme palette".to_owned()),
            is_active: active_theme.eq_ignore_ascii_case("dark")
                || active_theme.eq_ignore_ascii_case("default"),
            extra_search: "default dark".to_owned(),
            accepts_arg: false,
        },
        MenuItem {
            value: "light".to_owned(),
            label: "light".to_owned(),
            badge: Some("[builtin]".to_owned()),
            description: Some("Pi default light theme".to_owned()),
            detail: Some("Built-in Pi light theme palette".to_owned()),
            is_active: active_theme.eq_ignore_ascii_case("light"),
            extra_search: "light".to_owned(),
            accepts_arg: false,
        },
    ];
    for (name, source) in discovered {
        if name.eq_ignore_ascii_case("dark") || name.eq_ignore_ascii_case("light") {
            continue;
        }
        items.push(MenuItem {
            value: name.clone(),
            label: name.clone(),
            badge: Some(format!("[{source}]")),
            description: None,
            detail: Some(format!("Pi theme from {source}")),
            is_active: active_theme.eq_ignore_ascii_case(name),
            extra_search: source.clone(),
            accepts_arg: false,
        });
    }
    items
}

/// Snapshot of TUI settings displayed in `/settings`.
#[derive(Debug, Clone, Copy)]
pub struct SettingsSnapshot<'a> {
    pub theme_name: &'a str,
    pub hide_thinking: bool,
    pub expand_tools: bool,
    pub quiet_startup: bool,
    pub auto_compact: bool,
    pub editor_padding_x: usize,
    pub approval: ApprovalMode,
}

/// Build `MenuItem`s for Pi's `/settings` menu.
#[must_use]
pub fn settings_items(s: SettingsSnapshot<'_>) -> Vec<MenuItem> {
    vec![
        MenuItem {
            value: "auto_compact".to_owned(),
            label: "Auto-compact".to_owned(),
            badge: None,
            description: Some(s.auto_compact.to_string()),
            detail: Some("Automatically compact context when it gets too large".to_owned()),
            is_active: false,
            extra_search: "compact context".to_owned(),
            accepts_arg: false,
        },
        MenuItem {
            value: "hide_thinking".to_owned(),
            label: "Hide thinking blocks".to_owned(),
            badge: None,
            description: Some(s.hide_thinking.to_string()),
            detail: Some("Collapse reasoning blocks to 'Thinking...' (Ctrl+T toggles live)".to_owned()),
            is_active: false,
            extra_search: "thinking reasoning collapse".to_owned(),
            accepts_arg: false,
        },
        MenuItem {
            value: "expand_tools".to_owned(),
            label: "Expand tool output".to_owned(),
            badge: None,
            description: Some(s.expand_tools.to_string()),
            detail: Some("Show full tool output by default (Ctrl+O toggles live)".to_owned()),
            is_active: false,
            extra_search: "tools output expand".to_owned(),
            accepts_arg: false,
        },
        MenuItem {
            value: "quiet_startup".to_owned(),
            label: "Quiet startup".to_owned(),
            badge: None,
            description: Some(s.quiet_startup.to_string()),
            detail: Some("Hide startup banner and loaded resource summary on fresh sessions".to_owned()),
            is_active: false,
            extra_search: "startup banner quiet".to_owned(),
            accepts_arg: false,
        },
        MenuItem {
            value: "theme".to_owned(),
            label: "Theme".to_owned(),
            badge: None,
            description: Some(s.theme_name.to_owned()),
            detail: Some("Cycle through built-in and discovered Pi themes (/theme to pick)".to_owned()),
            is_active: false,
            extra_search: "color palette theme".to_owned(),
            accepts_arg: false,
        },
        MenuItem {
            value: "editor_padding".to_owned(),
            label: "Editor padding".to_owned(),
            badge: None,
            description: Some(s.editor_padding_x.to_string()),
            detail: Some("Horizontal padding inside the prompt editor (0-4 columns)".to_owned()),
            is_active: false,
            extra_search: "padding editor".to_owned(),
            accepts_arg: false,
        },
        MenuItem {
            value: "approval".to_owned(),
            label: "Tool approval".to_owned(),
            badge: None,
            description: Some(match s.approval {
                ApprovalMode::Ask => "Ask",
                ApprovalMode::AutoEdit => "Auto-approve edits",
                ApprovalMode::Yolo => "Auto-approve all (yolo)",
                ApprovalMode::Plan => "Plan / read-only",
            }.to_owned()),
            detail: Some("Space/Enter changes the running driver policy (defaults to yolo, matching Pi). Yolo allows all tools and disables the Codex sandbox. Set [defaults].approval in config.toml to persist.".to_owned()),
            is_active: false,
            extra_search: "approval auto approve permission policy yolo".to_owned(),
            accepts_arg: false,
        },
    ]
}

/// Build `MenuItem`s for saved sessions (`/resume`), optionally filtered to `cwd`.
#[must_use]
pub fn session_items(
    sessions: &[SessionRecord],
    active_session_id: &str,
    filter_cwd: Option<&str>,
) -> Vec<MenuItem> {
    sessions
        .iter()
        .filter(|s| filter_cwd.is_none_or(|cwd| s.cwd == cwd))
        .map(|s| {
            let short_id = &s.id[..8.min(s.id.len())];
            let model_str = s.model.as_deref().unwrap_or("default");
            let label = if s.title.is_empty() || s.title == "TUI session" {
                short_id.to_owned()
            } else {
                s.title.clone()
            };
            MenuItem {
                value: s.id.clone(),
                label,
                badge: Some(format!("[{}]", s.provider)),
                description: Some(s.updated_at.format("%Y-%m-%d %H:%M").to_string()),
                detail: Some(format!(
                    "{short_id} · {} ({model_str}) · {}",
                    s.provider, s.cwd
                )),
                is_active: s.id == active_session_id,
                extra_search: format!("{} {} {} {}", s.id, s.provider, s.title, s.cwd),
                accepts_arg: false,
            }
        })
        .collect()
}

/// Build `MenuItem`s for workspace files & top-level directories (`@file` autocomplete).
#[must_use]
pub fn file_items(files: &[String]) -> Vec<MenuItem> {
    files
        .iter()
        .map(|path| {
            let clean = path.trim_end_matches('/');
            MenuItem {
                value: path.clone(),
                label: path.clone(),
                badge: None,
                description: Some(clean.to_owned()),
                detail: None,
                is_active: false,
                extra_search: String::new(),
                accepts_arg: false,
            }
        })
        .collect()
}

/// Collect relative workspace directories and file paths for `@file` fuzzy completion.
#[must_use]
pub fn collect_workspace_files(cwd: &Path, limit: usize) -> Vec<String> {
    let mut entries = Vec::new();
    // Put top-level directories first (matching Pi's `@` menu: `assets/`, `crates/`, ...)
    if let Ok(rd) = std::fs::read_dir(cwd) {
        let mut dirs: Vec<String> = rd
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') || matches!(name.as_str(), "target" | "node_modules") {
                    return None;
                }
                if e.file_type().ok()?.is_dir() {
                    Some(format!("{name}/"))
                } else {
                    None
                }
            })
            .collect();
        dirs.sort();
        entries.extend(dirs);
    }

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
        files.sort_by(|a, b| {
            a.matches('/')
                .count()
                .cmp(&b.matches('/').count())
                .then_with(|| a.cmp(b))
        });
        entries.extend(files);
        entries.truncate(limit);
        return entries;
    }

    let mut out = entries;
    walk_dir_bounded(cwd, cwd, limit, 0, &mut out);
    out.sort();
    out
}

/// Format token counts concisely like Pi (`872k`, `26k`, `1.2M`, `560`).
#[must_use]
pub fn format_token_count(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 10_000 {
        format!("{}k", n / 1_000)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

fn walk_dir_bounded(
    root: &Path,
    dir: &Path,
    limit: usize,
    depth: usize,
    out: &mut Vec<String>,
) {
    if out.len() >= limit || depth > 8 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<_> = entries.flatten().collect();
    children.sort_by_key(std::fs::DirEntry::file_name);

    for entry in children {
        if out.len() >= limit {
            break;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if matches!(
            name_str.as_ref(),
            ".git" | "target" | "node_modules" | ".venv" | "dist" | "build" | ".next"
        ) {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            walk_dir_bounded(root, &path, limit, depth + 1, out);
        } else if let Ok(rel) = path.strip_prefix(root) {
            out.push(rel.to_string_lossy().into_owned());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_slash_command_arg_and_at_file_triggers() {
        assert_eq!(
            detect_trigger("/mo", 3),
            Some(AutocompleteTrigger::SlashCommand {
                query: "mo".to_owned()
            })
        );
        assert_eq!(
            detect_trigger("/model gpt", 10),
            Some(AutocompleteTrigger::SlashArg {
                cmd_name: "model".to_owned(),
                kind: SlashArgKind::Model,
                arg_start: 7,
                query: "gpt".to_owned(),
            })
        );
        assert_eq!(
            detect_trigger("/thinking hi", 12),
            Some(AutocompleteTrigger::SlashArg {
                cmd_name: "thinking".to_owned(),
                kind: SlashArgKind::Thinking,
                arg_start: 10,
                query: "hi".to_owned(),
            })
        );
        assert_eq!(detect_trigger("/help foo", 9), None);
        assert_eq!(
            detect_trigger("fix @crates/loomd", 17),
            Some(AutocompleteTrigger::AtFile {
                token_start: 4,
                token_end: 17,
                query: "crates/loomd".to_owned(),
            })
        );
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
    fn model_items_pins_active_model_first() {
        let models = vec![
            ModelInfo {
                id: "ai-router/claude-opus-5".to_owned(),
                name: "Claude Opus 5".to_owned(),
                provider: Some("ai-router".to_owned()),
                context_window: Some(200_000),
                supports_reasoning: Some(true),
            },
            ModelInfo {
                id: "ai-router/gpt-6.1-sol".to_owned(),
                name: "GPT-6.1 Sol".to_owned(),
                provider: Some("ai-router".to_owned()),
                context_window: Some(872_000),
                supports_reasoning: Some(true),
            },
        ];
        let items = model_items(&models, Some("ai-router/gpt-6.1-sol"));
        assert_eq!(items[0].label, "gpt-6.1-sol");
        assert!(items[0].is_active);
        assert!(items[0].detail.as_deref().unwrap_or("").contains("872k"));
    }

    #[test]
    fn handoff_items_includes_ranked_providers_and_cached_combos_and_deduplicates() {
        let health = vec![
            ProviderHealth {
                name: "pi".to_owned(),
                driver: "pi-rpc".to_owned(),
                binary: "pi".to_owned(),
                installed: true,
                resolved_path: Some("/usr/bin/pi".to_owned()),
                description: Some("Pi Coding Agent".to_owned()),
            },
            ProviderHealth {
                name: "codex".to_owned(),
                driver: "codex-app-server".to_owned(),
                binary: "codex".to_owned(),
                installed: true,
                resolved_path: Some("/usr/bin/codex".to_owned()),
                description: Some("OpenAI Codex".to_owned()),
            },
            ProviderHealth {
                name: "auto".to_owned(),
                driver: "ranked".to_owned(),
                binary: "—".to_owned(),
                installed: true,
                resolved_path: None,
                description: Some("Follow defaults.ranking".to_owned()),
            },
        ];
        let ranking = vec![
            RankedProvider {
                provider: "pi".to_owned(),
                model: Some("ai-router/claude-opus-5-5".to_owned()),
                effort: Some("medium".to_owned()),
            },
            RankedProvider {
                provider: "codex".to_owned(),
                model: Some("gpt-5.4".to_owned()),
                effort: None,
            },
        ];
        let mut provider_models = BTreeMap::new();
        provider_models.insert(
            "pi".to_owned(),
            vec![
                ModelInfo {
                    id: "ai-router/claude-opus-5-5".to_owned(),
                    name: "Claude Opus 5.5".to_owned(),
                    provider: Some("ai-router".to_owned()),
                    context_window: Some(200_000),
                    supports_reasoning: Some(true),
                },
                ModelInfo {
                    id: "ai-router/claude-sonnet-4-6".to_owned(),
                    name: "Claude Sonnet 4.6".to_owned(),
                    provider: Some("ai-router".to_owned()),
                    context_window: Some(200_000),
                    supports_reasoning: Some(true),
                },
            ],
        );
        provider_models.insert(
            "codex".to_owned(),
            vec![
                ModelInfo {
                    id: "gpt-5.4".to_owned(),
                    name: "GPT-5.4".to_owned(),
                    provider: Some("openai".to_owned()),
                    context_window: Some(1_000_000),
                    supports_reasoning: Some(true),
                },
                ModelInfo {
                    id: "gpt-5.3-codex".to_owned(),
                    name: "GPT-5.3 Codex".to_owned(),
                    provider: Some("openai".to_owned()),
                    context_window: Some(400_000),
                    supports_reasoning: Some(true),
                },
            ],
        );

        let items = handoff_items(
            &health,
            &ranking,
            &provider_models,
            "auto",
            Some("pi:ai-router/claude-opus-5-5"),
            ThinkingLevel::Medium,
        );

        assert_eq!(items[0].value, "pi:ai-router/claude-opus-5-5 medium");
        assert!(items[0].is_active);
        assert_eq!(items[0].badge.as_deref(), Some("[ranked #1]"));
        assert_eq!(items[1].value, "codex:gpt-5.4");
        assert_eq!(items[1].badge.as_deref(), Some("[ranked #2]"));

        assert_eq!(
            items
                .iter()
                .filter(|i| i.value.starts_with("pi:ai-router/claude-opus-5-5"))
                .count(),
            1
        );
        assert_eq!(
            items.iter().filter(|i| i.value == "codex:gpt-5.4").count(),
            1
        );
        assert!(
            items
                .iter()
                .any(|i| i.value == "pi:ai-router/claude-sonnet-4-6")
        );
        assert!(items.iter().any(|i| i.value == "codex:gpt-5.3-codex"));
        assert!(items.iter().any(|i| i.value == "codex"));
        assert!(items.iter().any(|i| i.value == "auto"));

        let filtered = filter_menu_items(&items, "codex 5.3");
        assert_eq!(filtered[0].item.value, "codex:gpt-5.3-codex");
    }

    #[test]
    fn all_model_items_spans_every_installed_provider_with_active_first() {
        let hp = |name: &str, driver: &str, installed: bool| ProviderHealth {
            name: name.to_owned(),
            driver: driver.to_owned(),
            binary: name.to_owned(),
            installed,
            resolved_path: None,
            description: None,
        };
        let health = vec![
            hp("agy", "acp", true),
            hp("claude", "claude-stream-json", true),
            hp("gemini", "acp", false),
            hp("pi", "pi-rpc", true),
            hp("auto", "ranked", true),
        ];
        let model = |id: &str, name: &str, provider: Option<&str>| ModelInfo {
            id: id.to_owned(),
            name: name.to_owned(),
            provider: provider.map(str::to_owned),
            context_window: None,
            supports_reasoning: None,
        };
        let mut catalog = BTreeMap::new();
        catalog.insert(
            "pi".to_owned(),
            vec![
                model("ai-router/gpt-6.1-sol", "GPT-6.1 Sol", Some("ai-router")),
                model(
                    "ai-router/claude-opus-5-5",
                    "Claude Opus 5.5",
                    Some("ai-router"),
                ),
            ],
        );
        catalog.insert("claude".to_owned(), vec![model("opus", "Opus", None)]);
        catalog.insert(
            "agy".to_owned(),
            vec![model("gemini-3-pro", "Gemini 3 Pro", None)],
        );
        catalog.insert("gemini".to_owned(), vec![model("missing", "Missing", None)]);

        let items = all_model_items(
            &health,
            &catalog,
            Some("pi"),
            Some("ai-router/claude-opus-5-5"),
        );
        let values: Vec<&str> = items.iter().map(|i| i.value.as_str()).collect();
        assert_eq!(
            values,
            vec![
                "pi:ai-router/claude-opus-5-5",
                "pi:ai-router/gpt-6.1-sol",
                "agy:gemini-3-pro",
                "claude:opus",
            ]
        );
        assert!(items[0].is_active);
        assert_eq!(items[0].badge.as_deref(), Some("[pi · ai-router]"));
        assert_eq!(items[0].label, "claude-opus-5-5");
        assert_eq!(items[3].badge.as_deref(), Some("[claude]"));

        let filtered = filter_menu_items(&items, "claude opus");
        assert!(filtered.iter().any(|f| f.item.value == "claude:opus"));
        let exact = filter_menu_items(&items, "claude:opus");
        assert_eq!(exact[0].item.value, "claude:opus");
    }
}
