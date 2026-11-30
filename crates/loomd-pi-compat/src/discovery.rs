use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use loomd_core::{PiCompatConfig, TsBridgeMode, config::expand_tilde};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::classify::{DiscoveredExtension, ExtensionCompatibility, classify_extension};
use crate::frontmatter::glob_match;
use crate::prompts::PiPromptTemplate;
use crate::skills::PiSkill;
use crate::themes::PiTheme;

/// Metadata about a discovered Pi package (from `~/.pi/agent/settings.json`, `.pi/settings.json`, or `extra_packages`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredPackage {
    pub name: String,
    pub source: String,
    pub root: PathBuf,
}

/// UI preferences loaded from `~/.pi/agent/settings.json` so `loomd` mirrors Pi out of the box.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PiUiSettings {
    #[serde(default)]
    pub quiet_startup: Option<bool>,
    #[serde(default)]
    pub hide_thinking_block: Option<bool>,
    #[serde(default)]
    pub editor_padding_x: Option<usize>,
    #[serde(default)]
    pub default_thinking_level: Option<String>,
    #[serde(default)]
    pub autocomplete_max_items: Option<usize>,
}

/// Complete registry of discovered Pi packages, skills, prompt templates, themes, and extensions.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PiCompatRegistry {
    pub pi_agent_dir: Option<PathBuf>,
    pub settings_theme: Option<String>,
    #[serde(default)]
    pub ui_settings: PiUiSettings,
    pub packages: Vec<DiscoveredPackage>,
    pub skills: Vec<PiSkill>,
    pub prompts: Vec<PiPromptTemplate>,
    pub themes: Vec<PiTheme>,
    pub extensions: Vec<DiscoveredExtension>,
    pub diagnostics: Vec<String>,
}

/// Resource filter parsed from Pi `settings.json` package object form (`[]`, `!glob`, `+path`, `-path`).
#[derive(Debug, Clone, Default)]
enum ResourceFilter {
    #[default]
    All,
    None,
    Rules(Vec<String>),
}

impl ResourceFilter {
    fn from_value(val: Option<&Value>) -> Self {
        let Some(v) = val else {
            return Self::All;
        };
        let Some(arr) = v.as_array() else {
            return Self::All;
        };
        if arr.is_empty() {
            return Self::None;
        }
        let rules: Vec<String> = arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        if rules.is_empty() {
            Self::None
        } else {
            Self::Rules(rules)
        }
    }

    fn allows(&self, rel_path: &str) -> bool {
        match self {
            Self::All => true,
            Self::None => false,
            Self::Rules(rules) => {
                let rel = rel_path.trim_start_matches("./");
                let has_positive = rules
                    .iter()
                    .any(|r| !r.starts_with('!') && !r.starts_with('-'));
                let mut included = !has_positive;

                for rule in rules {
                    if let Some(exact_exc) = rule.strip_prefix('-') {
                        if rel == exact_exc.trim_start_matches("./") {
                            return false;
                        }
                    } else if let Some(glob_exc) = rule.strip_prefix('!') {
                        if glob_match(glob_exc, rel) {
                            return false;
                        }
                    } else if let Some(exact_inc) = rule.strip_prefix('+') {
                        if rel == exact_inc.trim_start_matches("./") {
                            included = true;
                        }
                    } else if glob_match(rule, rel) {
                        included = true;
                    }
                }
                included
            }
        }
    }
}

/// Resolve the Pi agent directory (`config.pi_agent_dir` -> `PI_CODING_AGENT_DIR` -> `~/.pi/agent`).
#[must_use]
pub fn resolve_pi_agent_dir(config: &PiCompatConfig) -> Option<PathBuf> {
    if let Some(ref custom) = config.pi_agent_dir {
        return Some(expand_tilde(custom));
    }
    if let Ok(env_dir) = std::env::var("PI_CODING_AGENT_DIR")
        && !env_dir.trim().is_empty()
    {
        return Some(expand_tilde(Path::new(env_dir.trim())));
    }
    dirs::home_dir().map(|h| h.join(".pi").join("agent"))
}

/// Discover all configured Pi packages, skills, prompt templates, themes, and extensions.
#[must_use]
pub fn discover_pi_resources(config: &PiCompatConfig, cwd: &Path) -> PiCompatRegistry {
    if !config.enabled {
        return PiCompatRegistry::default();
    }

    let mut reg = PiCompatRegistry::default();
    let mut seen_skills: HashSet<String> = HashSet::new();
    let mut excluded_skills: HashSet<PathBuf> = HashSet::new();
    let mut seen_prompts: HashSet<String> = HashSet::new();
    let mut seen_themes: HashSet<String> = HashSet::new();
    let mut seen_ext_paths: HashSet<PathBuf> = HashSet::new();

    let agent_dir = if config.discover_pi_dir {
        resolve_pi_agent_dir(config)
    } else {
        None
    };
    reg.pi_agent_dir.clone_from(&agent_dir);

    // 1. User Pi directory (~/.pi/agent)
    if let Some(ref dir) = agent_dir
        && dir.is_dir()
    {
        let settings_path = dir.join("settings.json");
        let settings = read_json_file(&settings_path);

        if let Some(ref doc) = settings {
            if let Some(theme) = doc.get("theme").and_then(Value::as_str)
                && !theme.trim().is_empty()
            {
                reg.settings_theme = Some(theme.trim().to_owned());
            }
            if let Some(quiet) = doc.get("quietStartup").and_then(Value::as_bool) {
                reg.ui_settings.quiet_startup = Some(quiet);
            }
            if let Some(hide) = doc.get("hideThinkingBlock").and_then(Value::as_bool) {
                reg.ui_settings.hide_thinking_block = Some(hide);
            }
            if let Some(pad) = doc.get("editorPaddingX").and_then(Value::as_u64) {
                reg.ui_settings.editor_padding_x = Some((pad as usize).min(6));
            }
            if let Some(level) = doc.get("defaultThinkingLevel").and_then(Value::as_str)
                && !level.trim().is_empty()
            {
                reg.ui_settings.default_thinking_level = Some(level.trim().to_owned());
            }
            if let Some(max_items) = doc.get("autocompleteMaxItems").and_then(Value::as_u64) {
                reg.ui_settings.autocomplete_max_items = Some((max_items as usize).clamp(3, 15));
            }

            // Explicit resource entries in settings.json (`skills`, `prompts`, `themes`, `extensions`)
            if config.skills {
                load_settings_skills(
                    doc,
                    dir,
                    "pi:settings",
                    &mut excluded_skills,
                    &mut reg,
                    &mut seen_skills,
                );
            }
            if config.prompts {
                load_settings_prompts(doc, dir, "pi:settings", &mut reg, &mut seen_prompts);
            }
            if config.themes {
                load_settings_themes(doc, dir, "pi:settings", &mut reg, &mut seen_themes);
            }
            load_settings_extensions(
                doc,
                dir,
                "pi:settings",
                &config.disabled_extensions,
                &mut reg,
                &mut seen_ext_paths,
            );

            // Configured Pi packages in settings.json
            if let Some(pkgs) = doc.get("packages").and_then(Value::as_array) {
                for entry in pkgs {
                    load_package_entry(
                        entry,
                        dir,
                        dir,
                        config,
                        &mut reg,
                        &mut seen_skills,
                        &mut seen_prompts,
                        &mut seen_themes,
                        &mut seen_ext_paths,
                    );
                }
            }
        }

        // Conventional user directories inside ~/.pi/agent/
        if config.skills {
            discover_skills_in_path_excluding(
                &dir.join("skills"),
                "pi:user",
                &excluded_skills,
                &mut reg,
                &mut seen_skills,
            );
        }
        if config.prompts {
            discover_prompts_in_dir(&dir.join("prompts"), "pi:user", &mut reg, &mut seen_prompts);
        }
        if config.themes {
            discover_themes_in_dir(&dir.join("themes"), "pi:user", &mut reg, &mut seen_themes);
        }
        discover_extensions_in_dir(
            &dir.join("extensions"),
            "pi:user",
            &config.disabled_extensions,
            &mut reg,
            &mut seen_ext_paths,
        );
    }

    // 2. Portable Agent Skills directories (~/.agents/skills and ancestor .agents/skills up to git root)
    if config.skills {
        if let Some(home) = dirs::home_dir() {
            discover_skills_in_path_excluding(
                &home.join(".agents").join("skills"),
                "agents:user",
                &excluded_skills,
                &mut reg,
                &mut seen_skills,
            );
        }
        for ancestor_skills in find_project_agent_skill_dirs(cwd) {
            discover_skills_in_path_excluding(
                &ancestor_skills,
                "agents:project",
                &excluded_skills,
                &mut reg,
                &mut seen_skills,
            );
        }
    }

    // 3. Project-local .pi/ (only when explicitly trusted)
    if config.trust_project_pi {
        let project_pi = cwd.join(".pi");
        if project_pi.is_dir() {
            if let Some(doc) = read_json_file(&project_pi.join("settings.json"))
                && let Some(pkgs) = doc.get("packages").and_then(Value::as_array)
            {
                let npm_base = agent_dir.as_deref().unwrap_or(&project_pi);
                for entry in pkgs {
                    load_package_entry(
                        entry,
                        &project_pi,
                        npm_base,
                        config,
                        &mut reg,
                        &mut seen_skills,
                        &mut seen_prompts,
                        &mut seen_themes,
                        &mut seen_ext_paths,
                    );
                }
            }
            if config.skills {
                discover_skills_in_path(
                    &project_pi.join("skills"),
                    "pi:project",
                    &mut reg,
                    &mut seen_skills,
                );
            }
            if config.prompts {
                discover_prompts_in_dir(
                    &project_pi.join("prompts"),
                    "pi:project",
                    &mut reg,
                    &mut seen_prompts,
                );
            }
            if config.themes {
                discover_themes_in_dir(
                    &project_pi.join("themes"),
                    "pi:project",
                    &mut reg,
                    &mut seen_themes,
                );
            }
            discover_extensions_in_dir(
                &project_pi.join("extensions"),
                "pi:project",
                &config.disabled_extensions,
                &mut reg,
                &mut seen_ext_paths,
            );
        }
    }

    // 4. Explicit extra paths from loomd config.toml / .loomd.toml
    for pkg_path in &config.extra_packages {
        let resolved = resolve_config_path(pkg_path, cwd);
        if resolved.is_dir() {
            load_package_dir(
                &resolved,
                &resolved.display().to_string(),
                &ResourceFilter::All,
                &ResourceFilter::All,
                &ResourceFilter::All,
                &ResourceFilter::All,
                config,
                &mut reg,
                &mut seen_skills,
                &mut seen_prompts,
                &mut seen_themes,
                &mut seen_ext_paths,
            );
        }
    }
    if config.skills {
        for p in &config.extra_skills {
            discover_skills_in_path(
                &resolve_config_path(p, cwd),
                "loomd:config",
                &mut reg,
                &mut seen_skills,
            );
        }
    }
    if config.prompts {
        for p in &config.extra_prompts {
            let resolved = resolve_config_path(p, cwd);
            if resolved.is_file() {
                if let Some(tpl) = PiPromptTemplate::from_file(&resolved, "loomd:config")
                    && seen_prompts.insert(tpl.name.to_ascii_lowercase())
                {
                    reg.prompts.push(tpl);
                }
            } else {
                discover_prompts_in_dir(&resolved, "loomd:config", &mut reg, &mut seen_prompts);
            }
        }
    }
    if config.themes {
        for p in &config.extra_themes {
            let resolved = resolve_config_path(p, cwd);
            if resolved.is_file() {
                if let Some(theme) = PiTheme::from_file(&resolved, "loomd:config")
                    && seen_themes.insert(theme.name.to_ascii_lowercase())
                {
                    reg.themes.push(theme);
                }
            } else {
                discover_themes_in_dir(&resolved, "loomd:config", &mut reg, &mut seen_themes);
            }
        }
    }
    for p in &config.extra_extensions {
        let resolved = resolve_config_path(p, cwd);
        if resolved.is_file() {
            register_extension_file(
                &resolved,
                "loomd:config",
                &config.disabled_extensions,
                &mut reg,
                &mut seen_ext_paths,
            );
        } else if resolved.is_dir() {
            discover_extensions_in_dir(
                &resolved,
                "loomd:config",
                &config.disabled_extensions,
                &mut reg,
                &mut seen_ext_paths,
            );
        }
    }

    reg.skills.sort_by(|a, b| a.name.cmp(&b.name));
    reg.prompts.sort_by(|a, b| a.name.cmp(&b.name));
    reg.themes.sort_by(|a, b| a.name.cmp(&b.name));
    reg.extensions.sort_by(|a, b| a.name.cmp(&b.name));

    reg
}

impl PiCompatRegistry {
    /// Select extensions that should be loaded in the non-Pi TS compatibility bridge.
    #[must_use]
    pub fn bridgeable_extensions(&self, config: &PiCompatConfig) -> Vec<&DiscoveredExtension> {
        if !config.enabled || config.ts_bridge == TsBridgeMode::Off {
            return Vec::new();
        }
        self.extensions
            .iter()
            .filter(|ext| {
                if ext.compatibility == ExtensionCompatibility::Disabled {
                    return false;
                }
                let explicitly_enabled = config
                    .enabled_extensions
                    .iter()
                    .any(|e| e.eq_ignore_ascii_case(&ext.name));
                match config.ts_bridge {
                    TsBridgeMode::Off => false,
                    TsBridgeMode::Allowlist => explicitly_enabled,
                    TsBridgeMode::Portable => {
                        ext.compatibility == ExtensionCompatibility::Portable || explicitly_enabled
                    }
                }
            })
            .collect()
    }

    /// Resolve a theme by requested name (`"auto"` follows Pi `settings.json`, `"default"` disables Pi theme).
    #[must_use]
    pub fn resolve_theme(&self, requested: &str) -> Option<&PiTheme> {
        let req = requested.trim();
        if req.is_empty() || req.eq_ignore_ascii_case("default") {
            return None;
        }
        let target_name = if req.eq_ignore_ascii_case("auto") {
            let raw = self.settings_theme.as_deref()?;
            // Support Pi's "light/dark" automatic theme pair by preferring the dark half in terminals.
            let candidate = raw.split('/').next_back().unwrap_or(raw).trim();
            if candidate.eq_ignore_ascii_case("system") {
                return None;
            }
            candidate
        } else {
            req
        };

        self.themes
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case(target_name))
    }

    /// Find a skill by name (case-insensitive).
    #[must_use]
    pub fn find_skill(&self, name: &str) -> Option<&PiSkill> {
        self.skills
            .iter()
            .find(|s| s.name.eq_ignore_ascii_case(name))
    }

    /// Find a prompt template by name (case-insensitive).
    #[must_use]
    pub fn find_prompt(&self, name: &str) -> Option<&PiPromptTemplate> {
        self.prompts
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(name))
    }
}

fn read_json_file(path: &Path) -> Option<Value> {
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn resolve_config_path(path: &Path, cwd: &Path) -> PathBuf {
    let expanded = expand_tilde(path);
    if expanded.is_absolute() {
        expanded
    } else {
        cwd.join(expanded)
    }
}

fn find_project_agent_skill_dirs(cwd: &Path) -> Vec<PathBuf> {
    let mut dirs_found = Vec::new();
    let mut cur = Some(cwd);
    while let Some(dir) = cur {
        let cand = dir.join(".agents").join("skills");
        if cand.is_dir() {
            dirs_found.push(cand);
        }
        if dir.join(".git").exists() {
            break;
        }
        cur = dir.parent();
    }
    dirs_found
}

#[allow(clippy::too_many_arguments)]
fn load_package_entry(
    entry: &Value,
    settings_dir: &Path,
    pi_agent_dir: &Path,
    config: &PiCompatConfig,
    reg: &mut PiCompatRegistry,
    seen_skills: &mut HashSet<String>,
    seen_prompts: &mut HashSet<String>,
    seen_themes: &mut HashSet<String>,
    seen_ext_paths: &mut HashSet<PathBuf>,
) {
    let (source_str, ext_filter, skill_filter, prompt_filter, theme_filter) =
        if let Some(s) = entry.as_str() {
            (
                s,
                ResourceFilter::All,
                ResourceFilter::All,
                ResourceFilter::All,
                ResourceFilter::All,
            )
        } else if let Some(obj) = entry.as_object() {
            let Some(s) = obj.get("source").and_then(Value::as_str) else {
                return;
            };
            (
                s,
                ResourceFilter::from_value(obj.get("extensions")),
                ResourceFilter::from_value(obj.get("skills")),
                ResourceFilter::from_value(obj.get("prompts")),
                ResourceFilter::from_value(obj.get("themes")),
            )
        } else {
            return;
        };

    let Some(root) = resolve_package_source(source_str, settings_dir, pi_agent_dir) else {
        reg.diagnostics
            .push(format!("could not resolve Pi package '{source_str}'"));
        return;
    };

    if root.is_file() {
        if !matches!(ext_filter, ResourceFilter::None) {
            register_extension_file(
                &root,
                source_str,
                &config.disabled_extensions,
                reg,
                seen_ext_paths,
            );
        }
        return;
    }

    if root.is_dir() {
        load_package_dir(
            &root,
            source_str,
            &ext_filter,
            &skill_filter,
            &prompt_filter,
            &theme_filter,
            config,
            reg,
            seen_skills,
            seen_prompts,
            seen_themes,
            seen_ext_paths,
        );
    }
}

fn resolve_package_source(
    source: &str,
    settings_dir: &Path,
    pi_agent_dir: &Path,
) -> Option<PathBuf> {
    if let Some(npm_spec) = source.strip_prefix("npm:") {
        let pkg_name = strip_npm_version(npm_spec);
        let candidate = pi_agent_dir.join("npm").join("node_modules").join(pkg_name);
        if candidate.exists() {
            return Some(candidate);
        }
        return None;
    }
    if source.starts_with("git:") || source.starts_with("https://") || source.starts_with("http://")
    {
        // Best-effort check under ~/.pi/agent/git/
        let repo_name = source
            .rsplit('/')
            .next()
            .unwrap_or(source)
            .split('@')
            .next()
            .unwrap_or(source)
            .trim_end_matches(".git");
        let git_dir = pi_agent_dir.join("git");
        if git_dir.is_dir()
            && let Some(found) = find_dir_by_name(&git_dir, repo_name, 3)
        {
            return Some(found);
        }
        return None;
    }

    let expanded = expand_tilde(Path::new(source));
    let resolved = if expanded.is_absolute() {
        expanded
    } else {
        settings_dir.join(expanded)
    };
    resolved.exists().then_some(resolved)
}

fn strip_npm_version(spec: &str) -> &str {
    // Handle scoped packages like `@scope/pkg@1.2.3` as well as `pkg@1.2.3`.
    if let Some(rest) = spec.strip_prefix('@') {
        if let Some((scope_and_name, _ver)) = rest.rsplit_once('@')
            && scope_and_name.contains('/')
        {
            return &spec[..=scope_and_name.len()];
        }
        spec
    } else {
        spec.split_once('@').map_or(spec, |(name, _)| name)
    }
}

fn find_dir_by_name(root: &Path, target: &str, depth: usize) -> Option<PathBuf> {
    if depth == 0 {
        return None;
    }
    let entries = std::fs::read_dir(root).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path.file_name().and_then(|n| n.to_str()) == Some(target) {
                return Some(path);
            }
            if let Some(found) = find_dir_by_name(&path, target, depth - 1) {
                return Some(found);
            }
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn load_package_dir(
    root: &Path,
    source_label: &str,
    ext_filter: &ResourceFilter,
    skill_filter: &ResourceFilter,
    prompt_filter: &ResourceFilter,
    theme_filter: &ResourceFilter,
    config: &PiCompatConfig,
    reg: &mut PiCompatRegistry,
    seen_skills: &mut HashSet<String>,
    seen_prompts: &mut HashSet<String>,
    seen_themes: &mut HashSet<String>,
    seen_ext_paths: &mut HashSet<PathBuf>,
) {
    let pkg_json = read_json_file(&root.join("package.json"));
    let pkg_name = pkg_json
        .as_ref()
        .and_then(|d| d.get("name"))
        .and_then(Value::as_str)
        .map_or_else(
            || {
                root.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(source_label)
                    .to_owned()
            },
            str::to_owned,
        );

    reg.packages.push(DiscoveredPackage {
        name: pkg_name.clone(),
        source: source_label.to_owned(),
        root: root.to_path_buf(),
    });

    let pi_manifest = pkg_json.as_ref().and_then(|d| d.get("pi"));
    let tag = format!("pkg:{pkg_name}");

    // Skills
    if config.skills && !matches!(skill_filter, ResourceFilter::None) {
        let paths = manifest_entries(pi_manifest, "skills", root, "skills");
        for p in paths {
            if rel_allowed(&p, root, skill_filter) {
                discover_skills_in_path(&p, &tag, reg, seen_skills);
            }
        }
    }

    // Prompts
    if config.prompts && !matches!(prompt_filter, ResourceFilter::None) {
        let paths = manifest_entries(pi_manifest, "prompts", root, "prompts");
        for p in paths {
            if p.is_file() {
                if rel_allowed(&p, root, prompt_filter)
                    && let Some(tpl) = PiPromptTemplate::from_file(&p, &tag)
                    && seen_prompts.insert(tpl.name.to_ascii_lowercase())
                {
                    reg.prompts.push(tpl);
                }
            } else if p.is_dir() {
                discover_prompts_in_dir_filtered(&p, root, prompt_filter, &tag, reg, seen_prompts);
            }
        }
    }

    // Themes
    if config.themes && !matches!(theme_filter, ResourceFilter::None) {
        let paths = manifest_entries(pi_manifest, "themes", root, "themes");
        for p in paths {
            if p.is_file() {
                if rel_allowed(&p, root, theme_filter)
                    && let Some(theme) = PiTheme::from_file(&p, &tag)
                    && seen_themes.insert(theme.name.to_ascii_lowercase())
                {
                    reg.themes.push(theme);
                }
            } else if p.is_dir() {
                discover_themes_in_dir_filtered(&p, root, theme_filter, &tag, reg, seen_themes);
            }
        }
    }

    // Extensions
    if !matches!(ext_filter, ResourceFilter::None) {
        let paths = manifest_entries(pi_manifest, "extensions", root, "extensions");
        for p in paths {
            if p.is_file() {
                if rel_allowed(&p, root, ext_filter) {
                    register_extension_file(
                        &p,
                        &tag,
                        &config.disabled_extensions,
                        reg,
                        seen_ext_paths,
                    );
                }
            } else if p.is_dir() {
                discover_extensions_in_dir_filtered(
                    &p,
                    root,
                    ext_filter,
                    &tag,
                    &config.disabled_extensions,
                    reg,
                    seen_ext_paths,
                );
            }
        }
    }
}

fn manifest_entries(
    pi_manifest: Option<&Value>,
    key: &str,
    root: &Path,
    conventional_dir: &str,
) -> Vec<PathBuf> {
    if let Some(arr) = pi_manifest
        .and_then(|m| m.get(key))
        .and_then(Value::as_array)
    {
        let mut out = Vec::new();
        for item in arr {
            let Some(raw) = item.as_str() else {
                continue;
            };
            if raw.starts_with('!') || raw.starts_with('-') {
                continue;
            }
            let cleaned = raw.trim_start_matches('+').trim_start_matches("./");
            if cleaned.contains('*') {
                // Expand glob against package root.
                collect_glob_matches(root, cleaned, &mut out);
            } else {
                let p = root.join(cleaned);
                if p.exists() {
                    out.push(p);
                }
            }
        }
        return out;
    }

    let conv = root.join(conventional_dir);
    if conv.exists() {
        vec![conv]
    } else {
        Vec::new()
    }
}

fn collect_glob_matches(root: &Path, pattern: &str, out: &mut Vec<PathBuf>) {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let rel = path
                .strip_prefix(root)
                .map(|r| r.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default();
            if glob_match(pattern, &rel) {
                out.push(path.clone());
            }
            if path.is_dir() && path.file_name().and_then(|n| n.to_str()) != Some("node_modules") {
                stack.push(path);
            }
        }
    }
}

fn rel_allowed(path: &Path, root: &Path, filter: &ResourceFilter) -> bool {
    let rel = path.strip_prefix(root).map_or_else(
        |_| path.to_string_lossy().into_owned(),
        |r| r.to_string_lossy().replace('\\', "/"),
    );
    filter.allows(&rel)
}

fn load_settings_skills(
    doc: &Value,
    settings_dir: &Path,
    source: &str,
    excluded: &mut HashSet<PathBuf>,
    reg: &mut PiCompatRegistry,
    seen: &mut HashSet<String>,
) {
    let Some(arr) = doc.get("skills").and_then(Value::as_array) else {
        return;
    };
    let mut included: Vec<PathBuf> = Vec::new();
    for item in arr {
        let Some(raw) = item.as_str() else {
            continue;
        };
        if let Some(exc) = raw.strip_prefix('-').or_else(|| raw.strip_prefix('!')) {
            let p = resolve_settings_path(exc, settings_dir);
            excluded.insert(p.clone());
            if let Ok(canon) = std::fs::canonicalize(&p) {
                excluded.insert(canon);
            }
        } else {
            let inc = raw.strip_prefix('+').unwrap_or(raw);
            included.push(resolve_settings_path(inc, settings_dir));
        }
    }

    for p in included {
        discover_skills_in_path_excluding(&p, source, excluded, reg, seen);
    }
}

fn load_settings_prompts(
    doc: &Value,
    settings_dir: &Path,
    source: &str,
    reg: &mut PiCompatRegistry,
    seen: &mut HashSet<String>,
) {
    let Some(arr) = doc.get("prompts").and_then(Value::as_array) else {
        return;
    };
    for item in arr {
        let Some(raw) = item.as_str() else {
            continue;
        };
        if raw.starts_with('-') || raw.starts_with('!') {
            continue;
        }
        let p = resolve_settings_path(raw.strip_prefix('+').unwrap_or(raw), settings_dir);
        if p.is_file() {
            if let Some(tpl) = PiPromptTemplate::from_file(&p, source)
                && seen.insert(tpl.name.to_ascii_lowercase())
            {
                reg.prompts.push(tpl);
            }
        } else if p.is_dir() {
            discover_prompts_in_dir(&p, source, reg, seen);
        }
    }
}

fn load_settings_themes(
    doc: &Value,
    settings_dir: &Path,
    source: &str,
    reg: &mut PiCompatRegistry,
    seen: &mut HashSet<String>,
) {
    let Some(arr) = doc.get("themes").and_then(Value::as_array) else {
        return;
    };
    for item in arr {
        let Some(raw) = item.as_str() else {
            continue;
        };
        if raw.starts_with('-') || raw.starts_with('!') {
            continue;
        }
        let p = resolve_settings_path(raw.strip_prefix('+').unwrap_or(raw), settings_dir);
        if p.is_file() {
            if let Some(theme) = PiTheme::from_file(&p, source)
                && seen.insert(theme.name.to_ascii_lowercase())
            {
                reg.themes.push(theme);
            }
        } else if p.is_dir() {
            discover_themes_in_dir(&p, source, reg, seen);
        }
    }
}

fn load_settings_extensions(
    doc: &Value,
    settings_dir: &Path,
    source: &str,
    disabled: &[String],
    reg: &mut PiCompatRegistry,
    seen: &mut HashSet<PathBuf>,
) {
    let Some(arr) = doc.get("extensions").and_then(Value::as_array) else {
        return;
    };
    for item in arr {
        let Some(raw) = item.as_str() else {
            continue;
        };
        if raw.starts_with('-') || raw.starts_with('!') || raw.starts_with("builtin:") {
            continue;
        }
        let p = resolve_settings_path(raw.strip_prefix('+').unwrap_or(raw), settings_dir);
        if p.is_file() {
            register_extension_file(&p, source, disabled, reg, seen);
        } else if p.is_dir() {
            discover_extensions_in_dir(&p, source, disabled, reg, seen);
        }
    }
}

fn resolve_settings_path(raw: &str, settings_dir: &Path) -> PathBuf {
    let expanded = expand_tilde(Path::new(raw.trim()));
    if expanded.is_absolute() {
        expanded
    } else {
        settings_dir.join(expanded)
    }
}

fn discover_skills_in_path(
    root: &Path,
    source: &str,
    reg: &mut PiCompatRegistry,
    seen: &mut HashSet<String>,
) {
    discover_skills_in_path_excluding(root, source, &HashSet::new(), reg, seen);
}

fn discover_skills_in_path_excluding(
    root: &Path,
    source: &str,
    excluded: &HashSet<PathBuf>,
    reg: &mut PiCompatRegistry,
    seen: &mut HashSet<String>,
) {
    if !root.exists() {
        return;
    }
    if root.is_file() {
        let canon = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        if excluded.contains(&canon) {
            return;
        }
        if let Some(skill) = PiSkill::from_file(root, source)
            && seen.insert(skill.name.to_ascii_lowercase())
        {
            reg.skills.push(skill);
        }
        return;
    }

    let mut stack = vec![(root.to_path_buf(), 0usize)];
    let mut visited_dirs = HashSet::new();
    while let Some((dir, depth)) = stack.pop() {
        if depth > 6 {
            continue;
        }
        let canon_dir = std::fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
        if !visited_dirs.insert(canon_dir) {
            continue;
        }

        let skill_md = dir.join("SKILL.md");
        if skill_md.is_file() {
            let canon_file = std::fs::canonicalize(&skill_md).unwrap_or_else(|_| skill_md.clone());
            if !excluded.contains(&canon_file)
                && let Some(skill) = PiSkill::from_file(&skill_md, source)
                && seen.insert(skill.name.to_ascii_lowercase())
            {
                reg.skills.push(skill);
            }
            continue;
        }

        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut children: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        children.sort();
        for child in children {
            let fname = child.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if fname.starts_with('.') || fname == "node_modules" {
                continue;
            }
            if child.is_dir() {
                stack.push((child, depth + 1));
            }
        }
    }
}

fn discover_prompts_in_dir(
    dir: &Path,
    source: &str,
    reg: &mut PiCompatRegistry,
    seen: &mut HashSet<String>,
) {
    discover_prompts_in_dir_filtered(dir, dir, &ResourceFilter::All, source, reg, seen);
}

fn discover_prompts_in_dir_filtered(
    dir: &Path,
    pkg_root: &Path,
    filter: &ResourceFilter,
    source: &str,
    reg: &mut PiCompatRegistry,
    seen: &mut HashSet<String>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    files.sort();
    for path in files {
        if path.is_file()
            && path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("md"))
            && rel_allowed(&path, pkg_root, filter)
            && let Some(tpl) = PiPromptTemplate::from_file(&path, source)
            && seen.insert(tpl.name.to_ascii_lowercase())
        {
            reg.prompts.push(tpl);
        }
    }
}

fn discover_themes_in_dir(
    dir: &Path,
    source: &str,
    reg: &mut PiCompatRegistry,
    seen: &mut HashSet<String>,
) {
    discover_themes_in_dir_filtered(dir, dir, &ResourceFilter::All, source, reg, seen);
}

fn discover_themes_in_dir_filtered(
    dir: &Path,
    pkg_root: &Path,
    filter: &ResourceFilter,
    source: &str,
    reg: &mut PiCompatRegistry,
    seen: &mut HashSet<String>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    files.sort();
    for path in files {
        if path.is_file()
            && path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("json"))
            && rel_allowed(&path, pkg_root, filter)
            && let Some(theme) = PiTheme::from_file(&path, source)
            && seen.insert(theme.name.to_ascii_lowercase())
        {
            reg.themes.push(theme);
        }
    }
}

fn discover_extensions_in_dir(
    dir: &Path,
    source: &str,
    disabled: &[String],
    reg: &mut PiCompatRegistry,
    seen: &mut HashSet<PathBuf>,
) {
    discover_extensions_in_dir_filtered(dir, dir, &ResourceFilter::All, source, disabled, reg, seen);
}

fn discover_extensions_in_dir_filtered(
    dir: &Path,
    pkg_root: &Path,
    filter: &ResourceFilter,
    source: &str,
    disabled: &[String],
    reg: &mut PiCompatRegistry,
    seen: &mut HashSet<PathBuf>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();

    for path in paths {
        let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if fname.starts_with('.') || fname == "node_modules" {
            continue;
        }
        if path.is_file()
            && is_extension_script(&path)
            && rel_allowed(&path, pkg_root, filter)
        {
            register_extension_file(&path, source, disabled, reg, seen);
        } else if path.is_dir() {
            // Pi discovers subdirectory extensions via index.ts / index.js / package.json pi.extensions.
            if let Some(entry) = resolve_subdir_extension_entry(&path)
                && rel_allowed(&entry, pkg_root, filter)
            {
                let name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("extension");
                register_extension_named(name, &entry, source, disabled, reg, seen);
            }
        }
    }
}

fn is_extension_script(path: &Path) -> bool {
    let ext = path.extension().and_then(|e| e.to_str());
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if name.ends_with(".d.ts") || name.ends_with(".test.ts") || name.ends_with(".spec.ts") {
        return false;
    }
    matches!(ext, Some("ts" | "js" | "mjs" | "cjs"))
}

fn resolve_subdir_extension_entry(dir: &Path) -> Option<PathBuf> {
    for candidate in ["index.ts", "index.js", "index.mjs"] {
        let p = dir.join(candidate);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Some(pkg) = read_json_file(&dir.join("package.json"))
        && let Some(first) = pkg
            .pointer("/pi/extensions/0")
            .and_then(Value::as_str)
    {
        let p = dir.join(first.trim_start_matches("./"));
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn register_extension_file(
    path: &Path,
    source: &str,
    disabled: &[String],
    reg: &mut PiCompatRegistry,
    seen: &mut HashSet<PathBuf>,
) {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("extension");
    let name = if stem == "index" {
        path.parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or(stem)
    } else {
        stem
    };
    register_extension_named(name, path, source, disabled, reg, seen);
}

fn register_extension_named(
    name: &str,
    path: &Path,
    source: &str,
    disabled: &[String],
    reg: &mut PiCompatRegistry,
    seen: &mut HashSet<PathBuf>,
) {
    let canon = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if !seen.insert(canon) {
        return;
    }
    reg.extensions
        .push(classify_extension(name, path, source, disabled));
}

/// Summary counts by compatibility tier for diagnostics / CLI display.
#[must_use]
pub fn extension_tier_counts(exts: &[DiscoveredExtension]) -> BTreeMap<&'static str, usize> {
    let mut map = BTreeMap::new();
    for ext in exts {
        *map.entry(ext.compatibility.as_str()).or_insert(0) += 1;
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_npm_version_for_scoped_and_unscoped() {
        assert_eq!(strip_npm_version("pi-tuicr@0.0.2"), "pi-tuicr");
        assert_eq!(strip_npm_version("@haispeed/pi-obsidian@0.1.1"), "@haispeed/pi-obsidian");
        assert_eq!(strip_npm_version("@haispeed/pi-obsidian"), "@haispeed/pi-obsidian");
    }

    #[test]
    fn discovers_full_synthetic_pi_agent_dir() {
        let root = std::env::temp_dir().join(format!("loomd-disc-test-{}", uuid::Uuid::new_v4()));
        let pi_dir = root.join("pi-agent");
        let pkg_dir = pi_dir.join("packages").join("demo-pkg");
        std::fs::create_dir_all(pi_dir.join("prompts")).unwrap();
        std::fs::create_dir_all(pi_dir.join("themes")).unwrap();
        std::fs::create_dir_all(pi_dir.join("extensions")).unwrap();
        std::fs::create_dir_all(pkg_dir.join("skills").join("hello-skill")).unwrap();
        std::fs::create_dir_all(pkg_dir.join("extensions")).unwrap();

        std::fs::write(
            pi_dir.join("settings.json"),
            r#"{"theme":"demo-theme","packages":["./packages/demo-pkg"]}"#,
        )
        .unwrap();
        std::fs::write(
            pi_dir.join("prompts").join("quick.md"),
            "---\ndescription: Quick prompt\n---\nDo ${1:-everything}",
        )
        .unwrap();
        std::fs::write(
            pi_dir.join("themes").join("demo-theme.json"),
            r##"{"name":"demo-theme","colors":{"accent":"#fab283","text":"#eeeeee"}}"##,
        )
        .unwrap();
        std::fs::write(
            pkg_dir.join("package.json"),
            r#"{"name":"demo-pkg","pi":{"extensions":["./extensions"],"skills":["./skills"]}}"#,
        )
        .unwrap();
        std::fs::write(
            pkg_dir.join("skills").join("hello-skill").join("SKILL.md"),
            "---\nname: hello-skill\ndescription: Greets users\n---\nSay hello!",
        )
        .unwrap();
        std::fs::write(
            pkg_dir.join("extensions").join("greet.ts"),
            r#"export default function(pi) { pi.registerCommand("greet", { handler: async () => {} }); }"#,
        )
        .unwrap();

        let cfg = PiCompatConfig {
            pi_agent_dir: Some(pi_dir.clone()),
            ..PiCompatConfig::default()
        };
        let reg = discover_pi_resources(&cfg, &root);

        assert_eq!(reg.settings_theme.as_deref(), Some("demo-theme"));
        assert!(reg.resolve_theme("auto").is_some());
        assert!(reg.find_prompt("quick").is_some());
        assert!(reg.find_skill("hello-skill").is_some());
        assert_eq!(reg.extensions.len(), 1);
        assert_eq!(reg.extensions[0].compatibility, ExtensionCompatibility::Portable);

        let _ = std::fs::remove_dir_all(&root);
    }
}
