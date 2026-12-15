//! Paged session catalog navigation and commands shared with the plain frontend.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use bruh_core::session_store::{
    SessionCursor, SessionInfo, SessionPage, SessionQuery, SessionStore, validate_name,
};

pub(crate) struct Pager {
    store: Arc<dyn SessionStore>,
    pub page: SessionPage,
    pub cursor: usize,
    after: Option<SessionCursor>,
    previous: Vec<Option<SessionCursor>>,
    pub search: Option<Search>,
}

/// Name search over the whole catalog's metadata, loaded once when `/` opens it.
pub(crate) struct Search {
    pub query: String,
    catalog: Vec<SessionInfo>,
    /// Catalog index and matched character indices, best match first.
    hits: Vec<(usize, Vec<usize>)>,
    pub cursor: usize,
}

impl Search {
    fn new(catalog: Vec<SessionInfo>) -> Self {
        let mut search = Self {
            query: String::new(),
            catalog,
            hits: Vec::new(),
            cursor: 0,
        };
        search.refilter();
        search
    }

    fn refilter(&mut self) {
        let mut scored: Vec<(i64, usize, Vec<usize>)> = self
            .catalog
            .iter()
            .enumerate()
            .filter_map(|(i, session)| {
                // Only names are searched, so only named sessions are listed,
                // even before the first character is typed.
                let name = session.name.as_deref()?;
                if self.query.is_empty() {
                    return Some((0, i, Vec::new()));
                }
                let (score, at) = fuzzy(&self.query, name)?;
                Some((score, i, at))
            })
            .collect();
        // Stable: equal scores keep catalog (newest-first) order.
        scored.sort_by_key(|(score, _, _)| std::cmp::Reverse(*score));
        self.hits = scored.into_iter().map(|(_, i, at)| (i, at)).collect();
        self.cursor = 0;
    }

    pub fn push(&mut self, c: char) {
        self.query.push(c);
        self.refilter();
    }

    pub fn pop(&mut self) {
        if self.query.pop().is_some() {
            self.refilter();
        }
    }

    /// Move by `delta` matches, clamped to the result list.
    pub fn step(&mut self, delta: isize) {
        let last = self.hits.len().saturating_sub(1);
        self.cursor = self.cursor.saturating_add_signed(delta).min(last);
    }

    pub fn selected(&self) -> Option<&SessionInfo> {
        self.hits.get(self.cursor).map(|(i, _)| &self.catalog[*i])
    }
}

/// Case-insensitive in-order subsequence match. Returns a score (higher is
/// better) and the matched character indices of `text`. Every start position
/// of the first query character is tried, each matched greedily from there.
pub(crate) fn fuzzy(query: &str, text: &str) -> Option<(i64, Vec<usize>)> {
    fn fold(c: char) -> char {
        c.to_lowercase().next().unwrap_or(c)
    }
    let query: Vec<char> = query.chars().map(fold).collect();
    let text: Vec<char> = text.chars().collect();
    let folded: Vec<char> = text.iter().copied().map(fold).collect();
    let first = *query.first()?;
    let mut best: Option<(i64, Vec<usize>)> = None;
    for start in (0..folded.len()).filter(|&i| folded[i] == first) {
        let mut at = vec![start];
        let mut next = start + 1;
        for &q in &query[1..] {
            let Some(offset) = folded[next..].iter().position(|&c| c == q) else {
                break;
            };
            at.push(next + offset);
            next += offset + 1;
        }
        if at.len() < query.len() {
            break; // Later starts only leave less text to match in.
        }
        let mut score = 0;
        for (n, &i) in at.iter().enumerate() {
            score += 16;
            let boundary = i == 0 || !text[i - 1].is_alphanumeric();
            if boundary {
                score += 8;
            }
            if n > 0 {
                let gap = (i - at[n - 1] - 1) as i64;
                score += if gap == 0 { 12 } else { -gap.min(8) };
            }
        }
        score -= (start as i64).min(8);
        if best.as_ref().is_none_or(|(b, _)| score > *b) {
            best = Some((score, at));
        }
    }
    best
}

impl Pager {
    pub async fn new(store: Arc<dyn SessionStore>, current: Option<&Path>) -> Result<Self> {
        let page = page(store.clone(), None).await?;
        let cursor = page
            .sessions
            .iter()
            .position(|s| Some(s.path.as_path()) == current)
            .unwrap_or(0);
        Ok(Self {
            store,
            page,
            cursor,
            after: None,
            previous: Vec::new(),
            search: None,
        })
    }

    /// Start a name search over every catalog page. Metadata only.
    pub async fn start_search(&mut self) -> Result<()> {
        let store = self.store.clone();
        let catalog = tokio::task::spawn_blocking(move || -> Result<Vec<SessionInfo>> {
            let mut all = Vec::new();
            let mut after = None;
            loop {
                let page = store.list(&SessionQuery {
                    after,
                    ..Default::default()
                })?;
                all.extend(page.sessions);
                match page.next {
                    Some(next) => after = Some(next),
                    None => return Ok(all),
                }
            }
        })
        .await??;
        self.search = Some(Search::new(catalog));
        Ok(())
    }

    /// The session Enter would resume, in whichever mode is showing.
    pub fn selected(&self) -> Option<&SessionInfo> {
        match &self.search {
            Some(search) => search.selected(),
            None => self.page.sessions.get(self.cursor),
        }
    }

    pub fn draw(&self, frame: &mut ratatui::Frame, current: Option<&Path>, now_ms: i64) {
        if let Some(search) = &self.search {
            let rows: Vec<_> = search
                .hits
                .iter()
                .map(|(i, at)| (&search.catalog[*i], at.as_slice()))
                .collect();
            let named = search.catalog.iter().filter(|s| s.name.is_some()).count();
            let plural = if named == 1 { "" } else { "s" };
            let subtitle = if search.query.is_empty() {
                format!("Searching names · {named} named session{plural}")
            } else {
                format!(
                    "Searching names · {} of {named} named session{plural} match",
                    rows.len()
                )
            };
            let hints = crate::panel::hints(&[
                ("type", "filter names"),
                ("↑↓", "move"),
                ("Enter", "resume"),
                ("Esc", "clear search"),
                ("Ctrl-S", "close"),
            ]);
            let empty = if named == 0 {
                (
                    "No named sessions yet",
                    "Name one with :name. Esc returns to the full catalog.",
                )
            } else {
                (
                    "No matching session names",
                    "Esc returns to the full catalog.",
                )
            };
            return rows_view(
                frame,
                &rows,
                search.cursor,
                subtitle,
                hints,
                empty,
                Some(&search.query),
                current,
                now_ms,
            );
        }
        render(
            frame,
            &self.page,
            self.cursor,
            self.previous.len() + 1,
            current,
            now_ms,
        );
    }

    pub async fn refresh(&mut self, current: Option<&Path>) -> Result<Vec<String>> {
        let store = self.store.clone();
        let notes = tokio::task::spawn_blocking(move || store.reconcile()).await??;
        *self = Self::new(self.store.clone(), current).await?;
        Ok(notes)
    }

    pub async fn down(&mut self) -> Result<()> {
        if self.cursor + 1 < self.page.sessions.len() {
            self.cursor += 1;
        } else {
            self.next_page().await?;
        }
        Ok(())
    }

    pub async fn up(&mut self) -> Result<()> {
        if self.cursor > 0 {
            self.cursor -= 1;
        } else {
            self.previous_page().await?;
        }
        Ok(())
    }

    pub async fn next_page(&mut self) -> Result<()> {
        if let Some(next) = self.page.next.clone() {
            let page = page(self.store.clone(), Some(next.clone())).await?;
            if !page.sessions.is_empty() {
                self.previous.push(self.after.take());
                self.after = Some(next);
                self.page = page;
                self.cursor = 0;
            }
        }
        Ok(())
    }

    pub async fn previous_page(&mut self) -> Result<()> {
        if let Some(before) = self.previous.last().cloned() {
            let page = page(self.store.clone(), before.clone()).await?;
            self.previous.pop();
            self.after = before;
            self.cursor = page.sessions.len().saturating_sub(1);
            self.page = page;
        }
        Ok(())
    }
}

/// Metadata only: opening or moving in the picker never replays a journal.
fn render(
    frame: &mut ratatui::Frame,
    page: &SessionPage,
    cursor: usize,
    page_number: usize,
    current: Option<&Path>,
    now_ms: i64,
) {
    let position = if page.sessions.is_empty() {
        0
    } else {
        cursor + 1
    };
    let subtitle = format!(
        "Newest first · page {page_number} · {position}/{}{} · ● current session",
        page.sessions.len(),
        if page.next.is_some() { "+" } else { "" }
    );
    let hints = crate::panel::hints(&[
        ("↑↓/jk", "move"),
        ("→/l/Enter", "resume"),
        ("←/h/Esc/q", "close"),
        ("PgUp/Dn", "page"),
        ("/", "search"),
        ("r", "refresh"),
    ]);
    let rows: Vec<_> = page.sessions.iter().map(|s| (s, &[][..])).collect();
    let empty = (
        "No sessions to resume",
        "Conversations appear here when saved. Press r to refresh.",
    );
    rows_view(
        frame, &rows, cursor, subtitle, hints, empty, None, current, now_ms,
    );
}

/// The session table for either the paged catalog or search results. Each row
/// carries the character indices of its name to underline as matched.
#[allow(clippy::too_many_arguments)]
fn rows_view(
    frame: &mut ratatui::Frame,
    sessions: &[(&SessionInfo, &[usize])],
    cursor: usize,
    subtitle: String,
    hints: ratatui::text::Line<'static>,
    empty: (&str, &str),
    query: Option<&str>,
    current: Option<&Path>,
    now_ms: i64,
) {
    use crate::panel;
    use ratatui::{
        layout::Rect,
        style::{Modifier, Style},
        text::{Line, Span},
        widgets::Paragraph,
    };
    let mut area = panel::shell(frame, "Resume session", subtitle, hints);
    if let Some(query) = query
        && area.height > 0
    {
        // The search field is its own bright row, not the muted subtitle:
        // pressing `/` must visibly open something.
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("/ ", panel::title()),
                Span::raw(panel::fit(query, area.width.saturating_sub(3))),
                Span::styled("▏", panel::title()),
            ])),
            Rect::new(area.x, area.y, area.width, 1),
        );
        let used = if area.height >= 6 { 2 } else { 1 };
        area = Rect::new(area.x, area.y + used, area.width, area.height - used);
    }
    if sessions.is_empty() {
        frame.render_widget(
            Paragraph::new(vec![
                Line::styled(empty.0.to_string(), panel::title()),
                Line::styled(empty.1.to_string(), panel::muted()),
            ]),
            area,
        );
        return;
    }
    let preview = if area.height >= 7 { 4 } else { 0 };
    let table_area = Rect::new(
        area.x,
        area.y,
        area.width,
        area.height.saturating_sub(preview),
    );
    let columns = if area.width >= 100 {
        vec![
            ("SESSION", area.width - 59),
            ("ACTIVE", 9),
            ("PROJECT", 18),
            ("MODEL", 24),
        ]
    } else if area.width >= 70 {
        vec![("SESSION", area.width - 33), ("ACTIVE", 9), ("PROJECT", 18)]
    } else if area.width >= 48 {
        vec![("SESSION", area.width - 13), ("ACTIVE", 9)]
    } else {
        vec![("SESSION", area.width.saturating_sub(2))]
    };
    let rows = sessions
        .iter()
        .map(|&(session, matched)| {
            let label = session.name.as_deref().unwrap_or_else(|| {
                session
                    .path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("Unnamed session")
            });
            let is_current = Some(session.path.as_path()) == current;
            let project = Path::new(&session.meta.cwd)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&session.meta.cwd);
            let mut spans = Vec::new();
            if is_current {
                spans.push(Span::raw("● "));
            }
            let hit = Style::default().add_modifier(Modifier::UNDERLINED | Modifier::BOLD);
            let mut run = String::new();
            let mut run_hit = false;
            for (i, c) in label.chars().enumerate() {
                let is_hit = matched.contains(&i);
                if is_hit != run_hit && !run.is_empty() {
                    let text = std::mem::take(&mut run);
                    spans.push(if run_hit {
                        Span::styled(text, hit)
                    } else {
                        Span::raw(text)
                    });
                }
                run_hit = is_hit;
                run.push(c);
            }
            spans.push(if run_hit {
                Span::styled(run, hit)
            } else {
                Span::raw(run)
            });
            vec![
                Line::from(spans),
                Line::styled(activity(session.activity, now_ms), panel::muted()),
                Line::styled(project.to_string(), panel::muted()),
                Line::styled(session.meta.model.clone(), panel::muted()),
            ]
        })
        .collect();
    panel::table(frame, table_area, &columns, rows, cursor);
    if preview > 0
        && let Some((session, _)) = sessions.get(cursor)
    {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let path = crate::view::pwd(&session.path, home.as_deref());
        let details = vec![
            Line::raw(""),
            Line::styled(
                panel::fit(
                    &format!("{} / {}", session.meta.provider.label(), session.meta.model),
                    area.width,
                ),
                panel::title(),
            ),
            Line::styled(panel::fit(&session.meta.cwd, area.width), panel::muted()),
            Line::styled(panel::fit(&path, area.width), panel::muted()),
        ];
        frame.render_widget(
            Paragraph::new(details),
            Rect::new(area.x, table_area.bottom(), area.width, preview),
        );
    }
}

fn activity(timestamp_ms: i64, now_ms: i64) -> String {
    let seconds = now_ms.saturating_sub(timestamp_ms).max(0) / 1_000;
    match seconds {
        0..60 => "just now".into(),
        60..3600 => format!("{}m ago", seconds / 60),
        3600..86400 => format!("{}h ago", seconds / 3600),
        86400..604800 => format!("{}d ago", seconds / 86400),
        _ => format!("{}w ago", seconds / 604800),
    }
}

async fn page(store: Arc<dyn SessionStore>, after: Option<SessionCursor>) -> Result<SessionPage> {
    tokio::task::spawn_blocking(move || {
        store.list(&SessionQuery {
            after,
            ..Default::default()
        })
    })
    .await?
}

/// Frontend metadata cache: never load a journal or query storage while drawing.
pub(crate) async fn session_name(
    store: Option<Arc<dyn SessionStore>>,
    path: Option<PathBuf>,
) -> (Option<String>, u64) {
    let (Some(store), Some(path)) = (store, path) else {
        return (None, 0);
    };
    tokio::task::spawn_blocking(move || {
        let metadata = store.metadata(&path).ok()?;
        Some((
            metadata.name.filter(|name| validate_name(name).is_ok()),
            metadata.revision,
        ))
    })
    .await
    .ok()
    .flatten()
    .unwrap_or_default()
}

/// Both frontends use the same manual-only name command, without a model call.
pub async fn name_session(
    store: Option<Arc<dyn SessionStore>>,
    path: Option<PathBuf>,
    name: Option<String>,
) -> String {
    let result = tokio::task::spawn_blocking(move || -> Result<String> {
        let path = path.ok_or_else(|| anyhow::anyhow!("no session to name"))?;
        let store = store.ok_or_else(|| anyhow::anyhow!("session storage is disabled"))?;
        let current = store.metadata(&path)?;
        let Some(name) = name else {
            return Ok(current.name.map_or_else(
                || "session is unnamed".into(),
                |n| format!("session name: {n}"),
            ));
        };
        let name = if name == "-" {
            None
        } else {
            Some(validate_name(&name)?)
        };
        let saved = store.rename(&path, current.revision, name)?;
        Ok(saved.name.map_or_else(
            || "session name cleared".into(),
            |n| format!("session named: {n}"),
        ))
    })
    .await;
    match result {
        Ok(Ok(message)) => message,
        Ok(Err(error)) => format!("{error:#}"),
        Err(error) => format!("session name operation failed: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bruh_core::{session::Meta, session_store::SessionInfo};
    use ratatui::{Terminal, backend::TestBackend};

    fn catalog() -> SessionPage {
        SessionPage {
            sessions: (0..50)
                .map(|i| SessionInfo {
                    path: PathBuf::from(format!("/sessions/conversation-{i:02}.jsonl")),
                    name: Some(format!("Session {i:02} · 界 e\u{301}")),
                    meta: Meta {
                        provider: bruh_core::provider::ProviderId::default_instance(
                            "openai-compat",
                        ),
                        model: "gpt-5.4".into(),
                        cwd: "/projects/bruh".into(),
                    },
                    activity: 60_000,
                    revision: 0,
                })
                .collect(),
            next: None,
        }
    }

    #[test]
    fn sessions_are_a_blue_table_with_a_current_marker_and_metadata_preview() {
        let page = catalog();
        let mut terminal = Terminal::new(TestBackend::new(120, 24)).unwrap();
        terminal
            .draw(|frame| render(frame, &page, 49, 2, Some(&page.sessions[49].path), 120_000))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let rows: Vec<_> = buffer
            .content
            .chunks(120)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect();
        let text = rows.join("\n");
        for expected in [
            "Resume session",
            "page 2",
            "50/50",
            "SESSION",
            "ACTIVE",
            "PROJECT",
            "MODEL",
            "❯ ● Session 49",
            "1m ago",
            "openai-compat / gpt-5.4",
            "conversation-49.jsonl",
            "Esc/q close",
        ] {
            assert!(text.contains(expected), "missing {expected}:\n{text}");
        }
        assert_eq!(buffer[(2, 1)].fg, crate::panel::ACCENT);
        let selected = rows
            .iter()
            .position(|row| row.contains("❯ ● Session 49"))
            .unwrap();
        assert_eq!(buffer[(2, selected as u16)].bg, crate::panel::SELECTION);
        assert!(rows[5].contains("SESSION"), "the header scrolled away");
    }

    #[test]
    fn session_columns_yield_on_narrow_screens_and_empty_pages_are_safe() {
        let page = catalog();
        for width in [1, 2, 18, 48, 60, 80, 120] {
            for height in [1, 2, 5, 12, 24] {
                let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
                terminal
                    .draw(|frame| render(frame, &page, 49, 1, None, 120_000))
                    .unwrap();
                let text: String = terminal
                    .backend()
                    .buffer()
                    .content
                    .iter()
                    .map(|cell| cell.symbol())
                    .collect();
                if width >= 18 {
                    assert!(text.contains("Session 49"), "{width}×{height}: {text}");
                }
                if width < 48 {
                    assert!(!text.contains("ACTIVE"));
                }
                terminal
                    .draw(|frame| {
                        render(
                            frame,
                            &SessionPage {
                                sessions: vec![],
                                next: None,
                            },
                            0,
                            1,
                            None,
                            0,
                        )
                    })
                    .unwrap();
            }
        }
    }

    #[test]
    fn fuzzy_matches_in_order_case_insensitively_and_ranks_tight_matches_first() {
        assert!(fuzzy("cinv", "Cache investigation").is_some());
        assert_eq!(fuzzy("CI", "cache investigation").unwrap().1, vec![0, 6]);
        assert!(
            fuzzy("vni", "cache investigation").is_none(),
            "order matters"
        );
        assert!(fuzzy("x", "").is_none());
        assert!(fuzzy("", "anything").is_none());
        // Consecutive and word-start matches beat scattered ones.
        let tight = fuzzy("bug", "fix bug").unwrap().0;
        let loose = fuzzy("bug", "big nudge").unwrap().0;
        assert!(tight > loose, "{tight} <= {loose}");
        // The best start is chosen, not the first.
        assert_eq!(fuzzy("log", "l ... login").unwrap().1, vec![6, 7, 8]);
    }

    #[test]
    fn search_filters_names_only_ranks_and_underlines_matches() {
        let mut sessions = catalog().sessions;
        sessions[3].name = None; // unnamed: never matches a query
        sessions[5].name = Some("Session zz tight".into());
        let mut search = Search::new(sessions);
        assert_eq!(
            search.hits.len(),
            49,
            "an empty query lists named sessions only"
        );
        for c in "S04".chars() {
            search.push(c);
        }
        assert_eq!(
            search.selected().unwrap().name.as_deref(),
            Some("Session 04 · 界 e\u{301}")
        );
        search.pop();
        search.pop();
        search.pop();
        for c in "conversation".chars() {
            search.push(c);
        }
        assert!(search.hits.is_empty(), "paths are not searched");
        while !search.query.is_empty() {
            search.pop();
        }
        for c in "zzt".chars() {
            search.push(c);
        }
        assert_eq!(search.hits.len(), 1);
        search.step(5);
        assert_eq!(search.cursor, 0);

        let mut terminal = Terminal::new(TestBackend::new(120, 24)).unwrap();
        let rows: Vec<_> = search
            .hits
            .iter()
            .map(|(i, at)| (&search.catalog[*i], at.as_slice()))
            .collect();
        terminal
            .draw(|frame| {
                rows_view(
                    frame,
                    &rows,
                    0,
                    "Searching names".into(),
                    crate::panel::hints(&[]),
                    ("none", "none"),
                    Some("zzt"),
                    None,
                    0,
                )
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let screen: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
        assert!(screen.contains("/ zzt▏"), "the search field is not visible");
        let row = (0..24)
            .find(|&y| {
                (0..120)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    .contains("Session zz tight")
            })
            .unwrap();
        let underlined: String = (0..120)
            .filter(|&x| {
                buffer[(x, row)]
                    .modifier
                    .contains(ratatui::style::Modifier::UNDERLINED)
            })
            .map(|x| buffer[(x, row)].symbol())
            .collect();
        assert_eq!(underlined, "zzt");
    }

    #[test]
    fn relative_activity_uses_milliseconds_and_handles_future_clocks() {
        assert_eq!(activity(10_000, 0), "just now");
        assert_eq!(activity(0, 59_999), "just now");
        assert_eq!(activity(0, 60_000), "1m ago");
        assert_eq!(activity(0, 3_600_000), "1h ago");
        assert_eq!(activity(0, 86_400_000), "1d ago");
        assert_eq!(activity(0, 604_800_000), "1w ago");
    }
}
