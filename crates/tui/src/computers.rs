//! The computer an agent's machine tools run on, as the indicator beside it
//! shows it (`docs/specs/computers.md#indicator`).
/// The remote computer an agent's machine tools run on now: the indicator
/// beside whoever is on screen (`docs/specs/computers.md#indicator`). An
/// agent on `local` has none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attached {
    pub id: String,
    pub endpoint: String,
    /// Its working directory there; empty when unknown.
    pub cwd: String,
    pub connection: Connection,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Connection {
    /// Its calls run there.
    Connected,
    /// A connection is being made.
    Connecting,
    /// None: its calls are refused, never run here instead.
    Disconnected,
}
impl Attached {
    /// `⌁devbox`, and how its connection stands unless it serves calls.
    pub fn badge(&self) -> String {
        match self.connection {
            Connection::Connected => format!("⌁{}", self.id),
            Connection::Connecting => format!("⌁{} connecting", self.id),
            Connection::Disconnected => format!("⌁{} disconnected", self.id),
        }
    }
    /// Where its calls run, in place of the session's directory:
    /// `⌁devbox:/workspace`.
    pub fn location(&self) -> String {
        if self.connection == Connection::Connected && !self.cwd.is_empty() {
            format!("⌁{}:{}", self.id, self.cwd)
        } else {
            self.badge()
        }
    }
    pub fn style(&self) -> ratatui::style::Style {
        use ratatui::style::{Color, Style};
        // As a call's heading names its computer.
        Style::default().fg(match self.connection {
            Connection::Connected => Color::Magenta,
            Connection::Connecting => Color::Yellow,
            Connection::Disconnected => Color::Red,
        })
    }
}
