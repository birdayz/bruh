//! The session panel. Layout is cached by content width; only its own
//! viewport moves when the panel scrolls.

use std::sync::Arc;

use bruh_proto::pb;
use pb::{PanelTone, panel_block::Kind, panel_step::State, panel_table::Align};
use ratatui::buffer::{Buffer, CellWidth};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;

use crate::theme;

#[derive(Default)]
pub(crate) struct Sidebar {
    panel: Arc<pb::Panel>,
    layout: Option<Layout>,
    top: usize,
    last_top: Option<usize>,
}

struct Layout {
    width: usize,
    rows: Vec<Line<'static>>,
}

impl Sidebar {
    pub(crate) fn replace(&mut self, panel: Arc<pb::Panel>) {
        if !Arc::ptr_eq(&self.panel, &panel) {
            self.panel = panel;
            self.layout = None;
            self.last_top = None;
        }
    }

    pub(crate) fn scroll(&mut self, rows: i32) {
        self.top = self
            .top
            .saturating_add_signed(rows as isize)
            .min(self.last_top.unwrap_or(usize::MAX));
    }

    pub(crate) fn home(&mut self) {
        self.top = 0;
    }

    pub(crate) fn end(&mut self) {
        self.top = self.last_top.unwrap_or(usize::MAX);
    }

    pub(crate) fn reset(&mut self) {
        self.home();
    }

    pub(crate) fn draw(&mut self, buf: &mut Buffer, area: Rect) {
        let area = area.intersection(buf.area);
        if area.is_empty() {
            return;
        }
        // Clear underlying glyphs as well as colours when this is an overlay.
        for pos in area.positions() {
            let cell = &mut buf[pos];
            cell.reset();
            cell.set_bg(theme::CARD);
        }

        let left = if area.width >= 18 {
            3
        } else {
            u16::from(area.width >= 7)
        };
        let right = if area.width >= 18 {
            2
        } else {
            u16::from(area.width >= 7)
        };
        let x = area.x + left;
        let width = area.width - left - right;
        let first = area.y;
        let height = area.height as usize;
        let rule = theme::mix(theme::CARD, theme::RULE, 0.68);
        if left > 0 {
            for y in area.top()..area.bottom() {
                buf.set_string(area.x, y, "│", fg(rule));
            }
        }

        let width = width as usize;
        if self
            .layout
            .as_ref()
            .is_none_or(|layout| layout.width != width)
        {
            self.layout = Some(Layout {
                width,
                rows: layout(&self.panel, width),
            });
        }
        let rows = &self.layout.as_ref().expect("sidebar laid out").rows;
        let last_top = rows.len().saturating_sub(height);
        self.last_top = Some(last_top);
        self.top = self.top.min(last_top);
        for (i, row) in rows.iter().skip(self.top).take(height).enumerate() {
            buf.set_line(x, first + i as u16, row, width as u16);
        }

        if last_top > 0 && right > 0 {
            let thumb = (height * height / rows.len()).max(1);
            let thumb_top = ((height - thumb) as u64 * self.top as u64 / last_top as u64) as usize;
            for i in 0..height {
                let (glyph, color) = if (thumb_top..thumb_top + thumb).contains(&i) {
                    ("┃", theme::DIM)
                } else {
                    ("│", rule)
                };
                buf.set_string(area.right() - 1, first + i as u16, glyph, fg(color));
            }
        }
    }
}

fn fg(color: Color) -> Style {
    Style::default().fg(color)
}

fn strong(color: Color) -> Style {
    fg(color).add_modifier(Modifier::BOLD)
}

fn tone(tone: Option<PanelTone>, neutral: Color) -> Color {
    match tone {
        Some(PanelTone::Good) => theme::OK,
        Some(PanelTone::Warn) => theme::WARN,
        Some(PanelTone::Bad) => theme::ERR,
        Some(PanelTone::Info) => theme::CYAN,
        _ => neutral,
    }
}

fn user_span(text: &str, style: Style) -> Span<'static> {
    Span::styled(safe(text), style)
}

/// Never send terminal control sequences to the buffer. Show control
/// pictures where possible, and neutralize bidi formatting controls, but
/// preserve grapheme-forming characters such as ZWJ and variation selectors.
fn safe(text: &str) -> String {
    let mut chars = text.chars().peekable();
    let mut out = String::with_capacity(text.len());
    while let Some(c) = chars.next() {
        match c {
            '\r' if chars.peek() == Some(&'\n') => {}
            '\n' | '\u{2028}' | '\u{2029}' => out.push('\n'),
            '\t' => out.push_str("    "),
            '\0'..='\u{1f}' => out.push(char::from_u32(0x2400 + c as u32).unwrap()),
            '\u{7f}' => out.push('␡'),
            '\u{80}'..='\u{9f}'
            | '\u{061c}'
            | '\u{200e}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}' => out.push('�'),
            _ => out.push(c),
        }
    }
    out
}

/// The same two inline constructs as the web renderer. Unmatched delimiters
/// stay literal; nothing is interpreted as links, escapes, or rich markup.
fn inline(text: &str, style: Style) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    let mut from = 0;
    for (i, marker) in text.match_indices(['*', '`']) {
        if i < from {
            continue;
        }
        let delimiter = if marker == "*" { "**" } else { "`" };
        let Some(rest) = text[i..].strip_prefix(delimiter) else {
            continue;
        };
        let Some(len) = rest.find(marker).filter(|len| *len > 0) else {
            continue;
        };
        if !rest[len..].starts_with(delimiter) {
            continue;
        }
        if from < i {
            out.push(user_span(&text[from..i], style));
        }
        let highlight = if marker == "*" {
            style.add_modifier(Modifier::BOLD)
        } else {
            fg(theme::CYAN).bg(theme::PANEL)
        };
        out.push(user_span(&rest[..len], highlight));
        from = i + delimiter.len() * 2 + len;
    }
    if from < text.len() {
        out.push(user_span(&text[from..], style));
    }
    out
}

fn cells(text: &str) -> usize {
    text.graphemes(true)
        .map(|g| usize::from(g.cell_width()).max(1))
        .sum()
}

fn natural(text: &str) -> usize {
    text.split('\n').map(cells).max().unwrap_or_default()
}

struct Glyph<'a> {
    text: &'a str,
    width: usize,
    style: Style,
}

fn wrapped(spans: Vec<Span<'static>>, width: usize) -> Vec<Line<'static>> {
    debug_assert!(width > 0);
    let text: String = spans.iter().map(|span| span.content.as_ref()).collect();
    let mut styles = spans.iter();
    let mut style = Style::default();
    let mut until = 0;
    let mut glyphs = Vec::new();
    let mut rows = Vec::new();
    for (i, g) in text.grapheme_indices(true) {
        if g == "\n" {
            wrap_line(&glyphs, width, &mut rows);
            glyphs.clear();
            continue;
        }
        while i >= until {
            let span = styles.next().expect("span covers its graphemes");
            until += span.content.len();
            style = span.style;
        }
        let size = usize::from(g.cell_width());
        // An orphaned zero-width grapheme or a wide glyph in a one-cell
        // viewport still gets a visible cell instead of hiding the line tail.
        let (text, width) = if size == 0 || size > width {
            ("�", 1)
        } else {
            (g, size)
        };
        glyphs.push(Glyph { text, width, style });
    }
    wrap_line(&glyphs, width, &mut rows);
    rows
}

fn wrap_line(glyphs: &[Glyph<'_>], width: usize, rows: &mut Vec<Line<'static>>) {
    let mut start = 0;
    loop {
        let mut end = start;
        let mut used = 0;
        let mut space = None;
        while let Some(g) = glyphs.get(end) {
            let breakable = g.text == " " && g.style.bg.is_none();
            if used + g.width > width {
                if !breakable && let Some(space) = space {
                    end = space;
                }
                break;
            }
            if breakable && end > start {
                space = Some(end);
            }
            used += g.width;
            end += 1;
        }
        let mut row: Vec<Span<'static>> = Vec::new();
        for g in &glyphs[start..end] {
            if let Some(last) = row.last_mut().filter(|last| last.style == g.style) {
                last.content.to_mut().push_str(g.text);
            } else {
                row.push(Span::styled(g.text.to_owned(), g.style));
            }
        }
        rows.push(Line::from(row));
        if end == glyphs.len() {
            break;
        }
        start = end + usize::from(glyphs[end].text == " " && glyphs[end].style.bg.is_none());
        if start == glyphs.len() {
            break;
        }
    }
}

fn pad(n: usize) -> Span<'static> {
    Span::raw(" ".repeat(n))
}

fn hanging(
    marker: Span<'static>,
    mut text: Vec<Span<'static>>,
    width: usize,
) -> Vec<Line<'static>> {
    let indent = cells(&marker.content);
    if width.saturating_sub(indent) < 2 {
        text.insert(0, marker);
        return wrapped(text, width);
    }
    let mut rows = wrapped(text, width - indent);
    for (i, row) in rows.iter_mut().enumerate() {
        row.spans
            .insert(0, if i == 0 { marker.clone() } else { pad(indent) });
    }
    rows
}

/// Lay out styled columns without depending on `Line::width`, which does not
/// count terminal cell widths identically to `Buffer::set_line`.
fn columns(cols: Vec<(usize, bool, Vec<Span<'static>>)>, gap: usize) -> Vec<Line<'static>> {
    let mut cols: Vec<_> = cols
        .into_iter()
        .map(|(width, right, text)| (width, right, wrapped(text, width).into_iter()))
        .collect();
    let height = cols
        .iter()
        .map(|(_, _, rows)| rows.len())
        .max()
        .unwrap_or_default();
    let mut out = Vec::with_capacity(height);
    for _ in 0..height {
        let mut row = Vec::new();
        for (width, right, lines) in &mut cols {
            if !row.is_empty() {
                row.push(pad(gap));
            }
            let line = lines.next().unwrap_or_default();
            let padding = *width - line.spans.iter().map(|s| cells(&s.content)).sum::<usize>();
            if *right && padding > 0 {
                row.push(pad(padding));
            }
            row.extend(line.spans);
            if !*right && padding > 0 {
                row.push(pad(padding));
            }
        }
        out.push(Line::from(row));
    }
    out
}

fn note(text: Option<&str>, width: usize, out: &mut Vec<Line<'static>>) {
    if let Some(text) = text.filter(|text| !text.is_empty()) {
        out.extend(hanging(
            Span::raw("  "),
            vec![user_span(text, fg(theme::MUTED))],
            width,
        ));
    }
}

fn layout(panel: &pb::Panel, width: usize) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    if panel.sections.is_empty() {
        out.extend(hanging(
            Span::styled("◇ ", fg(theme::DIM)),
            vec![Span::styled("No sections published", fg(theme::MUTED))],
            width,
        ));
        return out;
    }
    for (i, section) in panel.sections.iter().enumerate() {
        if i != 0 {
            out.push(Line::default());
            out.push(Line::styled(
                "─".repeat(width),
                fg(theme::mix(theme::CARD, theme::RULE, 0.58)),
            ));
            out.push(Line::default());
        }
        let marker = Span::styled("▎ ", fg(theme::ACCENT));
        let title = user_span(&section.title, strong(theme::BRIGHT));
        let title_width = natural(&title.content) + 2;
        let badge = section.badge.as_option().map(|badge| {
            let color = tone(badge.tone.as_known(), theme::MUTED);
            let text = safe(&badge.text);
            Span::styled(
                format!(" {text} "),
                strong(color).bg(theme::mix(theme::CARD, color, 0.16)),
            )
        });
        let inline_badge = badge.as_ref().filter(|badge| {
            !title.content.contains('\n')
                && !badge.content.contains('\n')
                && title_width + 2 + natural(&badge.content) <= width
        });
        if let Some(badge) = inline_badge {
            out.extend(columns(
                vec![
                    (title_width, false, vec![marker, title]),
                    (width - title_width - 2, true, vec![badge.clone()]),
                ],
                2,
            ));
        } else {
            out.extend(hanging(marker, vec![title], width));
        }
        if !section.agent.is_empty() && section.agent != "root" {
            out.extend(hanging(
                Span::styled("↳ ", fg(theme::DIM)),
                vec![user_span(&section.agent, fg(theme::MUTED))],
                width,
            ));
        }
        if inline_badge.is_none()
            && let Some(badge) = badge
        {
            out.extend(hanging(Span::raw("  "), vec![badge], width));
        }
        for kind in section
            .blocks
            .iter()
            .filter_map(|block| block.kind.as_ref())
        {
            let before = out.len();
            out.push(Line::default());
            block(kind, width, &mut out);
            if out.len() == before + 1 {
                out.pop();
            }
        }
    }
    out
}

fn block(kind: &Kind, width: usize, out: &mut Vec<Line<'static>>) {
    match kind {
        Kind::Checklist(block) => {
            for item in &block.items {
                let (marker, color) = match item.state.as_known() {
                    Some(State::Doing) => ("◐ ", theme::ACCENT),
                    Some(State::Done) => ("✓ ", theme::OK),
                    Some(State::Failed) => ("× ", theme::ERR),
                    Some(State::Skipped) => ("– ", theme::DIM),
                    _ => ("○ ", theme::DIM),
                };
                out.extend(hanging(
                    Span::styled(marker, fg(color)),
                    vec![user_span(&item.text, fg(theme::TEXT))],
                    width,
                ));
                note(item.note.as_deref(), width, out);
            }
        }
        Kind::Progress(block) => progress(block, width, out),
        Kind::Stats(block) => stats(block, width, out),
        Kind::Fields(block) => {
            let label_width = block
                .rows
                .iter()
                .map(|row| natural(&safe(&row.label)))
                .max()
                .unwrap_or(1)
                .max(1);
            for row in &block.rows {
                let color = tone(
                    row.tone.as_known(),
                    if row.mono { theme::CYAN } else { theme::TEXT },
                );
                let value = if row.mono {
                    fg(color).bg(theme::PANEL)
                } else {
                    fg(color)
                };
                pair(
                    user_span(&row.label, fg(theme::MUTED)),
                    user_span(&row.value, value),
                    label_width,
                    width,
                    out,
                );
            }
        }
        Kind::List(block) => {
            for item in &block.items {
                let color = tone(item.tone.as_known(), theme::TEXT);
                out.extend(hanging(
                    Span::styled("• ", fg(tone(item.tone.as_known(), theme::DIM))),
                    inline(&item.text, fg(color)),
                    width,
                ));
                note(item.note.as_deref(), width, out);
            }
        }
        Kind::Text(block) => out.extend(wrapped(inline(&block.text, fg(theme::TEXT)), width)),
        Kind::Table(block) => table(block, width, out),
        Kind::Widget(widget) => {
            let title = widget
                .title
                .as_deref()
                .filter(|title| !title.is_empty())
                .unwrap_or(if widget.id.is_empty() {
                    "Widget"
                } else {
                    &widget.id
                });
            let title = user_span(title, strong(theme::MUTED));
            let label = Span::styled("Web only", fg(theme::DIM));
            let inline = natural(&title.content) + cells(&label.content) + 7 <= width
                && !title.content.contains('\n');
            let spans = if inline {
                vec![title, Span::styled("  ·  ", fg(theme::RULE)), label]
            } else {
                vec![title, Span::raw("\n"), label]
            };
            out.extend(hanging(Span::styled("◇ ", fg(theme::DIM)), spans, width));
        }
    }
}

fn progress(block: &pb::PanelProgress, width: usize, out: &mut Vec<Line<'static>>) {
    fn number(value: f64) -> String {
        if value.is_finite() && value != 0.0 && !(0.001..1e9).contains(&value.abs()) {
            format!("{value:e}")
        } else {
            value.to_string()
        }
    }
    let color = tone(block.tone.as_known(), theme::ACCENT);
    let label = user_span(&block.label, strong(theme::TEXT));
    let amount = format!("{} / {}", number(block.value), number(block.max));
    let count = amount.len();
    let amount = Span::styled(amount, strong(color));
    if label.content.is_empty() {
        out.extend(wrapped(vec![amount], width));
    } else if natural(&label.content) + count + 2 <= width && !label.content.contains('\n') {
        out.extend(columns(
            vec![
                (width - count - 2, false, vec![label]),
                (count, true, vec![amount]),
            ],
            2,
        ));
    } else {
        out.extend(wrapped(vec![label, Span::raw("\n"), amount], width));
    }
    let fraction = if block.max.is_finite() && block.max > 0.0 && block.value.is_finite() {
        (block.value / block.max).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let half_cells = (fraction * width as f64 * 2.0).round() as usize;
    let fill = half_cells / 2;
    let partial = half_cells % 2;
    out.push(Line::from(vec![
        Span::styled("━".repeat(fill), fg(color)),
        Span::styled("╸".repeat(partial), fg(color)),
        Span::styled("─".repeat(width - fill - partial), fg(theme::RULE)),
    ]));
    note(block.note.as_deref(), width, out);
}

fn stats(block: &pb::PanelStats, width: usize, out: &mut Vec<Line<'static>>) {
    let mut columns_in_row = Vec::new();
    let mut used = 0;
    for item in &block.items {
        let val = user_span(
            &item.value,
            strong(tone(item.tone.as_known(), theme::BRIGHT)),
        );
        let label = user_span(&item.label, fg(theme::MUTED));
        let size = natural(&val.content)
            .max(natural(&label.content))
            .clamp(1, width);
        if columns_in_row.len() == 3 || used + size > width {
            out.extend(columns(std::mem::take(&mut columns_in_row), 3));
            out.push(Line::default());
            used = 0;
        }
        columns_in_row.push((size, false, vec![val, Span::raw("\n"), label]));
        used += size + 3;
    }
    out.extend(columns(columns_in_row, 3));
}

fn pair(
    label: Span<'static>,
    value: Span<'static>,
    label_width: usize,
    width: usize,
    out: &mut Vec<Line<'static>>,
) {
    if label_width > 0 && label_width + 2 <= width / 2 && !label.content.contains('\n') {
        out.extend(columns(
            vec![
                (label_width, false, vec![label]),
                (width - label_width - 2, false, vec![value]),
            ],
            2,
        ));
    } else {
        out.extend(wrapped(vec![label], width));
        out.extend(hanging(Span::raw("  "), vec![value], width));
    }
}

fn table(block: &pb::PanelTable, width: usize, out: &mut Vec<Line<'static>>) {
    let count = block.columns.len().max(
        block
            .rows
            .iter()
            .map(|row| row.cells.len())
            .max()
            .unwrap_or_default(),
    );
    if count == 0 {
        return;
    }
    let headers: Vec<_> = (0..count)
        .map(|i| {
            block
                .columns
                .get(i)
                .map_or_else(|| format!("Column {}", i + 1), |label| safe(label))
        })
        .collect();
    let rows: Vec<Vec<_>> = block
        .rows
        .iter()
        .map(|row| row.cells.iter().map(|cell| safe(cell)).collect())
        .collect();
    let sizes: Vec<_> = headers
        .iter()
        .enumerate()
        .map(|(i, label)| {
            rows.iter()
                .filter_map(|row| row.get(i))
                .map(|cell| natural(cell))
                .fold(natural(label).max(1), usize::max)
        })
        .collect();
    let total = sizes.iter().sum::<usize>() + 2 * (count - 1);
    if total <= width {
        let col_layout = |row: &[String], style| {
            columns(
                sizes
                    .iter()
                    .enumerate()
                    .map(|(i, &size)| {
                        let right =
                            block.align.get(i).and_then(|a| a.as_known()) == Some(Align::Right);
                        let text = row.get(i).cloned().unwrap_or_default();
                        (size, right, vec![Span::styled(text, style)])
                    })
                    .collect(),
                2,
            )
        };
        out.extend(col_layout(&headers, strong(theme::MUTED)));
        if !rows.is_empty() {
            out.push(Line::styled("─".repeat(total), fg(theme::RULE)));
        }
        for row in rows {
            out.extend(col_layout(&row, fg(theme::TEXT)));
        }
    } else if rows.is_empty() {
        for header in headers {
            out.extend(wrapped(
                vec![Span::styled(header, strong(theme::MUTED))],
                width,
            ));
        }
    } else {
        let label_width = headers
            .iter()
            .map(|label| natural(label))
            .max()
            .unwrap_or(1);
        for (i, row) in rows.iter().enumerate() {
            if i != 0 {
                out.push(Line::default());
            }
            out.extend(wrapped(
                vec![Span::styled(format!("Row {}", i + 1), strong(theme::DIM))],
                width,
            ));
            for (j, label) in headers.iter().enumerate() {
                let label = if label.is_empty() {
                    format!("Column {}", j + 1)
                } else {
                    label.clone()
                };
                let value = row.get(j).cloned().unwrap_or_else(|| "—".to_owned());
                pair(
                    Span::styled(label, fg(theme::MUTED)),
                    Span::styled(value, fg(theme::TEXT)),
                    label_width,
                    width,
                    out,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn published(title: &str, kinds: Vec<Kind>) -> Arc<pb::Panel> {
        Arc::new(pb::Panel {
            sections: vec![pb::PanelSection {
                title: title.into(),
                agent: "researcher".into(),
                badge: Some(pb::PanelBadge {
                    text: "Review".into(),
                    tone: PanelTone::Warn.into(),
                    ..Default::default()
                })
                .into(),
                blocks: kinds
                    .into_iter()
                    .map(|kind| pb::PanelBlock {
                        kind: Some(kind),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            }],
            ..Default::default()
        })
    }

    fn draw(sidebar: &mut Sidebar, width: u16, height: u16) -> Buffer {
        let area = Rect::new(0, 0, width, height);
        let mut buf = Buffer::empty(area);
        sidebar.draw(&mut buf, area);
        buf
    }

    fn contents(buf: &Buffer) -> String {
        (buf.area.top()..buf.area.bottom())
            .map(|y| {
                (buf.area.left()..buf.area.right())
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn inventory() -> pb::PanelTable {
        pb::PanelTable {
            columns: vec!["Artifact".into(), "Build count".into()],
            align: vec![Align::Left.into(), Align::Right.into()],
            rows: vec![pb::PanelTableRow {
                cells: vec!["release".into(), "123".into()],
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[test]
    fn displays_all_native_blocks_and_the_widget_name() {
        let mut sidebar = Sidebar::default();
        sidebar.replace(published(
            "Deployment",
            vec![
                pb::PanelChecklist {
                    items: vec![pb::PanelStep {
                        text: "Build".into(),
                        state: State::Done.into(),
                        note: Some("Cache hit".into()),
                        ..Default::default()
                    }],
                    ..Default::default()
                }
                .into(),
                pb::PanelProgress {
                    label: "Packages".into(),
                    value: 3.0,
                    max: 4.0,
                    note: Some("One remaining".into()),
                    ..Default::default()
                }
                .into(),
                pb::PanelStats {
                    items: vec![pb::PanelStat {
                        label: "Files".into(),
                        value: "24".into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                }
                .into(),
                pb::PanelFields {
                    rows: vec![pb::PanelField {
                        label: "Output".into(),
                        value: "./out".into(),
                        mono: true,
                        ..Default::default()
                    }],
                    ..Default::default()
                }
                .into(),
                pb::PanelList {
                    items: vec![pb::PanelListItem {
                        text: "Upload".into(),
                        note: Some("Job queued".into()),
                        ..Default::default()
                    }],
                    ..Default::default()
                }
                .into(),
                pb::PanelText {
                    text: "**Ready** to `publish`".into(),
                    ..Default::default()
                }
                .into(),
                inventory().into(),
                pb::PanelWidget {
                    title: Some("Timeline".into()),
                    ..Default::default()
                }
                .into(),
            ],
        ));
        let buf = draw(&mut sidebar, 46, 40);
        let text = contents(&buf);
        for displayed in [
            "Deployment",
            "researcher",
            "Review",
            "✓ Build",
            "Cache hit",
            "Packages",
            "3 / 4",
            "━━━",
            "One remaining",
            "Files",
            "24",
            "Output",
            "./out",
            "• Upload",
            "Job queued",
            "Ready to publish",
            "Build count",
            "release",
            "123",
            "Timeline",
            "Web only",
        ] {
            assert!(text.contains(displayed), "Missing {displayed:?}:\n{text}");
        }
        let y = text
            .lines()
            .position(|row| row.contains("Ready to publish"))
            .unwrap() as u16;
        assert!(buf[(3, y)].modifier.contains(Modifier::BOLD));
        assert_eq!(buf[(12, y)].bg, theme::PANEL);
    }

    #[test]
    fn tables_right_align_when_wide_and_stack_without_losing_columns() {
        let table = inventory();
        let wide = layout(&published("Report", vec![table.clone().into()]), 40);
        let heading = crate::wrap::text(&wide[3]);
        let data = crate::wrap::text(&wide[5]);
        assert_eq!(
            heading.find("Build count").unwrap() + "Build count".len(),
            data.find("123").unwrap() + 3
        );

        let mut sidebar = Sidebar::default();
        sidebar.replace(published("Report", vec![table.into()]));
        let narrow = contents(&draw(&mut sidebar, 16, 20));
        for item in [
            "Row 1",
            "Artifact",
            "release",
            "Build count",
            "123",
            "Review",
        ] {
            assert!(narrow.contains(item), "Missing {item:?}:\n{narrow}");
        }
    }

    #[test]
    fn wraps_graphemes_and_replaces_terminal_controls_inside_its_area() {
        let mut sidebar = Sidebar::default();
        sidebar.replace(published(
            "国👩‍💻",
            vec![
                pb::PanelText {
                    text: "e\u{301}👩‍💻字 \u{1b}[3m\r\nnext\u{202e}!".into(),
                    ..Default::default()
                }
                .into(),
            ],
        ));
        let mut buf = Buffer::empty(Rect::new(2, 4, 17, 24));
        buf.set_string(2, 4, "Outside", Style::default());
        sidebar.draw(&mut buf, Rect::new(2, 5, 14, 21));
        let text = contents(&buf);
        for item in ["Outside", "国 👩‍💻", "e\u{301}👩‍💻 字", "␛[3m", "next�!"]
        {
            assert!(text.contains(item), "Missing {item:?}:\n{text}");
        }
        assert!(!text.contains(['\u{1b}', '\r', '\u{202e}']));
        let tiny = draw(&mut sidebar, 1, 60);
        assert!(contents(&tiny).contains('�'));
    }

    #[test]
    fn scrolls_cached_rows_and_clears_an_empty_replacement() {
        let mut sidebar = Sidebar::default();
        let panel = published(
            "Overview",
            vec![
                pb::PanelText {
                    text: (1..=12).map(|i| format!("Line {i}\n")).collect(),
                    ..Default::default()
                }
                .into(),
            ],
        );
        assert!(sidebar.layout.is_none());
        sidebar.replace(panel.clone());
        assert!(contents(&draw(&mut sidebar, 32, 7)).contains("Overview"));
        let rows = sidebar.layout.as_ref().unwrap().rows.as_ptr();
        sidebar.end();
        let bottom = contents(&draw(&mut sidebar, 32, 7));
        assert!(bottom.contains("Line 12"));
        assert!(!bottom.contains("Overview"));
        sidebar.replace(panel);
        sidebar.scroll(-2);
        let up = contents(&draw(&mut sidebar, 32, 7));
        assert!(up.contains("Line 8"));
        assert!(!up.contains("Line 12"));
        assert_eq!(rows, sidebar.layout.as_ref().unwrap().rows.as_ptr());
        sidebar.reset();
        assert!(contents(&draw(&mut sidebar, 32, 7)).contains("Overview"));
        sidebar.replace(Arc::new(pb::Panel::default()));
        let empty = contents(&draw(&mut sidebar, 32, 7));
        assert!(empty.contains("No sections published"));
        assert!(!empty.contains("Overview"));
    }
}
