//! The terminal itself: raw mode, the alternate screen, mouse and paste
//! reporting, the clipboard, what colours it shows, panics while it is
//! ours, and writing the transcript to the normal screen once the alternate
//! one is gone.

use std::backtrace::{Backtrace, BacktraceStatus};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, Once, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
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

use crate::keys::{self, Keys};
use crate::theme;

/// The terminal as this frontend sets it up; restored on drop, panics
/// included.
pub struct Guard {
    enhanced: bool,
    /// Held panics are reported by [`report_panics`] after the scrollback,
    /// not when the alternate screen goes.
    report_later: bool,
    /// Keys the query for the background read, and whether its reply may
    /// still come: the key reader starts with them.
    early: (Vec<Event>, bool),
    /// After raw mode, which goes back to this one when it ends.
    _quiet: Option<Quiet>,
}

/// While the alternate screen is ours, a panic's message is held and written
/// once it is gone: written at once it would land in the alternate screen
/// (in raw mode, over the frame), and leaving that screen erases it. A
/// panic that a task catches and survives is held too.
static OWNED: AtomicBool = AtomicBool::new(false);
static HELD: Mutex<Vec<String>> = Mutex::new(Vec::new());
static HOOK: Once = Once::new();

fn hold_panics() {
    HOOK.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if !OWNED.load(Ordering::SeqCst) {
                return previous(info);
            }
            let thread = std::thread::current();
            let name = thread.name().unwrap_or("<unnamed>");
            let payload = info.payload_as_str().unwrap_or("Box<dyn Any>");
            let location = info
                .location()
                .map(|l| format!(" at {l}"))
                .unwrap_or_default();
            let mut text = format!("thread '{name}' panicked{location}:\n{payload}\n");
            let backtrace = Backtrace::capture();
            if backtrace.status() == BacktraceStatus::Captured {
                text.push_str(&format!("stack backtrace:\n{backtrace}\n"));
            }
            HELD.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(text);
        }));
    });
}

/// The panics held while the alternate screen was up, to stderr.
pub fn report_panics() {
    let held = std::mem::take(&mut *HELD.lock().unwrap_or_else(PoisonError::into_inner));
    for text in held {
        eprint!("{text}");
    }
}

/// The terminal's colours: its depth and, unless `BRUH_THEME` or the
/// configuration says, whether its background is light, asked before
/// anything else reads the terminal. Returns the keys read while asking, and
/// whether the reply may still come.
fn detect_output(colours: crate::Colours, quiet: Option<&Quiet>) -> (Vec<Event>, bool) {
    let env = |k: &str| std::env::var(k).ok();
    let forced =
        colours.theme.is_some() || matches!(env("BRUH_THEME").as_deref(), Some("dark" | "light"));
    // The DA1 fence ends the wait as soon as a terminal answers; the deadline
    // is for a slow link.
    let reply = quiet
        .filter(|_| !forced)
        .and_then(|quiet| quiet.query_background(Duration::from_secs(1)));
    let background = reply.as_deref().and_then(theme::parse_osc11);
    theme::set_output(theme::Output {
        kind: theme::kind_from(env, colours.theme, background),
        depth: theme::depth_from(env, colours.depth),
        // Once a process: the palette a terminal starts with is the one it keeps.
        kept: theme::kept(colours.kept).leak(),
    });
    let late = reply.is_some() && background.is_none();
    (keys::typed(&reply.unwrap_or_default()), late)
}

/// The terminal before raw mode, while the conversation opens: Ctrl-C still
/// interrupts, and what is typed waits for the key reader without being
/// echoed into the frame. Dropped, the terminal is as it was found.
struct Quiet {
    tty: File,
    original: libc::termios,
}

impl Quiet {
    fn enter() -> Option<Self> {
        let tty = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .ok()?;
        // SAFETY: termios is plain data; tcgetattr fills it for an open fd.
        let mut original: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(tty.as_raw_fd(), &mut original) } != 0 {
            return None;
        }
        let quiet = Quiet { tty, original };
        quiet.set(&quiet.mode()).then_some(quiet)
    }

    fn mode(&self) -> libc::termios {
        let mut mode = self.original;
        mode.c_lflag &= !(libc::ECHO | libc::ICANON);
        mode.c_iflag &= !libc::ICRNL;
        mode
    }

    fn set(&self, mode: &libc::termios) -> bool {
        // SAFETY: the file is open and the struct was filled by tcgetattr.
        unsafe { libc::tcsetattr(self.tty.as_raw_fd(), libc::TCSANOW, mode) == 0 }
    }

    /// What the terminal sent when asked for its background (OSC 11), with a
    /// DA1 query behind it: every terminal answers DA1, so one that ignores
    /// OSC 11 costs one round trip, not the timeout.
    fn query_background(&self, timeout: Duration) -> Option<Vec<u8>> {
        let mut raw = self.original;
        // SAFETY: only touches the struct.
        unsafe { libc::cfmakeraw(&mut raw) };
        if !self.set(&raw) {
            return None;
        }
        let reply = self.ask(timeout);
        self.set(&self.mode());
        reply
    }

    fn ask(&self, timeout: Duration) -> Option<Vec<u8>> {
        let mut tty = &self.tty;
        tty.write_all(b"\x1b]11;?\x1b\\\x1b[c").ok()?;
        let deadline = Instant::now() + timeout;
        let mut reply = Vec::new();
        let mut chunk = [0u8; 64];
        while !theme::has_da1_reply(&reply) && reply.len() < 4096 {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let mut poll = libc::pollfd {
                fd: tty.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let ms = left.as_millis().clamp(1, i32::MAX as u128) as i32;
            // SAFETY: one pollfd, owned here.
            match unsafe { libc::poll(&mut poll, 1, ms) } {
                0 => break,
                n if n < 0 => {
                    if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }
                _ => {}
            }
            match tty.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => reply.extend_from_slice(&chunk[..n]),
            }
        }
        Some(reply)
    }
}

impl Drop for Quiet {
    fn drop(&mut self) {
        self.set(&self.original);
    }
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
    pub fn enter(colours: crate::Colours) -> Result<Self> {
        hold_panics();
        let quiet = Quiet::enter();
        let early = detect_output(colours, quiet.as_ref());
        let guard = Guard {
            enhanced: false,
            report_later: false,
            early,
            _quiet: quiet,
        };
        OWNED.store(true, Ordering::SeqCst);
        execute!(std::io::stdout(), EnterAlternateScreen)?;
        Ok(guard)
    }

    /// Leave held panics to [`report_panics`], after the scrollback.
    pub fn report_later(&mut self) {
        self.report_later = true;
    }

    /// Keep terminal-generated signals (especially Ctrl-C) during the open
    /// RPC. Switch to raw input only when the key reader can take over.
    pub fn start_input(&mut self) -> Result<Keys> {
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
        let (early, late) = std::mem::take(&mut self.early);
        Ok(Keys::start(early, late))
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
        OWNED.store(false, Ordering::SeqCst);
        if !self.report_later || std::thread::panicking() {
            report_panics();
        }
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
            let c = theme::output()
                .style(Style::default().fg(c))
                .fg
                .unwrap_or(c);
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
        let style = theme::output().style(
            Style {
                bg: None,
                ..line.style
            }
            .patch(span.style),
        );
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_panic_while_the_screen_is_ours_waits_for_the_normal_one() {
        hold_panics();
        OWNED.store(true, Ordering::SeqCst);
        let joined = std::thread::Builder::new()
            .name("held".into())
            .spawn(|| panic!("held for later"))
            .unwrap()
            .join();
        OWNED.store(false, Ordering::SeqCst);
        assert!(joined.is_err());
        let held = std::mem::take(&mut *HELD.lock().unwrap_or_else(PoisonError::into_inner));
        assert!(
            held.iter().any(
                |t| t.starts_with("thread 'held' panicked at ") && t.contains("held for later")
            ),
            "{held:?}"
        );
    }
}
