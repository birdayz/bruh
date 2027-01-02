//! Shared alternate-screen furniture. No I/O or navigation lives here.
use ratatui::{
    Frame,
    layout::{Constraint, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Cell, HighlightSpacing, Paragraph, Row, Table, TableState},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub const ACCENT: Color = Color::Cyan;
pub const SELECTION: Color = Color::Rgb(29, 48, 70);

thread_local! {
    static COMPACT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Draw with `f` in compact panels: one header row (the title, its
/// subtitle at the right) instead of three. The full-screen renderer's
/// overlays draw this way; the inline terminal's alternate screen does not.
pub fn compact<R>(f: impl FnOnce() -> R) -> R {
    COMPACT.with(|c| c.set(true));
    let result = f();
    COMPACT.with(|c| c.set(false));
    result
}

pub fn title() -> Style {
    Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
}

pub fn muted() -> Style {
    Style::default().add_modifier(Modifier::DIM)
}

pub fn selected() -> Style {
    title().bg(SELECTION).remove_modifier(Modifier::DIM)
}

pub fn hints(bindings: &[(&str, &str)]) -> Line<'static> {
    separated_hints(bindings, "  ·  ")
}

pub fn separated_hints(bindings: &[(&str, &str)], separator: &'static str) -> Line<'static> {
    let mut spans = Vec::new();
    for (i, (key, label)) in bindings.iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled(separator, muted()));
        }
        spans.push(Span::styled(key.to_string(), Style::default().fg(ACCENT)));
        spans.push(Span::styled(format!(" {label}"), muted()));
    }
    Line::from(spans)
}

/// Keep headline and hints outside the scrolling content. Tiny screens spend
/// their scarce rows on content first, then the headline, then decoration.
pub fn shell(
    frame: &mut Frame,
    heading: impl Into<String>,
    subtitle: impl Into<String>,
    hint: Line<'static>,
) -> Rect {
    shell_with_subtitle(frame, heading, Line::styled(subtitle.into(), muted()), hint)
}

/// The same shell with semantic subtitle spans, for primary names and dim ids.
/// Existing `shell` callers keep their wholly muted subtitle.
pub fn shell_with_subtitle(
    frame: &mut Frame,
    heading: impl Into<String>,
    subtitle: Line<'static>,
    hint: Line<'static>,
) -> Rect {
    let area = frame.area();
    let xpad = if area.width >= 24 { 2 } else { 0 };
    let ypad = u16::from(area.height >= 10);
    let inner = Rect::new(
        area.x + xpad,
        area.y + ypad,
        area.width.saturating_sub(xpad * 2),
        area.height.saturating_sub(ypad * 2),
    );
    let compact = COMPACT.with(|c| c.get());
    let header = if compact && inner.height >= 6 {
        2
    } else if inner.height >= 8 {
        4
    } else {
        u16::from(inner.height >= 3)
    };
    if header == 2 {
        let heading = heading.into();
        let title_width = heading.width() as u16;
        frame.render_widget(
            Paragraph::new(Line::styled(heading, title())),
            Rect::new(inner.x, inner.y, inner.width, 1),
        );
        let subtitle_width = subtitle.width() as u16;
        let room = inner.width.saturating_sub(title_width + 4);
        if room > 0 {
            let w = subtitle_width.min(room);
            frame.render_widget(
                Paragraph::new(subtitle).alignment(ratatui::layout::Alignment::Right),
                Rect::new(inner.right() - w, inner.y, w, 1),
            );
        }
        rule(frame, Rect::new(inner.x, inner.y + 1, inner.width, 1));
        let footer = if inner.height >= 6 { 2 } else { 0 };
        if footer > 0 {
            frame.render_widget(
                Paragraph::new(hint),
                Rect::new(inner.x, inner.bottom() - 1, inner.width, 1),
            );
        }
        return Rect::new(
            inner.x,
            inner.y + header + 1,
            inner.width,
            inner.height.saturating_sub(header + 1 + footer),
        );
    }
    let footer = if inner.height >= 6 { 2 } else { 0 };
    if header > 0 {
        frame.render_widget(
            Paragraph::new(Line::styled(heading.into(), title())),
            Rect::new(inner.x, inner.y, inner.width, 1),
        );
    }
    if header == 4 {
        frame.render_widget(
            Paragraph::new(subtitle),
            Rect::new(inner.x, inner.y + 1, inner.width, 1),
        );
        rule(frame, Rect::new(inner.x, inner.y + 2, inner.width, 1));
    }
    if footer > 0 {
        rule(
            frame,
            Rect::new(inner.x, inner.bottom() - 2, inner.width, 1),
        );
        frame.render_widget(
            Paragraph::new(hint),
            Rect::new(inner.x, inner.bottom() - 1, inner.width, 1),
        );
    }
    Rect::new(
        inner.x,
        inner.y + header,
        inner.width,
        inner.height.saturating_sub(header + footer),
    )
}

fn rule(frame: &mut Frame, area: Rect) {
    frame.render_widget(
        Paragraph::new("─".repeat(area.width as usize)).style(Style::default().fg(Color::DarkGray)),
        area,
    );
}

/// One line, bounded by display columns, never splitting a grapheme or sending
/// control characters from catalog metadata to the terminal.
pub fn fit(text: &str, width: u16) -> String {
    let text: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if text.width() <= width as usize {
        return text;
    }
    if width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0;
    for grapheme in text.graphemes(true) {
        let n = grapheme.width();
        if used + n >= width as usize {
            break;
        }
        out.push_str(grapheme);
        used += n;
    }
    out.push('…');
    out
}

pub fn table(
    frame: &mut Frame,
    area: Rect,
    columns: &[(&str, u16)],
    rows: Vec<Vec<Line<'static>>>,
    cursor: usize,
) {
    table_at(
        frame,
        area,
        columns,
        rows,
        Some(cursor),
        &std::cell::Cell::new(0),
    );
}

pub fn table_at(
    frame: &mut Frame,
    area: Rect,
    columns: &[(&str, u16)],
    rows: Vec<Vec<Line<'static>>>,
    selection: Option<usize>,
    offset: &std::cell::Cell<usize>,
) {
    let cursor = selection.unwrap_or(usize::MAX);
    let header_height = u16::from(area.height >= 3);
    let visible = area.height.saturating_sub(header_height) as usize;
    let first = offset.get().min(rows.len().saturating_sub(visible));
    let mut state = TableState::new()
        .with_selected(selection)
        .with_offset(first);
    let rows = rows.into_iter().enumerate().map(|(index, cells)| {
        Row::new(
            cells
                .into_iter()
                .zip(columns)
                .enumerate()
                .map(|(column, (line, (_, width)))| {
                    // Cell contents are already styled; clamp each span without losing
                    // its style. Most cells are one span, including metadata.
                    let mut remaining = *width;
                    let mut spans = Vec::new();
                    for span in line.spans {
                        let text = fit(&span.content, remaining);
                        remaining = remaining.saturating_sub(text.width() as u16);
                        spans.push(Span::styled(text, span.style));
                        if remaining == 0 {
                            break;
                        }
                    }
                    let style = if index == cursor && column == 0 {
                        title()
                    } else {
                        line.style
                    };
                    Cell::from(Line::from(spans).style(style))
                })
                .collect::<Vec<_>>(),
        )
    });
    let mut table = Table::new(
        rows,
        columns.iter().map(|(_, width)| Constraint::Length(*width)),
    )
    .column_spacing(2)
    .row_highlight_style(
        Style::default()
            .bg(SELECTION)
            .add_modifier(Modifier::BOLD)
            .remove_modifier(Modifier::DIM),
    )
    .highlight_symbol(Line::styled("❯ ", title()))
    .highlight_spacing(HighlightSpacing::Always);
    if header_height > 0 {
        table = table
            .header(Row::new(columns.iter().map(|(label, _)| Cell::from(*label))).style(title()));
    }
    frame.render_stateful_widget(table, area, &mut state);
    offset.set(state.offset());
}

/// The same scrolling selection treatment for model lists and action menus.
pub fn list(frame: &mut Frame, area: Rect, rows: Vec<Line<'static>>, cursor: usize) {
    let start = cursor.saturating_sub((area.height as usize).saturating_sub(1));
    for (i, line) in rows
        .into_iter()
        .enumerate()
        .skip(start)
        .take(area.height as usize)
    {
        let selected_row = i == cursor;
        let mut spans = vec![Span::raw(if selected_row { "❯ " } else { "  " })];
        spans.extend(line.spans);
        let row = Rect::new(area.x, area.y + (i - start) as u16, area.width, 1);
        frame.render_widget(
            Paragraph::new(Line::from(spans)).style(if selected_row {
                selected()
            } else {
                Style::default()
            }),
            row,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    #[test]
    fn truncation_respects_graphemes_columns_and_controls() {
        assert_eq!(fit("a\nb", 9), "a b");
        assert_eq!(fit("ab界e\u{301}xyz", 6), "ab界e\u{301}…");
        for width in 0..20 {
            assert!(fit("界界e\u{301} long label", width).width() <= width as usize);
        }
    }

    #[test]
    fn styled_subtitles_preserve_primary_text_without_changing_plain_callers() {
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        terminal
            .draw(|frame| {
                shell(frame, "Headline", "Subtitle", hints(&[]));
            })
            .unwrap();
        assert!(
            terminal.backend().buffer()[(2, 2)]
                .modifier
                .contains(Modifier::DIM)
        );
        terminal
            .draw(|frame| {
                shell_with_subtitle(
                    frame,
                    "Headline",
                    Line::from(vec![Span::raw("Label"), Span::styled(" [id]", muted())]),
                    hints(&[]),
                );
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert!(!buffer[(2, 2)].modifier.contains(Modifier::DIM));
        assert!(buffer[(8, 2)].modifier.contains(Modifier::DIM));
    }

    #[test]
    fn tiny_screens_and_scrolled_lists_keep_the_selection() {
        for width in [1, 2, 18, 60, 120] {
            for height in [1, 2, 5, 10, 24] {
                let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
                terminal
                    .draw(|frame| {
                        let area = shell(frame, "Headline", "Subtitle", hints(&[("Esc", "close")]));
                        list(
                            frame,
                            area,
                            (0..50).map(|i| Line::raw(format!("row-{i}"))).collect(),
                            49,
                        );
                    })
                    .unwrap();
                let buffer = terminal.backend().buffer();
                assert!(
                    buffer.content.iter().any(|cell| cell.symbol() == "❯"),
                    "{width}×{height}: {buffer:?}"
                );
                assert!(buffer.content.iter().any(|cell| cell.bg == SELECTION));
            }
        }
    }
}
