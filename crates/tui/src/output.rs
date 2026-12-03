use std::{fmt, ops::Deref, ops::Range, sync::Arc};

use ratatui::text::{Line, Span};

/// Terminal-independent link metadata over UTF-8 bytes in a styled output row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkRange {
    pub range: Range<usize>,
    pub target: Arc<str>,
}

/// Conversation output keeps links separate from Ratatui's visual styles.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OutputRow {
    pub line: Line<'static>,
    pub links: Vec<LinkRange>,
}

impl OutputRow {
    pub(crate) fn slice(&self, from: usize, to: usize) -> Self {
        Self {
            line: crate::view::slice_line(&self.line, from, to),
            links: self
                .links
                .iter()
                .filter_map(|link| {
                    let start = link.range.start.max(from);
                    let end = link.range.end.min(to);
                    (start < end).then(|| LinkRange {
                        range: start - from..end - from,
                        target: link.target.clone(),
                    })
                })
                .collect(),
        }
    }

    pub(crate) fn prepend(mut self, prefix: Line<'static>) -> Self {
        let bytes: usize = prefix.spans.iter().map(|span| span.content.len()).sum();
        for link in &mut self.links {
            link.range.start += bytes;
            link.range.end += bytes;
        }
        let mut spans = prefix.spans;
        spans.append(&mut self.line.spans);
        self.line.spans = spans;
        self
    }

    pub(crate) fn prepend_span(self, prefix: Span<'static>) -> Self {
        self.prepend(Line::from(prefix))
    }
}

impl From<Line<'static>> for OutputRow {
    fn from(line: Line<'static>) -> Self {
        Self {
            line,
            links: Vec::new(),
        }
    }
}

impl Deref for OutputRow {
    type Target = Line<'static>;

    fn deref(&self) -> &Self::Target {
        &self.line
    }
}

#[cfg(test)]
impl PartialEq<Line<'static>> for OutputRow {
    fn eq(&self, other: &Line<'static>) -> bool {
        self.links.is_empty() && self.line == *other
    }
}

impl fmt::Display for OutputRow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.line.fmt(f)
    }
}
