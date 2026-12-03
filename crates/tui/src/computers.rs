//! The computers this session uses, using the same table and shell as MCP.
use crate::panel;
use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Frame, text::Line};
use std::{future::Future, pin::Pin};

#[derive(Clone, Debug)]
pub struct Entry {
    pub id: String,
    pub endpoint: String,
    pub cwd: String,
    pub active: bool,
    pub connecting: bool,
    pub capabilities: String,
    /// Agents whose calls run here.
    pub agents: Vec<String>,
    pub error: Option<String>,
}
pub trait Control: Send + Sync {
    fn entries(&self) -> Vec<Entry>;
    /// Bumped whenever `entries` may have changed, for the indicator.
    fn subscribe(&self) -> Option<tokio::sync::watch::Receiver<u64>> {
        None
    }
    /// The session moved; the local entry should say so.
    fn set_local_cwd(&self, _cwd: &std::path::Path) {}
    /// `local` enables or disables local execution for the session; any other
    /// computer can only be disconnected, for every agent attached to it.
    fn set_active(
        &self,
        id: String,
        active: bool,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send>>;
}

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
    /// The remote computer among the session's `entries` that `agent` is
    /// attached to.
    pub fn find(entries: &[Entry], agent: &str) -> Option<Self> {
        let entry = entries
            .iter()
            .find(|entry| entry.id != "local" && entry.agents.iter().any(|a| a == agent))?;
        Some(Self {
            id: entry.id.clone(),
            endpoint: entry.endpoint.clone(),
            cwd: entry.cwd.clone(),
            // Connecting means there is no live connection yet to serve calls.
            connection: if entry.connecting {
                Connection::Connecting
            } else if entry.active {
                Connection::Connected
            } else {
                Connection::Disconnected
            },
        })
    }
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

#[derive(Default)]
pub(crate) struct Panel {
    selected: usize,
    pub notice: Option<String>,
}
pub(crate) enum Outcome {
    Stay,
    Close,
    Toggle(String, bool),
}
impl Panel {
    pub fn draw(&mut self, frame: &mut Frame, entries: &[Entry]) {
        self.selected = self.selected.min(entries.len().saturating_sub(1));
        let subtitle = self.notice.clone().unwrap_or_else(|| {
            format!(
                "{} in use in this session · agents attach with compute.attach",
                entries.len().saturating_sub(1)
            )
        });
        let area = panel::shell(
            frame,
            "Computers",
            panel::fit(&subtitle, frame.area().width),
            panel::hints(&[
                ("↑↓/jk", "move"),
                ("Enter/Space", "disconnect · local on/off"),
                ("Esc/q/Ctrl-H", "close"),
            ]),
        );
        let width = area.width.saturating_sub(6);
        let columns = if width >= 90 {
            vec![
                ("COMPUTER", 20),
                ("STATE", 10),
                ("ENDPOINT", (width - 30) / 2),
                ("WORKING DIRECTORY", (width - 30).div_ceil(2)),
            ]
        } else if width >= 40 {
            vec![("COMPUTER", 20), ("STATE", 10), ("ENDPOINT", width - 30)]
        } else {
            vec![("COMPUTER", width.saturating_sub(10)), ("STATE", 10)]
        };
        let mut table_area = area;
        table_area.height = table_area.height.saturating_sub(4);
        let rows = entries
            .iter()
            .map(|entry| {
                vec![
                    Line::raw(entry.id.clone()),
                    Line::raw(if entry.connecting {
                        "CONNECTING"
                    } else if entry.active {
                        "ACTIVE"
                    } else if entry.error.is_some() {
                        "ERROR"
                    } else {
                        "INACTIVE"
                    }),
                    Line::raw(entry.endpoint.clone()),
                    Line::raw(entry.cwd.clone()),
                ]
            })
            .collect();
        panel::table(frame, table_area, &columns, rows, self.selected);
        if let Some(entry) = entries.get(self.selected) {
            let agents = if entry.agents.is_empty() {
                "none".to_owned()
            } else {
                entry.agents.join(", ")
            };
            let detail = format!(
                "{} · {}\nDirectory: {} · Agents: {agents}\nCapabilities: {}\n{}",
                entry.id,
                entry.endpoint,
                entry.cwd,
                entry.capabilities,
                entry.error.as_deref().unwrap_or(
                    "Disconnecting refuses its agents' new calls; accepted tasks stay on their original computer."
                )
            );
            let lines: Vec<_> = detail
                .lines()
                .map(|line| Line::raw(panel::fit(line, area.width)))
                .collect();
            let mut footer = area;
            footer.y = table_area.bottom();
            footer.height = area.height.min(4);
            frame.render_widget(ratatui::widgets::Paragraph::new(lines), footer);
        }
    }
    pub fn key(&mut self, key: KeyEvent, entries: &[Entry]) -> Outcome {
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('h' | 'c'))
        {
            return Outcome::Close;
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return Outcome::Close,
            KeyCode::Up | KeyCode::Char('k') => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                self.selected = self
                    .selected
                    .saturating_add(1)
                    .min(entries.len().saturating_sub(1))
            }
            KeyCode::Home => self.selected = 0,
            KeyCode::End => self.selected = entries.len().saturating_sub(1),
            KeyCode::Enter | KeyCode::Char(' ') => {
                if let Some(entry) = entries.get(self.selected) {
                    return Outcome::Toggle(
                        entry.id.clone(),
                        !(entry.active || entry.connecting || entry.error.is_some()),
                    );
                }
            }
            _ => {}
        }
        Outcome::Stay
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn entries() -> Vec<Entry> {
        vec![Entry {
            id: "local".into(),
            endpoint: "This computer".into(),
            cwd: "/work".into(),
            active: true,
            connecting: false,
            capabilities: "bash, read".into(),
            agents: vec!["root".into()],
            error: None,
        }]
    }
    #[test]
    fn toggle_and_close() {
        let mut panel = Panel::default();
        assert!(
            matches!(panel.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &entries()), Outcome::Toggle(id, false) if id == "local")
        );
        assert!(matches!(
            panel.key(
                KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL),
                &entries()
            ),
            Outcome::Close
        ));
        assert!(matches!(
            panel.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &[]),
            Outcome::Stay
        ));
    }
    #[test]
    fn an_agent_is_attached_where_the_catalog_lists_it_and_local_is_never_named() {
        let remote = |connecting: bool, active: bool| Entry {
            id: "devbox".into(),
            endpoint: "sandbox_host devbox".into(),
            cwd: "/workspace".into(),
            active,
            connecting,
            capabilities: "bash, read, write, edit".into(),
            agents: vec!["worker".into()],
            error: None,
        };
        let mut session = entries();
        assert_eq!(Attached::find(&session, "root"), None);
        session.push(remote(false, true));
        assert_eq!(Attached::find(&session, "root"), None);
        let worker = Attached::find(&session, "worker").unwrap();
        assert_eq!(
            (worker.badge(), worker.location()),
            ("⌁devbox".into(), "⌁devbox:/workspace".into())
        );
        session[1] = remote(true, false);
        let worker = Attached::find(&session, "worker").unwrap();
        assert_eq!(
            (worker.badge(), worker.location()),
            ("⌁devbox connecting".into(), "⌁devbox connecting".into())
        );
        // Revoked: its calls are refused, and the directory is not where they run.
        session[1] = remote(false, false);
        let worker = Attached::find(&session, "worker").unwrap();
        assert_eq!(worker.connection, Connection::Disconnected);
        assert_eq!(worker.location(), "⌁devbox disconnected");
    }
    #[test]
    fn draws_at_small_and_large_sizes() {
        for (width, height) in [(25, 8), (80, 24), (140, 40)] {
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
            terminal
                .draw(|f| Panel::default().draw(f, &entries()))
                .unwrap();
        }
    }
}
