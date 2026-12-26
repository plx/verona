//! Replaceable semantic colors and cell-safe typography for the Inspector (#144).

use serde::{Deserialize, Deserializer, de::Error as _};
use tui_lipan::prelude::*;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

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

fn rgb<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Color, D::Error> {
    let s = String::deserialize(d)?;
    if !s.starts_with('#') || s.len() != 7 || !s.as_bytes()[1..].iter().all(u8::is_ascii_hexdigit) {
        return Err(D::Error::custom("expected #RRGGBB"));
    }
    let [_, r, g, b] = u32::from_str_radix(&s[1..], 16)
        .map_err(D::Error::custom)?
        .to_be_bytes();
    Ok(Color::Rgb(r, g, b))
}

impl Palette {
    pub fn base(self) -> Style {
        Style::new().fg(self.text).bg(self.background)
    }
    pub fn bar(self) -> Style {
        self.base().bg(self.surface)
    }
    pub fn accent(self) -> Style {
        Style::new().fg(self.accent).bold()
    }
    pub fn dim(self) -> Style {
        Style::new().fg(self.muted)
    }
    pub fn warn(self) -> Style {
        Style::new().fg(self.warning).bold()
    }
    pub fn selected(self) -> Style {
        Style::new().bg(self.selection).bold()
    }
}

pub fn run(s: impl ToString, style: Style) -> Span {
    Span::new(s.to_string()).style(style)
}

pub fn line(parts: impl IntoIterator<Item = Span>, base: Style) -> Text {
    Text::from_spans(parts)
        .style(base)
        .width(Length::Flex(1))
        .height(Length::Px(1))
        .overflow(Overflow::Ellipsis)
}

/// Clip a preview at a grapheme boundary. The detail keeps the whole value.
pub fn clip(text: &str, width: usize) -> String {
    let text = text.replace('\n', " ");
    if width == 0 {
        return String::new();
    }
    if text.width() <= width {
        return text;
    }
    let mut used = 1;
    let mut out = String::new();
    for g in text.graphemes(true) {
        used += g.width();
        if used > width {
            break;
        }
        out.push_str(g);
    }
    out.push('…');
    out
}
