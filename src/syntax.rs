pub(crate) mod edit;
pub(crate) mod themes;
mod worker;

use ratatui::style::{Color, Modifier, Style};
use std::{
    ops::Range,
    path::Path,
    sync::{Arc, OnceLock},
};
use syntect::highlighting::{FontStyle, Theme};
use syntect::parsing::SyntaxSet;

pub(crate) use worker::Client;

const LINE_LIMIT: usize = 64 * 1024;
const CONTEXT_LIMIT: usize = 8 * 1024 * 1024;
const RANGE_LIMIT: usize = 8 * 1024 * 1024 / std::mem::size_of::<StyledRange>();
const CHECKPOINT_LIMIT: usize = 127;

fn syntaxes() -> &'static SyntaxSet {
    static SYNTAXES: OnceLock<SyntaxSet> = OnceLock::new();
    SYNTAXES.get_or_init(two_face::syntax::extra_newlines)
}

fn syntax_index(path: &Path, first_line: &str) -> Option<usize> {
    let set = syntaxes();
    set.find_syntax_by_extension(
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(""),
    )
    .or_else(|| {
        set.find_syntax_by_extension(
            path.extension()
                .and_then(|extension| extension.to_str())
                .unwrap_or(""),
        )
    })
    .or_else(|| set.find_syntax_by_first_line(first_line))
    .and_then(|syntax| {
        set.syntaxes()
            .iter()
            .position(|entry| std::ptr::eq(entry, syntax))
    })
}

pub(crate) fn base_style(theme: Option<&Theme>) -> Style {
    theme.map_or(Style::default(), |theme| {
        let bg = background(theme);
        let mut style = Style::default().bg(rgb(bg, bg));
        if let Some(fg) = theme.settings.foreground {
            style = style.fg(rgb(fg, bg));
        }
        style
    })
}

#[derive(Debug, Clone)]
pub(crate) struct StyledRange {
    pub bytes: Range<usize>,
    pub style: Style,
}

#[derive(Debug)]
pub(crate) struct HighlightedPage {
    pub page: Arc<crate::viewer::Page>,
    pub rows: Vec<Vec<StyledRange>>,
    pub notice: Option<String>,
}

pub(crate) fn rgb(
    color: syntect::highlighting::Color,
    background: syntect::highlighting::Color,
) -> Color {
    let blend = |value: u8, base: u8| {
        ((u32::from(value) * u32::from(color.a) + u32::from(base) * (255 - u32::from(color.a)))
            / 255) as u8
    };
    Color::Rgb(
        blend(color.r, background.r),
        blend(color.g, background.g),
        blend(color.b, background.b),
    )
}

pub(crate) fn background(theme: &Theme) -> syntect::highlighting::Color {
    let base = syntect::highlighting::Color {
        r: 30,
        g: 30,
        b: 30,
        a: 255,
    };
    let color = theme.settings.background.unwrap_or(base);
    let Color::Rgb(r, g, b) = rgb(color, base) else {
        return base;
    };
    syntect::highlighting::Color { r, g, b, a: 255 }
}

pub(crate) fn style(style: syntect::highlighting::Style, theme: &Theme) -> Style {
    let bg = background(theme);
    let mut modifiers = Modifier::empty();
    if style.font_style.contains(FontStyle::BOLD) {
        modifiers |= Modifier::BOLD;
    }
    if style.font_style.contains(FontStyle::ITALIC) {
        modifiers |= Modifier::ITALIC;
    }
    if style.font_style.contains(FontStyle::UNDERLINE) {
        modifiers |= Modifier::UNDERLINED;
    }
    Style::default()
        .fg(rgb(style.foreground, bg))
        .bg(rgb(style.background, bg))
        .add_modifier(modifiers)
}
