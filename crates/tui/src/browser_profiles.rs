//! Explicit browser credential-source selection; browser I/O belongs to the frontend.
use crate::panel;
use anyhow::Result;
use bruh_proto::pb;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    Frame,
    layout::Rect,
    text::Line,
    widgets::{Paragraph, Wrap},
};

pub trait BrowserProfile: Send + Sync {
    /// Discovery only. Listing must not import credentials or choose a source.
    /// The chooser pins a profile by its absolute, canonical `path`, not its
    /// name.
    fn list(&self) -> Result<Vec<pb::BrowserProfile>>;
    /// Authorize fresh snapshots of this source on every future browser launch.
    fn select(&self, name_or_path: &str) -> Result<String>;
    /// Revoke source access, retaining the static import and open browsers.
    fn unlink(&self) -> Result<String>;
}

pub(crate) const AUTHORIZATION: &str =
    "Selecting authorizes fresh credential snapshots on every browser launch.";

/// Apply an explicit selection or an explicit `--unlink` command.
pub fn apply(control: &dyn BrowserProfile, selection: &str) -> Result<String> {
    if selection == "--unlink" {
        control.unlink()
    } else {
        control.select(selection)
    }
}

#[derive(Default)]
pub(crate) struct Panel {
    selected: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Stay,
    Close,
    Select(String),
}

impl Panel {
    pub fn draw(&mut self, frame: &mut Frame, entries: &[pb::BrowserProfile]) {
        self.selected = self.selected.min(entries.len().saturating_sub(1));
        let area = panel::shell(
            frame,
            "Browser profile",
            "Choose once; each new browser gets a fresh private copy. Originals are never opened or changed.",
            panel::hints(&[
                ("↑↓/jk", "move"),
                ("Enter", "authorize & select"),
                ("Esc/q", "cancel"),
            ]),
        );
        // Keep the authorization visible independently of the scrolling list.
        let authorization_height = 3.min(area.height);
        frame.render_widget(
            Paragraph::new(AUTHORIZATION).wrap(Wrap { trim: false }),
            Rect::new(area.x, area.y, area.width, authorization_height),
        );
        let mut table = area;
        table.y += authorization_height;
        table.height = table.height.saturating_sub(authorization_height);
        let details = 2.min(table.height);
        table.height = table.height.saturating_sub(details);
        if entries.is_empty() {
            frame.render_widget(
                Paragraph::new("No Firefox profiles found. Use :browser-profile <absolute-path> to select one."),
                table,
            );
        } else {
            let width = table.width.saturating_sub(6);
            let name_width = width.saturating_sub(12).min(24);
            panel::table(
                frame,
                table,
                &[
                    ("PROFILE", name_width),
                    ("STATE", 10),
                    ("SOURCE PATH", width.saturating_sub(name_width + 10)),
                ],
                entries
                    .iter()
                    .map(|entry| {
                        vec![
                            Line::raw(entry.name.clone()),
                            Line::raw(if entry.in_use { "IN USE" } else { "NOT IN USE" }),
                            Line::raw(entry.path.clone()),
                        ]
                    })
                    .collect(),
                self.selected,
            );
        }
        if let Some(entry) = entries.get(self.selected) {
            frame.render_widget(
                Paragraph::new(panel::fit(&entry.path, area.width)),
                Rect::new(area.x, table.bottom(), area.width, details),
            );
        }
    }

    pub fn key(&mut self, key: KeyEvent, entries: &[pb::BrowserProfile]) -> Outcome {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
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
            KeyCode::Enter => {
                if let Some(entry) = entries.get(self.selected) {
                    return Outcome::Select(entry.path.clone());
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
    use crate::overlays::{BrowserProfiles, Overlay, Step, compact};
    use std::sync::Mutex;

    #[derive(Default)]
    struct Control(Mutex<Vec<String>>);
    impl BrowserProfile for Control {
        fn list(&self) -> Result<Vec<pb::BrowserProfile>> {
            Ok(vec![
                pb::BrowserProfile {
                    name: "same label".into(),
                    path: "/profiles/first".into(),
                    in_use: true,
                    ..Default::default()
                },
                pb::BrowserProfile {
                    name: "same label".into(),
                    path: "/profiles/second profile".into(),
                    in_use: false,
                    ..Default::default()
                },
            ])
        }
        fn select(&self, source: &str) -> Result<String> {
            self.0.lock().unwrap().push(format!("select:{source}"));
            Ok("selected".into())
        }
        fn unlink(&self) -> Result<String> {
            self.0.lock().unwrap().push("unlink".into());
            Ok("unlinked".into())
        }
    }

    #[test]
    fn picker_selection_uses_exact_path_and_calls_frontend_once() {
        let control = Control::default();
        let entries = control.list().unwrap();
        let mut panel = Panel::default();
        assert_eq!(panel.key(KeyCode::Down.into(), &entries), Outcome::Stay);
        let Outcome::Select(path) = panel.key(KeyCode::Enter.into(), &entries) else {
            panic!("expected selection")
        };
        assert_eq!(path, "/profiles/second profile");
        assert_eq!(apply(&control, &path).unwrap(), "selected");
        assert_eq!(
            *control.0.lock().unwrap(),
            ["select:/profiles/second profile"]
        );
    }

    #[test]
    fn picker_cancel_and_empty_list_do_not_touch_credentials() {
        let control = Control::default();
        let entries = control.list().unwrap();
        let mut panel = Panel::default();
        assert_eq!(panel.key(KeyCode::Esc.into(), &entries), Outcome::Close);
        assert_eq!(panel.key(KeyCode::Enter.into(), &[]), Outcome::Stay);
        assert!(control.0.lock().unwrap().is_empty());
    }

    #[test]
    fn overlay_cancel_and_drop_do_not_touch_credentials() {
        let control = Control::default();
        for cancel in [
            KeyCode::Esc.into(),
            KeyCode::Char('q').into(),
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        ] {
            let mut overlay = BrowserProfiles::open(&control).unwrap();
            assert_eq!(overlay.key(KeyCode::Down.into()), Step::Stay);
            assert_eq!(overlay.key(cancel), Step::Close);
        }
        // The host may also dismiss the overlay directly (e.g. outside click).
        drop(BrowserProfiles::open(&control).unwrap());
        assert!(control.0.lock().unwrap().is_empty());
    }

    #[test]
    fn overlay_keeps_authorization_visible_and_returns_the_exact_path() {
        let control = Control::default();
        let mut overlay = BrowserProfiles::open(&control).unwrap();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(30, 8)).unwrap();
        terminal
            .draw(|frame| compact(|| overlay.draw(frame)))
            .unwrap();
        let text = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(
            text.split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .contains(AUTHORIZATION)
        );

        assert_eq!(overlay.key(KeyCode::Char('j').into()), Step::Stay);
        let Step::SelectBrowserProfile(path) = overlay.key(KeyCode::Enter.into()) else {
            panic!("expected a browser profile selection");
        };
        assert_eq!(path, "/profiles/second profile");
        assert!(control.0.lock().unwrap().is_empty());
        assert_eq!(apply(&control, &path).unwrap(), "selected");
        assert_eq!(
            *control.0.lock().unwrap(),
            ["select:/profiles/second profile"]
        );
    }

    #[test]
    fn direct_and_unlink_commands_call_distinct_frontend_operations() {
        let control = Control::default();
        assert_eq!(apply(&control, "default-esr").unwrap(), "selected");
        assert_eq!(apply(&control, "--unlink").unwrap(), "unlinked");
        assert_eq!(*control.0.lock().unwrap(), ["select:default-esr", "unlink"]);
    }

    #[test]
    fn picker_shows_authorization_paths_and_current_use() {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(110, 20)).unwrap();
        terminal
            .draw(|frame| Panel::default().draw(frame, &Control::default().list().unwrap()))
            .unwrap();
        let text = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(text.contains(AUTHORIZATION));
        assert!(text.contains("/profiles/first"));
        assert!(text.contains("/profiles/second profile"));
        assert!(text.contains("IN USE"));
        assert!(text.contains("NOT IN USE"));
        assert!(text.contains("cancel"));
    }
}
