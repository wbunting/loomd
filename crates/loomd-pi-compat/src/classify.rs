use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Compatibility classification for a discovered `.ts` / `.js` Pi extension on non-Pi harnesses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExtensionCompatibility {
    /// Only uses APIs that `loomd` can bridge across non-Pi harnesses (`registerCommand`,
    /// `registerTool`, `registerMcpServer`, `before_agent_start`, `input`, lifecycle observers,
    /// `ctx.ui.*`, `pi.exec`).
    Portable,
    /// Combines portable features with Pi-specific or approval-gated hooks (e.g. `tool_call`
    /// interception or `ctx.ui.custom`). Skipped by default unless allowlisted.
    Partial,
    /// Primarily hooks Pi's internal LLM/HTTP/compaction/provider/TUI loop. Runs natively
    /// when `provider = "pi"`, skipped on non-Pi harnesses.
    PiOnly,
    /// Explicitly disabled via `[pi_compat] disabled_extensions`.
    Disabled,
}

impl ExtensionCompatibility {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Portable => "portable",
            Self::Partial => "partial",
            Self::PiOnly => "pi-only",
            Self::Disabled => "disabled",
        }
    }
}

/// Discovered Pi `.ts` / `.js` extension metadata and compatibility report.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredExtension {
    pub name: String,
    pub path: PathBuf,
    pub source: String,
    pub compatibility: ExtensionCompatibility,
    pub portable_features: Vec<String>,
    pub pi_only_features: Vec<String>,
    pub reason: String,
}

/// Statically inspect a Pi extension file (or directory entrypoint) to classify its compatibility.
#[must_use]
pub fn classify_extension(
    name: &str,
    path: &Path,
    source: &str,
    disabled_names: &[String],
) -> DiscoveredExtension {
    if disabled_names
        .iter()
        .any(|d| d.eq_ignore_ascii_case(name) || path_stem_matches(path, d))
    {
        return DiscoveredExtension {
            name: name.to_owned(),
            path: path.to_path_buf(),
            source: source.to_owned(),
            compatibility: ExtensionCompatibility::Disabled,
            portable_features: Vec::new(),
            pi_only_features: Vec::new(),
            reason: "disabled in [pi_compat] disabled_extensions".to_owned(),
        };
    }

    let content = read_extension_text(path);
    let mut portable = Vec::new();
    let mut pi_only = Vec::new();

    // Portable / bridgeable features
    let portable_patterns: &[(&str, &[&str])] = &[
        ("registerCommand", &["registerCommand(", "registerCommand?.("]),
        ("registerTool", &["registerTool(", "registerTool?.("]),
        ("registerMcpServer", &["registerMcpServer(", "registerMcpServer?.("]),
        (
            "before_agent_start",
            &["\"before_agent_start\"", "'before_agent_start'"],
        ),
        ("input", &["on(\"input\"", "on('input'"]),
        (
            "session_lifecycle",
            &[
                "\"session_start\"",
                "'session_start'",
                "\"agent_start\"",
                "'agent_start'",
                "\"agent_end\"",
                "'agent_end'",
                "\"turn_end\"",
                "'turn_end'",
                "\"session_shutdown\"",
                "'session_shutdown'",
            ],
        ),
        (
            "ctx.ui",
            &[
                "ui.notify(",
                "ui.setStatus(",
                "ui.setWidget(",
                "ui.setTitle(",
                "ui.setEditorText(",
                "ui.select(",
                "ui.confirm(",
                "ui.input(",
                "ui.editor(",
            ],
        ),
        ("sendUserMessage", &["sendUserMessage(", "sendMessage("]),
        ("exec", &[".exec("]),
    ];

    for (label, needles) in portable_patterns {
        if needles.iter().any(|n| content.contains(n)) {
            portable.push((*label).to_owned());
        }
    }

    // Pi-loop-internal / non-portable features
    let hard_pi_only_patterns: &[(&str, &[&str])] = &[
        ("registerProvider", &["registerProvider("]),
        ("registerVirtualModel", &["registerVirtualModel("]),
        (
            "before_provider_request",
            &["\"before_provider_request\"", "'before_provider_request'"],
        ),
        (
            "session_before_compact",
            &["\"session_before_compact\"", "'session_before_compact'"],
        ),
        (
            "context_rewrite",
            &["on(\"context\"", "on('context'"],
        ),
        (
            "message_end_mutation",
            &["on(\"message_end\"", "on('message_end'"],
        ),
        ("setEditorComponent", &["setEditorComponent("]),
        ("registerToolRenderer", &["registerToolRenderer("]),
        ("registerMessageRenderer", &["registerMessageRenderer("]),
        ("registerEntryRenderer", &["registerEntryRenderer("]),
        ("registerMarkdownTransformer", &["registerMarkdownTransformer("]),
        ("setActiveTools", &["setActiveTools("]),
        ("sessionManager", &["sessionManager."]),
    ];

    for (label, needles) in hard_pi_only_patterns {
        if needles.iter().any(|n| content.contains(n)) {
            pi_only.push((*label).to_owned());
        }
    }

    // Partial / conditional features
    let partial_patterns: &[(&str, &[&str])] = &[
        ("tool_call_hook", &["\"tool_call\"", "'tool_call'"]),
        ("tool_result_hook", &["\"tool_result\"", "'tool_result'"]),
        ("ctx.ui.custom", &["ui.custom("]),
        ("registerShortcut", &["registerShortcut("]),
        ("proxy_wrapper", &["new Proxy("]),
    ];

    let mut partial_hits = Vec::new();
    for (label, needles) in partial_patterns {
        if needles.iter().any(|n| content.contains(n)) {
            partial_hits.push((*label).to_owned());
        }
    }

    // Special-case: herdr-agent-state markers even if renamed
    if content.contains("HERDR_INTEGRATION_ID=pi") {
        return DiscoveredExtension {
            name: name.to_owned(),
            path: path.to_path_buf(),
            source: source.to_owned(),
            compatibility: ExtensionCompatibility::Disabled,
            portable_features: portable,
            pi_only_features: vec!["herdr_managed_natively".to_owned()],
            reason: "loomd already reports Herdr pane state natively".to_owned(),
        };
    }

    let (compatibility, reason) = if !pi_only.is_empty() {
        (
            ExtensionCompatibility::PiOnly,
            format!("uses Pi-internal APIs: {}", pi_only.join(", ")),
        )
    } else if !partial_hits.is_empty() && !portable.is_empty() {
        pi_only.extend(partial_hits.clone());
        (
            ExtensionCompatibility::Partial,
            format!(
                "portable ({}) + Pi-specific ({})",
                portable.join(", "),
                partial_hits.join(", ")
            ),
        )
    } else if !portable.is_empty() {
        (
            ExtensionCompatibility::Portable,
            format!("bridgeable APIs: {}", portable.join(", ")),
        )
    } else if !partial_hits.is_empty() {
        pi_only.extend(partial_hits.clone());
        (
            ExtensionCompatibility::PiOnly,
            format!("relies on Pi-specific hooks: {}", partial_hits.join(", ")),
        )
    } else {
        (
            ExtensionCompatibility::PiOnly,
            "no recognized portable Pi extension hooks detected".to_owned(),
        )
    };

    DiscoveredExtension {
        name: name.to_owned(),
        path: path.to_path_buf(),
        source: source.to_owned(),
        compatibility,
        portable_features: portable,
        pi_only_features: pi_only,
        reason,
    }
}

fn path_stem_matches(path: &Path, candidate: &str) -> bool {
    path.file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.eq_ignore_ascii_case(candidate))
        || path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.eq_ignore_ascii_case(candidate))
}

fn read_extension_text(path: &Path) -> String {
    if path.is_file() {
        return std::fs::read_to_string(path).unwrap_or_default();
    }
    // If given a directory, concatenate top-level .ts/.js files up to 128 KB.
    let mut combined = String::new();
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file()
                && matches!(
                    p.extension().and_then(|e| e.to_str()),
                    Some("ts" | "js" | "mjs")
                )
                && let Ok(text) = std::fs::read_to_string(&p)
            {
                combined.push_str(&text);
                combined.push('\n');
                if combined.len() > 128_000 {
                    break;
                }
            }
        }
    }
    combined
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_portable_partial_and_pi_only_extensions() {
        let dir = std::env::temp_dir().join(format!("loomd-cls-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let portable_file = dir.join("tack.ts");
        std::fs::write(
            &portable_file,
            r#"export default function(pi) {
                pi.on("before_agent_start", async () => ({ message: { content: "hi" } }));
                pi.registerCommand("tack", { handler: async () => pi.sendUserMessage("go") });
            }"#,
        )
        .unwrap();
        let c1 = classify_extension("tack", &portable_file, "user", &[]);
        assert_eq!(c1.compatibility, ExtensionCompatibility::Portable);

        let pi_only_file = dir.join("retry.ts");
        std::fs::write(
            &pi_only_file,
            r#"export default function(pi) {
                pi.on("message_end", (e) => ({ message: e.message }));
            }"#,
        )
        .unwrap();
        let c2 = classify_extension("retry", &pi_only_file, "user", &[]);
        assert_eq!(c2.compatibility, ExtensionCompatibility::PiOnly);

        let disabled = classify_extension("tack", &portable_file, "user", &["tack".to_owned()]);
        assert_eq!(disabled.compatibility, ExtensionCompatibility::Disabled);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
