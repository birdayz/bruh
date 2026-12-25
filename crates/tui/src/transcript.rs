//! The display ledger, not the model's (possibly compacted) request history.
//! Keep source before layout; replay never executes an event or advances a stream.

use crate::{MarkdownPalette, OutputRow, Palette, view};
use bruh_md::{Checkpoint, Doc};
use bruh_proto::pb;

#[derive(Default)]
pub(super) struct Transcript {
    entries: Vec<Entry>,
    docs: Vec<Doc>,
}

enum Entry {
    Lines(Vec<OutputRow>),
    Item {
        item: Box<pb::Entry>,
        reasoning: bool,
        palette: Palette,
        conversation: view::Conversation,
    },
    Markdown {
        doc: usize,
        from: Checkpoint,
        to: Checkpoint,
        palette: MarkdownPalette,
        background: Option<[u8; 3]>,
    },
    Reasoning {
        text: String,
        background: Option<[u8; 3]>,
    },
    /// History a bounded resume leaves out, laid out only if a write ever
    /// reaches back this far (Ctrl-L, or every entry). Projected from its
    /// own start, numbered as it was.
    Deferred {
        items: Vec<pb::Entry>,
        human_turns: usize,
        reasoning: bool,
        palette: Palette,
        places: view::Places,
        /// Its tool outputs have been handed to the outputs list.
        outputs: bool,
    },
    /// The first entries of a history still being loaded, in its place.
    Loading {
        count: usize,
        human_turns: usize,
        failed: bool,
    },
}

impl Transcript {
    /// One entry per emission: the unit `tui.scrollback-items` counts.
    pub fn lines(&mut self, lines: &[OutputRow]) {
        if lines.is_empty() {
            return;
        }
        self.entries.push(Entry::Lines(lines.to_vec()));
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Hold `items` unprojected; `human_turns` counts human inputs up to
    /// their end, as `Conversation::seed` takes it.
    pub fn deferred(
        &mut self,
        items: Vec<pb::Entry>,
        human_turns: usize,
        reasoning: bool,
        palette: Palette,
        places: view::Places,
    ) {
        if items.is_empty() {
            return;
        }
        self.entries.push(Entry::Deferred {
            items,
            human_turns,
            reasoning,
            palette,
            places,
            outputs: false,
        });
    }

    /// Tool outputs of deferred history not yet handed out, oldest first.
    /// Only ever earlier than any handed out before: a deferred entry is
    /// placed ahead of everything projected, and history still loading is
    /// placed ahead of that.
    pub fn take_outputs(&mut self) -> Vec<std::sync::Arc<crate::outputs::Output>> {
        let mut taken = Vec::new();
        for entry in &mut self.entries {
            if let Entry::Deferred { items, outputs, .. } = entry
                && !*outputs
            {
                *outputs = true;
                taken.extend(view::tool_outputs(items));
            }
        }
        taken
    }

    /// Stand in for the `count` entries before what follows until they are
    /// loaded; `human_turns` counts human inputs up to their end.
    pub fn loading(&mut self, count: usize, human_turns: usize) {
        self.entries.push(Entry::Loading {
            count,
            human_turns,
            failed: false,
        });
    }

    /// The loaded history in its place: as a deferred entry, laid out only
    /// if a write reaches back to it.
    pub fn loaded(
        &mut self,
        items: Vec<pb::Entry>,
        reasoning: bool,
        palette: Palette,
        places: view::Places,
    ) -> bool {
        let Some(at) = self
            .entries
            .iter()
            .position(|entry| matches!(entry, Entry::Loading { .. }))
        else {
            return false;
        };
        let Entry::Loading { human_turns, .. } = self.entries[at] else {
            unreachable!()
        };
        self.entries[at] = Entry::Deferred {
            items,
            human_turns,
            reasoning,
            palette,
            places,
            outputs: false,
        };
        true
    }

    /// The history that was loading will not arrive.
    pub fn not_loaded(&mut self) {
        for entry in &mut self.entries {
            if let Entry::Loading { failed, .. } = entry {
                *failed = true;
            }
        }
    }

    /// Forget entries from `len` on: a projection that is being redone.
    pub fn truncate(&mut self, len: usize) {
        self.entries.truncate(len);
    }

    /// How many earlier things the entries in `range` stand for: one each,
    /// or the items a deferred entry holds.
    pub fn hidden(&self, range: std::ops::Range<usize>) -> usize {
        self.entries[range]
            .iter()
            .map(|entry| match entry {
                Entry::Deferred { items, .. } => items.len(),
                Entry::Loading { count, .. } => *count,
                _ => 1,
            })
            .sum()
    }

    pub fn item(
        &mut self,
        item: &pb::Entry,
        reasoning: bool,
        palette: Palette,
        conversation: view::Conversation,
    ) {
        self.entries.push(Entry::Item {
            item: Box::new(item.clone()),
            reasoning,
            palette,
            conversation,
        });
    }

    /// Preserve the spaces consumed by a soft wrap and the newlines of a hard
    /// break. Joining already-trimmed physical rows cannot recover either.
    pub fn reasoning(&mut self, text: &str, background: Option<[u8; 3]>) {
        if let Some(Entry::Reasoning {
            text: previous,
            background: colour,
        }) = self.entries.last_mut()
            && *colour == background
        {
            previous.push_str(text);
        } else {
            self.entries.push(Entry::Reasoning {
                text: text.to_owned(),
                background,
            });
        }
    }

    pub fn start_md(&mut self, width: usize) -> usize {
        let id = self.docs.len();
        self.docs
            .push(Doc::with_highlighter(width, &crate::highlight::FENCES));
        id
    }

    pub fn doc(&self, id: usize) -> &Doc {
        &self.docs[id]
    }

    pub fn doc_mut(&mut self, id: usize) -> &mut Doc {
        &mut self.docs[id]
    }

    pub fn markdown(
        &mut self,
        id: usize,
        from: Checkpoint,
        palette: MarkdownPalette,
        background: Option<[u8; 3]>,
    ) {
        let to = self.docs[id].checkpoint();
        if from == to {
            return;
        }
        if let Some(Entry::Markdown {
            doc,
            to: previous,
            palette: colours,
            background: colour,
            ..
        }) = self.entries.last_mut()
            && *doc == id
            && *previous == from
            && *colours == palette
            && *colour == background
        {
            *previous = to;
            return;
        }
        self.entries.push(Entry::Markdown {
            doc: id,
            from,
            to,
            palette,
            background,
        });
    }

    #[cfg(test)]
    pub fn render(&mut self, width: usize) -> Vec<OutputRow> {
        self.render_from(width, 0)
    }

    /// The newest `limit` entries, all when 0, under a line counting the rest.
    pub fn render_tail(&mut self, width: usize, limit: usize) -> Vec<OutputRow> {
        let start = tail_start(self.entries.len(), 0, limit);
        let mut out = omitted(self.hidden(0..start));
        out.extend(self.render_from(width, start));
        out
    }

    /// Entries from `start` on. Only the documents they use are laid out.
    pub fn render_from(&mut self, width: usize, start: usize) -> Vec<OutputRow> {
        let entries = &self.entries[start.min(self.entries.len())..];
        for entry in entries {
            if let Entry::Markdown { doc, .. } = entry {
                self.docs[*doc].set_width(width);
            }
        }
        let mut out = Vec::new();
        for entry in entries {
            let lines = match entry {
                Entry::Lines(lines) => lines.clone(),
                Entry::Item {
                    item,
                    reasoning,
                    palette,
                    conversation,
                } => conversation
                    .clone()
                    .item_lines(item, *reasoning, width, palette),
                Entry::Markdown {
                    doc,
                    from,
                    to,
                    palette,
                    background,
                } => self.docs[*doc]
                    .replay(*from, *to, width)
                    .into_iter()
                    .map(|row| {
                        view::background(view::md_line_with_palette(row, palette), *background)
                    })
                    .collect(),
                Entry::Reasoning { text, background } => text
                    .lines()
                    .map(|line| {
                        view::background(view::assistant_line(line.trim_end(), true), *background)
                    })
                    .collect(),
                Entry::Deferred {
                    items,
                    human_turns,
                    reasoning,
                    palette,
                    places,
                    ..
                } => view::Conversation::default().history_lines_at(
                    items,
                    *human_turns,
                    *reasoning,
                    width,
                    palette,
                    places,
                ),
                Entry::Loading { count, failed, .. } => loading_note(*count, *failed),
            };
            out.extend(
                lines
                    .into_iter()
                    .flat_map(|line| view::wrap_row(line, width)),
            );
        }
        out
    }
}

/// Where a write of at most `limit` entries (0: all) from `from..len` starts.
pub fn tail_start(len: usize, from: usize, limit: usize) -> usize {
    if limit == 0 {
        from
    } else {
        len.saturating_sub(limit).max(from)
    }
}

/// Where history may be left unprojected: before `items[cut]`, with no call
/// still waiting for its result and not on a result. Ascending, from 0.
pub fn cuts(items: &[pb::Entry]) -> Vec<usize> {
    use crate::entry::Kind;
    let mut waiting = std::collections::HashSet::new();
    let mut cuts = Vec::new();
    for (at, item) in items.iter().enumerate() {
        if waiting.is_empty() && !matches!(item.kind, Some(Kind::ToolResult(_))) {
            cuts.push(at);
        }
        match &item.kind {
            Some(Kind::ToolCall(call)) => {
                waiting.insert(call.id.as_str());
            }
            Some(Kind::ToolResult(result)) => {
                waiting.remove(result.id.as_str());
            }
            _ => {}
        }
    }
    cuts
}

/// The line standing in for history still loading, or that never will.
pub fn loading_note(count: usize, failed: bool) -> Vec<OutputRow> {
    let noun = if count == 1 { "entry" } else { "entries" };
    vec![
        view::note(&if failed {
            format!("… {count} earlier {noun} could not be loaded")
        } else {
            format!("… {count} earlier {noun} not shown · Ctrl-L shows all")
        })
        .into(),
    ]
}

/// The line standing in for entries a bounded write left out.
pub fn omitted(count: usize) -> Vec<OutputRow> {
    if count == 0 {
        return Vec::new();
    }
    let noun = if count == 1 { "item" } else { "items" };
    vec![
        view::note(&format!(
            "… {count} earlier {noun} not shown · Ctrl-L shows all"
        ))
        .into(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bounded_render_keeps_the_newest_entries_under_a_count_of_the_rest() {
        let mut transcript = Transcript::default();
        for i in 0..40 {
            transcript.lines(&[ratatui::text::Line::from(format!("entry-{i:02}")).into()]);
        }
        let text = |rows: Vec<OutputRow>| rows.iter().map(ToString::to_string).collect::<Vec<_>>();
        let tail = text(transcript.render_tail(80, 30));
        assert_eq!(tail.len(), 31);
        assert!(
            tail[0].contains("10 earlier items not shown"),
            "{}",
            tail[0]
        );
        assert_eq!(tail[1], "entry-10");
        assert_eq!(tail[30], "entry-39");
        assert_eq!(
            text(transcript.render_tail(80, 0)),
            text(transcript.render(80))
        );
        assert_eq!(text(transcript.render_tail(80, 40)).len(), 40);
        assert!(text(transcript.render_tail(80, 39))[0].contains("1 earlier item not"));
        assert_eq!(tail_start(40, 35, 30), 35);
        assert_eq!(tail_start(40, 5, 0), 5);
    }

    #[test]
    fn completed_tables_resample_when_a_rebuild_returns_to_the_original_width() {
        let mut transcript = Transcript::default();
        let id = transcript.start_md(40);
        let name = "abcdefghijklmnopqrstuvwx";
        let source = format!("| Name | Value |\n|---|---|\n| a | one |\n| {name} | two |\n");
        transcript.doc_mut(id).push(&source);
        transcript.doc_mut(id).finish();
        let frontier = transcript.doc(id).checkpoint();
        transcript.markdown(id, Checkpoint::default(), Palette::default().markdown, None);
        let text = |rows: Vec<OutputRow>| {
            rows.iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n")
        };
        let original = text(transcript.render(40));
        assert!(!original.contains(name));
        assert!(text(transcript.render(80)).contains(name));
        let rebuilt = text(transcript.render(40));
        assert!(rebuilt.contains(name), "{rebuilt}");
        assert_ne!(rebuilt, original);
        assert_eq!(text(transcript.render(40)), rebuilt);
        assert_eq!(transcript.doc(id).checkpoint(), frontier);
    }
}
