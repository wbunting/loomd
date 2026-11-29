use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::frontmatter::parse_markdown_frontmatter;

/// A discovered Agent Skill (`SKILL.md`) compatible with Pi and agentskills.io.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PiSkill {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    pub base_dir: PathBuf,
    pub source: String,
    pub disable_model_invocation: bool,
    #[serde(skip)]
    pub body: String,
}

impl PiSkill {
    /// Load and validate a `SKILL.md` file (or standalone `.md` skill).
    #[must_use]
    pub fn from_file(path: &Path, source: &str) -> Option<Self> {
        let raw = std::fs::read_to_string(path).ok()?;
        let parsed = parse_markdown_frontmatter(&raw);

        let description = parsed
            .frontmatter
            .get("description")
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())?;

        let base_dir = path
            .parent()
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf);

        let fallback_name = if path.file_name().and_then(|n| n.to_str()) == Some("SKILL.md") {
            base_dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("skill")
        } else {
            path.file_stem()
                .and_then(|n| n.to_str())
                .unwrap_or("skill")
        };

        let name = parsed
            .frontmatter
            .get("name")
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| fallback_name.to_owned());

        let disable_model_invocation = parsed
            .frontmatter
            .get("disable-model-invocation")
            .is_some_and(|v| v.eq_ignore_ascii_case("true"));

        Some(Self {
            name,
            description,
            path: path.to_path_buf(),
            base_dir,
            source: source.to_owned(),
            disable_model_invocation,
            body: parsed.body,
        })
    }

    /// Expand an explicit `/skill:<name> [args]` invocation into a prompt block for any harness.
    #[must_use]
    pub fn render_invocation(&self, args: &str) -> String {
        let trimmed_args = args.trim();
        let mut out = format!(
            "<skill name=\"{}\" location=\"{}\" base_dir=\"{}\">\nReferences are relative to {}.\n\n{}\n</skill>",
            escape_xml(&self.name),
            escape_xml(&self.path.display().to_string()),
            escape_xml(&self.base_dir.display().to_string()),
            self.base_dir.display(),
            self.body.trim(),
        );
        if !trimmed_args.is_empty() {
            out.push_str("\n\n");
            out.push_str(trimmed_args);
        }
        out
    }
}

/// Build the compact `<available_skills>` system context catalog injected into non-Pi harnesses.
///
/// Mirrors the Agent Skills / Pi startup catalog: advertises each skill's name, description,
/// and exact `SKILL.md` path so the model loads full instructions on demand without bloating context.
#[must_use]
pub fn render_skills_catalog(skills: &[PiSkill]) -> Option<String> {
    let visible: Vec<&PiSkill> = skills
        .iter()
        .filter(|s| !s.disable_model_invocation)
        .collect();
    if visible.is_empty() {
        return None;
    }

    let mut out = String::from(
        "The following skills provide specialized instructions for specific tasks.\n\
         When a task matches a skill's description, read its SKILL.md file at the listed location \
         and follow its instructions. Resolve relative paths inside a skill against its parent directory.\n\n\
         <available_skills>\n",
    );
    for skill in visible {
        out.push_str("  <skill>\n");
        let _ = writeln!(out, "    <name>{}</name>", escape_xml(&skill.name));
        let _ = writeln!(
            out,
            "    <description>{}</description>",
            escape_xml(&skill.description)
        );
        let _ = writeln!(
            out,
            "    <location>{}</location>",
            escape_xml(&skill.path.display().to_string())
        );
        out.push_str("  </skill>\n");
    }
    out.push_str("</available_skills>");
    Some(out)
}

fn escape_xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_skill_and_renders_catalog_and_invocation() {
        let dir = std::env::temp_dir().join(format!("loomd-skill-test-{}", uuid::Uuid::new_v4()));
        let skill_dir = dir.join("pdf-tools");
        std::fs::create_dir_all(&skill_dir).unwrap();
        let file = skill_dir.join("SKILL.md");
        std::fs::write(
            &file,
            "---\nname: pdf-tools\ndescription: Extract text from PDFs\n---\n\nRun scripts/extract.sh",
        )
        .unwrap();

        let skill = PiSkill::from_file(&file, "test").expect("skill should parse");
        assert_eq!(skill.name, "pdf-tools");
        assert!(!skill.disable_model_invocation);

        let catalog = render_skills_catalog(std::slice::from_ref(&skill)).expect("catalog");
        assert!(catalog.contains("<available_skills>"));
        assert!(catalog.contains("<name>pdf-tools</name>"));
        assert!(catalog.contains("SKILL.md"));

        let expanded = skill.render_invocation("report.pdf");
        assert!(expanded.contains("Run scripts/extract.sh"));
        assert!(expanded.contains("report.pdf"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
