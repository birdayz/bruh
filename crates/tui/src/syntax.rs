//! Colour schemes for highlighted code, in Neovim's terms.
//!
//! A scheme is a set of highlight groups. Code groups are tree-sitter captures
//! with Neovim's `@` names — `@keyword`, `@function.method` — and fall back
//! segment by segment, so a scheme that only defines `@function` colours
//! `@function.method.call` too. Diff rows use Neovim's UI groups: `DiffAdd` and
//! `DiffDelete` for the row, `Added` and `Removed` for the sign, `LineNr` for
//! the gutter. Configuration picks a scheme and then replaces single groups,
//! as `:colorscheme` followed by `nvim_set_hl` would.

use std::collections::BTreeMap;

use ratatui::style::{Color, Modifier, Style};

/// Built-in schemes, by the name `palette.syntax.colorscheme` takes.
pub const COLORSCHEMES: &[&str] = &[
    "tokyonight",
    "catppuccin",
    "dracula",
    "gruvbox",
    "monokai",
    "onedark",
    "ansi",
];

pub const DEFAULT_COLORSCHEME: &str = "tokyonight";

/// Highlight groups by name. Absent groups are unstyled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxPalette {
    groups: BTreeMap<String, Style>,
    ansi: bool,
}

impl Default for SyntaxPalette {
    fn default() -> Self {
        Self::colorscheme(DEFAULT_COLORSCHEME).expect("the default scheme is built in")
    }
}

impl SyntaxPalette {
    /// A built-in scheme, or `None` for a name not in [`COLORSCHEMES`].
    pub fn colorscheme(name: &str) -> Option<Self> {
        let scheme = match name {
            "tokyonight" => Scheme {
                bg: [26, 27, 38],
                keyword: [187, 154, 247],
                function: [122, 162, 247],
                typ: [42, 195, 222],
                string: [158, 206, 106],
                comment: [86, 95, 137],
                number: [255, 158, 100],
                property: [115, 218, 202],
                parameter: [224, 175, 104],
                builtin: [247, 118, 142],
                operator: [137, 221, 255],
                escape: [187, 154, 247],
                heading: [122, 162, 247],
                added: [158, 206, 106],
                removed: [247, 118, 142],
                line_nr: [59, 66, 97],
            },
            "catppuccin" => Scheme {
                bg: [30, 30, 46],
                keyword: [203, 166, 247],
                function: [137, 180, 250],
                typ: [249, 226, 175],
                string: [166, 227, 161],
                comment: [108, 112, 134],
                number: [250, 179, 135],
                property: [180, 190, 254],
                parameter: [235, 160, 172],
                builtin: [243, 139, 168],
                operator: [137, 220, 235],
                escape: [245, 194, 231],
                heading: [243, 139, 168],
                added: [166, 227, 161],
                removed: [243, 139, 168],
                line_nr: [69, 71, 90],
            },
            "dracula" => Scheme {
                bg: [40, 42, 54],
                keyword: [255, 121, 198],
                function: [80, 250, 123],
                typ: [139, 233, 253],
                string: [241, 250, 140],
                comment: [98, 114, 164],
                number: [189, 147, 249],
                property: [139, 233, 253],
                parameter: [255, 184, 108],
                builtin: [189, 147, 249],
                operator: [255, 121, 198],
                escape: [255, 121, 198],
                heading: [189, 147, 249],
                added: [80, 250, 123],
                removed: [255, 85, 85],
                line_nr: [68, 71, 90],
            },
            "gruvbox" => Scheme {
                bg: [40, 40, 40],
                keyword: [251, 73, 52],
                function: [184, 187, 38],
                typ: [250, 189, 47],
                string: [184, 187, 38],
                comment: [146, 131, 116],
                number: [211, 134, 155],
                property: [131, 165, 152],
                parameter: [131, 165, 152],
                builtin: [254, 128, 25],
                operator: [254, 128, 25],
                escape: [254, 128, 25],
                heading: [184, 187, 38],
                added: [184, 187, 38],
                removed: [251, 73, 52],
                line_nr: [80, 73, 69],
            },
            "monokai" => Scheme {
                bg: [39, 40, 34],
                keyword: [249, 38, 114],
                function: [166, 226, 46],
                typ: [102, 217, 239],
                string: [230, 219, 116],
                comment: [117, 113, 94],
                number: [174, 129, 255],
                property: [248, 248, 242],
                parameter: [253, 151, 31],
                builtin: [102, 217, 239],
                operator: [249, 38, 114],
                escape: [174, 129, 255],
                heading: [166, 226, 46],
                added: [166, 226, 46],
                removed: [249, 38, 114],
                line_nr: [90, 90, 80],
            },
            "onedark" => Scheme {
                bg: [40, 44, 52],
                keyword: [198, 120, 221],
                function: [97, 175, 239],
                typ: [229, 192, 123],
                string: [152, 195, 121],
                comment: [127, 132, 142],
                number: [209, 154, 102],
                property: [224, 108, 117],
                parameter: [224, 108, 117],
                builtin: [229, 192, 123],
                operator: [86, 182, 194],
                escape: [86, 182, 194],
                heading: [224, 108, 117],
                added: [152, 195, 121],
                removed: [224, 108, 117],
                line_nr: [76, 82, 99],
            },
            "ansi" => return Some(Self::ansi()),
            _ => return None,
        };
        Some(scheme.groups())
    }

    /// Replace one group, as `nvim_set_hl` does: the new style is the whole
    /// definition, not a patch over the scheme's.
    pub fn set(&mut self, group: impl Into<String>, highlight: Highlight) {
        let rgb = |[r, g, b]: [u8; 3]| Color::Rgb(r, g, b);
        let mut style = Style::new();
        if let Some(fg) = highlight.fg {
            style = style.fg(rgb(fg));
        }
        if let Some(bg) = highlight.bg {
            style = style.bg(rgb(bg));
        }
        for (on, modifier) in [
            (highlight.bold, Modifier::BOLD),
            (highlight.italic, Modifier::ITALIC),
            (highlight.underline, Modifier::UNDERLINED),
        ] {
            if on {
                style = style.add_modifier(modifier);
            }
        }
        self.groups.insert(group.into(), style);
    }

    /// Whether this palette uses the terminal’s own named colours.
    pub fn uses_ansi(&self) -> bool {
        self.ansi
    }

    /// Every 24-bit colour a group of this palette uses.
    pub fn colours(&self) -> Vec<[u8; 3]> {
        let mut colours = Vec::new();
        for style in self.groups.values() {
            for colour in [style.fg, style.bg].into_iter().flatten() {
                if let ratatui::style::Color::Rgb(r, g, b) = colour {
                    colours.push([r, g, b]);
                }
            }
        }
        colours
    }

    /// The style for `group`, falling back through its dotted parents:
    /// `@function.method.call`, then `@function.method`, then `@function`.
    pub fn get(&self, group: &str) -> Style {
        let mut name = group;
        loop {
            if let Some(style) = self.groups.get(name) {
                return *style;
            }
            match name.rsplit_once('.') {
                Some((parent, _)) => name = parent,
                None => return Style::default(),
            }
        }
    }

    /// The terminal's own sixteen colours, for a terminal already themed the
    /// way its user wants. Row tints cannot be derived from ANSI colours, so
    /// they stay fixed dark reds and greens.
    fn ansi() -> Self {
        let fg = |colour| Style::new().fg(colour);
        let mut groups = BTreeMap::new();
        for (group, style) in [
            ("@keyword", fg(Color::Magenta)),
            ("@function", fg(Color::Blue)),
            ("@constructor", fg(Color::Yellow)),
            ("@type", fg(Color::Yellow)),
            ("@module", fg(Color::Yellow)),
            ("@attribute", fg(Color::Yellow)),
            ("@string", fg(Color::Green)),
            ("@markup.raw", fg(Color::Green)),
            ("@string.escape", fg(Color::Cyan)),
            ("@string.special", fg(Color::Cyan)),
            ("@markup.link", fg(Color::Cyan)),
            (
                "@comment",
                fg(Color::DarkGray).add_modifier(Modifier::ITALIC),
            ),
            ("@number", fg(Color::LightRed)),
            ("@boolean", fg(Color::LightRed)),
            ("@constant", fg(Color::LightRed)),
            ("@property", fg(Color::Red)),
            ("@tag", fg(Color::Red)),
            ("@variable.builtin", fg(Color::Red)),
            ("@variable.parameter", fg(Color::Red)),
            (
                "@markup.heading",
                fg(Color::Red).add_modifier(Modifier::BOLD),
            ),
            ("Added", fg(Color::Green)),
            ("Removed", fg(Color::Red)),
            ("LineNr", Style::new().add_modifier(Modifier::DIM)),
            ("DiffAdd", Style::new().bg(Color::Rgb(28, 60, 38))),
            ("DiffDelete", Style::new().bg(Color::Rgb(72, 30, 36))),
        ] {
            groups.insert(group.to_string(), style);
        }
        Self { groups, ansi: true }
    }
}

/// One highlight group as configured. RGB rather than ratatui types, so the
/// application can project config without depending on the rendering library.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Highlight {
    pub fg: Option<[u8; 3]>,
    pub bg: Option<[u8; 3]>,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
}

/// The handful of colours a scheme is made of; every group derives from these.
struct Scheme {
    /// The scheme's editor background, which diff tints are mixed towards.
    bg: [u8; 3],
    keyword: [u8; 3],
    function: [u8; 3],
    typ: [u8; 3],
    string: [u8; 3],
    comment: [u8; 3],
    number: [u8; 3],
    property: [u8; 3],
    parameter: [u8; 3],
    builtin: [u8; 3],
    operator: [u8; 3],
    escape: [u8; 3],
    heading: [u8; 3],
    added: [u8; 3],
    removed: [u8; 3],
    line_nr: [u8; 3],
}

impl Scheme {
    fn groups(&self) -> SyntaxPalette {
        let fg = |[r, g, b]: [u8; 3]| Style::new().fg(Color::Rgb(r, g, b));
        // A little of the sign colour over the background: tinted enough to
        // read as a change, dark enough that the code on it stays legible even
        // for a scheme whose greens are bright.
        let tint = |colour: [u8; 3]| {
            let mix = |at: usize| {
                (f32::from(self.bg[at]) * 0.82 + f32::from(colour[at]) * 0.18).round() as u8
            };
            Style::new().bg(Color::Rgb(mix(0), mix(1), mix(2)))
        };
        let italic = Modifier::ITALIC;
        let mut groups = BTreeMap::new();
        for (group, style) in [
            ("@keyword", fg(self.keyword)),
            ("@keyword.operator", fg(self.operator)),
            ("@operator", fg(self.operator)),
            ("@function", fg(self.function)),
            ("@function.builtin", fg(self.builtin)),
            ("@constructor", fg(self.typ)),
            ("@type", fg(self.typ)),
            ("@type.builtin", fg(self.builtin)),
            ("@module", fg(self.typ)),
            ("@attribute", fg(self.typ)),
            ("@label", fg(self.escape)),
            ("@string", fg(self.string)),
            ("@string.escape", fg(self.escape)),
            ("@string.special", fg(self.escape)),
            ("@string.regexp", fg(self.escape)),
            ("@character", fg(self.string)),
            ("@comment", fg(self.comment).add_modifier(italic)),
            ("@number", fg(self.number)),
            ("@boolean", fg(self.number)),
            ("@constant", fg(self.number)),
            ("@constant.builtin", fg(self.builtin)),
            ("@property", fg(self.property)),
            ("@variable.member", fg(self.property)),
            ("@variable.builtin", fg(self.builtin)),
            ("@variable.parameter", fg(self.parameter)),
            ("@tag", fg(self.keyword)),
            ("@tag.attribute", fg(self.property)),
            (
                "@markup.heading",
                fg(self.heading).add_modifier(Modifier::BOLD),
            ),
            ("@markup.raw", fg(self.string)),
            ("@markup.link", fg(self.escape)),
            ("@markup.strong", Style::new().add_modifier(Modifier::BOLD)),
            ("@markup.italic", Style::new().add_modifier(italic)),
            ("@markup.list", fg(self.keyword)),
            ("Added", fg(self.added)),
            ("Removed", fg(self.removed)),
            ("LineNr", fg(self.line_nr)),
            ("DiffAdd", tint(self.added)),
            ("DiffDelete", tint(self.removed)),
        ] {
            groups.insert(group.to_string(), style);
        }
        SyntaxPalette {
            groups,
            ansi: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_listed_scheme_exists_and_defines_the_diff_groups() {
        for name in COLORSCHEMES {
            let scheme = SyntaxPalette::colorscheme(name).unwrap();
            for group in [
                "@keyword",
                "@string",
                "Added",
                "Removed",
                "DiffAdd",
                "DiffDelete",
            ] {
                assert_ne!(scheme.get(group), Style::default(), "{name} {group}");
            }
        }
        assert!(SyntaxPalette::colorscheme("nope").is_none());
    }

    #[test]
    fn groups_fall_back_through_their_parents_and_set_replaces_one() {
        let mut scheme = SyntaxPalette::colorscheme("monokai").unwrap();
        let function = scheme.get("@function");
        assert_eq!(scheme.get("@function.method.call"), function);
        assert_eq!(scheme.get("@nothing.at.all"), Style::default());

        let red = Style::new().fg(Color::Rgb(255, 0, 0));
        scheme.set(
            "@function.method",
            Highlight {
                fg: Some([255, 0, 0]),
                ..Highlight::default()
            },
        );
        assert_eq!(scheme.get("@function.method.call"), red);
        assert_eq!(scheme.get("@function"), function);
    }
}
