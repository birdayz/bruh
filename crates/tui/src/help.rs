use super::*;
use ratatui::widgets::Paragraph;

fn lines(names: &[String], width: usize) -> Vec<Line<'static>> {
    names
        .iter()
        .flat_map(|name| {
            view::wrap_line(
                Line::styled(format!(":{}", view::display_input(name)), panel::title()),
                width,
            )
        })
        .collect()
}

impl Ui {
    pub(super) async fn show_help(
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
            loop {
                let names = self.command_names();
                let mut page = 1;
                paint_panel(&mut term, |frame| {
                    let area = panel::shell(
                        frame,
                        "Help",
                        format!(
                            "{} available commands · Tab after : completes names",
                            names.len()
                        ),
                        panel::hints(&[("↑/↓ PgUp/PgDn", "scroll"), ("Esc/q", "close")]),
                    );
                    let text = lines(&names, usize::from(area.width));
                    let height = usize::from(area.height);
                    page = height.max(1);
                    offset = offset.min(text.len().saturating_sub(height));
                    frame.render_widget(
                        Paragraph::new(
                            text.into_iter()
                                .skip(offset)
                                .take(height)
                                .collect::<Vec<_>>(),
                        ),
                        area,
                    );
                })?;
                let key = match self.panel_wake(keys, width).await? {
                    PanelWake::Turn => continue,
                    PanelWake::Terminal(Some(Ok(TermEvent::Key(key))))
                        if key.kind == KeyEventKind::Press =>
                    {
                        key
                    }
                    PanelWake::Terminal(Some(Ok(_))) => continue,
                    PanelWake::Terminal(Some(Err(_)) | None) => break,
                };
                if matches!(key.code, KeyCode::Esc | KeyCode::Char('q'))
                    || (key.modifiers.contains(KeyModifiers::CONTROL)
                        && key.code == KeyCode::Char('c'))
                {
                    break;
                }
                match key.code {
                    KeyCode::Up | KeyCode::Char('k') => offset = offset.saturating_sub(1),
                    KeyCode::Down | KeyCode::Char('j') => offset = offset.saturating_add(1),
                    KeyCode::PageUp => offset = offset.saturating_sub(page),
                    KeyCode::PageDown => offset = offset.saturating_add(page),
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
    fn help_renders_the_supplied_catalog_without_a_separate_command_list() {
        let names = vec!["help".into(), "fixture-plugin".into()];
        let text: Vec<String> = lines(&names, 80).iter().map(ToString::to_string).collect();
        assert_eq!(text, [":help", ":fixture-plugin"]);
        assert!(matches!(Ui::command(":help"), Action::Help));
    }

    #[test]
    fn narrow_help_wraps_without_losing_names() {
        let rows = lines(&["fixture-plugin".into()], 1);
        assert!(rows.iter().all(|row| row.width() <= 1));
        let text: String = rows
            .iter()
            .flat_map(|row| row.spans.iter().map(|span| span.content.as_ref()))
            .collect();
        assert_eq!(text, ":fixture-plugin");
    }
}
