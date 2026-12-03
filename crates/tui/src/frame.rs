//! Frontend-owned output and the synchronous terminal-writer contract.
//!
//! An offer is disposable layout, not ownership transfer. Only accepted source
//! prefixes leave `Pending`; a resize can reject layout without losing output.

use std::collections::VecDeque;

use crate::{OutputRow, SCROLLBACK_CHUNK, view};

/// One complete visible update, laid out at `width` columns.
pub struct Frame {
    pub width: usize,
    pub history: Vec<OutputRow>,
    pub live: Vec<OutputRow>,
    pub cursor: Option<(u16, u16)>,
}

/// Writer acceptance, not an acknowledgement from the terminal emulator.
///
/// History can have reached the wire before a resize invalidates the live
/// paint. Retire that history even when the replacement viewport needs retrying.
#[derive(Default)]
pub struct Accepted {
    /// The entire offered history prefix was written; otherwise none of it was.
    pub history: bool,
    /// The replacement live region and its cursor were written.
    pub live: bool,
}

#[derive(Default)]
pub(crate) struct Pending {
    lines: VecDeque<SourceLine>,
}

struct SourceLine {
    line: OutputRow,
    /// Accepted bytes in the original line, excluding inserted continuations.
    offset: usize,
}

pub(crate) struct Offer {
    pub rows: Vec<OutputRow>,
    complete: usize,
    offset: usize,
}

impl Pending {
    pub fn extend(&mut self, lines: Vec<impl Into<OutputRow>>) {
        self.lines.extend(lines.into_iter().map(|line| SourceLine {
            line: line.into(),
            offset: 0,
        }));
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    /// Source lines not yet accepted.
    pub fn len(&self) -> usize {
        self.lines.len()
    }

    /// Drop unaccepted source lines queued after the first `len`.
    pub fn truncate(&mut self, len: usize) {
        self.lines.truncate(len);
    }

    /// Bound the temporary cell buffer, even for a single very long row. Keep
    /// source byte offsets, not a rendered row count, for retiring that prefix.
    pub fn offer(&self, width: usize) -> Offer {
        let mut offer = Offer {
            rows: Vec::new(),
            complete: 0,
            offset: 0,
        };
        for (i, source) in self.lines.iter().enumerate() {
            let len: usize = source
                .line
                .spans
                .iter()
                .map(|span| span.content.len())
                .sum();
            for (row, to) in view::WrappedRows::new(&source.line, width, source.offset) {
                offer.rows.push(row);
                let complete = to == len;
                offer.complete = i + usize::from(complete);
                offer.offset = if complete { 0 } else { to };
                if offer.rows.len() == SCROLLBACK_CHUNK {
                    return offer;
                }
            }
        }
        offer
    }

    /// Called synchronously for the just-offered prefix, only after acceptance.
    pub fn accept(&mut self, offer: Offer) {
        self.lines.drain(..offer.complete);
        if offer.offset > 0 {
            self.lines
                .front_mut()
                .expect("partially accepted source row")
                .offset = offer.offset;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{
        style::Style,
        text::{Line, Span},
    };

    #[test]
    fn rejected_layout_does_not_become_the_source_for_a_wider_retry() {
        let line = Line::from(vec![
            Span::styled("alpha beta ", Style::new().red()),
            Span::styled("gamma delta", Style::new().bold()),
        ]);
        let mut pending = Pending::default();
        pending.extend(vec![line.clone()]);
        assert!(pending.offer(6).rows.len() > 1);
        let retry = pending.offer(80);
        assert_eq!(retry.rows, vec![line]);
        pending.accept(retry);
        assert!(pending.is_empty());
    }

    #[test]
    fn offers_match_normal_wrapping_including_empty_and_wide_rows() {
        let lines = vec![
            Line::default(),
            Line::from("  alpha beta gamma  "),
            Line::from("界面 e\u{301} 👋 long words"),
            Line::styled("abcdefghijklmn", Style::new().blue()),
            Line::from(vec![
                Span::styled("  │ ", Style::new().dim()),
                Span::styled("  界面 e\u{301} 👩‍💻 command arguments", Style::new().green()),
            ]),
            Line::styled("  ⎿ output with a long second part", Style::new().red()),
            Line::styled("    more output with indentation", Style::new().dim()),
            Line::styled("  step · 123k in · 15 out", Style::new().dim()),
            Line::from(vec![
                Span::styled("  ❯ ", Style::new().cyan()),
                Span::styled("bash ", Style::new().dim()),
                Span::styled("alpha beta gamma", Style::new().green()),
            ]),
        ];
        let mut pending = Pending::default();
        pending.extend(lines.clone());
        for width in 1..30 {
            let expected: Vec<_> = lines
                .iter()
                .cloned()
                .flat_map(|line| view::wrap_line(line, width))
                .collect();
            assert_eq!(pending.offer(width).rows, expected, "width {width}");
        }
    }

    #[test]
    fn accepting_a_partial_source_row_preserves_its_styled_suffix() {
        let prefix = "界".repeat(SCROLLBACK_CHUNK);
        let mut pending = Pending::default();
        let style = Style::new().green();
        pending.extend(vec![
            Line::styled(format!("{prefix}suffix"), style),
            Line::from("next"),
        ]);
        let first = pending.offer(2);
        assert_eq!(first.rows.len(), SCROLLBACK_CHUNK);
        assert!(first.rows.iter().all(|row| row.to_string() == "界"));
        pending.accept(first);
        let second = pending.offer(80);
        assert_eq!(
            second.rows,
            vec![Line::styled("suffix", style), Line::from("next")]
        );
        pending.accept(second);
        assert!(pending.is_empty());
    }

    #[test]
    fn rejected_secondary_layout_keeps_original_source_and_gutter() {
        let line = Line::from(vec![
            Span::styled("  │ ", Style::new().dim()),
            Span::styled("  alpha beta 界面", Style::new().green()),
        ]);
        let mut pending = Pending::default();
        pending.extend(vec![line.clone()]);
        assert!(pending.offer(3).rows.len() > 1);
        assert_eq!(pending.lines[0].line, line);
        assert_eq!(pending.lines[0].offset, 0);
        let retry = pending.offer(80);
        assert_eq!(retry.rows, [line]);
        pending.accept(retry);
        assert!(pending.is_empty());
    }

    #[test]
    fn a_partial_secondary_acceptance_retains_gutter_and_absolute_source_offset() {
        let gutter = Style::new().dim();
        let body = Style::new().green();
        let tail = Style::new().blue().bold();
        let line = Line::from(vec![
            Span::styled("  │ ", gutter),
            Span::styled("界".repeat(SCROLLBACK_CHUNK), body),
            Span::styled("tail", tail),
        ]);
        let mut pending = Pending::default();
        pending.extend(vec![line.clone(), Line::from("next")]);
        let first = pending.offer(6);
        assert_eq!(first.rows.len(), SCROLLBACK_CHUNK);
        assert!(first.rows.iter().all(|row| row.to_string() == "  │ 界"));
        let offset = "  │ ".len() + "界".len() * SCROLLBACK_CHUNK;
        assert_eq!(first.offset, offset);
        pending.accept(first);
        assert_eq!(pending.lines[0].line, line);
        assert_eq!(pending.lines[0].offset, offset);
        let rejected = pending.offer(3);
        assert_eq!(rejected.rows[0].to_string(), "│ t");
        assert_eq!(pending.lines[0].offset, offset);
        let retry = pending.offer(80);
        assert_eq!(
            retry.rows,
            [
                Line::from(vec![
                    Span::styled("  │ ", gutter),
                    Span::styled("tail", tail)
                ]),
                Line::from("next"),
            ],
        );
        pending.accept(retry);
        assert!(pending.is_empty());
    }

    #[test]
    fn partially_accepted_output_does_not_repeat_its_hook_or_body() {
        let style = Style::new().red();
        let line = Line::styled(format!("  ⎿ {}tail", "x".repeat(SCROLLBACK_CHUNK)), style);
        let mut pending = Pending::default();
        pending.extend(vec![line.clone()]);
        let first = pending.offer(5);
        assert_eq!(first.rows.len(), SCROLLBACK_CHUNK);
        assert_eq!(first.rows[0].to_string(), "  ⎿ x");
        assert!(first.rows[1..].iter().all(|row| row.to_string() == "    x"));
        let offset = "  ⎿ ".len() + SCROLLBACK_CHUNK;
        assert_eq!(first.offset, offset);
        pending.accept(first);
        assert_eq!(pending.lines[0].line, line);
        assert_eq!(pending.lines[0].offset, offset);
        assert_eq!(pending.offer(2).rows[0].to_string(), " t");
        let retry = pending.offer(80);
        let mut expected = Line::from(vec![Span::raw("    "), Span::raw("tail")]);
        expected.style = style;
        assert_eq!(retry.rows, [expected]);
        pending.accept(retry);
        assert!(pending.is_empty());
    }

    #[test]
    fn secondary_rows_match_replay_across_multiple_accepted_chunks() {
        for prefix in ["  │ ", "  ⎿ ", "    ", "  "] {
            let line = Line::from(vec![
                Span::styled(prefix, Style::new().dim()),
                Span::styled("界".repeat(SCROLLBACK_CHUNK * 2 + 1), Style::new().green()),
                Span::styled("tail", Style::new().blue()),
            ]);
            let expected = view::wrap_line(line.clone(), 6);
            let mut pending = Pending::default();
            pending.extend(vec![line]);
            let mut accepted = Vec::new();
            while !pending.is_empty() {
                let offer = pending.offer(6);
                assert!(!offer.rows.is_empty());
                assert!(offer.rows.len() <= SCROLLBACK_CHUNK);
                accepted.extend(offer.rows.clone());
                pending.accept(offer);
            }
            assert_eq!(accepted, expected);
        }
    }

    #[test]
    fn linked_partial_acceptance_keeps_full_targets_and_unlinked_continuation_gutters() {
        let target: std::sync::Arc<str> = "https://example.com/oauth?state=complete-target".into();
        let body = format!("{}tail", "界".repeat(SCROLLBACK_CHUNK));
        let prefix = "  │ ";
        let line = OutputRow {
            line: Line::from(vec![
                Span::raw(prefix),
                Span::styled(body.clone(), Style::new().bold()),
            ]),
            links: vec![crate::LinkRange {
                range: prefix.len()..prefix.len() + body.len(),
                target: target.clone(),
            }],
        };
        let mut pending = Pending::default();
        pending.extend(vec![line.clone()]);
        let first = pending.offer(6);
        assert_eq!(first.rows.len(), SCROLLBACK_CHUNK);
        for row in &first.rows {
            assert_eq!(row.to_string(), "  │ 界");
            assert_eq!(
                row.links,
                [crate::LinkRange {
                    range: prefix.len()..prefix.len() + "界".len(),
                    target: target.clone(),
                }]
            );
        }
        pending.accept(first);
        assert_eq!(pending.lines[0].line, line);
        let rejected = pending.offer(2);
        assert_eq!(rejected.rows[0].to_string(), "│t");
        assert_eq!(rejected.rows[0].links[0].range, "│".len().."│t".len());
        let retry = pending.offer(80);
        assert_eq!(retry.rows[0].to_string(), "  │ tail");
        assert_eq!(
            retry.rows[0].links,
            [crate::LinkRange {
                range: prefix.len()..prefix.len() + "tail".len(),
                target,
            }]
        );
        pending.accept(retry);
        assert!(pending.is_empty());
    }

    #[test]
    fn new_output_cannot_overtake_an_unaccepted_offer() {
        let mut pending = Pending::default();
        pending.extend(vec![Line::from("first")]);
        let _rejected = pending.offer(80);
        pending.extend(vec![Line::from("second")]);
        let accepted = pending.offer(80);
        assert_eq!(
            accepted.rows,
            vec![Line::from("first"), Line::from("second")]
        );
        pending.accept(accepted);
        assert!(pending.is_empty());
    }
}
