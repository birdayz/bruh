//! Pure MCP panel navigation. I/O is dispatched through the frontend seam.
use crate::{McpAction, McpRuntimeEntry, McpRuntimeState, panel};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Style},
    text::{Line, Span},
    widgets::Paragraph,
};

#[derive(Default)]
pub(crate) struct Panel {
    selected: Option<String>,
    detail: bool,
    cursor: usize,
    pub notice: Option<String>,
}
pub(crate) enum Outcome {
    Stay,
    Close,
    Action(Box<McpRuntimeEntry>, McpAction),
}
pub(crate) fn state(state: &McpRuntimeState) -> &'static str {
    match state {
        McpRuntimeState::Applying => "CONNECTING",
        McpRuntimeState::Ready => "READY",
        McpRuntimeState::Degraded(_) => "DISCONNECTED",
        McpRuntimeState::AuthorizationRequired(_) => "AUTHORIZATION_REQUIRED",
        McpRuntimeState::Authorizing(_) => "AUTHORIZING",
        McpRuntimeState::Disabled => "DISABLED",
    }
}
fn rows_len(entry: &McpRuntimeEntry) -> usize {
    actions(entry).len() + entry.catalog.len()
}
fn actions(entry: &McpRuntimeEntry) -> Vec<(&'static str, McpAction)> {
    match &entry.state {
        McpRuntimeState::Disabled => vec![("Enable", McpAction::Enable)],
        McpRuntimeState::AuthorizationRequired(_) => vec![
            ("Authenticate", McpAction::Authenticate),
            ("Disable", McpAction::Disable),
        ],
        McpRuntimeState::Authorizing(url) => {
            let mut actions = vec![("Cancel authorization", McpAction::CancelAuthorization)];
            if let Some(url) = url {
                actions.push((
                    "Open authorization link again",
                    McpAction::OpenBrowser(url.clone()),
                ));
            }
            actions.push(("Disable", McpAction::Disable));
            actions
        }
        McpRuntimeState::Applying => vec![("Disable", McpAction::Disable)],
        _ => vec![
            ("Reconnect", McpAction::Reconnect),
            ("Disable", McpAction::Disable),
        ],
    }
}
impl Panel {
    pub fn sync(&mut self, entries: &[McpRuntimeEntry]) {
        if !entries
            .iter()
            .any(|entry| Some(&entry.id) == self.selected.as_ref())
        {
            self.selected = entries.first().map(|e| e.id.clone());
            self.detail = false;
            self.cursor = 0;
        }
        if let Some(entry) = self.entry(entries) {
            self.cursor = self.cursor.min(rows_len(entry).saturating_sub(1));
        }
    }
    fn entry<'a>(&self, entries: &'a [McpRuntimeEntry]) -> Option<&'a McpRuntimeEntry> {
        entries
            .iter()
            .find(|entry| Some(&entry.id) == self.selected.as_ref())
    }
    pub fn draw(&self, frame: &mut Frame, entries: &[McpRuntimeEntry]) {
        let detail = self.detail.then(|| self.entry(entries)).flatten();
        let heading = detail.map_or_else(
            || "Manage MCP servers".into(),
            |e| format!("{} MCP Server", e.id),
        );
        let subtitle = detail.map_or_else(
            || {
                format!(
                    "{} servers · connections, tools & authorization",
                    entries.len()
                )
            },
            |e| format!("MCP / {} · {}", e.id, e.transport),
        );
        let hint = if detail.is_some() {
            panel::hints(&[
                ("↑↓/jk", "move/scroll"),
                ("→/l/Enter", "select"),
                ("←/h/Esc", "back"),
                ("q", "close"),
            ])
        } else {
            panel::hints(&[
                ("↑↓/jk", "move"),
                ("→/l/Enter", "details"),
                ("←/h/Esc/q", "close"),
                ("PgUp/Dn", "page"),
            ])
        };
        let mut area = panel::shell(frame, heading, subtitle, hint);
        if let Some(notice) = &self.notice {
            let bottom = Rect::new(
                area.x,
                area.bottom().saturating_sub(1),
                area.width,
                area.height.min(1),
            );
            frame.render_widget(
                Paragraph::new(panel::fit(notice, area.width))
                    .style(Style::default().fg(Color::Red)),
                bottom,
            );
            area.height = area.height.saturating_sub(2);
        }
        if let Some(entry) = detail {
            let auth = match &entry.state {
                McpRuntimeState::AuthorizationRequired(_) => "Not authenticated",
                McpRuntimeState::Authorizing(_) => "Waiting for browser consent",
                McpRuntimeState::Ready if entry.authenticated => "Authenticated",
                McpRuntimeState::Ready => "Not required",
                _ => "Not connected",
            };
            let mut rows = vec![
                field("Status", state(&entry.state), state_style(&entry.state)),
                field("Auth", auth, Style::default()),
                field("Tools", &entry.tools.to_string(), Style::default()),
                field("Transport", &entry.transport, Style::default()),
            ];
            if let Some(url) = &entry.endpoint {
                rows.push(field("URL", url, Style::default()));
            }
            rows.push(field("Config", &entry.config_location, Style::default()));
            if let McpRuntimeState::Degraded(summary)
            | McpRuntimeState::AuthorizationRequired(summary) = &entry.state
            {
                rows.push(field("Details", summary, state_style(&entry.state)));
            }
            rows.push(Line::raw(""));
            if let McpRuntimeState::Authorizing(Some(url)) = &entry.state {
                rows.push(Line::raw(""));
                rows.push(Line::styled(
                    "Authorization link · also opened in your browser",
                    panel::muted(),
                ));
                rows.push(Line::raw(url.clone()));
            }
            rows.push(Line::styled("Actions", panel::title()));
            let action_start = rows.len();
            for (i, (label, _)) in actions(entry).iter().enumerate() {
                rows.push(Line::raw(format!("{}. {label}", i + 1)));
            }
            let action_count = actions(entry).len();
            let show_tools = matches!(entry.state, McpRuntimeState::Ready);
            // Metadata is a quiet, aligned key/value list. The cursor walks the
            // actions, then the tools table below them.
            let in_actions = self.cursor < action_count;
            let mut focus = 0;
            let mut wrapped = Vec::new();
            for (i, line) in rows.into_iter().enumerate() {
                if i >= action_start
                    && i - action_start == self.cursor.min(action_count.saturating_sub(1))
                {
                    focus = wrapped.len();
                }
                wrapped.extend(crate::view::wrap_line(
                    line,
                    area.width.saturating_sub(2).max(1) as usize,
                ));
            }
            let top_height = if show_tools {
                wrapped.len().min((area.height as usize).saturating_sub(6))
            } else {
                area.height as usize
            };
            let start = focus.saturating_sub(top_height.saturating_sub(1));
            for (i, line) in wrapped.into_iter().enumerate().skip(start).take(top_height) {
                let row_area = Rect::new(area.x, area.y + (i - start) as u16, area.width, 1);
                let selected = in_actions && i == focus;
                let mut spans = vec![Span::raw(if selected { "❯ " } else { "  " })];
                spans.extend(line.spans);
                let style = if selected {
                    panel::selected()
                } else {
                    line.style
                };
                frame.render_widget(Paragraph::new(Line::from(spans)).style(style), row_area);
            }
            if show_tools {
                let used = top_height as u16;
                let below = Rect::new(
                    area.x,
                    area.y + used + 1,
                    area.width,
                    area.height.saturating_sub(used + 1),
                );
                if below.height >= 2 {
                    frame.render_widget(
                        Paragraph::new(Line::styled(
                            format!("Tools ({})", entry.catalog.len()),
                            panel::title(),
                        )),
                        Rect::new(below.x, below.y, below.width, 1),
                    );
                    let table = Rect::new(
                        below.x,
                        below.y + 1,
                        below.width,
                        below.height.saturating_sub(1),
                    );
                    if entry.catalog.is_empty() {
                        frame.render_widget(
                            Paragraph::new(Line::styled("none", panel::muted())),
                            table,
                        );
                    } else {
                        tools_table(frame, table, entry, self.cursor.checked_sub(action_count));
                    }
                }
            }
        } else if entries.is_empty() {
            frame.render_widget(
                Paragraph::new(vec![
                    Line::styled("no MCP servers configured", panel::title()),
                    Line::styled(
                        "Add an mcp entry to ~/.bruh/config.yaml to get started.",
                        panel::muted(),
                    ),
                ]),
                area,
            );
        } else {
            let selected = entries
                .iter()
                .position(|e| Some(&e.id) == self.selected.as_ref())
                .unwrap_or_default();
            let columns = if area.width >= 76 {
                vec![
                    ("SERVER", area.width - 44),
                    ("STATUS", 22),
                    ("TRANSPORT", 9),
                    ("TOOLS", 5),
                ]
            } else if area.width >= 40 {
                vec![("SERVER", area.width - 26), ("STATUS", 22)]
            } else {
                vec![("SERVER", area.width.saturating_sub(2))]
            };
            let rows = entries
                .iter()
                .map(|entry| {
                    vec![
                        Line::raw(entry.id.clone()),
                        Line::styled(state(&entry.state), state_style(&entry.state)),
                        Line::styled(entry.transport.clone(), panel::muted()),
                        Line::raw(entry.tools.to_string()),
                    ]
                })
                .collect();
            panel::table(frame, area, &columns, rows, selected);
        }
    }
    pub fn key(&mut self, key: KeyEvent, entries: &[McpRuntimeEntry]) -> Outcome {
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('c' | 'm'))
        {
            return Outcome::Close;
        }
        match key.code {
            KeyCode::Char('q') => return Outcome::Close,
            KeyCode::Esc | KeyCode::Left | KeyCode::Char('h') => {
                if !self.detail {
                    return Outcome::Close;
                }
                self.detail = false;
                self.cursor = 0;
                self.notice = None;
            }
            KeyCode::Up
            | KeyCode::Char('k')
            | KeyCode::Down
            | KeyCode::Char('j')
            | KeyCode::PageUp
            | KeyCode::PageDown => {
                let forward = matches!(
                    key.code,
                    KeyCode::Down | KeyCode::Char('j') | KeyCode::PageDown
                );
                if self.detail {
                    let count = self.entry(entries).map(rows_len).unwrap_or(1);
                    let step = if matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) {
                        10
                    } else {
                        1
                    };
                    self.cursor = if forward {
                        (self.cursor + step).min(count.saturating_sub(1))
                    } else {
                        self.cursor.saturating_sub(step)
                    };
                } else if !entries.is_empty() {
                    let current = entries
                        .iter()
                        .position(|e| Some(&e.id) == self.selected.as_ref())
                        .unwrap_or_default();
                    let step = if matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) {
                        10
                    } else {
                        1
                    };
                    let next = if forward {
                        (current + step).min(entries.len() - 1)
                    } else {
                        current.saturating_sub(step)
                    };
                    self.selected = Some(entries[next].id.clone());
                }
            }
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                if self.detail {
                    if let Some(entry) = self.entry(entries)
                        && let Some((_, action)) = actions(entry).get(self.cursor)
                    {
                        let outcome = Outcome::Action(Box::new(entry.clone()), action.clone());
                        self.notice = None;
                        return outcome;
                    }
                } else if self.entry(entries).is_some() {
                    self.detail = true;
                    self.cursor = 0;
                }
            }
            _ => {}
        }
        Outcome::Stay
    }
}

fn state_style(state: &McpRuntimeState) -> Style {
    Style::default().fg(match state {
        McpRuntimeState::Ready => Color::Green,
        McpRuntimeState::Degraded(_) => Color::Red,
        McpRuntimeState::AuthorizationRequired(_) => Color::Yellow,
        McpRuntimeState::Applying | McpRuntimeState::Authorizing(_) => panel::ACCENT,
        McpRuntimeState::Disabled => Color::DarkGray,
    })
}

fn tools_table(frame: &mut Frame, area: Rect, entry: &McpRuntimeEntry, selected: Option<usize>) {
    let inner = area.width.saturating_sub(4);
    let longest = entry
        .catalog
        .iter()
        .map(|tool| tool.name.chars().count())
        .max()
        .unwrap_or(0)
        .max(4);
    let name = (longest as u16).min(inner / 2);
    let columns = [("NAME", name), ("DESCRIPTION", inner.saturating_sub(name))];
    let rows = entry
        .catalog
        .iter()
        .map(|tool| {
            vec![
                Line::raw(tool.name.clone()),
                Line::styled(
                    tool.description
                        .lines()
                        .next()
                        .unwrap_or("")
                        .trim()
                        .to_string(),
                    panel::muted(),
                ),
            ]
        })
        .collect();
    panel::table_at(frame, area, &columns, rows, selected);
}

fn field(label: &str, value: &str, style: Style) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{label:<12}"), panel::muted()),
        Span::styled(panel::fit(value, u16::MAX), style),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    fn entry(id: &str, state: McpRuntimeState) -> McpRuntimeEntry {
        McpRuntimeEntry {
            id: id.into(),
            generation: 4,
            state,
            transport: "HTTP".into(),
            endpoint: Some("https://example.com/mcp".into()),
            config_location: "/home/test/.bruh/config.yaml".into(),
            tools: 0,
            catalog: Vec::new(),
            authenticated: false,
        }
    }
    fn key(panel: &mut Panel, code: KeyCode, entries: &[McpRuntimeEntry]) -> Outcome {
        panel.key(KeyEvent::new(code, KeyModifiers::NONE), entries)
    }
    fn text(panel: &Panel, entries: &[McpRuntimeEntry]) -> String {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(110, 30)).unwrap();
        terminal.draw(|frame| panel.draw(frame, entries)).unwrap();
        terminal
            .backend()
            .buffer()
            .content
            .chunks(110)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }
    #[test]
    fn arrows_and_vim_keys_match_in_lists_and_actions_and_q_closes_directly() {
        let entries = [
            entry("docs", McpRuntimeState::Ready),
            entry("weather", McpRuntimeState::Ready),
        ];
        for (up, down, back, select) in [
            (KeyCode::Up, KeyCode::Down, KeyCode::Left, KeyCode::Right),
            (
                KeyCode::Char('k'),
                KeyCode::Char('j'),
                KeyCode::Char('h'),
                KeyCode::Char('l'),
            ),
            (KeyCode::Up, KeyCode::Down, KeyCode::Esc, KeyCode::Enter),
        ] {
            let mut panel = Panel::default();
            panel.sync(&entries);
            key(&mut panel, down, &entries);
            assert_eq!(panel.selected.as_deref(), Some("weather"));
            key(&mut panel, up, &entries);
            assert_eq!(panel.selected.as_deref(), Some("docs"));
            key(&mut panel, select, &entries);
            assert!(panel.detail);
            key(&mut panel, down, &entries);
            assert_eq!(panel.cursor, 1);
            key(&mut panel, up, &entries);
            assert_eq!(panel.cursor, 0);
            assert!(matches!(
                key(&mut panel, select, &entries),
                Outcome::Action(_, _)
            ));
            assert!(matches!(key(&mut panel, back, &entries), Outcome::Stay));
            assert!(!panel.detail);
            assert!(matches!(key(&mut panel, back, &entries), Outcome::Close));
            assert!(matches!(
                key(&mut panel, KeyCode::Char('q'), &entries),
                Outcome::Close
            ));
            key(&mut panel, select, &entries);
            assert!(matches!(
                key(&mut panel, KeyCode::Char('q'), &entries),
                Outcome::Close
            ));
        }
    }

    #[test]
    fn list_enter_details_authenticate_then_escape_back_not_submit() {
        let entries = [
            entry("docs", McpRuntimeState::Ready),
            entry(
                "weather",
                McpRuntimeState::AuthorizationRequired("Login needed".into()),
            ),
        ];
        let mut panel = Panel::default();
        panel.sync(&entries);
        assert!(text(&panel, &entries).contains("docs"));
        key(&mut panel, KeyCode::Down, &entries);
        key(&mut panel, KeyCode::Enter, &entries);
        let details = text(&panel, &entries);
        assert!(details.contains("weather MCP Server"));
        assert!(details.contains("AUTHORIZATION_REQUIRED"));
        assert!(details.contains("Not authenticated"));
        assert!(details.contains("https://example.com/mcp"));
        assert!(details.contains("config.yaml"));
        assert!(details.contains("1. Authenticate"));
        assert!(
            matches!(key(&mut panel, KeyCode::Enter, &entries), Outcome::Action(entry, McpAction::Authenticate) if entry.id == "weather" && entry.generation == 4)
        );
        assert!(matches!(
            key(&mut panel, KeyCode::Esc, &entries),
            Outcome::Stay
        ));
        assert!(matches!(
            key(&mut panel, KeyCode::Esc, &entries),
            Outcome::Close
        ));
    }
    fn with_tools(count: usize) -> McpRuntimeEntry {
        let mut entry = entry("docs", McpRuntimeState::Ready);
        entry.tools = count;
        entry.catalog = (0..count)
            .map(|i| crate::McpToolInfo {
                name: format!("tool-{i}"),
                description: format!("does thing {i}\nsecond line"),
            })
            .collect();
        entry
    }
    #[test]
    fn details_list_the_tools_below_the_actions() {
        let entries = [with_tools(2)];
        let mut panel = Panel::default();
        panel.sync(&entries);
        key(&mut panel, KeyCode::Enter, &entries);
        let screen = text(&panel, &entries);
        let action = screen.find("2. Disable").unwrap();
        let heading = screen.find("Tools (2)").unwrap();
        assert!(action < heading);
        let header = screen.find("NAME").unwrap();
        assert!(heading < header);
        assert!(screen.contains("DESCRIPTION"));
        let row = screen.lines().find(|l| l.contains("tool-0")).unwrap();
        assert!(row.contains("does thing 0"));
        assert!(
            row.find("does").unwrap()
                == screen
                    .lines()
                    .find(|l| l.contains("tool-1"))
                    .unwrap()
                    .find("does")
                    .unwrap()
        );
        assert!(header < screen.find("tool-0").unwrap());
        assert!(!screen.contains("second line"));
        let mut idle = entries.clone();
        idle[0].state = McpRuntimeState::Disabled;
        panel.sync(&idle);
        assert!(!text(&panel, &idle).contains("Tools ("));
    }
    #[test]
    fn long_tool_lists_scroll_with_the_cursor_and_actions_stay_selectable() {
        let entries = [with_tools(60)];
        let mut panel = Panel::default();
        panel.sync(&entries);
        key(&mut panel, KeyCode::Enter, &entries);
        for _ in 0..100 {
            key(&mut panel, KeyCode::Down, &entries);
        }
        assert_eq!(panel.cursor, 61);
        let screen = text(&panel, &entries);
        assert!(screen.contains("❯ tool-59"));
        assert!(!screen.contains("tool-0 "));
        assert!(matches!(
            key(&mut panel, KeyCode::Enter, &entries),
            Outcome::Stay
        ));
        for _ in 0..100 {
            key(&mut panel, KeyCode::Up, &entries);
        }
        assert!(matches!(
            key(&mut panel, KeyCode::Enter, &entries),
            Outcome::Action(_, McpAction::Reconnect)
        ));
    }
    #[test]
    fn server_actions_follow_state_and_disabled_entries_can_be_enabled() {
        let mut panel = Panel::default();
        for (state, expected) in [
            (McpRuntimeState::Disabled, McpAction::Enable),
            (
                McpRuntimeState::Degraded("offline".into()),
                McpAction::Reconnect,
            ),
            (
                McpRuntimeState::Authorizing(None),
                McpAction::CancelAuthorization,
            ),
        ] {
            let entries = [entry("weather", state)];
            panel.sync(&entries);
            panel.detail = true;
            panel.cursor = 0;
            assert!(
                matches!(key(&mut panel, KeyCode::Enter, &entries), Outcome::Action(_, action) if action == expected)
            );
        }
        let entries = [entry("weather", McpRuntimeState::Ready)];
        panel.sync(&entries);
        key(&mut panel, KeyCode::Down, &entries);
        assert!(matches!(
            key(&mut panel, KeyCode::Enter, &entries),
            Outcome::Action(_, McpAction::Disable)
        ));
    }
    #[test]
    fn hot_removal_returns_to_list_and_long_lists_keep_selection_visible() {
        let entries: Vec<_> = (0..64)
            .map(|i| entry(&format!("server-{i}"), McpRuntimeState::Ready))
            .collect();
        let mut panel = Panel::default();
        panel.sync(&entries);
        for _ in 0..64 {
            key(&mut panel, KeyCode::Down, &entries);
        }
        assert!(text(&panel, &entries).contains("❯ server-63"));
        key(&mut panel, KeyCode::Enter, &entries);
        panel.sync(&entries[..63]);
        assert!(!panel.detail);
        panel.sync(&[]);
        assert!(text(&panel, &[]).contains("no MCP servers configured"));
    }
}
