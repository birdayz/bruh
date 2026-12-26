//! Colours. Tokyo Night's, the default colour scheme's, so the chrome
//! matches the code highlighted inside it.

use ratatui::style::Color;

/// What a cell fades in from: about the terminal's own background.
pub const BG: Color = Color::Rgb(26, 27, 38);
/// The composer and the human's messages.
pub const PANEL: Color = Color::Rgb(36, 40, 59);
/// Tool calls: a card a shade above the page.
pub const CARD: Color = Color::Rgb(30, 33, 48);
/// Fenced code in a message.
pub const CODE: Color = Color::Rgb(32, 35, 52);
/// The focused block, in the transcript's focus.
pub const FOCUS: Color = Color::Rgb(41, 46, 66);
/// Selected text.
pub const SELECT: Color = Color::Rgb(51, 70, 124);
/// A flash: where a focus or a copy lands.
pub const FLASH: Color = Color::Rgb(70, 86, 140);

pub const ACCENT: Color = Color::Rgb(122, 162, 247);
pub const USER: Color = Color::Rgb(187, 154, 247);
pub const OK: Color = Color::Rgb(158, 206, 106);
pub const ERR: Color = Color::Rgb(247, 118, 142);
pub const WARN: Color = Color::Rgb(224, 175, 104);
pub const CYAN: Color = Color::Rgb(125, 207, 255);
pub const TEXT: Color = Color::Rgb(192, 202, 245);
/// Secondary text.
pub const MUTED: Color = Color::Rgb(154, 165, 206);
/// Metadata that still has to be read.
pub const DIM: Color = Color::Rgb(125, 137, 176);
/// Rules, rails and other marks nobody reads.
pub const RULE: Color = Color::Rgb(86, 95, 137);
/// Text on a selection.
pub const BRIGHT: Color = Color::Rgb(224, 230, 255);
/// Text on a coloured pill.
pub const INK: Color = Color::Rgb(26, 27, 38);

/// `colour` at `t` (0..=1) of the way from `from`.
pub fn mix(from: Color, colour: Color, t: f32) -> Color {
    match (from, colour) {
        (Color::Rgb(r0, g0, b0), Color::Rgb(r1, g1, b1)) => {
            let lerp = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * t.clamp(0.0, 1.0)) as u8;
            Color::Rgb(lerp(r0, r1), lerp(g0, g1), lerp(b0, b1))
        }
        _ => colour,
    }
}
