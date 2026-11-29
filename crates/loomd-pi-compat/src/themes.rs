use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Terminal color value independent of Ratatui so `loomd-pi-compat` stays UI-crate-agnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ThemeColor {
    Reset,
    Indexed { index: u8 },
    Rgb { r: u8, g: u8, b: u8 },
}

/// Parsed Pi JSON theme (`themes/*.json`) mapped onto semantic terminal UI roles.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PiTheme {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub appearance: Option<String>,
    pub path: PathBuf,
    pub source: String,
    pub colors: BTreeMap<String, ThemeColor>,
}

impl PiTheme {
    /// Load and resolve a Pi JSON theme file (resolving `vars` chains, hex, ANSI 256, OKLCH, and OKHSL).
    #[must_use]
    pub fn from_file(path: &Path, source: &str) -> Option<Self> {
        let raw = std::fs::read_to_string(path).ok()?;
        let doc: Value = serde_json::from_str(&raw).ok()?;
        let name = doc
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.contains('/') && *s != "system")?
            .to_owned();

        let appearance = doc
            .get("appearance")
            .and_then(Value::as_str)
            .map(str::to_owned);

        let vars = doc
            .get("vars")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();

        let colors_obj = doc.get("colors").and_then(Value::as_object)?;
        let mut resolved = BTreeMap::new();
        for (role, val) in colors_obj {
            let mut visited = HashSet::new();
            if let Some(color) = resolve_color_value(val, &vars, &mut visited) {
                resolved.insert(role.clone(), color);
            }
        }

        Some(Self {
            name,
            appearance,
            path: path.to_path_buf(),
            source: source.to_owned(),
            colors: resolved,
        })
    }

    #[must_use]
    pub fn color(&self, role: &str) -> Option<ThemeColor> {
        self.colors.get(role).copied()
    }
}

fn resolve_color_value(
    val: &Value,
    vars: &serde_json::Map<String, Value>,
    visited: &mut HashSet<String>,
) -> Option<ThemeColor> {
    if let Some(n) = val.as_u64() {
        return u8::try_from(n).ok().map(|index| ThemeColor::Indexed { index });
    }
    let s = val.as_str()?.trim();
    if s.is_empty() {
        return Some(ThemeColor::Reset);
    }
    if let Some(hex) = parse_hex_color(s) {
        return Some(hex);
    }
    if let Some(rgb) = parse_oklch_color(s) {
        return Some(rgb);
    }
    if let Some(rgb) = parse_okhsl_color(s) {
        return Some(rgb);
    }
    if let Some(var_val) = vars.get(s) {
        if !visited.insert(s.to_owned()) {
            return None; // cycle guard
        }
        return resolve_color_value(var_val, vars, visited);
    }
    None
}

fn parse_hex_color(s: &str) -> Option<ThemeColor> {
    let hex = s.strip_prefix('#')?;
    match hex.len() {
        3 => {
            let r = u8::from_str_radix(&hex[0..1], 16).ok()? * 17;
            let g = u8::from_str_radix(&hex[1..2], 16).ok()? * 17;
            let b = u8::from_str_radix(&hex[2..3], 16).ok()? * 17;
            Some(ThemeColor::Rgb { r, g, b })
        }
        6 => {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            Some(ThemeColor::Rgb { r, g, b })
        }
        _ => None,
    }
}

/// Parse `oklch(L C H)` where L may be `0..1` or `0%..100%`, C is chroma, H is degrees.
fn parse_oklch_color(s: &str) -> Option<ThemeColor> {
    let inner = s
        .strip_prefix("oklch(")
        .and_then(|r| r.strip_suffix(')'))?
        .trim();
    let parts: Vec<&str> = inner.split_whitespace().collect();
    if parts.len() < 3 {
        return None;
    }
    let light = parse_percent_or_unit(parts[0])?;
    let chroma: f64 = parts[1].parse().ok()?;
    let h_deg: f64 = parts[2].trim_end_matches("deg").parse().ok()?;
    let h_rad = h_deg.to_radians();
    let lab_a = chroma * h_rad.cos();
    let lab_b = chroma * h_rad.sin();
    Some(oklab_to_srgb(light, lab_a, lab_b))
}

/// Parse `okhsl(H S L)` where H is degrees `0..360`, S and L are `0%..100%` or `0..1`.
fn parse_okhsl_color(s: &str) -> Option<ThemeColor> {
    let inner = s
        .strip_prefix("okhsl(")
        .and_then(|r| r.strip_suffix(')'))?
        .trim();
    let parts: Vec<&str> = inner.split_whitespace().collect();
    if parts.len() < 3 {
        return None;
    }
    let h_deg: f64 = parts[0].trim_end_matches("deg").parse().ok()?;
    let sat = parse_percent_or_unit(parts[1])?.clamp(0.0, 1.0);
    let light = parse_percent_or_unit(parts[2])?.clamp(0.0, 1.0);

    // Approximate OKHSL -> OKLab via gamut-bounded chroma at (light, hue).
    if light <= 0.0 {
        return Some(ThemeColor::Rgb { r: 0, g: 0, b: 0 });
    }
    if light >= 1.0 {
        return Some(ThemeColor::Rgb {
            r: 255,
            g: 255,
            b: 255,
        });
    }
    let h_rad = h_deg.to_radians();
    let cos_h = h_rad.cos();
    let sin_h = h_rad.sin();

    // Binary search max in-gamut chroma in OKLab at (light, hue).
    let mut lo = 0.0_f64;
    let mut hi = 0.4_f64;
    for _ in 0..18 {
        let mid = f64::midpoint(lo, hi);
        let (red, green, blue) = oklab_to_linear_srgb(light, mid * cos_h, mid * sin_h);
        if (0.0..=1.0).contains(&red)
            && (0.0..=1.0).contains(&green)
            && (0.0..=1.0).contains(&blue)
        {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    let chroma = lo * sat;
    Some(oklab_to_srgb(light, chroma * cos_h, chroma * sin_h))
}

fn parse_percent_or_unit(s: &str) -> Option<f64> {
    if let Some(pct) = s.strip_suffix('%') {
        pct.parse::<f64>().ok().map(|v| v / 100.0)
    } else {
        s.parse::<f64>().ok()
    }
}

fn oklab_to_linear_srgb(light: f64, lab_a: f64, lab_b: f64) -> (f64, f64, f64) {
    let l_ = light + 0.396_337_777_4 * lab_a + 0.215_803_757_3 * lab_b;
    let m_ = light - 0.105_561_345_8 * lab_a - 0.063_854_172_8 * lab_b;
    let s_ = light - 0.089_484_177_5 * lab_a - 1.291_485_548_0 * lab_b;

    let l3 = l_ * l_ * l_;
    let m3 = m_ * m_ * m_;
    let s3 = s_ * s_ * s_;

    let red = 4.076_741_662_1 * l3 - 3.307_711_591_3 * m3 + 0.230_969_929_2 * s3;
    let green = -1.268_438_004_6 * l3 + 2.609_757_401_1 * m3 - 0.341_319_396_5 * s3;
    let blue = -0.004_196_086_3 * l3 - 0.703_418_614_7 * m3 + 1.707_614_701_0 * s3;
    (red, green, blue)
}

fn linear_to_srgb_byte(x: f64) -> u8 {
    let clamped = x.clamp(0.0, 1.0);
    let encoded = if clamped <= 0.003_130_8 {
        12.92 * clamped
    } else {
        1.055 * clamped.powf(1.0 / 2.4) - 0.055
    };
    (encoded * 255.0).round().clamp(0.0, 255.0) as u8
}

fn oklab_to_srgb(light: f64, lab_a: f64, lab_b: f64) -> ThemeColor {
    let (red, green, blue) = oklab_to_linear_srgb(light, lab_a, lab_b);
    ThemeColor::Rgb {
        r: linear_to_srgb_byte(red),
        g: linear_to_srgb_byte(green),
        b: linear_to_srgb_byte(blue),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pi_theme_vars_hex_ansi_oklch_okhsl() {
        let dir = std::env::temp_dir().join(format!("loomd-theme-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("custom.json");
        std::fs::write(
            &file,
            r##"{
              "name": "custom",
              "vars": {
                "primary": "#fab283",
                "alias": "primary"
              },
              "colors": {
                "accent": "alias",
                "dim": "#555",
                "muted": 244,
                "text": "",
                "oklchRole": "oklch(62% 0.1 200)",
                "okhslRole": "okhsl(250 60% 55%)"
              }
            }"##,
        )
        .unwrap();

        let theme = PiTheme::from_file(&file, "test").expect("theme should parse");
        assert_eq!(theme.name, "custom");
        assert_eq!(
            theme.color("accent"),
            Some(ThemeColor::Rgb {
                r: 0xfa,
                g: 0xb2,
                b: 0x83
            })
        );
        assert_eq!(
            theme.color("dim"),
            Some(ThemeColor::Rgb {
                r: 0x55,
                g: 0x55,
                b: 0x55
            })
        );
        assert_eq!(
            theme.color("muted"),
            Some(ThemeColor::Indexed { index: 244 })
        );
        assert_eq!(theme.color("text"), Some(ThemeColor::Reset));
        assert!(matches!(theme.color("oklchRole"), Some(ThemeColor::Rgb { .. })));
        assert!(matches!(theme.color("okhslRole"), Some(ThemeColor::Rgb { .. })));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
