//! The screen, as iocraft components: the transcript (only the blocks in
//! view), the prompt, the status bar and the hint line. Rows are drawn by
//! one custom component straight into iocraft's canvas; everything around
//! them (panels, cards, bars, padding, the scroll pill) is iocraft's
//! flexbox.

use std::sync::Arc;

use iocraft::prelude::*;
use unicode_width::UnicodeWidthStr;

use crate::blocks::{ACCENT, Chrome, Rendered, Segment};
use crate::model::{Frame, PlacedView};
use crate::rows::{self, Row, Rows};

/// The selection's background.
const SELECTED: Color = Color::Rgb {
    r: 54,
    g: 74,
    b: 130,
};

/// A left bar, for panels and cards.
const BAR: BorderCharacters = BorderCharacters {
    top_left: '▎',
    top_right: ' ',
    bottom_left: '▎',
    bottom_right: ' ',
    left: '▎',
    right: ' ',
    top: ' ',
    bottom: ' ',
};

/// Cells selected in a run of rows: start inclusive, end exclusive.
pub type Span2 = ((usize, usize), (usize, usize));

#[derive(Default, Props)]
pub struct RowsProps {
    pub rows: Rows,
    pub selected: Option<Span2>,
    /// A copy marker on this row.
    pub marker: Option<usize>,
}

/// Rows of styled text, drawn cell by cell: the inline terminal's lines
/// with their colours, backgrounds, links, the selection and a copy marker.
#[derive(Default)]
pub struct RowsView {
    rows: Rows,
    selected: Option<Span2>,
    marker: Option<usize>,
}

impl Component for RowsView {
    type Props<'a> = RowsProps;

    fn new(_props: &Self::Props<'_>) -> Self {
        Self::default()
    }

    fn update(
        &mut self,
        props: &mut Self::Props<'_>,
        _hooks: Hooks,
        updater: &mut ComponentUpdater,
    ) {
        self.rows = props.rows.clone();
        self.selected = props.selected;
        self.marker = props.marker;
        updater.set_layout_style(taffy::Style {
            size: taffy::Size {
                width: taffy::Dimension::Percent(1.0),
                height: taffy::Dimension::Length(self.rows.len() as f32),
            },
            flex_shrink: 0.0,
            ..Default::default()
        });
    }

    fn draw(&mut self, drawer: &mut ComponentDrawer<'_>) {
        let width = drawer.size().width as usize;
        let visible = drawer.visible_rect();
        let mut canvas = drawer.canvas();
        for (y, row) in self.rows.iter().enumerate() {
            // Only what can be seen: a block taller than the screen draws
            // the rows in view.
            if (y as isize) < visible.top || (y as isize) >= visible.bottom {
                continue;
            }
            draw_row(&mut canvas, row, y as isize, width);
            if let Some(((sr, sc), (er, ec))) = self.selected
                && y >= sr
                && y <= er
            {
                let from = if y == sr { sc } else { 0 };
                let to = if y == er { ec } else { usize::MAX };
                let to = to.min(row.width().max(from + 1)).min(width);
                let from = from.min(width);
                if to > from {
                    canvas.set_background_color(from as isize, y as isize, to - from, 1, SELECTED);
                }
            }
            if self.marker == Some(y) && width > 4 {
                let mut style = CanvasTextStyle::default();
                style.color = Some(ACCENT);
                canvas.set_background_color(
                    width as isize - 3,
                    y as isize,
                    3,
                    1,
                    Color::Rgb {
                        r: 41,
                        g: 46,
                        b: 66,
                    },
                );
                canvas.set_text(width as isize - 2, y as isize, "⧉", style);
            }
        }
    }
}

fn draw_row(canvas: &mut CanvasSubviewMut<'_>, row: &Row, y: isize, width: usize) {
    if let Some(bg) = row.line.style.bg.and_then(rows::color) {
        canvas.set_background_color(0, y, width, 1, bg);
    }
    let mut x = 0usize;
    let mut byte = 0usize;
    for span in &row.line.spans {
        let text = span.content.as_ref();
        let w = text.width();
        let style = row.line.style.patch(span.style);
        if let Some(bg) = span.style.bg.and_then(rows::color) {
            canvas.set_background_color(x as isize, y, w, 1, bg);
        }
        canvas.set_text(x as isize, y, text, rows::text_style(style));
        for link in &row.links {
            let start = link.range.start.max(byte);
            let end = link.range.end.min(byte + text.len());
            if start < end {
                let before = text[..start - byte].width();
                let inside = text[start - byte..end - byte].width();
                canvas.set_hyperlink(
                    (x + before) as isize,
                    y,
                    inside,
                    1,
                    Some(link.target.clone()),
                );
            }
        }
        x += w;
        byte += text.len();
    }
}

#[derive(Default, Props)]
pub struct BlockProps {
    pub rendered: Option<Arc<Rendered>>,
    pub margin: i32,
    pub selected: Vec<Option<Span2>>,
    pub marker: Option<(usize, usize)>,
    pub focused: bool,
}

/// One block of the transcript: its segments, each in its chrome.
#[component]
pub fn BlockView(props: &BlockProps) -> impl Into<AnyElement<'static>> {
    let Some(rendered) = props.rendered.clone() else {
        return element!(View).into_any();
    };
    let marker = props.marker;
    let segments = rendered.segments.iter().enumerate().map(|(s, seg)| {
        let selected = props.selected.get(s).copied().flatten();
        let marker = marker.filter(|(ms, _)| *ms == s).map(|(_, row)| row);
        segment(seg, selected, marker)
    });
    element! {
        View(
            flex_direction: FlexDirection::Column,
            flex_shrink: 0.0,
            margin_top: props.margin,
            width: 100pct,
            position: Position::Relative,
        ) {
            #(segments)
            #(props.focused.then(|| element! {
                View(
                    position: Position::Absolute,
                    left: 0,
                    top: 0,
                    width: 1,
                    height: 100pct,
                    background_color: ACCENT,
                )
            }))
        }
    }
    .into_any()
}

fn segment(seg: &Segment, selected: Option<Span2>, marker: Option<usize>) -> AnyElement<'static> {
    let rows = seg.rows.clone();
    match seg.chrome {
        Chrome::Plain { left } => element! {
            View(padding_left: left as u32, padding_right: 1, flex_shrink: 0.0, width: 100pct) {
                RowsView(rows, selected, marker)
            }
        }
        .into_any(),
        Chrome::Panel { bar, bg } => element! {
            View(
                border_style: BorderStyle::Custom(BAR),
                border_edges: Edges::Left,
                border_color: bar,
                background_color: bg,
                padding_left: 1,
                padding_right: 1,
                padding_top: 1,
                padding_bottom: 1,
                margin_right: 1,
                flex_shrink: 0.0,
            ) {
                RowsView(rows, selected, marker)
            }
        }
        .into_any(),
        Chrome::Card { left, bar, bg } => element! {
            View(
                border_style: BorderStyle::Custom(BAR),
                border_edges: Edges::Left,
                border_color: bar,
                background_color: bg,
                margin_left: left as i32,
                padding_left: 1,
                padding_right: 1,
                margin_right: 1,
                flex_shrink: 0.0,
            ) {
                RowsView(rows, selected, marker)
            }
        }
        .into_any(),
    }
}

fn block(placed: PlacedView) -> AnyElement<'static> {
    let PlacedView {
        block,
        margin,
        rendered,
        selected,
        marker,
        focused,
    } = placed;
    element! {
        BlockView(key: block, rendered: Some(rendered), margin, selected, marker, focused)
    }
    .into_any()
}

/// The whole screen for `frame`.
pub fn screen(frame: Frame) -> AnyElement<'static> {
    let Frame {
        width,
        height,
        transcript,
        placed,
        prompt,
        status,
        hint,
        unseen,
        ..
    } = frame;
    let blocks = placed.into_iter().map(block);
    element! {
        View(width: width as u32, height: height as u32, flex_direction: FlexDirection::Column) {
            View(
                height: transcript as u32,
                flex_shrink: 0.0,
                overflow: Overflow::Hidden,
                flex_direction: FlexDirection::Column,
                position: Position::Relative,
            ) {
                #(blocks)
                #(unseen.then(|| element! {
                    View(position: Position::Absolute, bottom: 0, right: 2, background_color: ACCENT, padding_left: 1, padding_right: 1) {
                        Text(content: "↓ new output below · End", color: Color::Black, weight: Weight::Bold)
                    }
                }))
            }
            View(
                border_style: BorderStyle::Single,
                border_edges: Edges::Top,
                border_color: Color::DarkGrey,
                flex_shrink: 0.0,
                width: 100pct,
            ) {
                RowsView(rows: Arc::new(prompt))
            }
            RowsView(rows: Arc::new(vec![status]))
            RowsView(rows: Arc::new(vec![hint]))
        }
    }
    .into_any()
}

/// Blocks as they print to the normal screen on exit.
pub fn printed(blocks: Vec<(i32, Arc<Rendered>)>, width: usize) -> AnyElement<'static> {
    let blocks = blocks.into_iter().enumerate().map(|(n, (margin, rendered))| {
        element! {
            BlockView(key: n, rendered: Some(rendered), margin, selected: Vec::new(), marker: None, focused: false)
        }
        .into_any()
    });
    element! {
        View(width: width as u32, flex_direction: FlexDirection::Column) {
            #(blocks)
        }
    }
    .into_any()
}
