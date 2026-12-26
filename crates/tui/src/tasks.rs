//! The root's background tasks, full screen: what each was started with, how
//! it is doing, and for how long. Read-only: collecting a result and
//! cancelling stay with the model and its tasks tool.

use super::*;
use bruh_proto::pb::{TaskInfo as Listing, TaskStateKind as State};
use ratatui::style::{Color, Modifier, Style};
use view::Places;

/// A task's state as the terminal reads it: one this terminal does not know,
/// or none, reads as failed.
pub(crate) fn state_kind(known: Option<State>) -> State {
    match known {
        Some(state @ (State::Queued | State::Running | State::Finished | State::Cancelled)) => {
            state
        }
        _ => State::Failed,
    }
}

/// A finished task's result: the update's own, timed as the task was when it
/// carries no time of its own; from an older host, only whether it failed and
/// its presentation.
pub(crate) fn result(update: &bruh_proto::pb::TaskUpdate) -> Option<bruh_proto::pb::ToolResult> {
    let mut result = match update.result.as_option() {
        Some(result) => result.clone(),
        None if update.has_result => bruh_proto::pb::ToolResult {
            is_error: update.is_error,
            presentation_json: update.presentation_json.clone(),
            ..Default::default()
        },
        None => return None,
    };
    result.id = update.id.to_string();
    result.elapsed_ms = result.elapsed_ms.or(update.elapsed_ms);
    Some(result)
}

pub(crate) fn open(task: &Listing) -> bool {
    matches!(
        state_kind(task.state.as_known()),
        State::Queued | State::Running
    )
}

fn elapsed(task: &Listing) -> Duration {
    Duration::from_millis(task.elapsed_ms)
}

/// A glyph and a word for a task's state, coloured by how it went. A finished
/// task whose result nobody has collected yet says `ready`, as the status bar
/// counts it.
fn state(task: &Listing, tick: usize) -> (&'static str, &'static str, Style) {
    match state_kind(task.state.as_known()) {
        State::Queued => ("·", "queued", view::dim()),
        State::Running => (
            view::SPINNER[tick % view::SPINNER.len()],
            "running",
            Style::default().fg(view::TOOL),
        ),
        State::Finished if task.ready => (
            "✓",
            "ready",
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ),
        State::Finished => ("✓", "finished", Style::default().fg(Color::Green)),
        State::Cancelled => ("⊘", "cancelled", view::dim()),
        _ => ("✗", "failed", Style::default().fg(view::ERROR)),
    }
}

fn state_cell(task: &Listing, tick: usize) -> Line<'static> {
    let (glyph, word, style) = state(task, tick);
    Line::styled(format!("{glyph} {word}"), style)
}

/// What it was started with, on one line: a command as typed, a script's
/// first line, or whichever arguments say most.
fn command(task: &Listing, places: &Places) -> String {
    if task.tool == "script"
        && let Ok(args) = serde_json::from_str::<serde_json::Value>(&task.args)
        && let Some(source) = args.get("source").and_then(|s| s.as_str())
    {
        let lines = source.lines().count();
        let first = source
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or_default();
        let plural = if lines == 1 { "" } else { "s" };
        return format!("{lines} line{plural} · {first}");
    }
    view::summarize(&task.tool, &task.args, places)
}

fn literal(text: &str, style: Style) -> impl Iterator<Item = Line<'static>> {
    view::display_input(text)
        .split('\n')
        .map(|line| Line::styled(line.to_owned(), style))
        .collect::<Vec<_>>()
        .into_iter()
}

/// Everything about one task, unwrapped: its command or source whole, then
/// any other arguments, then where its result went.
fn detail(task: &Listing) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    match serde_json::from_str::<serde_json::Value>(&task.args) {
        Ok(serde_json::Value::Object(fields)) => {
            let main = ["command", "source"]
                .into_iter()
                .find_map(|key| Some((key, fields.get(key)?.as_str()?)));
            if let Some((key, text)) = main {
                let heading = if key == "source" { "Source" } else { "Command" };
                lines.push(Line::styled(heading, panel::title()));
                lines.extend(literal(text, Style::default()));
                lines.push(Line::default());
            }
            let rest: Vec<_> = fields
                .iter()
                .filter(|(key, _)| main.is_none_or(|(main, _)| main != key.as_str()))
                .collect();
            if !rest.is_empty() {
                let heading = if main.is_some() {
                    "Options"
                } else {
                    "Arguments"
                };
                lines.push(Line::styled(heading, panel::title()));
                for (key, value) in rest {
                    let value = match value {
                        serde_json::Value::String(text) => text.clone(),
                        other => serde_json::to_string_pretty(other).unwrap_or_default(),
                    };
                    let mut values = literal(&value, Style::default());
                    let mut first = vec![Span::styled(format!("{key}: "), view::dim())];
                    first.extend(values.next().map(|line| line.spans).unwrap_or_default());
                    lines.push(Line::from(first));
                    lines.extend(values.map(|line| {
                        let mut spans = vec![Span::raw("  ")];
                        spans.extend(line.spans);
                        Line::from(spans)
                    }));
                }
                lines.push(Line::default());
            }
            if main.is_none() && fields.is_empty() {
                lines.push(view::note("(no arguments)"));
                lines.push(Line::default());
            }
        }
        _ => {
            lines.push(Line::styled("Arguments", panel::title()));
            lines.extend(literal(&task.args, Style::default()));
            lines.push(Line::default());
        }
    }
    let output = format!("task {} · {}", task.id, task.tool);
    match state_kind(task.state.as_known()) {
        State::Queued => lines.push(view::note("Waiting for a free slot to start.")),
        State::Running => {}
        State::Cancelled => lines.push(view::note("Cancelled: it has no result.")),
        _ if task.ready => lines.push(view::note(&format!(
            "Its result waits for the model to collect it. Ctrl-R shows it, as “{output}”."
        ))),
        _ => lines.push(view::note(&format!(
            "Collected. Ctrl-R shows its result, as “{output}”."
        ))),
    }
    lines
}

pub(super) enum Outcome {
    Stay,
    Close,
}

#[derive(Default)]
pub(super) struct Panel {
    /// The selected task, by id, so it keeps its row while others start.
    selected: Option<u64>,
    /// The selected task shown whole, scrolled this many rows down.
    detail: Option<usize>,
}

impl Panel {
    fn cursor(&self, tasks: &[Listing]) -> usize {
        self.selected
            .and_then(|id| tasks.iter().position(|task| task.id == id))
            .unwrap_or(0)
    }

    /// `tasks` newest first. Returns the rows a page scrolls.
    pub fn draw(
        &mut self,
        frame: &mut ratatui::Frame,
        tasks: &[Listing],
        omitted: usize,
        places: &Places,
        tick: usize,
    ) -> usize {
        let cursor = self.cursor(tasks);
        self.selected = tasks.get(cursor).map(|task| task.id);
        match (self.detail, tasks.get(cursor)) {
            (Some(offset), Some(task)) => self.draw_detail(frame, task, offset),
            _ => {
                self.detail = None;
                self.draw_list(frame, tasks, omitted, places, tick, cursor);
                1
            }
        }
    }

    fn draw_list(
        &self,
        frame: &mut ratatui::Frame,
        tasks: &[Listing],
        omitted: usize,
        places: &Places,
        tick: usize,
        cursor: usize,
    ) {
        let running = tasks.iter().filter(|task| open(task)).count();
        let ready = tasks.iter().filter(|task| task.ready).count();
        let mut subtitle = if tasks.is_empty() {
            "none in this session · the model starts them with background: true".to_string()
        } else {
            format!(
                "{running} running · {ready} ready · {} in all · newest first",
                tasks.len() + omitted
            )
        };
        if omitted > 0 {
            subtitle.push_str(&format!(" · {omitted} older not shown"));
        }
        let mut hints = vec![("↑↓/jk", "move")];
        if !tasks.is_empty() {
            hints.push(("Enter", "details"));
        }
        hints.push(("Esc/q/Ctrl-B", "close"));
        let area = panel::shell(
            frame,
            "Background tasks",
            panel::fit(&subtitle, frame.area().width),
            panel::hints(&hints),
        );
        if tasks.is_empty() {
            frame.render_widget(Paragraph::new(view::note("No background tasks yet.")), area);
            return;
        }
        // The selection marker and the spaces between columns.
        let width = area.width.saturating_sub(10);
        let columns = if width >= 80 {
            vec![
                ("TASK", 6),
                ("STATE", 11),
                ("TIME", 8),
                ("TOOL", 10),
                ("COMMAND", width - 35),
            ]
        } else if width >= 40 {
            vec![("STATE", 11), ("TIME", 8), ("COMMAND", width - 19)]
        } else {
            vec![("STATE", 11), ("COMMAND", width.saturating_sub(11))]
        };
        let rows = tasks
            .iter()
            .map(|task| {
                let cells = [
                    Line::raw(format!("{}", task.id)),
                    state_cell(task, tick),
                    Line::styled(bruh_core::fmt::tool_duration(elapsed(task)), view::dim()),
                    Line::styled(task.tool.clone(), Style::default().fg(view::TOOL)),
                    Line::raw(command(task, places)),
                ];
                cells
                    .into_iter()
                    .enumerate()
                    .filter(|(column, _)| match columns.len() {
                        5 => true,
                        3 => matches!(column, 1 | 2 | 4),
                        _ => matches!(column, 1 | 4),
                    })
                    .map(|(_, cell)| cell)
                    .collect()
            })
            .collect();
        // Under the table, the selected task's command, as much as fits.
        let footer = if area.height >= 12 { 4 } else { 0 };
        let mut table = area;
        table.height = table.height.saturating_sub(footer);
        panel::table(frame, table, &columns, rows, cursor);
        if footer > 0
            && let Some(task) = tasks.get(cursor)
        {
            let full = format!("{} {}", task.tool, command_text(task, places));
            let lines: Vec<_> = view::wrap_line(
                Line::styled(view::display_input(&full), view::dim()),
                usize::from(area.width).max(1),
            )
            .into_iter()
            .take(usize::from(footer) - 1)
            .collect();
            frame.render_widget(
                Paragraph::new(lines),
                Rect::new(area.x, table.bottom() + 1, area.width, footer - 1),
            );
        }
    }

    fn draw_detail(&mut self, frame: &mut ratatui::Frame, task: &Listing, offset: usize) -> usize {
        let mut subtitle = format!(
            "{} · {}",
            state(task, 0).1,
            bruh_core::fmt::tool_duration(elapsed(task))
        );
        if open(task) {
            subtitle.push_str(" so far");
        }
        let area = panel::shell(
            frame,
            format!("Task {} · {}", task.id, task.tool),
            panel::fit(&subtitle, frame.area().width),
            panel::hints(&[
                ("↑/↓ PgUp/PgDn", "scroll"),
                ("Esc/←", "back"),
                ("q/Ctrl-B", "close"),
            ]),
        );
        let text: Vec<_> = detail(task)
            .into_iter()
            .flat_map(|line| view::wrap_line(line, usize::from(area.width).max(1)))
            .collect();
        let height = usize::from(area.height);
        let offset = offset.min(text.len().saturating_sub(height));
        self.detail = Some(offset);
        frame.render_widget(
            Paragraph::new(
                text.into_iter()
                    .skip(offset)
                    .take(height)
                    .collect::<Vec<_>>(),
            ),
            area,
        );
        height.max(1)
    }

    /// `tasks` newest first, as drawn; `page` from the last draw.
    pub fn key(&mut self, key: KeyEvent, tasks: &[Listing], page: usize) -> Outcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && matches!(key.code, KeyCode::Char('b' | 'c')) || key.code == KeyCode::Char('q') {
            return Outcome::Close;
        }
        if let Some(offset) = self.detail.as_mut() {
            match key.code {
                KeyCode::Esc | KeyCode::Left | KeyCode::Char('h') => self.detail = None,
                KeyCode::Up | KeyCode::Char('k') => *offset = offset.saturating_sub(1),
                KeyCode::Down | KeyCode::Char('j') => *offset = offset.saturating_add(1),
                KeyCode::PageUp => *offset = offset.saturating_sub(page),
                KeyCode::PageDown => *offset = offset.saturating_add(page),
                KeyCode::Home => *offset = 0,
                KeyCode::End => *offset = usize::MAX,
                _ => {}
            }
            return Outcome::Stay;
        }
        let cursor = self.cursor(tasks);
        let select = |at: usize| tasks.get(at).map(|task| task.id);
        match key.code {
            KeyCode::Esc | KeyCode::Left | KeyCode::Char('h') => return Outcome::Close,
            KeyCode::Up | KeyCode::Char('k') => {
                self.selected = select(cursor.saturating_sub(1));
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.selected = select((cursor + 1).min(tasks.len().saturating_sub(1)));
            }
            KeyCode::Home => self.selected = select(0),
            KeyCode::End => self.selected = select(tasks.len().saturating_sub(1)),
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') if !tasks.is_empty() => {
                self.selected = select(cursor);
                self.detail = Some(0);
            }
            _ => {}
        }
        Outcome::Stay
    }
}

/// The command whole, for the line under the table: a script's source with
/// its lines run together, other arguments as the column shows them.
fn command_text(task: &Listing, places: &Places) -> String {
    match serde_json::from_str::<serde_json::Value>(&task.args) {
        Ok(args) => match args
            .get("command")
            .or_else(|| args.get("source"))
            .and_then(|text| text.as_str())
        {
            Some(text) => text.split_whitespace().collect::<Vec<_>>().join(" "),
            None => command(task, places),
        },
        Err(_) => task.args.clone(),
    }
}

impl Ui {
    pub(super) async fn show_tasks(
        &mut self,
        screen: &mut dyn Screen,
        keys: &mut Keys,
    ) -> Result<()> {
        {
            let width = screen.width().max(1);
            let _alt = AltScreen::enter(screen)?;
            let mut term = Terminal::with_options(
                CrosstermBackend::new(std::io::stdout()),
                TerminalOptions {
                    viewport: Viewport::Fullscreen,
                },
            )?;
            let mut panel = Panel::default();
            let mut changes = self.tasks.subscribe_tally();
            loop {
                let list = self.tasks.list();
                let mut tasks = list.tasks;
                tasks.reverse();
                let omitted = usize::try_from(list.omitted).unwrap_or(usize::MAX);
                let tick = agents::spinner_frame();
                let mut page = 1;
                paint_panel(&mut term, |frame| {
                    page = panel.draw(frame, &tasks, omitted, &self.places, tick);
                })?;
                let ticking = tasks.iter().any(open);
                let event = tokio::select! {
                    wake = self.panel_wake(keys, width) => match wake? {
                        PanelWake::Terminal(event) => event,
                        // The session may be another now, with its own table.
                        PanelWake::Turn => {
                            changes = self.tasks.subscribe_tally();
                            continue;
                        }
                    },
                    Ok(()) = changes.changed() => continue,
                    _ = tokio::time::sleep(SPINNER_FRAME), if ticking => continue,
                };
                let key = match event {
                    Some(Ok(TermEvent::Key(key))) if key.kind == KeyEventKind::Press => key,
                    Some(Ok(_)) => continue,
                    Some(Err(_)) | None => break,
                };
                if let Outcome::Close = panel.key(key, &tasks, page) {
                    break;
                }
            }
        }
        self.refit_with_keys(screen, keys).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    fn task(id: u64, tool: &str, args: serde_json::Value, state: State, ready: bool) -> Listing {
        Listing {
            id,
            tool: tool.into(),
            args: args.to_string(),
            state: state.into(),
            elapsed_ms: id * 61_000,
            ready,
            ..Default::default()
        }
    }

    /// Newest first, as the panel is handed them.
    fn tasks() -> Vec<Listing> {
        vec![
            task(
                4,
                "script",
                serde_json::json!({"source": "\nconst r = await bash('make');\nreturn r;", "background": true}),
                State::Running,
                false,
            ),
            task(
                3,
                "bash",
                serde_json::json!({"command": "cargo build --release", "background": true}),
                State::Finished,
                true,
            ),
            task(
                2,
                "bash",
                serde_json::json!({"command": "false"}),
                State::Failed,
                false,
            ),
            task(
                1,
                "bash",
                serde_json::json!({"command": "npm run dev", "background": true, "timeout_ms": 3_600_000}),
                State::Cancelled,
                false,
            ),
        ]
    }

    fn draw(panel: &mut Panel, tasks: &[Listing], width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| {
                panel.draw(frame, tasks, 0, &Places::default(), 0);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn the_list_says_what_each_task_runs_and_how_it_is_doing() {
        let mut panel = Panel::default();
        let text = draw(&mut panel, &tasks(), 120, 24);
        assert!(text.contains("Background tasks"), "{text}");
        assert!(text.contains("1 running · 1 ready · 4 in all"), "{text}");
        for expected in [
            "running",
            "ready",
            "failed",
            "cancelled",
            "cargo build --release",
            "npm run dev",
            "3 lines · const r = await bash('make');",
            "4m04s",
        ] {
            assert!(text.contains(expected), "{expected} missing:\n{text}");
        }
        // The selected task is the newest, its source under the table.
        assert!(text.contains("❯"), "{text}");
        assert!(
            text.contains("script const r = await bash('make'); return r;"),
            "{text}"
        );
    }

    #[test]
    fn the_panel_survives_tiny_terminals_and_says_when_there_is_nothing() {
        let mut panel = Panel::default();
        for (width, height) in [(1, 1), (12, 4), (30, 8), (60, 12), (200, 50)] {
            draw(&mut panel, &tasks(), width, height);
            draw(&mut panel, &[], width, height);
        }
        let empty = draw(&mut panel, &[], 80, 24);
        assert!(empty.contains("No background tasks yet."), "{empty}");
        assert!(empty.contains("background: true"), "{empty}");
        assert!(!empty.contains("Enter"), "{empty}");
    }

    #[test]
    fn a_task_opens_whole_with_its_options_and_where_its_result_went() {
        let tasks = tasks();
        let mut panel = Panel::default();
        draw(&mut panel, &tasks, 100, 30);
        for _ in 0..3 {
            assert!(matches!(
                panel.key(KeyCode::Down.into(), &tasks, 1),
                Outcome::Stay
            ));
        }
        assert!(matches!(
            panel.key(KeyCode::Enter.into(), &tasks, 1),
            Outcome::Stay
        ));
        let text = draw(&mut panel, &tasks, 100, 30);
        assert!(text.contains("Task 1 · bash"), "{text}");
        assert!(text.contains("cancelled · 1m01s"), "{text}");
        assert!(text.contains("Command"), "{text}");
        assert!(text.contains("npm run dev"), "{text}");
        assert!(text.contains("Options"), "{text}");
        assert!(text.contains("timeout_ms: 3600000"), "{text}");
        assert!(text.contains("Cancelled: it has no result."), "{text}");

        // Back to the list, still on the same task, then to a ready one.
        assert!(matches!(
            panel.key(KeyCode::Esc.into(), &tasks, 1),
            Outcome::Stay
        ));
        assert!(draw(&mut panel, &tasks, 100, 30).contains("Background tasks"));
        panel.key(KeyCode::Char('k').into(), &tasks, 1);
        panel.key(KeyCode::Char('k').into(), &tasks, 1);
        panel.key(KeyCode::Char('l').into(), &tasks, 1);
        let text = draw(&mut panel, &tasks, 100, 30);
        assert!(text.contains("Task 3 · bash"), "{text}");
        assert!(text.contains("waits for the model to collect it"), "{text}");
        assert!(text.contains("“task 3 · bash”"), "{text}");

        // The selection follows the task, not the row, as newer ones start.
        let mut more = tasks.clone();
        more.insert(
            0,
            task(
                5,
                "bash",
                serde_json::json!({"command": "sleep 9"}),
                State::Queued,
                false,
            ),
        );
        let text = draw(&mut panel, &more, 100, 30);
        assert!(text.contains("Task 3 · bash"), "{text}");
    }

    #[test]
    fn scripts_show_their_source_and_anything_else_its_arguments() {
        let script = &tasks()[0];
        let text: Vec<_> = detail(script).iter().map(ToString::to_string).collect();
        assert_eq!(text[0], "Source");
        assert!(
            text.contains(&"const r = await bash('make');".to_string()),
            "{text:?}"
        );
        assert!(text.contains(&"background: true".to_string()), "{text:?}");
        // Clipped on the way to an attached terminal, it is no longer JSON.
        let mut clipped = task(9, "bash", serde_json::json!({}), State::Running, false);
        clipped.args = "{\"command\":\"echo \u{1b}[31m…".into();
        let text: Vec<_> = detail(&clipped).iter().map(ToString::to_string).collect();
        assert_eq!(text[0], "Arguments");
        assert!(!text.concat().contains('\u{1b}'), "{text:?}");
        let other = task(
            8,
            "browser",
            serde_json::json!({"action": "open"}),
            State::Queued,
            false,
        );
        let text: Vec<_> = detail(&other).iter().map(ToString::to_string).collect();
        assert_eq!(
            text[..2],
            ["Arguments".to_string(), "action: open".to_string()]
        );
        assert!(text.concat().contains("free slot"), "{text:?}");
    }

    #[test]
    fn ctrl_b_and_tasks_open_it_and_close_it_without_touching_the_draft() {
        let mut ui = crate::tests::ui(false);
        ui.input.insert_str("keep this draft");
        let toggle = KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert!(matches!(ui.key(toggle), Action::Tasks));
        assert_eq!(ui.input.text(), "keep this draft");
        assert!(matches!(Ui::command(":tasks"), Action::Tasks));
        assert!(ui.inbox.is_empty());

        let tasks = tasks();
        for key in [
            toggle,
            KeyCode::Char('q').into(),
            KeyCode::Esc.into(),
            KeyCode::Char('h').into(),
        ] {
            assert!(matches!(
                Panel::default().key(key, &tasks, 1),
                Outcome::Close
            ));
        }
        let mut panel = Panel::default();
        panel.key(KeyCode::Enter.into(), &tasks, 1);
        // In a task, Esc goes back to the list; q and Ctrl-B still close.
        assert!(matches!(
            panel.key(KeyCode::Esc.into(), &tasks, 1),
            Outcome::Stay
        ));
        panel.key(KeyCode::Enter.into(), &tasks, 1);
        assert!(matches!(
            panel.key(KeyCode::Char('q').into(), &tasks, 1),
            Outcome::Close
        ));
        assert!(matches!(panel.key(toggle, &tasks, 1), Outcome::Close));
        // Nothing to open in an empty list.
        let mut empty = Panel::default();
        empty.key(KeyCode::Enter.into(), &[], 1);
        assert!(empty.detail.is_none());
    }

    /// A finished task's result is the update's typed one, whatever legacy
    /// annotation sits beside it; an older host sends only the legacy fields,
    /// which are read then: whether it failed, its presentation and its time.
    #[test]
    fn task_results_use_legacy_fields_only_when_the_typed_result_is_absent() {
        use bruh_core::tool::{Diff, Done, ToolPresentation};
        let tasks = bruh_core::task::Tasks::new();
        let mut expected = Done::err("exit 7");
        expected.elapsed = Some(Duration::from_millis(456));
        expected.presentation = Some(ToolPresentation::Diff(Diff {
            added: 1,
            removed: 0,
            lines: vec![],
            path: None,
        }));
        let event = bruh_core::Event::Task {
            id: 12,
            tool: "bash".into(),
            state: bruh_core::task::State::Failed,
            result: Some(Box::new(expected.clone())),
        };
        let original =
            bruh_web::proto_conv::task_update_to_proto(&event, &tasks.activity()).unwrap();

        let mut update = original.clone();
        update.has_result = false;
        update.is_error = false;
        update.presentation_json = Some("invalid legacy annotation".into());
        update.elapsed_ms = None;
        let read = result(&update).unwrap();
        assert_eq!(read.id, "12");
        assert_eq!(read.output, "exit 7");
        assert!(read.is_error);
        assert_eq!(crate::result::presentation(&read), expected.presentation);
        assert_eq!(crate::result::elapsed(&read), expected.elapsed);

        let mut legacy = original;
        legacy.result = Default::default();
        let read = result(&legacy).unwrap();
        assert_eq!(read.id, "12");
        assert!(read.output.is_empty());
        assert!(read.is_error);
        assert_eq!(crate::result::presentation(&read), expected.presentation);
        assert_eq!(crate::result::elapsed(&read), expected.elapsed);
        legacy.has_result = false;
        assert!(result(&legacy).is_none());
    }
}
