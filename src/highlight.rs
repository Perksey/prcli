// Copyright (c) [2026] Dylan Perks
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0. If a copy of the MPL was not
// distributed with this file, You can obtain one at http://mozilla.org/MPL/2.0/.

//! Syntax highlighting with syntect.
//!
//! This module changes the syntect styles into ratatui styles. It does not
//! set a background color. Thus the diff tint stays visible.

use ratatui::style::{Color, Modifier, Style};
use syntect::easy::HighlightLines;
use syntect::highlighting::{FontStyle, Theme, ThemeSet};
use syntect::parsing::SyntaxSet;

/// The maximum number of lines that get highlights. The application shows a
/// larger file as plain text. This keeps the interface fast.
const MAX_HIGHLIGHT_LINES: usize = 20_000;

pub struct Highlighter {
    syntaxes: SyntaxSet,
    theme: Theme,
}

pub type StyledLine = Vec<(Style, String)>;

impl Highlighter {
    pub fn new() -> Self {
        Self {
            syntaxes: SyntaxSet::load_defaults_newlines(),
            theme: ThemeSet::load_defaults().themes["base16-ocean.dark"].clone(),
        }
    }

    /// Highlight a full file. The result has one styled-span list for each
    /// input line.
    pub fn highlight_file(&self, path: &str, lines: &[String]) -> Vec<StyledLine> {
        let syntax = path
            .rsplit('/')
            .next()
            .and_then(|name| {
                self.syntaxes.find_syntax_by_extension(
                    name.rsplit('.').next().filter(|e| *e != name).unwrap_or(""),
                )
            })
            .filter(|_| lines.len() <= MAX_HIGHLIGHT_LINES);
        let Some(syntax) = syntax else {
            return lines
                .iter()
                .map(|l| vec![(Style::default(), l.clone())])
                .collect();
        };
        let mut hl = HighlightLines::new(syntax, &self.theme);
        lines
            .iter()
            .map(|line| {
                let with_nl = format!("{line}\n");
                hl.highlight_line(&with_nl, &self.syntaxes).map_or_else(
                    |_| vec![(Style::default(), line.clone())],
                    |regions| {
                        regions
                            .into_iter()
                            .map(|(style, text)| {
                                (convert(style), text.trim_end_matches('\n').to_owned())
                            })
                            .filter(|(_, text)| !text.is_empty())
                            .collect()
                    },
                )
            })
            .collect()
    }
}

/// Change a syntect style into a ratatui style.
fn convert(s: syntect::highlighting::Style) -> Style {
    let mut style = Style::default().fg(Color::Rgb(s.foreground.r, s.foreground.g, s.foreground.b));
    if s.font_style.contains(FontStyle::BOLD) {
        style = style.add_modifier(Modifier::BOLD);
    }
    if s.font_style.contains(FontStyle::ITALIC) {
        style = style.add_modifier(Modifier::ITALIC);
    }
    if s.font_style.contains(FontStyle::UNDERLINE) {
        style = style.add_modifier(Modifier::UNDERLINED);
    }
    style
}
