//! The terminal itself: raw mode, the alternate screen, mouse and paste
//! reporting, the clipboard, and writing the transcript to the normal screen
//! once the alternate one is gone.

use std::io::Write;

use anyhow::Result;
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::style::{
    Attribute, Color as CColor, Print, ResetColor, SetAttribute, SetBackgroundColor,
    SetForegroundColor,
};
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use crossterm::{execute, queue};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;

/// The terminal as this frontend sets it up; restored on drop, panics
/// included.
pub struct Guard {
    enhanced: bool,
}

fn restore(enhanced: bool) {
    let mut out = std::io::stdout();
    if enhanced {
        let _ = execute!(out, PopKeyboardEnhancementFlags);
    }
    let _ = execute!(
        out,
        crossterm::terminal::EndSynchronizedUpdate,
        DisableMouseCapture,
        DisableBracketedPaste,
        LeaveAlternateScreen,
        crossterm::cursor::Show
    );
    let _ = disable_raw_mode();
}

impl Guard {
    pub fn enter() -> Result<Self> {
        let guard = Guard { enhanced: false };
        execute!(std::io::stdout(), EnterAlternateScreen)?;
        Ok(guard)
    }

    /// Keep terminal-generated signals (especially Ctrl-C) during the open
    /// RPC. Switch to raw input only when the key reader can take over.
    pub fn start_input(&mut self) -> Result<()> {
        enable_raw_mode()?;
        // Asked before any reader exists to swallow the terminal's answer.
        let enhanced = matches!(
            crossterm::terminal::supports_keyboard_enhancement(),
            Ok(true)
        );
        let mut out = std::io::stdout();
        execute!(out, EnableBracketedPaste, EnableMouseCapture)?;
        if enhanced {
            execute!(
                out,
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
            )?;
        }
        self.enhanced = enhanced;
        Ok(())
    }

    /// Mouse reporting on, or off for the terminal's own selection and
    /// scrolling.
    pub fn mouse(&self, on: bool) {
        let mut out = std::io::stdout();
        let _ = if on {
            execute!(out, EnableMouseCapture)
        } else {
            execute!(out, DisableMouseCapture)
        };
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        restore(self.enhanced);
    }
}

/// Put `text` on the system clipboard (OSC 52).
pub fn copy(text: &str) {
    let mut out = std::io::stdout();
    let _ = execute!(
        out,
        crossterm::clipboard::CopyToClipboard::to_clipboard_from(text.as_bytes())
    );
}

fn colour(colour: Color) -> Option<CColor> {
    Some(match colour {
        Color::Reset => return None,
        Color::Black => CColor::Black,
        Color::Red => CColor::DarkRed,
        Color::Green => CColor::DarkGreen,
        Color::Yellow => CColor::DarkYellow,
        Color::Blue => CColor::DarkBlue,
        Color::Magenta => CColor::DarkMagenta,
        Color::Cyan => CColor::DarkCyan,
        Color::Gray => CColor::Grey,
        Color::DarkGray => CColor::DarkGrey,
        Color::LightRed => CColor::Red,
        Color::LightGreen => CColor::Green,
        Color::LightYellow => CColor::Yellow,
        Color::LightBlue => CColor::Blue,
        Color::LightMagenta => CColor::Magenta,
        Color::LightCyan => CColor::Cyan,
        Color::White => CColor::White,
        Color::Rgb(r, g, b) => CColor::Rgb { r, g, b },
        Color::Indexed(i) => CColor::AnsiValue(i),
    })
}

pub fn write_gutter(out: &mut impl Write, bar: Option<(&str, Color)>) -> std::io::Result<()> {
    match bar {
        Some((glyph, c)) => {
            if let Some(c) = colour(c) {
                queue!(out, SetForegroundColor(c))?;
            }
            queue!(out, Print(glyph), ResetColor, Print(" "))?;
        }
        None => queue!(out, Print("  "))?,
    }
    Ok(())
}

/// One row, styled, to `out` as escape sequences: for the normal screen,
/// where it becomes native scrollback.
pub fn write_row(
    out: &mut impl Write,
    bar: Option<(&str, Color)>,
    line: &Line,
) -> std::io::Result<()> {
    write_gutter(out, bar)?;
    for (i, span) in line.spans.iter().enumerate() {
        // The code tint and the disclosure chevrons belong to the live view.
        let style = Style {
            bg: None,
            ..line.style
        }
        .patch(span.style);
        if i == 0 && matches!(span.content.as_ref(), "▸ " | "▾ ") {
            queue!(out, Print("  "))?;
            continue;
        }
        if let Some(fg) = style.fg.and_then(colour) {
            queue!(out, SetForegroundColor(fg))?;
        }
        if let Some(bg) = style.bg.and_then(colour) {
            queue!(out, SetBackgroundColor(bg))?;
        }
        let m = style.add_modifier;
        for (modifier, attribute) in [
            (Modifier::BOLD, Attribute::Bold),
            (Modifier::DIM, Attribute::Dim),
            (Modifier::ITALIC, Attribute::Italic),
            (Modifier::UNDERLINED, Attribute::Underlined),
            (Modifier::CROSSED_OUT, Attribute::CrossedOut),
            (Modifier::REVERSED, Attribute::Reverse),
        ] {
            if m.contains(modifier) {
                queue!(out, SetAttribute(attribute))?;
            }
        }
        // Unlike the live buffer, this is written directly to the tty.
        for part in span.content.split(char::is_control) {
            out.write_all(part.as_bytes())?;
        }
        queue!(out, SetAttribute(Attribute::Reset), ResetColor)?;
    }
    queue!(out, Print("\n"))
}
