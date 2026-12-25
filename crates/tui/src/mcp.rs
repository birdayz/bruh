//! Pure MCP panel navigation. I/O is dispatched through the frontend seam.
use crate::panel;
use bruh_proto::pb;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use pb::McpServerState as S;
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Style},
    text::{Line, Span},
    widgets::Paragraph,
};
use std::cell::Cell;

#[derive(Default)]
pub(crate) struct Panel {
    selected: Option<String>,
    detail: bool,
    cursor: usize,
    tool: Option<usize>,
    tools_offset: Cell<usize>,
    scroll: Cell<usize>,
    max_scroll: Cell<usize>,
    pub notice: Option<String>,
}
pub(crate) enum Outcome {
    Stay,
    Close,
    Action(Box<pb::McpServer>, Choice),
}
/// What one of a server's action rows does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Choice {
    /// Run this on the server, where it runs.
    Run(pb::McpAction),
    /// Open its authorization link again, here, where the human is.
    OpenLink(String),
}
/// A server's state; one the host did not name is still being applied.
fn known(entry: &pb::McpServer) -> S {
    entry
        .state
        .as_known()
        .unwrap_or(S::MCP_SERVER_STATE_APPLYING)
}
/// The authorization URL of a server waiting for consent, when one is known.
fn authorization_url(entry: &pb::McpServer) -> Option<&str> {
    (known(entry) == S::MCP_SERVER_STATE_AUTHORIZING && !entry.detail.is_empty())
        .then_some(entry.detail.as_str())
}
pub(crate) fn state(entry: &pb::McpServer) -> &'static str {
    match known(entry) {
        S::MCP_SERVER_STATE_UNSPECIFIED | S::MCP_SERVER_STATE_APPLYING => "CONNECTING",
        S::MCP_SERVER_STATE_READY => "READY",
        S::MCP_SERVER_STATE_DEGRADED => "DISCONNECTED",
        S::MCP_SERVER_STATE_AUTHORIZATION_REQUIRED => "AUTHORIZATION_REQUIRED",
        S::MCP_SERVER_STATE_AUTHORIZING => "AUTHORIZING",
        S::MCP_SERVER_STATE_DISABLED => "DISABLED",
    }
}
fn rows_len(entry: &pb::McpServer) -> usize {
    actions(entry).len() + entry.catalog.len()
}
fn actions(entry: &pb::McpServer) -> Vec<(&'static str, Choice)> {
    use pb::McpAction as A;
    let run = Choice::Run;
    match known(entry) {
        S::MCP_SERVER_STATE_DISABLED => vec![("Enable", run(A::MCP_ACTION_ENABLE))],
        S::MCP_SERVER_STATE_AUTHORIZATION_REQUIRED => vec![
            ("Authenticate", run(A::MCP_ACTION_AUTHENTICATE)),
            ("Disable", run(A::MCP_ACTION_DISABLE)),
        ],
        S::MCP_SERVER_STATE_AUTHORIZING => {
            let mut actions = vec![(
                "Cancel authorization",
                run(A::MCP_ACTION_CANCEL_AUTHORIZATION),
            )];
            if let Some(url) = authorization_url(entry) {
                actions.push((
                    "Open authorization link again",
                    Choice::OpenLink(url.to_owned()),
                ));
            }
            actions.push(("Disable", run(A::MCP_ACTION_DISABLE)));
            actions
        }
        S::MCP_SERVER_STATE_UNSPECIFIED | S::MCP_SERVER_STATE_APPLYING => {
            vec![("Disable", run(A::MCP_ACTION_DISABLE))]
        }
        _ => vec![
            ("Reconnect", run(A::MCP_ACTION_RECONNECT)),
            ("Disable", run(A::MCP_ACTION_DISABLE)),
        ],
    }
}
impl Panel {
    pub fn sync(&mut self, entries: &[pb::McpServer]) {
        if !entries
            .iter()
            .any(|entry| Some(&entry.id) == self.selected.as_ref())
        {
            self.selected = entries.first().map(|e| e.id.clone());
            self.detail = false;
            self.cursor = 0;
            self.tool = None;
            self.tools_offset.set(0);
        }
        if let Some(entry) = self.entry(entries) {
            if entry.catalog.is_empty() {
                self.tools_offset.set(0);
            }
            self.cursor = self.cursor.min(rows_len(entry).saturating_sub(1));
            if self.tool.is_some_and(|tool| tool >= entry.catalog.len()) {
                self.tool = None;
            }
        }
    }
    fn entry<'a>(&self, entries: &'a [pb::McpServer]) -> Option<&'a pb::McpServer> {
        entries
            .iter()
            .find(|entry| Some(&entry.id) == self.selected.as_ref())
    }
    pub fn draw(&self, frame: &mut Frame, entries: &[pb::McpServer]) {
        let detail = self.detail.then(|| self.entry(entries)).flatten();
        let tool = detail.and_then(|e| self.tool.and_then(|i| e.catalog.get(i)));
        let heading = detail.map_or_else(
            || "Manage MCP servers".into(),
            |e| match tool {
                Some(tool) => format!("{} · {}", e.id, tool.name),
                None => format!("{} MCP Server", e.id),
            },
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
        let hint = if tool.is_some() {
            panel::hints(&[
                ("↑↓/jk", "scroll"),
                ("PgUp/Dn", "page"),
                ("←/h/Esc", "back"),
                ("q", "close"),
            ])
        } else if detail.is_some() {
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
        if let Some(tool) = tool {
            self.draw_tool(frame, area, tool);
        } else if let Some(entry) = detail {
            let auth = match known(entry) {
                S::MCP_SERVER_STATE_AUTHORIZATION_REQUIRED => "Not authenticated",
                S::MCP_SERVER_STATE_AUTHORIZING => "Waiting for browser consent",
                S::MCP_SERVER_STATE_READY if entry.authenticated => "Authenticated",
                S::MCP_SERVER_STATE_READY => "Not required",
                _ => "Not connected",
            };
            let mut rows = vec![
                field("Status", state(entry), state_style(entry)),
                field("Auth", auth, Style::default()),
                field("Tools", &entry.tools.to_string(), Style::default()),
                field("Transport", &entry.transport, Style::default()),
            ];
            if let Some(url) = &entry.endpoint {
                rows.push(field("URL", url, Style::default()));
            }
            rows.push(field("Config", &entry.config_location, Style::default()));
            if matches!(
                known(entry),
                S::MCP_SERVER_STATE_DEGRADED | S::MCP_SERVER_STATE_AUTHORIZATION_REQUIRED
            ) {
                rows.push(field("Details", &entry.detail, state_style(entry)));
            }
            rows.push(Line::raw(""));
            if let Some(url) = authorization_url(entry) {
                rows.push(Line::raw(""));
                rows.push(Line::styled(
                    "Authorization link · also opened in your browser",
                    panel::muted(),
                ));
                rows.push(Line::raw(url.to_owned()));
            }
            rows.push(Line::styled("Actions", panel::title()));
            let action_start = rows.len();
            let actions = actions(entry);
            for (i, (label, _)) in actions.iter().enumerate() {
                rows.push(Line::raw(format!("{}. {label}", i + 1)));
            }
            let action_count = actions.len();
            let show_tools = known(entry) == S::MCP_SERVER_STATE_READY;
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
                        tools_table(
                            frame,
                            table,
                            entry,
                            self.cursor.checked_sub(action_count),
                            &self.tools_offset,
                        );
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
                        Line::styled(state(entry), state_style(entry)),
                        Line::styled(entry.transport.clone(), panel::muted()),
                        Line::raw(entry.tools.to_string()),
                    ]
                })
                .collect();
            panel::table(frame, area, &columns, rows, selected);
        }
    }
    fn draw_tool(&self, frame: &mut Frame, area: Rect, tool: &pb::McpTool) {
        let mut lines = vec![
            field("Name", &tool.name, Style::default()),
            Line::raw(""),
            Line::styled("Description", panel::title()),
        ];
        if tool.description.is_empty() {
            lines.push(Line::styled("none", panel::muted()));
        }
        lines.extend(tool.description.lines().map(|l| Line::raw(l.to_string())));
        lines.push(Line::raw(""));
        lines.push(Line::styled("Input schema", panel::title()));
        lines.extend(tool.input_schema.lines().map(|l| Line::raw(l.to_string())));
        lines.push(Line::raw(""));
        match &tool.output_schema {
            Some(schema) => {
                lines.push(Line::styled("Output schema", panel::title()));
                lines.extend(schema.lines().map(|l| Line::raw(l.to_string())));
            }
            None => lines.push(Line::from(vec![
                Span::styled("Output schema  ", panel::title()),
                Span::styled("none declared", panel::muted()),
            ])),
        }
        let wrapped: Vec<Line<'static>> = lines
            .into_iter()
            .flat_map(|line| crate::view::wrap_line(line, area.width.max(1) as usize))
            .collect();
        let height = area.height as usize;
        let max = wrapped.len().saturating_sub(height);
        self.max_scroll.set(max);
        let start = self.scroll.get().min(max);
        self.scroll.set(start);
        for (i, line) in wrapped.into_iter().skip(start).take(height).enumerate() {
            let row = Rect::new(area.x, area.y + i as u16, area.width, 1);
            frame.render_widget(Paragraph::new(line), row);
        }
    }
    pub fn key(&mut self, key: KeyEvent, entries: &[pb::McpServer]) -> Outcome {
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('c' | 'm'))
        {
            return Outcome::Close;
        }
        match key.code {
            KeyCode::Char('q') => return Outcome::Close,
            KeyCode::Esc | KeyCode::Left | KeyCode::Char('h') if self.tool.is_some() => {
                self.tool = None;
                self.scroll.set(0);
            }
            KeyCode::Up
            | KeyCode::Char('k')
            | KeyCode::Down
            | KeyCode::Char('j')
            | KeyCode::PageUp
            | KeyCode::PageDown
                if self.tool.is_some() =>
            {
                let step = if matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) {
                    10
                } else {
                    1
                };
                let at = self.scroll.get();
                self.scroll.set(
                    if matches!(
                        key.code,
                        KeyCode::Down | KeyCode::Char('j') | KeyCode::PageDown
                    ) {
                        (at + step).min(self.max_scroll.get())
                    } else {
                        at.saturating_sub(step)
                    },
                );
            }
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') if self.tool.is_some() => {}
            KeyCode::Esc | KeyCode::Left | KeyCode::Char('h') => {
                if !self.detail {
                    return Outcome::Close;
                }
                self.tools_offset.set(0);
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
                    if let Some(entry) = self.entry(entries) {
                        let actions = actions(entry);
                        if let Some((_, action)) = actions.get(self.cursor) {
                            let outcome = Outcome::Action(Box::new(entry.clone()), action.clone());
                            self.notice = None;
                            return outcome;
                        }
                        let tool = self.cursor - actions.len();
                        if tool < entry.catalog.len() {
                            self.tool = Some(tool);
                            self.scroll.set(0);
                        }
                    }
                } else if self.entry(entries).is_some() {
                    self.detail = true;
                    self.cursor = 0;
                    self.tools_offset.set(0);
                }
            }
            _ => {}
        }
        Outcome::Stay
    }
}

fn state_style(entry: &pb::McpServer) -> Style {
    Style::default().fg(match known(entry) {
        S::MCP_SERVER_STATE_READY => Color::Green,
        S::MCP_SERVER_STATE_DEGRADED => Color::Red,
        S::MCP_SERVER_STATE_AUTHORIZATION_REQUIRED => Color::Yellow,
        S::MCP_SERVER_STATE_UNSPECIFIED
        | S::MCP_SERVER_STATE_APPLYING
        | S::MCP_SERVER_STATE_AUTHORIZING => panel::ACCENT,
        S::MCP_SERVER_STATE_DISABLED => Color::DarkGray,
    })
}

fn tools_table(
    frame: &mut Frame,
    area: Rect,
    entry: &pb::McpServer,
    selected: Option<usize>,
    offset: &Cell<usize>,
) {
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
    panel::table_at(frame, area, &columns, rows, selected, offset);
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
    use pb::McpAction as A;
    fn entry(id: &str, state: S, detail: &str) -> pb::McpServer {
        pb::McpServer {
            id: id.into(),
            generation: 4,
            state: state.into(),
            detail: detail.into(),
            transport: "HTTP".into(),
            endpoint: Some("https://example.com/mcp".into()),
            config_location: "/home/test/.bruh/config.yaml".into(),
            tools: 0,
            catalog: Vec::new(),
            authenticated: false,
            ..Default::default()
        }
    }
    fn key(panel: &mut Panel, code: KeyCode, entries: &[pb::McpServer]) -> Outcome {
        panel.key(KeyEvent::new(code, KeyModifiers::NONE), entries)
    }
    fn text(panel: &Panel, entries: &[pb::McpServer]) -> String {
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
            entry("docs", S::MCP_SERVER_STATE_READY, ""),
            entry("weather", S::MCP_SERVER_STATE_READY, ""),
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
            entry("docs", S::MCP_SERVER_STATE_READY, ""),
            entry(
                "weather",
                S::MCP_SERVER_STATE_AUTHORIZATION_REQUIRED,
                "Login needed",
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
            matches!(key(&mut panel, KeyCode::Enter, &entries), Outcome::Action(entry, Choice::Run(A::MCP_ACTION_AUTHENTICATE)) if entry.id == "weather" && entry.generation == 4)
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
    fn with_tools(count: usize) -> pb::McpServer {
        let mut entry = entry("docs", S::MCP_SERVER_STATE_READY, "");
        entry.tools = count as u32;
        entry.catalog = (0..count)
            .map(|i| pb::McpTool {
                name: format!("tool-{i}"),
                description: format!("does thing {i}\nsecond line"),
                input_schema: "{}".into(),
                output_schema: None,
                ..Default::default()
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
        idle[0].state = S::MCP_SERVER_STATE_DISABLED.into();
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
        assert_eq!(panel.tool, Some(59));
        key(&mut panel, KeyCode::Esc, &entries);
        assert_eq!(panel.tool, None);
        for _ in 0..100 {
            key(&mut panel, KeyCode::Up, &entries);
        }
        assert!(matches!(
            key(&mut panel, KeyCode::Enter, &entries),
            Outcome::Action(_, Choice::Run(A::MCP_ACTION_RECONNECT))
        ));
    }
    fn table_rows(screen: &str) -> (Vec<usize>, Option<usize>) {
        let mut shown = Vec::new();
        let mut selected = None;
        for line in screen.lines() {
            if let Some(at) = line.find("tool-") {
                let n: usize = line[at + 5..]
                    .chars()
                    .take_while(char::is_ascii_digit)
                    .collect::<String>()
                    .parse()
                    .unwrap();
                shown.push(n);
                if line.contains('❯') {
                    selected = Some(n);
                }
            }
        }
        (shown, selected)
    }
    #[test]
    fn the_tools_window_scrolls_only_when_the_selection_leaves_it() {
        let entries = [with_tools(64)];
        let mut panel = Panel::default();
        panel.sync(&entries);
        key(&mut panel, KeyCode::Enter, &entries);
        let (first_window, selected) = table_rows(&text(&panel, &entries));
        assert_eq!(selected, None);
        let visible = first_window.len();
        assert!(visible > 3 && visible < 64);
        let mut previous = first_window;
        let down = 2 + 63_usize;
        let steps = (1..=down)
            .map(|cursor| (KeyCode::Down, cursor))
            .chain((0..down).rev().map(|cursor| (KeyCode::Up, cursor)));
        for (code, cursor) in steps {
            key(&mut panel, code, &entries);
            let (shown, selected) = table_rows(&text(&panel, &entries));
            assert_eq!(selected, cursor.checked_sub(2));
            assert_eq!(shown.len(), visible);
            let Some(selected) = selected else {
                assert_eq!(shown, previous);
                continue;
            };
            assert!(shown.contains(&selected));
            if previous.contains(&selected) {
                assert_eq!(shown[0], previous[0], "scrolled with {selected} in view");
            } else {
                assert_eq!(shown[0].abs_diff(previous[0]), 1);
            }
            previous = shown;
        }
    }
    #[test]
    fn enter_on_a_tool_opens_its_schemas_and_escape_returns_to_the_table() {
        let mut entry = with_tools(3);
        entry.catalog[1].input_schema = "{\n  \"type\": \"object\"\n}".into();
        entry.catalog[1].output_schema = Some("{\n  \"type\": \"string\"\n}".into());
        let entries = [entry];
        let mut panel = Panel::default();
        panel.sync(&entries);
        key(&mut panel, KeyCode::Enter, &entries);
        for _ in 0..3 {
            key(&mut panel, KeyCode::Down, &entries);
        }
        key(&mut panel, KeyCode::Enter, &entries);
        let screen = text(&panel, &entries);
        assert!(screen.contains("docs · tool-1"));
        assert!(screen.contains("does thing 1"));
        assert!(screen.contains("second line"));
        assert!(screen.contains("Input schema"));
        assert!(screen.contains("  \"type\": \"object\""));
        assert!(screen.contains("Output schema"));
        assert!(screen.contains("  \"type\": \"string\""));
        assert!(matches!(
            key(&mut panel, KeyCode::Esc, &entries),
            Outcome::Stay
        ));
        assert!(text(&panel, &entries).contains("❯ tool-1"));
        key(&mut panel, KeyCode::Up, &entries);
        key(&mut panel, KeyCode::Enter, &entries);
        let screen = text(&panel, &entries);
        assert!(screen.contains("docs · tool-0"));
        assert!(screen.contains("Output schema  none declared"));
    }
    #[test]
    fn a_long_schema_scrolls_inside_the_tool_view() {
        let mut entry = with_tools(1);
        entry.catalog[0].input_schema = (0..80)
            .map(|i| format!("  \"field{i}\": 1,"))
            .collect::<Vec<_>>()
            .join("\n");
        let entries = [entry];
        let mut panel = Panel::default();
        panel.sync(&entries);
        key(&mut panel, KeyCode::Enter, &entries);
        key(&mut panel, KeyCode::Down, &entries);
        key(&mut panel, KeyCode::Down, &entries);
        key(&mut panel, KeyCode::Enter, &entries);
        assert!(text(&panel, &entries).contains("field0"));
        for _ in 0..200 {
            key(&mut panel, KeyCode::Char('j'), &entries);
        }
        let screen = text(&panel, &entries);
        assert!(!screen.contains("field0\""));
        assert!(screen.contains("field79"));
        key(&mut panel, KeyCode::PageUp, &entries);
        assert!(panel.scroll.get() < panel.max_scroll.get());
    }
    #[test]
    fn server_actions_follow_state_and_disabled_entries_can_be_enabled() {
        let mut panel = Panel::default();
        for (state, detail, expected) in [
            (S::MCP_SERVER_STATE_DISABLED, "", A::MCP_ACTION_ENABLE),
            (
                S::MCP_SERVER_STATE_DEGRADED,
                "offline",
                A::MCP_ACTION_RECONNECT,
            ),
            (
                S::MCP_SERVER_STATE_AUTHORIZING,
                "",
                A::MCP_ACTION_CANCEL_AUTHORIZATION,
            ),
        ] {
            let entries = [entry("weather", state, detail)];
            panel.sync(&entries);
            panel.detail = true;
            panel.cursor = 0;
            assert!(
                matches!(key(&mut panel, KeyCode::Enter, &entries), Outcome::Action(_, action) if action == Choice::Run(expected))
            );
        }
        let entries = [entry("weather", S::MCP_SERVER_STATE_READY, "")];
        panel.sync(&entries);
        key(&mut panel, KeyCode::Down, &entries);
        assert!(matches!(
            key(&mut panel, KeyCode::Enter, &entries),
            Outcome::Action(_, Choice::Run(A::MCP_ACTION_DISABLE))
        ));
    }
    #[test]
    fn hot_removal_returns_to_list_and_long_lists_keep_selection_visible() {
        let entries: Vec<_> = (0..64)
            .map(|i| entry(&format!("server-{i}"), S::MCP_SERVER_STATE_READY, ""))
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
