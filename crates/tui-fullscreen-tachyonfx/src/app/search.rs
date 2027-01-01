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
    // A refresh or a panel can interrupt a query between typing and Enter.
    // Never redirect that Enter to the draft underneath.
    pub(super) fn restore_input(&mut self) {
        if self.search.as_ref().is_some_and(|s| s.editing) {
            self.focus = Focus::Transcript;
        } else {
            if self.search.take().is_some() {
                self.selection = None;
            }
            self.focus = Focus::Composer;
        }
    }

    pub(super) fn find(&mut self, query: String) -> Action {
        if self.blocks.is_empty() {
            self.focus = Focus::Composer;
            self.search = None;
            self.say("no match");
            return Action::None;
        }
        let editing = query.is_empty();
        self.search = Some(Search {
            query,
            editing,
            hit: None,
        });
        self.focus = Focus::Transcript;
        self.cancel_drag();
        if !editing {
            self.repeat_find(false);
        }
        Action::None
    }

    pub(super) fn search_event(&mut self, event: &Event) -> bool {
        if self.quit.prompt || self.dictation.is_some() {
            return false;
        }
        let Some(search) = self.search.as_mut() else {
            return false;
        };
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release && key.code == KeyCode::Esc => {
                if self.panel_overlay {
                    return false;
                }
                self.search = None;
                self.selection = None;
                self.focus = Focus::Composer;
                self.message = None;
            }
            _ if !search.editing => return false,
            Event::Key(key) if key.kind != KeyEventKind::Release => match key.code {
                KeyCode::Enter => {
                    let query = std::mem::take(&mut search.query);
                    if query.is_empty() {
                        self.search = None;
                        self.focus = Focus::Composer;
                    } else {
                        self.find(query);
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
                    // A hidden boundary can disqualify one candidate while
                    // the next, overlapping candidate is fully selectable.
                    let query = search.query.as_str();
                    text.char_indices().filter_map(move |(byte, _)| {
                        text[byte..].starts_with(query).then_some((line, byte))
                    })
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
                })
                .filter_map(|(line, byte)| {
                    // A wrap can hide a separating space. Don't widen such
                    // a match to the neighbouring letters or cut a grapheme.
                    let cell = |offset, end| {
                        let pos = screen_cell(layout, block, line as u32, offset, end)?;
                        let (_, a, b) = layout.piece(pos.row, pos.col, pos.col + 1)?;
                        (a < b && offset == if end { b } else { a }).then_some(pos)
                    };
                    Some((
                        (block, line, byte),
                        cell(byte, false)?,
                        cell(byte + search.query.len(), true)?,
                    ))
                });
            found = if backwards {
                hits.next_back()
            } else {
                hits.next()
            };
            if found.is_some() {
                break;
            }
            if !cached {
                self.blocks[block].invalidate();
            }
        }
        if let Some((hit, anchor, head)) = found {
            search.hit = Some(hit);
            self.focused = Some(anchor.block);
            self.selection = Some(Selection { anchor, head });
            self.scroll = Scroll::At(anchor.block, anchor.row);
            self.pending_scroll = 0;
            self.say("n/N next/previous · Esc close");
        } else {
            self.selection = None;
            search.hit = None;
            self.say("no match · Esc close");
        }
        self.search = Some(search);
    }
}
