use loomd_pi_compat::{PiTheme, ThemeColor};
use ratatui::style::Color;

/// Resolved terminal color palette for `loomd-tui`, defaulting to loomd's built-in colors
/// and overridable from any Pi JSON theme (`themes/*.json`).
#[derive(Debug, Clone)]
pub struct UiTheme {
    pub accent: Color,
    pub border: Color,
    pub border_muted: Color,
    pub success: Color,
    pub error: Color,
    pub warning: Color,
    pub muted: Color,
    pub dim: Color,
    pub text: Color,
    pub thinking: Color,
    pub selected_bg: Color,
    pub tool_title: Color,
    pub md_heading_1: Color,
    pub md_heading_2: Color,
    pub md_heading_3: Color,
    pub md_code_fg: Color,
    pub md_code_bg: Color,
    pub md_code_block: Color,
    pub md_code_fence: Color,
    pub md_list_bullet: Color,
    pub badge_fg: Color,
    pub badge_bg: Color,
}

impl Default for UiTheme {
    fn default() -> Self {
        Self {
            accent: Color::Cyan,
            border: Color::Cyan,
            border_muted: Color::DarkGray,
            success: Color::Green,
            error: Color::Red,
            warning: Color::Yellow,
            muted: Color::Gray,
            dim: Color::DarkGray,
            text: Color::Reset,
            thinking: Color::DarkGray,
            selected_bg: Color::Yellow,
            tool_title: Color::White,
            md_heading_1: Color::Cyan,
            md_heading_2: Color::Green,
            md_heading_3: Color::Yellow,
            md_code_fg: Color::Yellow,
            md_code_bg: Color::Rgb(35, 38, 46),
            md_code_block: Color::Cyan,
            md_code_fence: Color::DarkGray,
            md_list_bullet: Color::Cyan,
            badge_fg: Color::Black,
            badge_bg: Color::Cyan,
        }
    }
}

impl UiTheme {
    /// Convert a parsed Pi JSON theme into a Ratatui `UiTheme`.
    #[must_use]
    pub fn from_pi_theme(pi: &PiTheme) -> Self {
        let mut t = Self::default();
        let pick = |role: &str| pi.color(role).map(to_ratatui_color);

        if let Some(c) = pick("accent") {
            t.accent = c;
            t.badge_bg = c;
        }
        if let Some(c) = pick("border") {
            t.border = c;
        }
        if let Some(c) = pick("borderMuted") {
            t.border_muted = c;
        }
        if let Some(c) = pick("success") {
            t.success = c;
        }
        if let Some(c) = pick("error") {
            t.error = c;
        }
        if let Some(c) = pick("warning") {
            t.warning = c;
        }
        if let Some(c) = pick("muted") {
            t.muted = c;
        }
        if let Some(c) = pick("dim") {
            t.dim = c;
        }
        if let Some(c) = pick("text") {
            t.text = c;
        }
        if let Some(c) = pick("thinkingText") {
            t.thinking = c;
        }
        if let Some(c) = pick("selectedBg") {
            t.selected_bg = c;
        }
        if let Some(c) = pick("toolTitle") {
            t.tool_title = c;
        }
        if let Some(c) = pick("mdHeading") {
            t.md_heading_1 = c;
            t.md_heading_2 = c;
        }
        if let Some(c) = pick("mdLink") {
            t.md_heading_3 = c;
        }
        if let Some(c) = pick("mdCode") {
            t.md_code_fg = c;
        }
        if let Some(c) = pick("mdCodeBlock") {
            t.md_code_block = c;
        }
        if let Some(c) = pick("mdCodeBlockBorder") {
            t.md_code_fence = c;
        }
        if let Some(c) = pick("mdListBullet") {
            t.md_list_bullet = c;
        }
        if let Some(c) = pick("userMessageBg") {
            t.md_code_bg = c;
        }
        t
    }
}

fn to_ratatui_color(c: ThemeColor) -> Color {
    match c {
        ThemeColor::Reset => Color::Reset,
        ThemeColor::Indexed { index } => Color::Indexed(index),
        ThemeColor::Rgb { r, g, b } => Color::Rgb(r, g, b),
    }
}
