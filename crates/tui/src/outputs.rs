//! Full retained tool text, kept off the append-only primary screen.
use super::*;
use ratatui::style::Style;

pub(crate) struct Output {
    pub name: String,
    pub args: String,
    pub text: String,
    pub is_error: bool,
    /// A finished script's presentation, for its detail view (Ctrl-O).
    pub script: Option<Arc<crate::scripts::ScriptRun>>,
}

impl Output {
    fn lines(&self, width: usize) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        if !self.args.is_empty() {
            lines.push(Line::styled("Arguments", panel::title()));
            lines.extend(literal(&self.args, Style::default()));
            lines.push(Line::default());
        }
        lines.push(Line::styled(
            if self.is_error { "Error" } else { "Result" },
            panel::title(),
        ));
        let style = if self.is_error {
            Style::default().fg(view::ERROR)
        } else {
            Style::default()
        };
        if self.text.is_empty() {
            lines.push(view::note("(no output)"));
        } else {
            lines.extend(literal(&self.text, style));
        }
        lines
            .into_iter()
            .flat_map(|line| view::wrap_line(line, width))
            .collect()
    }
}

fn literal(text: &str, style: Style) -> Vec<Line<'static>> {
    view::display_input(text)
        .split('\n')
        .map(|line| Line::styled(line.to_owned(), style))
        .collect()
}

pub(crate) struct Viewer {
    selected: usize,
    offset: usize,
    source: Option<Arc<Output>>,
    width: usize,
    rows: Vec<Line<'static>>,
}

impl Default for Viewer {
    fn default() -> Self {
        Self {
            selected: usize::MAX,
            offset: 0,
            source: None,
            width: 0,
            rows: Vec::new(),
        }
    }
}

impl Viewer {
    pub(crate) fn render(&mut self, frame: &mut ratatui::Frame, outputs: &[Arc<Output>]) -> usize {
        self.selected = self.selected.min(outputs.len().saturating_sub(1));
        let output = outputs.get(self.selected);
        let subtitle = output.map_or_else(String::new, |output| {
            format!(
                "{} / {} · {}",
                self.selected + 1,
                outputs.len(),
                panel::fit(&output.name, frame.area().width)
            )
        });
        let area = panel::shell(
            frame,
            "Tool outputs",
            subtitle,
            panel::hints(&[
                ("←/→", "result"),
                ("↑/↓ PgUp/PgDn", "scroll"),
                ("Esc/q/Ctrl-R", "close"),
            ]),
        );
        let same = match (&self.source, output) {
            (Some(old), Some(new)) => Arc::ptr_eq(old, new),
            (None, None) => true,
            _ => false,
        };
        let width = usize::from(area.width).max(1);
        // Reflow only on a resize or selection change, not on every key or
        // model event. Replaced histories cannot reuse a stale cached result.
        if !same || self.width != width {
            if !same {
                self.offset = 0;
            }
            self.rows = output.map_or_else(
                || vec![view::note("No completed tool outputs.")],
                |output| output.lines(width),
            );
            self.source = output.cloned();
            self.width = width;
        }
        let height = usize::from(area.height);
        self.offset = self.offset.min(self.rows.len().saturating_sub(height));
        frame.render_widget(
            Paragraph::new(
                self.rows
                    .iter()
                    .skip(self.offset)
                    .take(height)
                    .cloned()
                    .collect::<Vec<_>>(),
            ),
            area,
        );
        height.max(1)
    }

    /// Returns true when the panel should close. Never edits the composer.
    pub(crate) fn key(&mut self, key: KeyEvent, page: usize, count: usize) -> bool {
        if matches!(key.code, KeyCode::Esc | KeyCode::Char('q'))
            || (key.modifiers.contains(KeyModifiers::CONTROL)
                && matches!(key.code, KeyCode::Char('r' | 'c')))
        {
            return true;
        }
        match key.code {
            KeyCode::Left => self.selected = self.selected.saturating_sub(1),
            KeyCode::Right => {
                self.selected = self.selected.saturating_add(1).min(count.saturating_sub(1));
            }
            KeyCode::Up | KeyCode::Char('k') => self.offset = self.offset.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => self.offset = self.offset.saturating_add(1),
            KeyCode::PageUp => self.offset = self.offset.saturating_sub(page),
            KeyCode::PageDown => self.offset = self.offset.saturating_add(page),
            KeyCode::Home => self.offset = 0,
            KeyCode::End => self.offset = usize::MAX,
            _ => {}
        }
        false
    }
}

impl Ui {
    pub(super) fn viewed_outputs(&self) -> &[Arc<Output>] {
        &self
            .viewing
            .as_ref()
            .map_or(&self.tool_transcript, |view| &view.tools)
            .outputs
    }

    pub(super) async fn show_outputs(
        &mut self,
        screen: &mut dyn Screen,
        keys: &mut Keys,
    ) -> Result<()> {
        // History restored without being laid out still has its outputs.
        let mut earlier = self.transcript.take_outputs();
        if !earlier.is_empty() {
            earlier.append(&mut self.tool_transcript.outputs);
            self.tool_transcript.outputs = earlier;
        }
        {
            let width = screen.width().max(1);
            let _alt = AltScreen::enter(screen)?;
            let mut term = Terminal::with_options(
                CrosstermBackend::new(std::io::stdout()),
                TerminalOptions {
                    viewport: Viewport::Fullscreen,
                },
            )?;
            let mut viewer = Viewer::default();
            let mut changes = self.opts.agents.as_ref().map(|agents| agents.subscribe());
            self.refresh_view(width);
            loop {
                let mut page = 1;
                paint_panel(&mut term, |frame| {
                    page = viewer.render(frame, self.viewed_outputs());
                })?;
                let event = tokio::select! {
                    wake = self.panel_wake(keys, width) => match wake? {
                        PanelWake::Terminal(event) => event,
                        PanelWake::Turn => continue,
                    },
                    Some(()) = agent_news(&mut changes) => {
                        self.refresh_view(width);
                        continue;
                    }
                };
                let key = match event {
                    Some(Ok(TermEvent::Key(key))) if key.kind == KeyEventKind::Press => key,
                    Some(Ok(_)) => continue,
                    Some(Err(_)) | None => break,
                };
                if viewer.key(key, page, self.viewed_outputs().len()) {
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
    use crate::tests::{entries, entry};
    use bruh_core::Item;
    use bruh_core::tool::ToolRenderer;
    use ratatui::backend::TestBackend;

    fn output(text: &str) -> Arc<Output> {
        Arc::new(Output {
            name: "bash".into(),
            args: "{\"command\":\"echo result\"}".into(),
            text: text.into(),
            is_error: false,
            script: None,
        })
    }

    fn text(terminal: &Terminal<TestBackend>) -> String {
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    #[test]
    fn full_output_keeps_hidden_tail_arguments_and_sanitizes_controls() {
        let mut output = output(&format!("{}HIDDEN-TAIL\n\x1b[31m", "x".repeat(60_000)));
        Arc::get_mut(&mut output).unwrap().args = format!("{}ARG-TAIL", "a".repeat(1000));
        let rows = output.lines(40);
        let text = rows.iter().map(ToString::to_string).collect::<String>();
        assert!(text.contains("HIDDEN-TAIL"));
        assert!(text.contains("ARG-TAIL"));
        assert!(!text.contains('\x1b'));
        assert!(rows.iter().all(|row| row.width() <= 40));
        assert!(
            output.text.contains('\x1b'),
            "retained source must not be modified"
        );
    }

    #[test]
    fn viewer_selects_latest_scrolls_and_survives_resizes() {
        let outputs = vec![
            output("older"),
            output(&format!("{}TAIL", "row\n".repeat(200))),
        ];
        let mut viewer = Viewer::default();
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| {
                viewer.render(frame, &outputs);
            })
            .unwrap();
        assert_eq!(viewer.selected, 1);
        assert!(!text(&terminal).contains("TAIL"));
        viewer.key(KeyCode::End.into(), 10, outputs.len());
        terminal
            .draw(|frame| {
                viewer.render(frame, &outputs);
            })
            .unwrap();
        assert!(text(&terminal).contains("TAIL"));
        viewer.key(KeyCode::Left.into(), 10, outputs.len());
        terminal
            .draw(|frame| {
                viewer.render(frame, &outputs);
            })
            .unwrap();
        assert!(text(&terminal).contains("older"));
        assert_eq!(viewer.offset, 0);
        // Same index, different source: recovery/session replacement must not
        // show the old cached rows.
        let replacement = vec![output("replacement")];
        terminal
            .draw(|frame| {
                viewer.render(frame, &replacement);
            })
            .unwrap();
        assert!(text(&terminal).contains("replacement"));
        assert!(!text(&terminal).contains("older"));
        for (width, height) in [(1, 1), (12, 4), (120, 30)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal
                .draw(|frame| {
                    viewer.render(frame, &outputs);
                })
                .unwrap();
        }
        terminal
            .draw(|frame| {
                viewer.render(frame, &[]);
            })
            .unwrap();
        assert!(text(&terminal).contains("No completed tool outputs."));
    }

    fn result(text: &str) -> Item {
        Item::ToolResult {
            id: "call".into(),
            output: text.into(),
            is_error: false,
            presentation: None,
            output_kind: Default::default(),
            metadata: Default::default(),
            synthetic: None,
            elapsed: None,
            images: Vec::new(),
        }
    }

    #[test]
    fn live_restored_and_recovered_outputs_retain_raw_text_without_duplicates() {
        let mut ui = crate::tests::ui(false);
        let args = r#"{"command":"printf result"}"#;
        let text = format!("{}hidden-tail", "x".repeat(10_000));
        ui.fold_event(
            Event::ToolStart {
                id: "call".into(),
                name: "bash".into(),
                args: args.into(),
                of: 1,
            },
            80,
        )
        .unwrap();
        ui.fold_event(
            Event::ToolEnd {
                id: "call".into(),
                output: text.clone().into(),
                is_error: false,
                elapsed: None,
                presentation: None,
                output_kind: Default::default(),
                metadata: Default::default(),
            },
            80,
        )
        .unwrap();
        ui.fold_event(Event::Item(result(&text)), 80).unwrap();
        assert_eq!(ui.viewed_outputs().len(), 1);
        assert_eq!(ui.viewed_outputs()[0].text, text);
        assert_eq!(ui.viewed_outputs()[0].args, args);
        let items = vec![
            Item::ToolCall {
                id: "call".into(),
                name: "bash".into(),
                args: args.into(),
                opaque: None,
            },
            result(&text),
        ];
        let mut restored = crate::tests::ui(false);
        restored.emit_history(80, &entries(&items), 1, None);
        assert_eq!(restored.viewed_outputs().len(), 1);
        assert_eq!(restored.viewed_outputs()[0].text, text);
        assert_eq!(restored.viewed_outputs()[0].args, args);
        ui.recover(crate::tests::recovery(vec![result("replacement")]), 80)
            .unwrap();
        assert_eq!(ui.viewed_outputs().len(), 1);
        assert_eq!(ui.viewed_outputs()[0].text, "replacement");
        ui.recover(crate::tests::recovery(Vec::new()), 80).unwrap();
        assert!(ui.viewed_outputs().is_empty());
    }

    #[test]
    fn compact_exploration_still_retains_its_result_for_the_viewer() {
        let mut tools = view::ToolTranscript::default();
        let syntax = SyntaxPalette::default();
        let args = r#"{"command":"cat example.txt"}"#;
        tools.push(
            &entry(&Item::ToolCall {
                id: "call".into(),
                name: "bash".into(),
                args: args.into(),
                opaque: None,
            }),
            &syntax,
        );
        let mut item = result("hidden file contents");
        let done = bruh_core::tool::Done::ok("hidden file contents");
        if let Item::ToolResult { presentation, .. } = &mut item {
            *presentation = bruh_core::tools::Bash::default()
                .render(&serde_json::from_str(args).unwrap(), &done);
        }
        let preview = tools
            .push(&entry(&item), &syntax)
            .iter()
            .map(ToString::to_string)
            .collect::<String>();
        assert!(!preview.contains("hidden file contents"));
        assert_eq!(tools.outputs[0].text, "hidden file contents");
        assert_eq!(tools.outputs[0].args, args);
    }

    #[test]
    fn toggle_preserves_draft_and_closes_without_submitting() {
        let mut ui = crate::tests::ui(false);
        ui.input.insert_str("keep this draft");
        ui.input.left();
        let cursor = ui.input.cursor();
        let toggle = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL);
        assert!(matches!(ui.key(toggle), Action::Outputs));
        assert_eq!(ui.input.text(), "keep this draft");
        assert_eq!(ui.input.cursor(), cursor);
        assert!(matches!(Ui::command(":outputs"), Action::Outputs));
        assert!(ui.inbox.is_empty());
        let mut viewer = Viewer::default();
        assert!(viewer.key(toggle, 10, 0));
        assert!(viewer.key(KeyCode::Esc.into(), 10, 0));
        assert!(viewer.key(KeyCode::Char('q').into(), 10, 0));
        assert!(!viewer.key(KeyCode::Down.into(), 10, 0));
    }
}
