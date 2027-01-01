//! A panel over the transcript: the inline terminal's panel
//! (`bruh_tui::overlays`) drawn into a centred card. The transcript behind it
//! dims; keys go to the panel until it closes; Esc, or a click outside it,
//! closes it (unless it must be answered) and the composer has the keys again.

use bruh_tui::overlays::{Overlay, Step};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier};

use crate::theme;

pub struct Host {
    pub panel: Box<dyn Overlay>,
    term: Terminal<TestBackend>,
    pub rect: Rect,
}

impl Host {
    pub fn new(panel: Box<dyn Overlay>) -> Self {
        Host {
            panel,
            term: Terminal::new(TestBackend::new(1, 1)).expect("an in-memory terminal"),
            rect: Rect::default(),
        }
    }

    /// Where the card goes on a screen of `area` for a panel that wants
    /// `size`: as wide as it asks, as tall as its content up to 85% of the
    /// screen, centred. One that takes what it can get has a short screen down
    /// to the status bar.
    pub fn place(area: Rect, size: (u16, Option<u16>)) -> Rect {
        let width = size
            .0
            .min(area.width.saturating_sub(4))
            .max(area.width.min(30));
        let tallest = (area.height as u32 * 85 / 100) as u16;
        let height = size
            .1
            .map_or(
                tallest.max(area.height.saturating_sub(1).min(23)),
                |wants| wants.min(tallest),
            )
            .max(area.height.min(8));
        Rect::new(
            area.x + (area.width - width) / 2,
            area.y + (area.height - height) / 2,
            width,
            height,
        )
    }

    /// Dim what is behind, then draw the panel into its card.
    pub fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        dim(buf, area);
        let rect = Self::place(area, self.panel.size());
        self.rect = rect;
        if rect.width < 4 || rect.height < 3 {
            return;
        }
        // The card is a shade above the dimmed page; no border, no shadow.
        let size = (rect.width, rect.height);
        if self.term.backend().buffer().area.as_size() != size.into() {
            self.term.backend_mut().resize(size.0, size.1);
            let _ = self.term.resize(Rect::new(0, 0, size.0, size.1));
        }
        let panel = &mut self.panel;
        let _ = self
            .term
            .draw(|frame| bruh_tui::overlays::compact(|| panel.draw(frame)));
        let src = self.term.backend().buffer();
        for y in 0..rect.height {
            for x in 0..rect.width {
                let mut cell = src[(x, y)].clone();
                restyle(&mut cell);
                buf[(rect.x + x, rect.y + y)] = cell;
            }
        }
    }

    pub fn key(&mut self, key: KeyEvent) -> Step {
        if key.kind == KeyEventKind::Release {
            return Step::Stay;
        }
        self.panel.key(key)
    }

    /// The wheel moves through the panel's rows; a click outside closes it,
    /// unless it waits for an answer.
    pub fn mouse(&mut self, mouse: MouseEvent) -> Step {
        let inside = self.rect.contains((mouse.column, mouse.row).into());
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        match mouse.kind {
            MouseEventKind::ScrollUp if inside => self.panel.key(key(KeyCode::Up)),
            MouseEventKind::ScrollDown if inside => self.panel.key(key(KeyCode::Down)),
            MouseEventKind::Down(_) if !inside && !self.panel.must_answer() => Step::Close,
            _ => Step::Stay,
        }
    }
}

/// The panels' own colours (the inline terminal's ANSI cyan, its default
/// background) in this renderer's palette, so a panel looks like the rest.
fn restyle(cell: &mut ratatui::buffer::Cell) {
    let selected = cell.bg == Color::Rgb(29, 48, 70);
    cell.bg = match cell.bg {
        Color::Reset => theme::PANEL,
        Color::Rgb(29, 48, 70) => theme::SELECT,
        other => other,
    };
    if selected {
        // Bright text on the selection: blue on blue loses the very row
        // that matters.
        cell.fg = match cell.fg {
            Color::Cyan | Color::LightCyan | Color::Reset => theme::BRIGHT,
            Color::Red | Color::LightRed | theme::ERR => Color::Rgb(255, 166, 183),
            Color::Rgb(r, _, _) if r > 200 => Color::Rgb(255, 166, 183),
            other => other,
        };
        cell.modifier.remove(Modifier::DIM);
        return;
    }
    cell.fg = match cell.fg {
        Color::Reset => theme::TEXT,
        Color::Cyan | Color::LightCyan => theme::ACCENT,
        Color::DarkGray => theme::RULE,
        // The syntax palette's comment grey, too faint to read here.
        Color::Rgb(86, 95, 137) => theme::MUTED,
        other => other,
    };
    if cell.modifier.contains(Modifier::DIM) {
        cell.modifier.remove(Modifier::DIM);
        cell.fg = theme::MUTED;
    }
}

/// Everything in `area` pushed towards the page's background: what is behind
/// a panel recedes without going away.
pub(crate) fn dim(buf: &mut Buffer, area: Rect) {
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            let cell = &mut buf[(x, y)];
            let fg = if cell.fg == Color::Reset {
                theme::TEXT
            } else {
                cell.fg
            };
            cell.fg = theme::mix(fg, theme::BG, 0.6);
            cell.bg = match cell.bg {
                Color::Reset => theme::BG,
                bg => theme::mix(bg, theme::BG, 0.6),
            };
        }
    }
}
