use loomd_core::ThinkingLevel;
use loomd_pi_compat::{PiTheme, ThemeColor};
use ratatui::style::Color;

/// Complete Pi-compatible semantic terminal color palette for `loomd-tui`.
///
/// Defaults match Pi's official `dark.json` theme, and every token is overridable
/// from any Pi JSON theme (`~/.pi/agent/themes/*.json`, built-in `dark`/`light`, etc.).
#[derive(Debug, Clone)]
pub struct UiTheme {
    // Core UI
    pub accent: Color,
    pub border: Color,
    pub border_accent: Color,
    pub border_muted: Color,
    pub success: Color,
    pub error: Color,
    pub warning: Color,
    pub muted: Color,
    pub dim: Color,
    pub text: Color,
    pub thinking_text: Color,
    pub selected_bg: Color,

    // Message blocks
    pub user_message_bg: Color,
    pub user_message_text: Color,
    pub custom_message_bg: Color,
    pub custom_message_text: Color,
    pub custom_message_label: Color,

    // Tool cards
    pub tool_pending_bg: Color,
    pub tool_success_bg: Color,
    pub tool_error_bg: Color,
    pub tool_title: Color,
    pub tool_output: Color,
    pub tool_diff_added: Color,
    pub tool_diff_removed: Color,
    pub tool_diff_context: Color,

    // Markdown
    pub md_heading: Color,
    pub md_link: Color,
    pub md_link_url: Color,
    pub md_code: Color,
    pub md_code_block: Color,
    pub md_code_block_border: Color,
    pub md_quote: Color,
    pub md_quote_border: Color,
    pub md_hr: Color,
    pub md_list_bullet: Color,

    // Syntax highlighting (code blocks)
    pub syntax_comment: Color,
    pub syntax_keyword: Color,
    pub syntax_function: Color,
    pub syntax_variable: Color,
    pub syntax_string: Color,
    pub syntax_number: Color,
    pub syntax_type: Color,
    pub syntax_operator: Color,
    pub syntax_punctuation: Color,

    // Editor rule borders (thinking level + bash mode)
    pub thinking_off: Color,
    pub thinking_minimal: Color,
    pub thinking_low: Color,
    pub thinking_medium: Color,
    pub thinking_high: Color,
    pub thinking_xhigh: Color,
    pub thinking_max: Color,
    pub bash_mode: Color,
}

impl Default for UiTheme {
    fn default() -> Self {
        Self::dark()
    }
}

impl UiTheme {
    /// Pi's built-in `dark.json` palette (truecolor RGB equivalents of Pi's OKHSL tokens).
    #[must_use]
    pub fn dark() -> Self {
        let text = Color::Rgb(227, 228, 232);
        let muted = Color::Rgb(161, 165, 175);
        let dim = Color::Rgb(126, 130, 143);
        let violet = Color::Rgb(189, 137, 214);
        let blue = Color::Rgb(122, 162, 247);
        let green = Color::Rgb(125, 207, 152);
        let red = Color::Rgb(231, 122, 114);
        let yellow = Color::Rgb(224, 198, 108);
        let blue_bg = Color::Rgb(42, 48, 72);

        Self {
            accent: violet,
            border: Color::Rgb(115, 154, 240),
            border_accent: violet,
            border_muted: Color::Rgb(118, 122, 134),
            success: green,
            error: red,
            warning: yellow,
            muted,
            dim,
            text,
            thinking_text: Color::Rgb(154, 160, 174),
            selected_bg: blue_bg,

            user_message_bg: blue_bg,
            user_message_text: text,
            custom_message_bg: Color::Rgb(62, 45, 72),
            custom_message_text: muted,
            custom_message_label: violet,

            tool_pending_bg: Color::Rgb(46, 48, 56),
            tool_success_bg: Color::Rgb(33, 62, 51),
            tool_error_bg: Color::Rgb(70, 39, 36),
            tool_title: text,
            tool_output: muted,
            tool_diff_added: green,
            tool_diff_removed: red,
            tool_diff_context: muted,

            md_heading: yellow,
            md_link: blue,
            md_link_url: muted,
            md_code: violet,
            md_code_block: green,
            md_code_block_border: muted,
            md_quote: muted,
            md_quote_border: muted,
            md_hr: muted,
            md_list_bullet: violet,

            syntax_comment: muted,
            syntax_keyword: blue,
            syntax_function: yellow,
            syntax_variable: Color::Rgb(116, 186, 218),
            syntax_string: Color::Rgb(219, 179, 110),
            syntax_number: green,
            syntax_type: violet,
            syntax_operator: muted,
            syntax_punctuation: muted,

            thinking_off: Color::Rgb(108, 112, 124),
            thinking_minimal: Color::Rgb(106, 116, 140),
            thinking_low: Color::Rgb(104, 132, 186),
            thinking_medium: Color::Rgb(138, 122, 206),
            thinking_high: Color::Rgb(186, 114, 214),
            thinking_xhigh: Color::Rgb(220, 108, 152),
            thinking_max: Color::Rgb(240, 118, 92),
            bash_mode: Color::Rgb(114, 206, 152),
        }
    }

    /// Pi's built-in `light` palette.
    #[must_use]
    pub fn light() -> Self {
        let text = Color::Rgb(34, 37, 44);
        let muted = Color::Rgb(102, 108, 120);
        let dim = Color::Rgb(136, 142, 154);
        let violet = Color::Rgb(126, 62, 168);
        let blue = Color::Rgb(42, 92, 198);
        let green = Color::Rgb(32, 134, 78);
        let red = Color::Rgb(192, 54, 54);
        let yellow = Color::Rgb(166, 112, 18);
        let blue_bg = Color::Rgb(226, 232, 246);

        Self {
            accent: violet,
            border: blue,
            border_accent: violet,
            border_muted: Color::Rgb(176, 182, 194),
            success: green,
            error: red,
            warning: yellow,
            muted,
            dim,
            text,
            thinking_text: muted,
            selected_bg: blue_bg,

            user_message_bg: blue_bg,
            user_message_text: text,
            custom_message_bg: Color::Rgb(238, 228, 246),
            custom_message_text: muted,
            custom_message_label: violet,

            tool_pending_bg: Color::Rgb(236, 238, 242),
            tool_success_bg: Color::Rgb(224, 242, 232),
            tool_error_bg: Color::Rgb(248, 228, 228),
            tool_title: text,
            tool_output: muted,
            tool_diff_added: green,
            tool_diff_removed: red,
            tool_diff_context: muted,

            md_heading: yellow,
            md_link: blue,
            md_link_url: muted,
            md_code: violet,
            md_code_block: green,
            md_code_block_border: muted,
            md_quote: muted,
            md_quote_border: muted,
            md_hr: muted,
            md_list_bullet: violet,

            syntax_comment: muted,
            syntax_keyword: blue,
            syntax_function: yellow,
            syntax_variable: Color::Rgb(28, 116, 152),
            syntax_string: Color::Rgb(152, 102, 28),
            syntax_number: green,
            syntax_type: violet,
            syntax_operator: muted,
            syntax_punctuation: muted,

            thinking_off: dim,
            thinking_minimal: Color::Rgb(112, 122, 146),
            thinking_low: blue,
            thinking_medium: Color::Rgb(102, 82, 184),
            thinking_high: violet,
            thinking_xhigh: Color::Rgb(188, 56, 108),
            thinking_max: red,
            bash_mode: green,
        }
    }

    /// Convert any parsed Pi JSON theme (`themes/*.json`) into a full `UiTheme`.
    #[must_use]
    pub fn from_pi_theme(pi: &PiTheme) -> Self {
        let mut t = if pi.appearance.as_deref() == Some("light") {
            Self::light()
        } else {
            Self::dark()
        };
        let pick = |role: &str| pi.color(role).map(to_ratatui_color);

        if let Some(c) = pick("accent") {
            t.accent = c;
        }
        if let Some(c) = pick("border") {
            t.border = c;
        }
        if let Some(c) = pick("borderAccent") {
            t.border_accent = c;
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
            t.thinking_text = c;
        }
        if let Some(c) = pick("selectedBg") {
            t.selected_bg = c;
        }

        if let Some(c) = pick("userMessageBg") {
            t.user_message_bg = c;
        }
        if let Some(c) = pick("userMessageText") {
            t.user_message_text = c;
        }
        if let Some(c) = pick("customMessageBg") {
            t.custom_message_bg = c;
        }
        if let Some(c) = pick("customMessageText") {
            t.custom_message_text = c;
        }
        if let Some(c) = pick("customMessageLabel") {
            t.custom_message_label = c;
        }

        if let Some(c) = pick("toolPendingBg") {
            t.tool_pending_bg = c;
        }
        if let Some(c) = pick("toolSuccessBg") {
            t.tool_success_bg = c;
        }
        if let Some(c) = pick("toolErrorBg") {
            t.tool_error_bg = c;
        }
        if let Some(c) = pick("toolTitle") {
            t.tool_title = c;
        }
        if let Some(c) = pick("toolOutput") {
            t.tool_output = c;
        }
        if let Some(c) = pick("toolDiffAdded") {
            t.tool_diff_added = c;
        }
        if let Some(c) = pick("toolDiffRemoved") {
            t.tool_diff_removed = c;
        }
        if let Some(c) = pick("toolDiffContext") {
            t.tool_diff_context = c;
        }

        if let Some(c) = pick("mdHeading") {
            t.md_heading = c;
        }
        if let Some(c) = pick("mdLink") {
            t.md_link = c;
        }
        if let Some(c) = pick("mdLinkUrl") {
            t.md_link_url = c;
        }
        if let Some(c) = pick("mdCode") {
            t.md_code = c;
        }
        if let Some(c) = pick("mdCodeBlock") {
            t.md_code_block = c;
        }
        if let Some(c) = pick("mdCodeBlockBorder") {
            t.md_code_block_border = c;
        }
        if let Some(c) = pick("mdQuote") {
            t.md_quote = c;
        }
        if let Some(c) = pick("mdQuoteBorder") {
            t.md_quote_border = c;
        }
        if let Some(c) = pick("mdHr") {
            t.md_hr = c;
        }
        if let Some(c) = pick("mdListBullet") {
            t.md_list_bullet = c;
        }

        if let Some(c) = pick("syntaxComment") {
            t.syntax_comment = c;
        }
        if let Some(c) = pick("syntaxKeyword") {
            t.syntax_keyword = c;
        }
        if let Some(c) = pick("syntaxFunction") {
            t.syntax_function = c;
        }
        if let Some(c) = pick("syntaxVariable") {
            t.syntax_variable = c;
        }
        if let Some(c) = pick("syntaxString") {
            t.syntax_string = c;
        }
        if let Some(c) = pick("syntaxNumber") {
            t.syntax_number = c;
        }
        if let Some(c) = pick("syntaxType") {
            t.syntax_type = c;
        }
        if let Some(c) = pick("syntaxOperator") {
            t.syntax_operator = c;
        }
        if let Some(c) = pick("syntaxPunctuation") {
            t.syntax_punctuation = c;
        }

        if let Some(c) = pick("thinkingOff") {
            t.thinking_off = c;
        }
        if let Some(c) = pick("thinkingMinimal") {
            t.thinking_minimal = c;
        }
        if let Some(c) = pick("thinkingLow") {
            t.thinking_low = c;
        }
        if let Some(c) = pick("thinkingMedium") {
            t.thinking_medium = c;
        }
        if let Some(c) = pick("thinkingHigh") {
            t.thinking_high = c;
        }
        if let Some(c) = pick("thinkingXhigh") {
            t.thinking_xhigh = c;
        }
        if let Some(c) = pick("thinkingMax") {
            t.thinking_max = c;
        } else if let Some(c) = pick("thinkingXhigh") {
            t.thinking_max = c;
        }
        if let Some(c) = pick("bashMode") {
            t.bash_mode = c;
        }

        t
    }

    /// Return the horizontal-rule editor border color corresponding to a Pi thinking level.
    #[must_use]
    pub fn thinking_border_color(&self, level: ThinkingLevel) -> Color {
        match level {
            ThinkingLevel::Off => self.thinking_off,
            ThinkingLevel::Minimal => self.thinking_minimal,
            ThinkingLevel::Low => self.thinking_low,
            ThinkingLevel::Medium => self.thinking_medium,
            ThinkingLevel::High => self.thinking_high,
            ThinkingLevel::Xhigh => self.thinking_xhigh,
            ThinkingLevel::Max => self.thinking_max,
        }
    }
}

fn to_ratatui_color(c: ThemeColor) -> Color {
    match c {
        ThemeColor::Reset => Color::Reset,
        ThemeColor::Indexed { index } => Color::Indexed(index),
        ThemeColor::Rgb { r, g, b } => Color::Rgb(r, g, b),
    }
}
