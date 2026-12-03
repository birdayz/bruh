//! Read-only delivery diagnostics. Never inserted into the conversation or
//! appended as a second rendering of queued user/agent messages.

use super::*;
use bruh_core::delivery::{Snapshot, State};
use ratatui::widgets::Paragraph;

fn lines(snapshot: &Snapshot) -> Vec<Line<'static>> {
    let mut rows = vec![view::note(&format!(
        "Owner {} · conversation {}",
        snapshot.owner, snapshot.generation
    ))];
    for wait in &snapshot.waits {
        rows.push(view::note(&format!("Waiting: {}", wait.label())));
    }
    rows.push(Line::raw(""));
    if snapshot.inputs.is_empty() {
        rows.push(view::note("No input delivery recorded in this runtime."));
    }
    for input in &snapshot.inputs {
        let operation = input
            .operation_id
            .map(|id| format!(" · task {id}"))
            .unwrap_or_default();
        let origin = match input.origin {
            Some(bruh_core::item::MessageOrigin::Agent) => "agent",
            Some(bruh_core::item::MessageOrigin::Runtime) => "runtime",
            Some(bruh_core::item::MessageOrigin::Compaction) => "compaction",
            None => "human",
        };
        rows.push(Line::raw(format!(
            "#{} · conversation {} · {origin}{operation}",
            input.id, input.generation
        )));
        rows.push(view::note(&snapshot.status(input)));
        // Once accepted, its body belongs solely in the transcript. Diagnostic
        // history retains identity and state, not a duplicate message bubble.
        if input.state == State::Queued {
            rows.extend(
                view::display_input(&input.preview)
                    .lines()
                    .map(|line| Line::raw(line.to_string())),
            );
        }
        rows.push(Line::raw(""));
    }
    rows
}

impl Ui {
    pub(super) fn delivery_snapshot(&self) -> Snapshot {
        self.viewing
            .as_ref()
            .and_then(|view| self.opts.agents.as_ref()?.delivery(&view.name))
            .unwrap_or_else(|| self.inbox.delivery())
    }

    pub(super) async fn show_delivery(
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
            let mut offset: usize = 0;
            let mut changes = self.opts.agents.as_ref().map(|agents| agents.subscribe());
            loop {
                let snapshot = self.delivery_snapshot();
                let name = self
                    .viewing
                    .as_ref()
                    .map_or("root", |view| view.name.as_str());
                paint_panel(&mut term, |frame| {
                    let area = panel::shell(
                        frame,
                        format!("Input delivery · {name}"),
                        "Runtime diagnostics · submitted is not read/understood · recent history retained",
                        panel::hints(&[("↑/↓", "scroll"), ("Esc/q", "close")]),
                    );
                    let text: Vec<_> = lines(&snapshot)
                        .into_iter()
                        .flat_map(|line| view::wrap_line(line, usize::from(area.width)))
                        .collect();
                    // Scroll physical rows, including wraps on narrow screens.
                    offset = offset.min(text.len().saturating_sub(usize::from(area.height)));
                    frame.render_widget(
                        Paragraph::new(
                            text.into_iter()
                                .skip(offset)
                                .take(usize::from(area.height))
                                .collect::<Vec<_>>(),
                        ),
                        area,
                    );
                })?;
                let event = tokio::select! {
                    wake = self.panel_wake(keys, width) => match wake? {
                        PanelWake::Terminal(event) => event,
                        PanelWake::Turn => continue,
                    },
                    Some(()) = agent_news(&mut changes) => continue,
                };
                let key = match event {
                    Some(Ok(TermEvent::Key(key))) if key.kind == KeyEventKind::Press => key,
                    Some(Ok(_)) => continue,
                    Some(Err(_)) | None => break,
                };
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q') => break,
                    KeyCode::Up | KeyCode::Char('k') => offset = offset.saturating_sub(1),
                    KeyCode::Down | KeyCode::Char('j') => offset = offset.saturating_add(1),
                    KeyCode::PageUp => offset = offset.saturating_sub(10),
                    KeyCode::PageDown => offset = offset.saturating_add(10),
                    KeyCode::Home => offset = 0,
                    KeyCode::End => offset = usize::MAX,
                    _ => {}
                }
            }
        }
        self.refit_with_keys(screen, keys).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delivery_history_labels_submission_without_duplicating_the_message() {
        assert!(matches!(Ui::command(":delivery"), Action::Delivery));
        let inbox = bruh_core::Inbox::new();
        inbox.push_user("only show this while queued");
        let mut snapshot = inbox.delivery();
        assert!(
            lines(&snapshot)
                .iter()
                .any(|line| line.to_string().contains("only show this"))
        );
        snapshot.inputs[0].state = State::Accepted;
        let accepted = lines(&snapshot)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(accepted.contains("awaiting provider submission"));
        assert!(!accepted.contains("only show this"));
        snapshot.inputs[0].state = State::Submitted;
        snapshot.inputs[0].request = Some(7);
        let submitted = lines(&snapshot)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(submitted.contains("request #7 (not a read receipt)"));
        assert!(!submitted.contains("only show this"));
    }
}
