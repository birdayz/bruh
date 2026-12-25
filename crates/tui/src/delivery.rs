//! Read-only delivery diagnostics. Never inserted into the conversation or
//! appended as a second rendering of queued user/agent messages.

use super::*;
use bruh_proto::pb;
use pb::delivery_input::State;
use ratatui::widgets::Paragraph;

fn lines(snapshot: &pb::Delivery) -> Vec<Line<'static>> {
    let mut rows = vec![view::note(&format!(
        "Owner {} · conversation {}",
        snapshot.owner, snapshot.generation
    ))];
    for wait in &snapshot.waits {
        rows.push(view::note(&format!("Waiting: {}", wait.label)));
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
        let origin = match input.origin.as_known() {
            Some(pb::message::Origin::ORIGIN_AGENT) => "agent",
            Some(pb::message::Origin::ORIGIN_RUNTIME) => "runtime",
            Some(pb::message::Origin::ORIGIN_COMPACTION) => "compaction",
            _ => "human",
        };
        rows.push(Line::raw(format!(
            "#{} · conversation {} · {origin}{operation}",
            input.id, input.generation
        )));
        rows.push(view::note(&input.status));
        // Once accepted, its body belongs solely in the transcript. Diagnostic
        // history retains identity and state, not a duplicate message bubble.
        if queued(input) {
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

/// Still waiting to be accepted into the conversation: a state this terminal
/// does not know reads as queued.
pub(super) fn queued(input: &pb::DeliveryInput) -> bool {
    !matches!(
        input.state.as_known(),
        Some(State::STATE_ACCEPTED | State::STATE_SUBMITTED | State::STATE_DISCARDED)
    )
}

impl Ui {
    pub(super) fn delivery_snapshot(&self) -> pb::Delivery {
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
        let mut snapshot = pb::Delivery {
            inputs: vec![pb::DeliveryInput {
                id: 1,
                preview: "only show this while queued".into(),
                state: State::STATE_QUEUED.into(),
                status: "queued for next safe boundary".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let queued = lines(&snapshot)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(queued.contains("only show this"), "{queued}");
        assert!(queued.contains("queued for next safe boundary"), "{queued}");
        snapshot.inputs[0].state = State::STATE_ACCEPTED.into();
        snapshot.inputs[0].status =
            "accepted into conversation · awaiting provider submission".into();
        let accepted = lines(&snapshot)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(accepted.contains("awaiting provider submission"));
        assert!(!accepted.contains("only show this"));
        snapshot.inputs[0].state = State::STATE_SUBMITTED.into();
        snapshot.inputs[0].request = Some(7);
        snapshot.inputs[0].status =
            "submitted to provider · request #7 (not a read receipt)".into();
        let submitted = lines(&snapshot)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(submitted.contains("request #7 (not a read receipt)"));
        assert!(!submitted.contains("only show this"));
    }
}
