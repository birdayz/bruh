//! Drawing a frame: only the transcript rows on screen are laid out and
//! drawn; effects run over the drawn buffer last.

use std::time::Instant;

use bruh_proto::pb;
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout as Split, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Scrollbar, ScrollbarOrientation, ScrollbarState, StatefulWidget};

use crate::app::{App, Focus, GUTTER, Marker, RIGHT, Scroll, Target, layout_of};
use crate::blocks::Row;
use crate::theme;
use crate::wrap;

impl App {
    pub fn draw(&mut self, frame: &mut Frame) {
        let area = frame.area();
        self.width = area.width.saturating_sub(GUTTER + RIGHT).max(8) as usize;
        let composer_width = area.width.saturating_sub(4).max(1) as usize;
        let composer_rows = self.composer.height(composer_width) as u16;
        let [transcript, activity, composer, status] = Split::vertical([
            Constraint::Min(1),
            Constraint::Length(1),
            Constraint::Length(composer_rows + 2),
            Constraint::Length(1),
        ])
        .areas(area);
        self.step_scroll();
        let buf = frame.buffer_mut();
        self.draw_transcript(buf, transcript);
        self.draw_activity(buf, activity);
        let caret = self.draw_composer(buf, composer, composer_width);
        self.draw_status(buf, status);
        self.run_effects(buf);
        if let Some(caret) = caret {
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
                        theme::BG,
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
            if toggleable && heading {
                let glyph = if expanded { "▾" } else { "▸" };
                let colour = if hovered || focused {
                    theme::ACCENT
                } else {
                    theme::DIM
                };
                let rect = Rect::new(right.saturating_sub(2), y, 2, 1);
                buf.set_string(rect.x, y, format!("{glyph} "), Style::default().fg(colour));
                self.map.markers.push((rect, Marker::Toggle(b)));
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
                .thumb_style(Style::default().fg(theme::mix(theme::BG, theme::DIM, 0.8)))
                .render(area, buf, &mut state);
        }

        if self.unseen && self.scroll != Scroll::Tail && area.height > 2 {
            let text = " ↓ new output · End ";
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

    fn draw_activity(&mut self, buf: &mut Buffer, area: Rect) {
        let mut spans: Vec<Span> = vec![Span::raw(" ")];
        if self.quit.prompt {
            spans.push(Span::styled(
                "A turn is still running: (b)ackground (the daemon continues it) · (s)top · (c)ancel",
                Style::default().fg(theme::WARN),
            ));
        } else if self.running_turn.is_some() {
            // A pulse moving through blocks, as OpenCode's working indicator.
            let head = (self.frame % 14) as f32;
            let head = if head > 7.0 { 14.0 - head } else { head };
            for i in 0..8 {
                let d = (i as f32 - head).abs();
                let t = (1.0 - d / 3.5).max(0.12);
                spans.push(Span::styled(
                    "■",
                    Style::default().fg(theme::mix(theme::BG, theme::ACCENT, t)),
                ));
            }
            spans.push(Span::styled(
                "  esc ",
                Style::default()
                    .fg(theme::TEXT)
                    .add_modifier(Modifier::BOLD),
            ));
            spans.push(Span::styled("interrupt", Style::default().fg(theme::DIM)));
            let doing = if self.quit.requested {
                "stopping the turn before quitting".to_string()
            } else if let Some(progress) = &self.progress {
                progress.clone()
            } else {
                match self.status.phase {
                    pb::Phase::PHASE_RUNNING_TOOLS => match &self.status.activity {
                        Some(tool) => format!("running {tool}"),
                        None => "running tools".into(),
                    },
                    pb::Phase::PHASE_CHECKING_STOP => "checking".into(),
                    _ => "thinking".into(),
                }
            };
            spans.push(Span::styled(
                format!("   {doing}"),
                Style::default().fg(theme::MUTED),
            ));
            if let Some(started) = self.turn_started {
                spans.push(Span::styled(
                    format!(" · {}s", started.elapsed().as_secs()),
                    Style::default().fg(theme::DIM),
                ));
            }
        } else if self.focus == Focus::Transcript {
            spans.push(Span::styled(
                "j/k move · enter expand · y copy · g/G top/end · esc back",
                Style::default().fg(theme::DIM),
            ));
        }
        buf.set_line(area.x, area.y, &Line::from(spans), area.width);
    }

    fn draw_composer(&mut self, buf: &mut Buffer, area: Rect, width: usize) -> Option<(u16, u16)> {
        self.map.composer = area;
        let focused = self.focus == Focus::Composer;
        buf.set_style(
            Rect::new(
                area.x + 1,
                area.y,
                area.width.saturating_sub(2),
                area.height,
            ),
            Style::default().bg(theme::PANEL),
        );
        let accent = if focused { theme::ACCENT } else { theme::DIM };
        for y in area.y..area.y + area.height {
            buf.set_string(area.x, y, "┃", Style::default().fg(accent));
        }
        let rows = area.height.saturating_sub(2) as usize;
        let (lines, (row, col)) = self.composer.view(width, rows.max(1));
        let text_x = area.x + 3;
        if self.composer.is_empty() {
            buf.set_string(
                text_x,
                area.y + 1,
                "Message bruh…",
                Style::default()
                    .fg(theme::DIM)
                    .add_modifier(Modifier::ITALIC),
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
        // Its last row: who answers, and how to send.
        let info_y = area.y + area.height - 1;
        let mut left = vec![
            Span::styled(
                "bruh",
                Style::default()
                    .fg(theme::ACCENT)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" · ", Style::default().fg(theme::DIM)),
            Span::styled(self.status.model.clone(), Style::default().fg(theme::TEXT)),
        ];
        if self.status.effort != "default" {
            left.push(Span::styled(
                format!(" {}", self.status.effort),
                Style::default().fg(theme::MUTED),
            ));
        }
        buf.set_line(
            text_x,
            info_y,
            &Line::from(left),
            area.width.saturating_sub(4),
        );
        let hint = if self.running_turn.is_some() {
            "enter queue · shift+enter newline"
        } else {
            "enter send · shift+enter newline · tab transcript"
        };
        let w = wrap::width(hint) as u16;
        if area.width > w + 30 {
            buf.set_string(
                area.x + area.width - w - 2,
                info_y,
                hint,
                Style::default().fg(theme::DIM),
            );
        }
        focused.then_some((text_x + col as u16, area.y + 1 + row as u16))
    }

    fn draw_status(&mut self, buf: &mut Buffer, area: Rect) {
        let (label, colour) = match self.status.phase {
            pb::Phase::PHASE_AWAITING_PROVIDER => ("thinking", theme::ACCENT),
            pb::Phase::PHASE_RUNNING_TOOLS => ("tools", theme::WARN),
            pb::Phase::PHASE_CHECKING_STOP => ("checking", theme::USER),
            _ if self.running_turn.is_some() => ("working", theme::ACCENT),
            _ => ("idle", theme::mix(theme::BG, theme::OK, 0.75)),
        };
        let pill = format!(" {label} ");
        let pill_width = wrap::width(&pill) as u16;
        self.map.pill = Rect::new(area.x, area.y, pill_width, 1);
        let sep = || Span::styled(" ❯ ", Style::default().fg(theme::DIM));
        let mut left = vec![
            Span::styled(
                pill,
                Style::default()
                    .fg(theme::INK)
                    .bg(colour)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" "),
            Span::styled(
                self.status.provider.label(),
                Style::default().fg(theme::MUTED),
            ),
            Span::styled("/", Style::default().fg(theme::DIM)),
            Span::styled(self.status.model.clone(), Style::default().fg(theme::TEXT)),
            Span::styled(
                format!(" · {}", self.status.effort),
                Style::default().fg(theme::MUTED),
            ),
            sep(),
            Span::styled(self.status.cwd.clone(), Style::default().fg(theme::MUTED)),
        ];
        if let Some(title) = &self.title {
            left.push(sep());
            left.push(Span::styled(
                title.clone(),
                Style::default().fg(theme::TEXT),
            ));
        }
        let abbrev = bruh_core::fmt::abbrev;
        let input = bruh_tui::kit::input_tokens(&self.status.cost);
        let mut right: Vec<Span> = Vec::new();
        let toast_text = self.toast.as_ref().map(|(text, _)| text.clone());
        if let Some(toast) = &toast_text {
            right.push(Span::styled(
                format!("✓ {toast}"),
                Style::default().fg(theme::OK),
            ));
            right.push(Span::raw("  "));
        } else if let Some(message) = &self.message {
            right.push(Span::styled(
                message.clone(),
                Style::default().fg(theme::WARN),
            ));
            right.push(Span::raw("  "));
        }
        if !self.mouse {
            right.push(Span::styled(
                "mouse off · alt+m ",
                Style::default().fg(theme::WARN),
            ));
        }
        right.push(Span::styled(
            format!("{}↑ {}↓", abbrev(input), abbrev(self.status.cost.output)),
            Style::default().fg(theme::MUTED),
        ));
        let context = self.status.context.unwrap_or(self.status.cost.context);
        let (ctx_text, ctx_colour) = match self.status.window.filter(|w| *w > 0) {
            Some(window) => {
                let pct = context * 100 / window;
                (
                    format!("{}/{} {pct}%", abbrev(context), abbrev(window)),
                    if pct >= 80 { theme::WARN } else { theme::MUTED },
                )
            }
            None => (abbrev(context), theme::MUTED),
        };
        right.push(Span::styled(" · ", Style::default().fg(theme::DIM)));
        right.push(Span::styled(ctx_text, Style::default().fg(ctx_colour)));
        right.push(Span::raw(" "));
        let right_line = Line::from(right);
        let right_width = right_line.width() as u16;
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
                            area.width.saturating_sub(1),
                            last - first + 1,
                        ),
                        _ => Rect::default(),
                    }
                }
                Target::Pill => self.map.pill,
                Target::Toast => self.map.toast,
            };
            anim.effect.process(delta.into(), buf, rect);
        }
        self.anims.retain(|anim| !anim.effect.done());
    }
}

/// A row as plain text with its colours, for writing to the normal screen.
pub fn row_spans(row: &Row) -> (Option<(&'static str, Color)>, &Line<'static>) {
    (row.bar, &row.line)
}
