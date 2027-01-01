use std::sync::{Mutex, PoisonError};

use super::*;
use ratatui::style::{Color, Modifier, Style};

const CAPACITY: usize = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Info,
    Warning,
    Error,
}

impl Severity {
    fn label(self) -> &'static str {
        match self {
            Self::Info => "INFO",
            Self::Warning => "WARNING",
            Self::Error => "ERROR",
        }
    }

    pub fn color(self) -> Color {
        match self {
            Self::Info => Color::Cyan,
            Self::Warning => Color::Yellow,
            Self::Error => view::ERROR,
        }
    }
}

struct Entry {
    severity: Severity,
    source: String,
    message: String,
    seen: bool,
}

#[derive(Default)]
pub struct Diagnostics {
    entries: VecDeque<Entry>,
}

impl Diagnostics {
    pub fn push(&mut self, severity: Severity, source: String, message: String) {
        // Action failures arrive first as a display-only daemon notice,
        // then as the typed outcome. Keep just the latter.
        if source == "command"
            && self.entries.back().is_some_and(|last| {
                last.source == "daemon"
                    && last.severity == Severity::Error
                    && last.message == message
            })
        {
            self.entries.pop_back();
        }
        if self.entries.len() == CAPACITY {
            self.entries.pop_front();
        }
        self.entries.push_back(Entry {
            severity,
            source,
            message,
            seen: false,
        });
    }

    fn acknowledge(&mut self) {
        for entry in &mut self.entries {
            entry.seen = true;
        }
    }

    /// For the status bar: a symbol, how many are kept, and how severe the
    /// unseen ones are. `None` without any.
    pub fn tally(&self) -> Option<(&'static str, usize, Option<Severity>)> {
        if self.entries.is_empty() {
            return None;
        }
        let unseen = self
            .entries
            .iter()
            .filter(|entry| !entry.seen)
            .map(|entry| entry.severity)
            .max();
        let symbol = match unseen {
            Some(Severity::Error) => "!",
            Some(Severity::Warning) => "⚠",
            _ => "i",
        };
        Some((symbol, self.entries.len(), unseen))
    }

    pub(super) fn badge(&self, width: usize, palette: &Palette) -> Option<Span<'static>> {
        let (symbol, count, unseen) = self.tally().filter(|_| width > 0)?;
        let label = format!(" {symbol} {count} ");
        let label = if label.width() <= width {
            label
        } else {
            view::clip_columns(&format!("{symbol} {count}"), width)
        };
        let [r, g, b] = palette.status.background;
        let style = Style::default().bg(Color::Rgb(r, g, b));
        let [r, g, b] = palette.status.foreground;
        let style = match unseen {
            Some(severity) => style.fg(severity.color()).add_modifier(Modifier::BOLD),
            None => style.fg(Color::Rgb(r, g, b)).add_modifier(Modifier::DIM),
        };
        Some(Span::styled(label, style))
    }

    pub(super) fn lines(&self, width: usize) -> Vec<Line<'static>> {
        if self.entries.is_empty() {
            return vec![view::note("No warnings or errors.")];
        }
        self.entries
            .iter()
            .rev()
            .flat_map(|entry| {
                let heading = Line::from(vec![
                    Span::styled(
                        entry.severity.label(),
                        Style::default()
                            .fg(entry.severity.color())
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!(" · {}", panel::fit(&entry.source, u16::MAX)),
                        panel::muted(),
                    ),
                ]);
                std::iter::once(heading)
                    .chain(
                        view::display_input(&entry.message)
                            .lines()
                            .map(|line| Line::raw(line.to_owned()))
                            .collect::<Vec<_>>(),
                    )
                    .chain(std::iter::once(Line::default()))
            })
            .flat_map(|line| view::wrap_line(line, width))
            .collect()
    }

    fn render(&self, frame: &mut ratatui::Frame, offset: &mut usize) -> usize {
        let area = panel::shell(
            frame,
            "Diagnostics",
            format!(
                "{} retained · newest first · last {CAPACITY} in this process",
                self.entries.len()
            ),
            panel::hints(&[("↑/↓ PgUp/PgDn", "scroll"), ("Esc/q/Ctrl-W", "close")]),
        );
        let text = self.lines(usize::from(area.width));
        let height = usize::from(area.height);
        *offset = (*offset).min(text.len().saturating_sub(height));
        frame.render_widget(
            Paragraph::new(
                text.into_iter()
                    .skip(*offset)
                    .take(height)
                    .collect::<Vec<_>>(),
            ),
            area,
        );
        height.max(1)
    }
}

/// Whether to seal any partial output before the provider starts afresh.
pub fn resets_output(notice: &pb::Notice) -> bool {
    match notice.retry.as_option() {
        Some(retry) => retry.reset_output,
        None => notice.source.as_deref() == Some("provider_retry"),
    }
}

/// A notice of the root's host, as it is filed.
pub struct Filed {
    pub severity: Severity,
    pub source: String,
    pub message: String,
    /// Its first line is also said where the human looks.
    pub say: bool,
}

/// Where `notice` is filed; `Err` with its text when it belongs in the
/// transcript instead: explicit command output. A stop's evaluation and a
/// core error are the caller's.
pub fn file(notice: &pb::Notice) -> Result<Filed, String> {
    if let Some(retry) = notice.retry.as_option() {
        return Ok(Filed {
            severity: Severity::Warning,
            source: "provider".into(),
            message: fmt::retry(
                retry.attempt,
                retry.max_retries,
                Duration::from_millis(retry.delay_ms),
                &retry.error,
            ),
            say: false,
        });
    }
    if notice.repaired.unwrap_or(false) {
        return Ok(Filed {
            severity: Severity::Warning,
            source: "history".into(),
            message: format!("repaired history: {}", notice.text),
            say: false,
        });
    }
    let source = match notice.source.as_deref() {
        Some(source) if !source.is_empty() => source,
        _ => "daemon",
    };
    let text = &notice.text;
    let message = text
        .strip_prefix(&format!("{source}: "))
        .unwrap_or(text)
        .to_string();
    let (severity, say) = match source {
        "command" => return Err(message),
        // A session switch that failed, chosen here or run by the host.
        "session" | "switch" => (Severity::Error, true),
        link::CONNECTION => (Severity::Warning, true),
        "startup" => (Severity::Warning, false),
        _ if notice.level.as_known() == Some(pb::notice::Level::LEVEL_ERROR) => {
            (Severity::Error, false)
        }
        _ => (Severity::Info, false),
    };
    Ok(Filed {
        severity,
        source: source.into(),
        message,
        say,
    })
}

/// The panel over a log another frontend keeps.
pub struct Panel {
    log: Arc<Mutex<Diagnostics>>,
    offset: usize,
    page: usize,
}

impl Panel {
    pub fn open(log: Arc<Mutex<Diagnostics>>) -> Self {
        Panel {
            log,
            offset: 0,
            page: 1,
        }
    }
}

impl overlays::Overlay for Panel {
    fn name(&self) -> &'static str {
        "diagnostics"
    }

    fn draw(&mut self, frame: &mut ratatui::Frame) {
        let mut log = self.log.lock().unwrap_or_else(PoisonError::into_inner);
        self.page = log.render(frame, &mut self.offset);
        log.acknowledge();
    }

    fn key(&mut self, key: KeyEvent) -> overlays::Step {
        if closes(key) {
            return overlays::Step::Close;
        }
        scroll(key, &mut self.offset, self.page);
        overlays::Step::Stay
    }

    fn changed(&mut self) -> futures_util::future::BoxFuture<'_, overlays::Step> {
        // Whoever adds to the log draws again.
        Box::pin(std::future::pending())
    }
}

impl Ui {
    pub(super) fn diagnostic(
        &mut self,
        severity: Severity,
        source: impl Into<String>,
        message: impl Into<String>,
    ) {
        self.diagnostics
            .push(severity, source.into(), message.into());
        self.dirty = true;
    }

    pub(super) async fn show_diagnostics(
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
                let mut page = 1;
                paint_panel(&mut term, |frame| {
                    page = self.diagnostics.render(frame, &mut offset);
                })?;
                self.diagnostics.acknowledge();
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
                if closes(key) {
                    break;
                }
                scroll(key, &mut offset, page);
            }
        }
        self.refit_with_keys(screen, keys).await
    }
}

fn scroll(key: KeyEvent, offset: &mut usize, page: usize) {
    match key.code {
        KeyCode::Up | KeyCode::Char('k') => *offset = offset.saturating_sub(1),
        KeyCode::Down | KeyCode::Char('j') => *offset = offset.saturating_add(1),
        KeyCode::PageUp => *offset = offset.saturating_sub(page),
        KeyCode::PageDown => *offset = offset.saturating_add(page),
        KeyCode::Home => *offset = 0,
        KeyCode::End => *offset = usize::MAX,
        _ => {}
    }
}

fn closes(key: KeyEvent) -> bool {
    matches!(key.code, KeyCode::Esc | KeyCode::Char('q'))
        || (key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('w' | 'c')))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    #[test]
    fn bounded_history_acknowledges_without_losing_entries() {
        let mut diagnostics = Diagnostics::default();
        let palette = Palette::default();
        assert!(diagnostics.badge(80, &palette).is_none());
        for i in 0..CAPACITY + 3 {
            diagnostics.push(Severity::Warning, "config".into(), format!("entry {i}"));
        }
        assert_eq!(diagnostics.entries.len(), CAPACITY);
        assert_eq!(diagnostics.entries.front().unwrap().message, "entry 3");
        let badge = diagnostics.badge(80, &palette).unwrap();
        assert_eq!(badge.content, " ⚠ 200 ");
        assert_eq!(badge.style.fg, Some(Color::Yellow));
        diagnostics.acknowledge();
        assert_eq!(diagnostics.entries.len(), CAPACITY);
        assert!(
            diagnostics
                .badge(80, &palette)
                .unwrap()
                .style
                .add_modifier
                .contains(Modifier::DIM)
        );
        diagnostics.push(Severity::Error, "root".into(), "request failed".into());
        assert_eq!(
            diagnostics.badge(80, &palette).unwrap().style.fg,
            Some(Color::Red)
        );
        for width in 0..80 {
            if let Some(badge) = diagnostics.badge(width, &palette) {
                assert!(badge.content.width() <= width);
            }
        }
    }

    #[test]
    fn messages_are_newest_first_wrapped_and_sanitized() {
        let mut diagnostics = Diagnostics::default();
        diagnostics.push(Severity::Info, "old".into(), "first".into());
        diagnostics.push(
            Severity::Error,
            "root\x1b".into(),
            "second\nthird\x1b[31m".into(),
        );
        let lines = diagnostics.lines(40);
        let text = lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.starts_with("ERROR · root"));
        assert!(text.find("second\nthird").unwrap() < text.find("first").unwrap());
        assert!(!text.contains('\x1b'));
        for width in 2..40 {
            assert!(
                diagnostics
                    .lines(width)
                    .iter()
                    .all(|line| line.width() <= width)
            );
        }
    }

    #[test]
    fn panel_scrolls_and_survives_tiny_resizes() {
        let mut diagnostics = Diagnostics::default();
        diagnostics.push(Severity::Warning, "oldest".into(), "oldest-message".into());
        for i in 0..20 {
            diagnostics.push(Severity::Error, "root".into(), format!("newer-message-{i}"));
        }
        let mut offset = usize::MAX;
        for (width, height) in [(80, 24), (1, 1), (12, 4), (120, 30)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal
                .draw(|frame| {
                    diagnostics.render(frame, &mut offset);
                })
                .unwrap();
            assert!(offset < usize::MAX);
        }
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        offset = usize::MAX;
        terminal
            .draw(|frame| {
                diagnostics.render(frame, &mut offset);
            })
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("oldest-message"));
        offset = 0;
        terminal
            .draw(|frame| {
                diagnostics.render(frame, &mut offset);
            })
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("newer-message-19"));
        assert!(!text.contains("oldest-message"));
    }

    #[test]
    fn close_keys_do_not_include_navigation() {
        for code in [KeyCode::Esc, KeyCode::Char('q')] {
            assert!(closes(KeyEvent::new(code, KeyModifiers::NONE)));
        }
        assert!(closes(KeyEvent::new(
            KeyCode::Char('w'),
            KeyModifiers::CONTROL
        )));
        assert!(!closes(KeyEvent::new(
            KeyCode::Char('w'),
            KeyModifiers::NONE
        )));
        assert!(!closes(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)));
    }
}
