//! Semantic colors supplied at launch (#144).

use ratatui::style::{Color, Modifier, Style};
use serde::{Deserialize, Deserializer};

#[derive(Deserialize)]
pub struct Themes {
    pub dark: Palette,
    pub light: Palette,
}

#[derive(Clone, Copy, Deserialize)]
pub struct Palette {
    #[serde(deserialize_with = "rgb")]
    pub background: Color,
    #[serde(deserialize_with = "rgb")]
    pub surface: Color,
    #[serde(deserialize_with = "rgb")]
    pub text: Color,
    #[serde(deserialize_with = "rgb")]
    pub muted: Color,
    #[serde(deserialize_with = "rgb")]
    pub accent: Color,
    #[serde(deserialize_with = "rgb")]
    pub selection: Color,
    #[serde(deserialize_with = "rgb")]
    pub warning: Color,
    #[serde(deserialize_with = "rgb")]
    pub error: Color,
}

fn rgb<'de, D: Deserializer<'de>>(d: D) -> Result<Color, D::Error> {
    let raw = String::deserialize(d)?;
    if raw.len() != 7 || !raw.starts_with('#') || !raw[1..].bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(serde::de::Error::custom("expected #RRGGBB"));
    }
    raw.parse().map_err(serde::de::Error::custom)
}

impl Palette {
    pub fn base(self) -> Style {
        Style::new().bg(self.background).fg(self.text)
    }
    pub fn bar(self) -> Style {
        self.base().bg(self.surface)
    }
    pub fn strong(self) -> Style {
        Style::new().add_modifier(Modifier::BOLD)
    }
    pub fn accent(self) -> Style {
        self.strong().fg(self.accent)
    }
    pub fn muted(self) -> Style {
        Style::new().fg(self.muted)
    }
    pub fn warning(self) -> Style {
        self.strong().fg(self.warning)
    }
    pub fn inverse(self) -> Style {
        self.strong().fg(self.background).bg(self.accent)
    }
}
