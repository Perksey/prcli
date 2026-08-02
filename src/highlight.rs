//! Syntax highlighting of file contents via syntect, converted to ratatui
//! styles. Backgrounds are left unset so diff row tinting shows through.

use ratatui::style::{Color, Modifier, Style};
use syntect::easy::HighlightLines;
use syntect::highlighting::{FontStyle, Theme, ThemeSet};
use syntect::parsing::SyntaxSet;

/// Files larger than this are rendered unhighlighted to keep the UI snappy.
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

    /// Highlight a whole file. Returns one styled-span list per input line.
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
                match hl.highlight_line(&with_nl, &self.syntaxes) {
                    Ok(regions) => regions
                        .into_iter()
                        .map(|(style, text)| {
                            (convert(style), text.trim_end_matches('\n').to_string())
                        })
                        .filter(|(_, text)| !text.is_empty())
                        .collect(),
                    Err(_) => vec![(Style::default(), line.clone())],
                }
            })
            .collect()
    }
}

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
