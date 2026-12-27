//! Read-only native command tables using the same furniture as the MCP panel.
use crate::{panel, view};
use bruh_proto::pb::CommandTableInfo as CommandTable;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Style},
    text::Line,
    widgets::Paragraph,
};

#[derive(Default)]
pub(crate) struct Panel {
    table: CommandTable,
    selected: Option<String>,
    detail: bool,
    cursor: usize,
    page: usize,
    detail_lines: usize,
}
impl Panel {
    /// How many skills it lists.
    pub fn len(&self) -> usize {
        self.table.rows.len()
    }

    pub fn sync(&mut self, table: CommandTable) {
        if !table
            .rows
            .iter()
            .any(|row| Some(&row.id) == self.selected.as_ref())
        {
            self.selected = table.rows.first().map(|row| row.id.clone());
            self.detail = false;
            self.cursor = 0;
        }
        self.table = table;
    }
    fn selected_index(&self) -> usize {
        self.table
            .rows
            .iter()
            .position(|row| Some(&row.id) == self.selected.as_ref())
            .unwrap_or_default()
    }
    pub fn draw(&mut self, frame: &mut Frame) {
        let entry = self.table.rows.get(self.selected_index());
        let heading = if self.detail {
            entry
                .and_then(|row| row.cells.first())
                .cloned()
                .unwrap_or_else(|| "Skills".into())
        } else {
            self.table.title.clone()
        };
        let heading = panel::fit(&heading, frame.area().width);
        let mut area = panel::shell(
            frame,
            heading,
            self.table.subtitle.clone(),
            if self.detail {
                panel::hints(&[
                    ("↑↓/jk", "scroll"),
                    ("PgUp/Dn", "page"),
                    ("←/h/Esc", "back"),
                    ("q/Ctrl-K", "close"),
                ])
            } else {
                panel::hints(&[
                    ("↑↓/jk", "move"),
                    ("→/l/Enter", "details"),
                    ("PgUp/Dn", "page"),
                    ("Esc/q/Ctrl-K", "close"),
                ])
            },
        );
        self.page = usize::from(area.height).saturating_sub(1).max(1);
        if self.detail
            && let Some(row) = entry
        {
            let mut lines = Vec::new();
            for detail in &row.details {
                let value = &detail.value;
                lines.push(Line::styled(
                    panel::fit(&detail.key, area.width),
                    panel::title(),
                ));
                // Keep the whole value readable in details, without passing
                // control characters from metadata through to the terminal.
                let value: String = value
                    .chars()
                    .map(|c| if c.is_control() && c != '\n' { ' ' } else { c })
                    .collect();
                for line in value.lines() {
                    lines.extend(view::wrap_line(
                        Line::raw(line.to_owned()),
                        area.width.saturating_sub(2) as usize,
                    ));
                }
                lines.push(Line::raw(""));
            }
            self.detail_lines = lines.len();
            self.cursor = self.cursor.min(lines.len().saturating_sub(1));
            panel::list(frame, area, lines, self.cursor);
        } else if self.table.rows.is_empty() {
            let notice = if self.table.notice.is_empty() {
                "No skills found. Add a SKILL.md file under .claude/skills/<name>/."
            } else {
                &self.table.notice
            };
            let notice: String = notice
                .chars()
                .map(|c| if c.is_control() && c != '\n' { ' ' } else { c })
                .collect();
            let rows = notice
                .lines()
                .flat_map(|line| view::wrap_line(Line::raw(line.to_owned()), area.width as usize))
                .collect::<Vec<_>>();
            frame.render_widget(Paragraph::new(rows), area);
        } else {
            if !self.table.notice.is_empty() && area.height > 3 {
                frame.render_widget(
                    Paragraph::new(panel::fit(&self.table.notice, area.width))
                        .style(panel::muted()),
                    Rect::new(area.x, area.bottom() - 1, area.width, 1),
                );
                area.height -= 2;
            }
            let columns = if area.width >= 110 {
                let available = area.width - 8;
                let file = available / 3;
                vec![
                    ("SKILL", 26),
                    ("STATUS", 18),
                    ("FILE", file),
                    ("DESCRIPTION", available - file - 44),
                ]
            } else if area.width >= 72 {
                vec![("SKILL", 24), ("STATUS", 18), ("FILE", area.width - 48)]
            } else if area.width >= 38 {
                vec![("SKILL", area.width - 22), ("STATUS", 18)]
            } else {
                vec![("SKILL", area.width.saturating_sub(2))]
            };
            let rows = self
                .table
                .rows
                .iter()
                .map(|row| {
                    row.cells
                        .iter()
                        .enumerate()
                        .map(|(i, cell)| {
                            let style = if i == 1 && cell.starts_with("LOADED") {
                                Style::default().fg(Color::Green)
                            } else if i == 1 && cell == "ERROR" {
                                Style::default().fg(Color::Red)
                            } else if i >= 2 {
                                panel::muted()
                            } else {
                                Style::default()
                            };
                            Line::styled(cell.clone(), style)
                        })
                        .collect()
                })
                .collect();
            panel::table(frame, area, &columns, rows, self.selected_index());
        }
    }
    pub fn key(&mut self, key: KeyEvent) -> bool {
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('k' | 'c'))
        {
            return true;
        }
        let mut cursor = if self.detail {
            self.cursor
        } else {
            self.selected_index()
        };
        match key.code {
            KeyCode::Char('q') => return true,
            KeyCode::Esc | KeyCode::Left | KeyCode::Char('h') => {
                if !self.detail {
                    return true;
                }
                self.detail = false;
                self.cursor = 0;
                return false;
            }
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                if !self.table.rows.is_empty() {
                    self.detail = true;
                    self.cursor = 0;
                }
                return false;
            }
            KeyCode::Up | KeyCode::Char('k') => cursor = cursor.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => cursor = cursor.saturating_add(1),
            KeyCode::PageUp => cursor = cursor.saturating_sub(self.page),
            KeyCode::PageDown => cursor = cursor.saturating_add(self.page),
            KeyCode::Home => cursor = 0,
            KeyCode::End => cursor = usize::MAX,
            _ => {}
        }
        if self.detail {
            self.cursor = cursor.min(self.detail_lines.saturating_sub(1));
        } else {
            self.selected = self
                .table
                .rows
                .get(cursor.min(self.table.rows.len().saturating_sub(1)))
                .map(|row| row.id.clone());
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bruh_proto::pb::{CommandDetail, CommandRowInfo as CommandRow};
    use ratatui::{Terminal, backend::TestBackend};
    fn table() -> CommandTable {
        CommandTable {
            title: "Skills".into(),
            subtitle: "2 available · 1 loaded".into(),
            columns: vec![],
            notice: String::new(),
            rows: vec![
                CommandRow {
                    id: "one".into(),
                    cells: vec![
                        "one".into(),
                        "LOADED".into(),
                        ".claude/skills/one/SKILL.md".into(),
                        "A description".into(),
                    ],
                    details: vec![CommandDetail {
                        key: "Description".into(),
                        value: "A complete description that remains readable on narrow screens."
                            .into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                CommandRow {
                    id: "two".into(),
                    cells: vec!["two".into(), "AVAILABLE".into()],
                    details: vec![],
                    ..Default::default()
                },
            ],
            ..Default::default()
        }
    }
    #[test]
    fn uses_the_shared_table_with_details_and_handles_resize_and_hot_removal() {
        let mut panel = Panel::default();
        panel.sync(table());
        for (width, height) in [(120, 20), (45, 10), (1, 1)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|frame| panel.draw(frame)).unwrap();
            if width == 120 {
                let text: String = terminal
                    .backend()
                    .buffer()
                    .content
                    .iter()
                    .map(|cell| cell.symbol())
                    .collect();
                for expected in [
                    "SKILL",
                    "STATUS",
                    "FILE",
                    "LOADED",
                    "AVAILABLE",
                    ".claude/skills/one/SKILL.md",
                ] {
                    assert!(text.contains(expected), "missing {expected}: {text}");
                }
                assert!(
                    terminal
                        .backend()
                        .buffer()
                        .content
                        .iter()
                        .any(|cell| cell.bg == panel::SELECTION)
                );
            }
        }
        assert!(!panel.key(KeyEvent::from(KeyCode::Enter)));
        assert!(panel.detail);
        assert!(!panel.key(KeyEvent::from(KeyCode::Esc)));
        assert!(!panel.detail);
        panel.key(KeyEvent::from(KeyCode::Down));
        assert_eq!(panel.selected.as_deref(), Some("two"));
        let mut changed = table();
        changed.rows.pop();
        panel.sync(changed);
        assert_eq!(panel.selected.as_deref(), Some("one"));
        assert!(panel.key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL)));
    }
}
