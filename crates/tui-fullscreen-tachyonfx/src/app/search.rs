//! Search the transcript's logical lines, not its decorations or soft wraps.

use super::*;

pub struct Search {
    query: String,
    editing: bool,
    /// Block, logical line, UTF-8 byte in that line.
    hit: Option<(usize, usize, usize)>,
}

impl Search {
    pub fn editing(&self) -> Option<&str> {
        self.editing.then_some(&self.query)
    }

    pub(super) fn prepend(&mut self, blocks: usize) {
        if let Some((block, ..)) = &mut self.hit {
            *block += blocks;
        }
    }
}

impl App {
    pub(super) fn find(&mut self, query: String) -> Action {
        let editing = query.is_empty();
        self.search = Some(Search {
            query,
            editing,
            hit: None,
        });
        self.focus = Focus::Transcript;
        self.selection = None;
        if !editing {
            self.repeat_find(false);
        }
        Action::None
    }

    pub(super) fn search_event(&mut self, event: &Event) -> bool {
        let Some(search) = self.search.as_mut() else {
            return false;
        };
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release && key.code == KeyCode::Esc => {
                self.search = None;
                self.selection = None;
                self.focus = Focus::Composer;
                self.message = None;
            }
            _ if !search.editing => return false,
            Event::Key(key) if key.kind != KeyEventKind::Release => match key.code {
                KeyCode::Enter => {
                    if search.query.is_empty() {
                        self.search = None;
                    } else {
                        search.editing = false;
                        self.repeat_find(false);
                    }
                }
                KeyCode::Backspace => {
                    if let Some((at, _)) = search.query.grapheme_indices(true).next_back() {
                        search.query.truncate(at);
                    }
                }
                KeyCode::Char(c)
                    if !key.modifiers.contains(KeyModifiers::CONTROL) && !c.is_control() =>
                {
                    search.query.push(c)
                }
                _ => {}
            },
            Event::Paste(text) => search
                .query
                .extend(text.chars().filter(|c| !c.is_control())),
            Event::Mouse(_) => {}
            _ => return false,
        }
        true
    }

    pub(super) fn repeat_find(&mut self, backwards: bool) {
        let Some(mut search) = self.search.take() else {
            return;
        };
        let count = self.blocks.len();
        let start = search.hit.map_or(0, |h| h.0).min(count.saturating_sub(1));
        let mut found = None;
        // Revisit the starting block once on wraparound, for matches before
        // the cursor in that same block. Don't keep an entire journal laid out.
        for step in 0..count + usize::from(search.hit.is_some() && count > 0) {
            let block = if backwards {
                (start + count - step) % count
            } else {
                (start + step) % count
            };
            let cached = self.blocks[block].cached().is_some();
            let layout = self.layout(block);
            let mut hits = layout
                .logical
                .iter()
                .enumerate()
                .flat_map(|(line, text)| {
                    text.match_indices(&search.query)
                        .map(move |(byte, _)| (line, byte))
                })
                .filter(|&(line, byte)| {
                    step != 0
                        || search.hit.is_none_or(|(_, l, b)| {
                            if backwards {
                                (line, byte) < (l, b)
                            } else {
                                (line, byte) > (l, b)
                            }
                        })
                });
            let hit = if backwards { hits.last() } else { hits.next() };
            if let Some((line, byte)) = hit {
                let text = &layout.logical[line];
                let edge = |offset| SelectionEdge::Text {
                    block,
                    logical: line as u32,
                    byte: offset,
                    text: text.clone(),
                };
                found = Some((
                    (block, line, byte),
                    edge(byte),
                    edge(byte + search.query.len()),
                ));
                break;
            }
            if !cached {
                self.blocks[block].invalidate();
            }
        }
        if let Some((hit, start, end)) = found
            && let Some(anchor) = self.screen_pos(start, false)
            && let Some(head) = self.screen_pos(end, true)
        {
            search.hit = Some(hit);
            self.focused = Some(anchor.block);
            self.selection = Some(Selection { anchor, head });
            self.scroll = Scroll::At(anchor.block, anchor.row);
            self.pending_scroll = 0;
            self.say("n/N next/previous · Esc close");
        } else {
            self.say("no match · Esc close");
        }
        self.search = Some(search);
    }
}
