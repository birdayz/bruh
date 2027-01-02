//! Drawing a frame: only the transcript rows on screen are laid out and
//! drawn; effects run over the drawn buffer last.

use std::sync::PoisonError;
use std::time::Instant;

use bruh_proto::pb;
use ratatui::Frame;
use ratatui::buffer::{Buffer, CellWidth};
use ratatui::layout::{Constraint, Layout as Split, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Scrollbar, ScrollbarOrientation, ScrollbarState, StatefulWidget};

use crate::app::{App, Focus, GUTTER, Marker, Scroll, Target, layout_of};
use crate::blocks::Row;
use crate::theme;
use crate::wrap;

impl App {
    pub fn draw(&mut self, frame: &mut Frame) {
        let area = frame.area();
        // A split can briefly collapse during a resize. Don't reflow the
        // transcript or move its anchor until the minimum layout fits.
        if area.width < 12 || area.height < 6 {
            if let Some(host) = &mut self.overlay {
                host.panel.resized();
            }
            self.map = Default::default();
            self.anims.clear();
            self.dirty = false;
            frame.buffer_mut().set_stringn(
                area.x,
                area.y,
                "Enlarge terminal",
                area.width as usize,
                Style::default().fg(theme::DIM),
            );
            return;
        }
        self.resize(area.width);
        let sidebar_width = self.panel_width(area.width);
        let conversation_width = area.width - sidebar_width;
        let composer_width = conversation_width.saturating_sub(5).max(1) as usize;
        let composer_rows = self.composer.height(composer_width) as u16;
        let greeting = self
            .setup_greeting
            .as_deref()
            .filter(|line| {
                self.message.as_deref() == Some(*line) && !self.opening && self.toast.is_none()
            })
            .map(|line| bruh_tui::setup::greeting_rows(line, area.width as usize))
            .unwrap_or_default();
        let beside = self.beside_rows(
            conversation_width.saturating_sub(1) as usize,
            area.height.saturating_sub(composer_rows + 10) as usize,
        );
        // The transcript, a blank row, agents at work and the queue, the
        // composer (a pad row above its text and one below, which says what a
        // running turn is doing), the status bar.
        let [transcript, _gap, above, composer, status] = Split::vertical([
            Constraint::Min(1),
            Constraint::Length(1),
            Constraint::Length(beside.len() as u16),
            Constraint::Length((composer_rows + 2).min(area.height - 3)),
            Constraint::Length(greeting.len().clamp(1, usize::from(area.height - 4)) as u16),
        ])
        .areas(area);
        let transcript = Rect {
            width: conversation_width,
            ..transcript
        };
        let composer = Rect {
            width: conversation_width,
            ..composer
        };
        self.panel_overlay = self.panel_open && sidebar_width == 0;
        self.map.sidebar = if sidebar_width > 0 {
            Rect::new(
                area.x + conversation_width,
                area.y,
                sidebar_width,
                status.y - area.y,
            )
        } else if self.panel_overlay {
            // Overlay the transcript, not the composer or its status bar.
            let width = transcript
                .width
                .saturating_sub(4)
                .clamp(1, 48)
                .min(transcript.width);
            Rect::new(
                transcript.right() - width,
                transcript.y,
                width,
                transcript.height,
            )
        } else {
            Rect::default()
        };
        self.step_scroll();
        let buf = frame.buffer_mut();
        if self.blocks.is_empty() {
            self.draw_empty(buf, transcript);
        } else {
            self.draw_transcript(buf, transcript);
        }
        for (y, row) in (above.y..).zip(&beside) {
            buf.set_line(above.x, y, row, conversation_width.saturating_sub(1));
        }
        let caret = self.draw_composer(buf, composer, composer_width);
        if greeting.is_empty() {
            self.draw_status(buf, status);
        } else {
            self.map.pill = Rect::default();
            self.map.toast = Rect::default();
            for (row, line) in (status.y..status.bottom()).zip(greeting) {
                let line = line.style(Style::default().fg(theme::WARN));
                buf.set_line(status.x, row, &line, status.width);
            }
        }
        if self.panel_open && !self.map.sidebar.is_empty() {
            if self.panel_overlay {
                let pane = self.map.sidebar;
                // A wide transcript glyph cannot straddle the drawer seam.
                for y in pane.top()..pane.bottom() {
                    for x in pane.x.saturating_sub(2).max(area.x)..pane.x {
                        let cell = &mut buf[(x, y)];
                        if cell.symbol().cell_width() > pane.x - x {
                            cell.set_symbol(" ");
                        }
                    }
                }
            }
            if self.panel_overlay {
                crate::overlay::dim(buf, transcript);
            }
            self.sidebar.draw(buf, self.map.sidebar);
        }
        if let Some(host) = &mut self.overlay {
            host.draw(buf, area);
        }
        self.run_effects(buf);
        if let Some(caret) = caret.filter(|_| self.overlay.is_none()) {
            frame.set_cursor_position(caret);
        }
        self.dirty = false;
    }

    fn draw_transcript(&mut self, buf: &mut Buffer, area: Rect) {
        self.height = area.height as usize;
        self.map.transcript = area;
        self.map.content_x = area.x + GUTTER;
        self.map.markers.clear();
        self.map.below = None;
        let visible = self.visible(area.height as usize);
        self.map.rows = visible.iter().map(|v| Some(*v)).collect();
        self.map.rows.resize(area.height as usize, None);
        let content_x = area.x + GUTTER;
        let content_width = self.width as u16;
        let fill_width = area.width.saturating_sub(1);
        let selection = self.selection.map(|s| s.ordered());
        let transcript_focus = self.focus == Focus::Transcript;

        // The streaming block's new rows fade in.
        if self.live
            && let Some(&(b, _)) = visible.iter().rev().find(|(b, _)| {
                matches!(
                    &self.blocks[*b].kind,
                    crate::blocks::Kind::Assistant {
                        streaming: true,
                        ..
                    }
                )
            })
        {
            let rows = layout_of(&mut self.blocks, b, &self.look, self.width, self.frame)
                .rows
                .len();
            if rows > self.stream_rows && self.stream_rows > 0 {
                let id = self.blocks[b].id;
                self.anims.push(crate::app::Anim {
                    target: Target::Block {
                        id,
                        from: self.stream_rows,
                        to: rows,
                    },
                    effect: tachyonfx::fx::fade_from_fg(
                        theme::DIM,
                        (180, tachyonfx::Interpolation::QuadOut),
                    ),
                });
            }
            self.stream_rows = rows;
        }

        let mut previous: Option<usize> = None;
        for (i, &(b, r)) in visible.iter().enumerate() {
            let y = area.y + i as u16;
            let focused_block = transcript_focus && self.focused == Some(b);
            let hovered = self.hover == Some(b);
            let toggleable = self.blocks[b].toggleable();
            let expanded = self.blocks[b].expanded;
            let note = matches!(&self.blocks[b].kind, crate::blocks::Kind::Note { .. });
            let layout = layout_of(&mut self.blocks, b, &self.look, self.width, self.frame);
            let row: &Row = &layout.rows[r];
            let heading = layout.heading == Some(r);
            let run = layout.runs.iter().position(|run| run.row == r);
            // The blank line between blocks is nobody's.
            let spacer = row.fill.is_none() && row.bar.is_none() && row.line.spans.is_empty();
            let first_row = !spacer && previous != Some(b);
            if !spacer {
                previous = Some(b);
            }
            let focused = focused_block && !spacer;

            let fill = match (focused, row.fill) {
                (true, Some(fill)) => Some(theme::mix(fill, theme::FOCUS, 0.7)),
                (true, None) if row.logical != crate::blocks::NONE || row.bar.is_some() => {
                    Some(theme::mix(theme::BG, theme::FOCUS, 0.5))
                }
                (_, fill) => fill,
            };
            if let Some(fill) = fill {
                buf.set_style(
                    Rect::new(area.x, y, fill_width, 1),
                    Style::default().bg(fill),
                );
            }
            if let Some(bg) = row.line.style.bg {
                buf.set_style(
                    Rect::new(content_x, y, content_width, 1),
                    Style::default().bg(bg),
                );
            }
            let bar = match (focused, row.bar) {
                (true, _) if row.fill.is_some() || row.logical != crate::blocks::NONE => {
                    Some(("▎", theme::ACCENT))
                }
                (_, bar) => bar,
            };
            if let Some((glyph, colour)) = bar {
                buf.set_string(area.x, y, glyph, Style::default().fg(colour));
            }
            buf.set_line(content_x, y, &row.line, content_width);

            // Markers at the right edge: expand, copy.
            let right = content_x + content_width;
            if let Some(aside) = &row.aside {
                let w = wrap::width(aside) as u16;
                if content_width > w + 30 {
                    buf.set_string(right - 3 - w, y, aside, Style::default().fg(theme::DIM));
                }
            }
            if toggleable && heading {
                // The chevron at the row's start toggles it, as the row does.
                self.map
                    .markers
                    .push((Rect::new(content_x, y, 2, 1), Marker::Toggle(b)));
                let _ = expanded;
            } else if let Some(run) = run {
                let colour = if hovered { theme::ACCENT } else { theme::DIM };
                let rect = Rect::new(right.saturating_sub(6), y, 6, 1);
                buf.set_string(rect.x, y, "⧉ copy", Style::default().fg(colour));
                self.map.markers.push((rect, Marker::CopyRun(b, run)));
            } else if first_row
                && (hovered || focused)
                && row.logical != crate::blocks::NONE
                && !note
            {
                let rect = Rect::new(right.saturating_sub(2), y, 2, 1);
                buf.set_string(rect.x, y, "⧉", Style::default().fg(theme::ACCENT));
                self.map.markers.push((rect, Marker::CopyBlock(b)));
            }

            // The selection, over the text it copies.
            if let Some((a, z)) = selection
                && (b, r) >= (a.block, a.row)
                && (b, r) <= (z.block, z.row)
                && row.logical != crate::blocks::NONE
            {
                let from = if (b, r) == (a.block, a.row) { a.col } else { 0 };
                let to = if (b, r) == (z.block, z.row) {
                    z.col.saturating_add(1)
                } else {
                    usize::MAX
                };
                let text_end = wrap::width(&wrap::text(&row.line));
                let from = from.max(row.col as usize);
                let to = to
                    .min(text_end.max(row.col as usize + 1))
                    .min(content_width as usize);
                if from < to {
                    buf.set_style(
                        Rect::new(content_x + from as u16, y, (to - from) as u16, 1),
                        Style::default().bg(theme::SELECT),
                    );
                }
            }
        }

        // The scrollbar, over an estimate of rows not yet laid out.
        let total: usize = self.blocks.iter().map(|b| b.estimate(self.width)).sum();
        if total > area.height as usize {
            let above: usize = self.blocks[..self.top.0.min(self.blocks.len())]
                .iter()
                .map(|b| b.estimate(self.width))
                .sum::<usize>()
                + self.top.1;
            let position = if self.scroll == Scroll::Tail {
                total.saturating_sub(area.height as usize)
            } else {
                above
            };
            let mut state = ScrollbarState::new(total.saturating_sub(area.height as usize))
                .position(position)
                .viewport_content_length(area.height as usize);
            Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .begin_symbol(None)
                .end_symbol(None)
                .track_symbol(Some(" "))
                .thumb_symbol("▐")
                .thumb_style(Style::default().fg(theme::RULE))
                .render(area, buf, &mut state);
        }

        if self.unseen && self.scroll != Scroll::Tail && area.height > 2 {
            let text = " ↓ new output · Ctrl-End ";
            let w = wrap::width(text) as u16;
            let rect = Rect::new(
                area.x + area.width.saturating_sub(w) / 2,
                area.y + area.height - 1,
                w.min(area.width),
                1,
            );
            buf.set_string(
                rect.x,
                rect.y,
                text,
                Style::default()
                    .fg(theme::INK)
                    .bg(theme::ACCENT)
                    .add_modifier(Modifier::BOLD),
            );
            self.map.below = Some(rect);
        }
    }

    /// Use the same queued settings for the welcome and the status bar.
    fn desired_settings(&self) -> (String, String, String, Option<u64>) {
        let mut provider = self.status.provider.clone();
        let mut model = self.status.model.clone();
        let mut effort = self.status.effort.clone();
        let mut window = self.status.window;
        bruh_tui::kit::desired(
            &self.beside.inbox,
            &mut provider,
            &mut model,
            &mut effort,
            &mut window,
        );
        (provider.label(), model, effort, window)
    }

    /// A session with nothing in it yet: what it is, and where the keys are.
    fn draw_empty(&mut self, buf: &mut Buffer, area: Rect) {
        self.height = area.height as usize;
        self.map.transcript = area;
        self.map.content_x = area.x + GUTTER;
        self.map.markers.clear();
        self.map.below = None;
        self.map.rows = vec![None; area.height as usize];
        let key = |k: &'static str| Span::styled(k, Style::default().fg(theme::ACCENT));
        let what = |w: &'static str| Span::styled(w, Style::default().fg(theme::DIM));
        let mut lines = vec![Line::from(Span::styled(
            "bruh",
            Style::default()
                .fg(theme::TEXT)
                .add_modifier(Modifier::BOLD),
        ))];
        if self.opening {
            lines.push(Line::from(what("opening the session…")));
        } else {
            if area.height >= 6 {
                lines.push(Line::default());
            }
            if self.viewed().is_none() {
                if area.height <= 2 {
                    lines.clear(); // The selection comes before the heading.
                }
                let (_, model, effort, _) = self.desired_settings();
                for (label, value) in [("Model  ", &model), ("Reasoning  ", &effort)] {
                    let room = usize::from(area.width).saturating_sub(label.len());
                    lines.push(Line::from(vec![
                        what(label),
                        Span::styled(
                            if value.ends_with(" (pending)") && room > " (pending)".len() {
                                clip_start(value, room)
                            } else {
                                bruh_tui::clip_columns(value, room)
                            },
                            Style::default().fg(theme::TEXT),
                        ),
                    ]));
                }
                if area.height >= 6 {
                    lines.push(Line::default());
                }
            }
            let mut hints = Line::from(vec![key("F1"), what(" keys")]);
            // Reserve the picker before offering sessions on narrow screens.
            let picker = [key("Ctrl-P"), what(" model   ")];
            let sessions = [key("Ctrl-S"), what(" sessions   ")];
            let commands = [key(":"), what(" commands   ")];
            let width = |hint: &[Span]| hint.iter().map(Span::width).sum::<usize>();
            let room = usize::from(area.width).saturating_sub(hints.width());
            if width(&picker) <= room {
                let room = room - width(&picker);
                if width(&sessions) <= room {
                    hints.spans.splice(0..0, sessions);
                }
                hints.spans.splice(0..0, picker);
                if hints.width() + width(&commands) <= usize::from(area.width) {
                    hints.spans.splice(0..0, commands);
                }
            }
            lines.push(hints);
        }
        let top = area.y + area.height.saturating_sub(lines.len() as u16) / 2;
        for (i, line) in lines.iter().take(area.height as usize).enumerate() {
            let w = (line.width() as u16).min(area.width);
            buf.set_line(
                area.x + area.width.saturating_sub(w) / 2,
                top + i as u16,
                line,
                w,
            );
        }
    }

    /// The composer: a card with a bar on its left. Its last row says how a
    /// dictation is going, what a running turn is doing (and how to stop it),
    /// or which commands fit what is typed after `:`; otherwise it is the
    /// card's padding.
    fn draw_composer(&mut self, buf: &mut Buffer, area: Rect, width: usize) -> Option<(u16, u16)> {
        self.map.composer = area;
        let focused = self.focus == Focus::Composer && self.overlay.is_none();
        let command = bruh_tui::kit::is_command(self.composer.text());
        buf.set_style(
            Rect::new(area.x, area.y, area.width.saturating_sub(1), area.height),
            Style::default().bg(theme::PANEL),
        );
        let accent = match (focused, command) {
            _ if self.dictation.is_some() => theme::ERR,
            (false, _) => theme::RULE,
            (true, true) => theme::WARN,
            (true, false) => theme::ACCENT,
        };
        for y in area.y..area.y + area.height {
            buf.set_string(area.x, y, "▎", Style::default().fg(accent).bg(theme::PANEL));
        }
        let rows = area.height.saturating_sub(2) as usize;
        if let Some(query) = self.search.as_ref().and_then(|search| search.editing()) {
            // Keep the end of a long search and its caret in view.
            let mut query = query;
            let available = width.saturating_sub(7);
            let mut used = 0;
            for (at, grapheme) in
                unicode_segmentation::UnicodeSegmentation::grapheme_indices(query, true).rev()
            {
                used += wrap::width(grapheme);
                if used > available {
                    query = &query[at + grapheme.len()..];
                    break;
                }
            }
            let prompt = format!("Find: {query}");
            buf.set_stringn(
                area.x + GUTTER,
                area.y + 1,
                &prompt,
                width,
                Style::default().fg(theme::TEXT),
            );
            return Some((
                area.x + GUTTER + wrap::width(&prompt).min(width - 1) as u16,
                area.y + 1,
            ));
        }
        let (lines, (row, col)) = self.composer.view(width, rows.max(1));
        let text_x = area.x + GUTTER;
        if self.composer.is_empty() {
            buf.set_string(
                text_x,
                area.y + 1,
                format!("Message {}", self.viewed().unwrap_or("bruh")),
                Style::default().fg(theme::DIM),
            );
        }
        for (i, line) in lines.iter().enumerate() {
            buf.set_stringn(
                text_x,
                area.y + 1 + i as u16,
                line,
                width,
                Style::default().fg(theme::TEXT),
            );
        }
        // Dictated words still being decided, dim.
        if let Some(range) = self.dictation.as_ref().and_then(|d| d.splice.dim()) {
            for (row, from, to) in self.composer.place(width, rows.max(1), range) {
                let to = to.min(width) as u16;
                for x in from as u16..to {
                    buf[(text_x + x, area.y + 1 + row as u16)].set_fg(theme::DIM);
                }
            }
        }
        let info = Rect::new(
            text_x,
            area.y + area.height - 1,
            area.width.saturating_sub(GUTTER + 2),
            1,
        );
        self.draw_activity(buf, info);
        focused.then_some((text_x + col as u16, area.y + 1 + row as u16))
    }

    /// Agents at work, then what waits for the running turn.
    fn beside_rows(&self, width: usize, room: usize) -> Vec<Line<'static>> {
        use bruh_tui::kit;
        let beside = &self.beside;
        if let Some(name) = self.viewed() {
            let entry = beside.agents.iter().find(|agent| agent.name == name);
            let root = if self.running_turn.is_some() {
                "working"
            } else {
                "idle"
            };
            return vec![kit::view_banner(
                name,
                entry,
                &self.look.palette.agents,
                &self.look.places,
                root,
                width,
            )];
        }
        let mut rows = kit::agent_rows(&beside.agents, self.frame, &self.look.places, width, room);
        let room = room - rows.len();
        let pending = beside.inbox.pending.clone();
        rows.extend(kit::queue_rows(
            pending,
            &self.look.palette.agents,
            width,
            room,
        ));
        rows
    }

    fn draw_activity(&mut self, buf: &mut Buffer, area: Rect) {
        let mut spans: Vec<Span> = Vec::new();
        let typed = self.composer.text();
        if let Some(dictating) = &self.dictation {
            spans.push(Span::styled(
                dictating.status(),
                Style::default().fg(theme::ERR),
            ));
        } else if self.quit.prompt {
            spans.push(Span::styled(
                "A turn is still running: (b)ackground, the daemon continues it · (s)top · (c)ancel",
                Style::default().fg(theme::WARN),
            ));
        } else if let Some(prefix) = typed.strip_prefix(':').filter(|t| !t.contains(' ')) {
            let (base, selected) = match &self.completion {
                Some((base, index)) => (base.as_str(), Some(*index)),
                // Tab takes the first: say so before it is pressed.
                None => (prefix, Some(0)),
            };
            let names = crate::commands::completions(base, &self.beside.commands);
            if names.is_empty() {
                spans.push(Span::styled(
                    "no such command",
                    Style::default().fg(theme::DIM),
                ));
            } else {
                // Whole commands, as many as fit, and how many did not.
                let mut used = 0;
                let budget = (area.width as usize).saturating_sub(18);
                for (i, name) in names.iter().enumerate() {
                    let w = name.len() + 3;
                    if used + w > budget {
                        spans.push(Span::styled(
                            format!("+{} ", names.len() - i),
                            Style::default().fg(theme::DIM),
                        ));
                        break;
                    }
                    used += w;
                    let chosen = selected == Some(i);
                    let style = if chosen {
                        Style::default().fg(theme::BRIGHT).bg(theme::SELECT)
                    } else {
                        Style::default().fg(theme::MUTED)
                    };
                    spans.push(Span::styled(format!(" :{name} "), style));
                    spans.push(Span::raw(" "));
                }
                spans.push(Span::styled(" Tab", Style::default().fg(theme::TEXT)));
                spans.push(Span::styled(" complete", Style::default().fg(theme::DIM)));
            }
        } else if let Some(waiting) = bruh_tui::kit::waiting(&self.connection) {
            let line: String = waiting
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect();
            spans.push(Span::styled(
                bruh_tui::clip_columns(&line, area.width as usize),
                Style::default().fg(theme::WARN),
            ));
        } else if self.viewed().is_none() && self.running_turn.is_some() {
            // A pulse moving through blocks, as OpenCode's working indicator.
            let head = (self.frame % 14) as f32;
            let head = if head > 7.0 { 14.0 - head } else { head };
            for i in 0..6 {
                let d = (i as f32 * 1.4 - head).abs();
                let t = (1.0 - d / 3.5).max(0.15);
                spans.push(Span::styled(
                    "▪",
                    Style::default().fg(theme::mix(theme::PANEL, theme::ACCENT, t)),
                ));
            }
            let doing = if self.quit.requested {
                "stopping the turn before quitting".to_string()
            } else if let Some(progress) = &self.progress {
                progress.clone()
            } else {
                // The status bar's pill says the phase; only which tool is news.
                match (&self.status.phase, &self.status.activity) {
                    (pb::Phase::PHASE_RUNNING_TOOLS, Some(tool)) => tool.clone(),
                    _ => String::new(),
                }
            };
            if let Some(started) = self.turn_started {
                spans.push(Span::styled(
                    format!(
                        "  {}",
                        bruh_core::fmt::duration(std::time::Duration::from_secs(
                            started.elapsed().as_secs()
                        ))
                    ),
                    Style::default().fg(theme::MUTED),
                ));
            }
            if !doing.is_empty() {
                spans.push(Span::styled(
                    format!("  {doing}"),
                    Style::default().fg(theme::MUTED),
                ));
            }
            spans.push(Span::styled("    Esc", Style::default().fg(theme::TEXT)));
            spans.push(Span::styled(" interrupt", Style::default().fg(theme::DIM)));
        }
        buf.set_line(area.x, area.y, &Line::from(spans), area.width);
    }

    /// Agents with their state and the background tasks, as far as `room` goes.
    fn beside_spans(&self, width: usize, mut room: usize) -> Vec<Span<'static>> {
        let sep = || Span::styled("  ·  ", Style::default().fg(theme::DIM));
        let mut spans = Vec::new();
        for (count, what) in [
            (self.beside.tasks.running, "bg"),
            (self.beside.tasks.ready, "ready"),
        ] {
            let text = format!("{count} {what}");
            if count > 0 && text.len() + 5 <= room {
                room -= text.len() + 5;
                spans.push(Span::styled(text, Style::default().fg(theme::MUTED)));
                spans.push(sep());
            }
        }
        let mut agents = bruh_tui::kit::agent_spans(
            &self.beside.agents,
            self.frame,
            (width / 3).min(room.saturating_sub(5)),
            &self.look.palette.agents,
        );
        if !agents.is_empty() {
            agents.push(sep());
            spans.splice(0..0, agents);
        }
        spans
    }

    fn draw_status(&mut self, buf: &mut Buffer, area: Rect) {
        let (label, colour) = match self.status.phase {
            _ if !self.connection.is_connected() => ("offline", theme::ERR),
            pb::Phase::PHASE_AWAITING_PROVIDER => ("thinking", theme::ACCENT),
            pb::Phase::PHASE_RUNNING_TOOLS => ("tools", theme::WARN),
            pb::Phase::PHASE_CHECKING_STOP => ("checking", theme::USER),
            _ if self.opening => ("starting", theme::DIM),
            _ if self.running_turn.is_some() => ("working", theme::ACCENT),
            _ => ("idle", theme::mix(theme::BG, theme::OK, 0.75)),
        };
        let pill = format!(" {label} ");
        let pill_width = wrap::width(&pill) as u16;
        self.map.pill = Rect::new(area.x, area.y, pill_width, 1);
        let abbrev = bruh_core::fmt::abbrev;
        let input = bruh_tui::kit::input_tokens(&self.status.cost);
        let mut right: Vec<Span> = Vec::new();
        let toast_text = self.toast.as_ref().map(|(text, _)| text.clone());
        if let Some(toast) = &toast_text {
            right.push(Span::styled(
                format!("✓ {toast}"),
                Style::default().fg(theme::OK),
            ));
            right.push(Span::raw("   "));
        } else if let Some(message) = &self.message {
            right.push(Span::styled(
                bruh_tui::clip_columns(message, (area.width / 2) as usize),
                Style::default().fg(theme::WARN),
            ));
            right.push(Span::raw("   "));
        }
        if !self.mouse {
            right.push(Span::styled(
                "mouse off · Alt-M   ",
                Style::default().fg(theme::WARN),
            ));
        }
        let (plugins, plugins_colour) =
            bruh_tui::kit::plugin_label(&self.beside.plugins, self.status.phase);
        let plugins_width = wrap::width(&plugins);
        if plugins_width > 0 {
            right.push(Span::styled(plugins, Style::default().fg(plugins_colour)));
            right.push(Span::styled("  ·  ", Style::default().fg(theme::DIM)));
        }
        // On a narrow bar a goal's state goes before the totals.
        let totals_start = right.len();
        if plugins_width == 0 || area.width >= 72 {
            right.push(Span::styled(
                format!("{}↑ {}↓", abbrev(input), abbrev(self.status.cost.output)),
                Style::default().fg(theme::MUTED),
            ));
            right.push(Span::styled("  ·  ", Style::default().fg(theme::DIM)));
        }
        let totals = totals_start..right.len();
        let context = self.status.context.unwrap_or(self.status.cost.context);
        let (provider, model, effort, window) = self.desired_settings();
        let (ctx_text, ctx_colour) = match window.filter(|w| *w > 0) {
            Some(window) => {
                let pct = context * 100 / window;
                (
                    format!("{}/{} {pct}%", abbrev(context), abbrev(window)),
                    if pct >= 80 { theme::WARN } else { theme::MUTED },
                )
            }
            None => (abbrev(context), theme::MUTED),
        };
        right.push(Span::styled(ctx_text, Style::default().fg(ctx_colour)));
        let log = self
            .diagnostics
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some((symbol, count, unseen)) = log.tally() {
            let style = match unseen {
                Some(severity) => Style::default()
                    .fg(severity.color())
                    .add_modifier(Modifier::BOLD),
                None => Style::default().fg(theme::DIM),
            };
            right.push(Span::styled(format!("  {symbol} {count}"), style));
        }
        drop(log);
        right.push(Span::raw(" "));
        if self.opening {
            right.clear();
        }
        let sep = || Span::styled(" ❯ ", Style::default().fg(theme::DIM));
        let mut left = vec![Span::styled(
            pill,
            Style::default()
                .fg(theme::INK)
                .bg(colour)
                .add_modifier(Modifier::BOLD),
        )];
        if !self.opening {
            let available = usize::from(area.width.saturating_sub(pill_width + 2));
            let room =
                |right: &[Span]| available.saturating_sub(right.iter().map(Span::width).sum());
            let pending = self.beside.inbox.desired.as_option();
            let model_pending = pending.is_some_and(|d| d.model_pending);
            let effort_pending = pending.is_some_and(|d| d.effort_pending);
            let mut name = model.as_str();
            let mut level = if effort == "default" {
                ""
            } else {
                effort.as_str()
            };
            let mut sep = if level.is_empty() { "" } else { " · " };
            let width =
                |name: &str, sep: &str| wrap::width(name) + wrap::width(sep) + wrap::width(level);
            // The projected effort already has the marker. Share it on narrow bars.
            if model_pending && effort_pending && width(name, sep) > room(&right) {
                name = model.strip_suffix(" (pending)").unwrap_or(&model);
            }
            if width(name, sep) > room(&right) {
                right.drain(totals);
            }
            let space = room(&right);
            let pair_fits = width(name, sep) <= space;
            if !pair_fits && (model_pending || effort_pending) {
                // Prefer a complete pair. If only one value fits, show the
                // requested field with its own marker, never the other field's.
                if width(name, " ") <= space {
                    sep = " ";
                } else {
                    name = if model_pending { &model } else { &effort };
                    level = "";
                    sep = "";
                }
            }
            let mut suffix = format!("{sep}{level}");
            let needed = wrap::width(name) + wrap::width(&suffix);
            left.push(Span::raw(" "));
            if pair_fits && space > needed + wrap::width(&provider) {
                left.push(Span::styled(provider, Style::default().fg(theme::MUTED)));
                left.push(Span::styled("/", Style::default().fg(theme::DIM)));
            }
            let name_room = space.saturating_sub(wrap::width(&suffix));
            let shown = if name_room < 2
                || (name.ends_with(" (pending)") && name_room <= " (pending)".len() + 1)
            {
                suffix.clear();
                bruh_tui::clip_columns(name, space)
            } else {
                clip_start(name, name_room)
            };
            left.push(Span::styled(shown, Style::default().fg(theme::TEXT)));
            left.push(Span::styled(suffix, Style::default().fg(theme::MUTED)));
        }
        // Agents and tasks get the room the state, the model and the counts
        // leave; a message takes it from them, and goes at the next key.
        if !self.opening && toast_text.is_none() && self.message.is_none() {
            let used = Line::from(left.clone()).width() + Line::from(right.clone()).width() + 2;
            let room = (area.width as usize).saturating_sub(used);
            right.splice(0..0, self.beside_spans(area.width as usize, room));
        }
        let right_line = Line::from(right);
        let right_width = right_line
            .width()
            .min(usize::from(area.width.saturating_sub(pill_width + 1)))
            as u16;
        // What is left goes to the directory, cut from its start, and the title.
        let used = Line::from(left.clone()).width() as u16 + 3;
        let room = area.width.saturating_sub(used + right_width + 2) as usize;
        let title = self.title.clone().unwrap_or_default();
        let title_room = if title.is_empty() {
            0
        } else {
            (wrap::width(&title) + 3).min(room / 2)
        };
        let cwd_room = room.saturating_sub(title_room);
        if cwd_room > 4 {
            left.push(sep());
            // The root's calls run where it is attached, once that is another
            // computer.
            let (place, style) = match &self.beside.computer {
                Some(computer) => (
                    bruh_tui::computers::location(computer),
                    bruh_tui::computers::style(computer),
                ),
                None => (self.status.cwd.clone(), Style::default().fg(theme::MUTED)),
            };
            left.push(Span::styled(clip_start(&place, cwd_room), style));
        }
        if title_room > 4 {
            left.push(sep());
            left.push(Span::styled(
                bruh_tui::clip_columns(&title, title_room - 3),
                Style::default().fg(theme::TEXT),
            ));
        }
        let left_line = Line::from(left);
        buf.set_line(
            area.x,
            area.y,
            &left_line,
            area.width.saturating_sub(right_width + 1),
        );
        let rx = area.x + area.width.saturating_sub(right_width);
        buf.set_line(rx, area.y, &right_line, right_width);
        self.map.toast = match toast_text {
            Some(toast) => Rect::new(rx, area.y, wrap::width(&toast) as u16 + 2, 1),
            None => Rect::default(),
        };
    }

    /// Advance every effect by the time since the last frame, over where
    /// its target is drawn now; drop the finished ones.
    fn run_effects(&mut self, buf: &mut Buffer) {
        let now = Instant::now();
        let delta = now
            .duration_since(self.fx_clock)
            .min(std::time::Duration::from_millis(100));
        self.fx_clock = now;
        if self.anims.is_empty() {
            return;
        }
        let area = self.map.transcript;
        let ids: Vec<Option<(u64, usize)>> = self
            .map
            .rows
            .iter()
            .map(|v| v.map(|(b, r)| (self.blocks[b].id, r)))
            .collect();
        for anim in &mut self.anims {
            let rect = match &anim.target {
                Target::Block { id, from, to } => {
                    let ys: Vec<u16> = ids
                        .iter()
                        .enumerate()
                        .filter(|(_, v)| v.is_some_and(|(i, r)| i == *id && r >= *from && r < *to))
                        .map(|(y, _)| y as u16)
                        .collect();
                    match (ys.first(), ys.last()) {
                        (Some(first), Some(last)) => Rect::new(
                            area.x,
                            area.y + first,
                            if self.panel_overlay {
                                self.map.sidebar.x.saturating_sub(area.x)
                            } else {
                                area.width.saturating_sub(1)
                            },
                            last - first + 1,
                        ),
                        _ => Rect::default(),
                    }
                }
                Target::Pill => self.map.pill,
                Target::Toast => self.map.toast,
                Target::Overlay => self
                    .overlay
                    .as_ref()
                    .map_or(Rect::default(), |host| host.rect),
            };
            anim.effect.process(delta.into(), buf, rect);
        }
        self.anims.retain(|anim| !anim.effect.done());
    }
}

/// `text` in `width` columns, cut from its start: a path keeps its end.
fn clip_start(text: &str, width: usize) -> String {
    use unicode_segmentation::UnicodeSegmentation;
    if wrap::width(text) <= width {
        return text.to_string();
    }
    let mut kept: Vec<&str> = Vec::new();
    let mut used = 1;
    for g in text.graphemes(true).rev() {
        let w = wrap::width(g);
        if used + w > width {
            break;
        }
        used += w;
        kept.push(g);
    }
    kept.reverse();
    format!("…{}", kept.concat())
}

impl App {
    /// Terminal-only pass, after selection and effects. The diff sees target
    /// changes even when the visible label stays the same.
    pub fn encode_links(&mut self, buf: &mut Buffer) {
        if self.overlay.is_some() || self.panel_overlay {
            return;
        }
        let x = self.map.content_x;
        for (i, pos) in self.map.rows.iter().enumerate() {
            let Some((b, r)) = *pos else { continue };
            let layout = layout_of(&mut self.blocks, b, &self.look, self.width, self.frame);
            let row = &layout.rows[r].line;
            if row.links.is_empty() {
                continue;
            }
            let y = self.map.transcript.y + i as u16;
            let mut targets = bruh_tui::kit::link_columns(row, self.width);
            for rect in self
                .map
                .markers
                .iter()
                .map(|(rect, _)| rect)
                .chain(self.map.below.iter())
            {
                if rect.top() <= y && y < rect.bottom() {
                    let start = usize::from(rect.left().saturating_sub(x)).min(self.width);
                    let end = usize::from(rect.right().saturating_sub(x)).min(self.width);
                    targets[start..end].fill(None);
                }
            }
            encode_runs(buf, x, y, &targets);
        }
    }
}

/// One self-contained OSC 8 per contiguous, equally styled fragment. Ratatui
/// treats the encoded symbol as a single wide cell; mark its tail too so that
/// removing a link repaints every column even if the text is unchanged.
fn encode_runs(buf: &mut Buffer, x: u16, y: u16, targets: &[Option<&str>]) {
    use ratatui::buffer::CellDiffOption;
    let mut i = 0;
    while i < targets.len() {
        let start = i;
        let first = &buf[(x + i as u16, y)];
        let Some(target) = targets[i] else {
            i += 1;
            continue;
        };
        let mut encoded = format!("\x1b]8;;{target}\x1b\\");
        while i < targets.len() && targets[i] == Some(target) {
            let cell = &buf[(x + i as u16, y)];
            let end = i + usize::from(cell.symbol().cell_width().max(1));
            if cell.style() != first.style()
                || end > targets.len()
                || targets[i..end].contains(&None)
            {
                break;
            }
            encoded.push_str(cell.symbol());
            i = end;
        }
        let Some(width) = std::num::NonZeroU16::new((i - start) as u16) else {
            i += 1;
            continue;
        };
        encoded.push_str("\x1b]8;;\x1b\\");
        buf[(x + start as u16, y)]
            .set_symbol(&encoded)
            .set_diff_option(CellDiffOption::ForcedWidth(width));
        for col in start + 1..i {
            buf[(x + col as u16, y)].set_diff_option(CellDiffOption::Skip);
        }
    }
}
