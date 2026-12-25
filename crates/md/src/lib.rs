//! Streaming Markdown, for a transcript that can only ever grow downwards.
//!
//! # The problem
//!
//! A model's prose arrives a few characters at a time and is Markdown. A
//! terminal transcript is append-only during streaming: once a row has been
//! written it belongs to scrollback. A frontend may rebuild that display on
//! resize using source-based [`Checkpoint`]s; it must not replay deltas.
//! Markdown, meanwhile, reaches backwards — `Title` becomes a heading when `\n===` arrives after it,
//! a list becomes loose when a blank line appears inside it, a paragraph's last
//! row rewraps with every word.
//!
//! So the only question is: **which rows can never change again?** Everything
//! else in here follows from the answer.
//!
//! # The shape of the answer
//!
//! [`Doc`] holds the text received so far and `sealed`, the source boundary
//! below which every block has already been handed out as permanent. Partial
//! emission inside the open region has its own source boundary. On each delta
//! it asks [`seal`] for a cut, *verifies* the cut against the rendered rows,
//! and only then hands out rows.
//!
//! ```text
//!  text ──────────────────────────────────────────────
//!  │ permanent, already emitted │ open region        │
//!  0                        sealed                 len
//!                               │ emitted │ tail    │
//! ```
//!
//! - [`Doc::push`] returns rows that just became permanent. A frontend appends
//!   them to scrollback and forgets them.
//! - [`Doc::tail`] returns the rest, rendered as well as it can be for right
//!   now. A frontend redraws this every frame and never keeps it.
//! - [`Doc::finish`] closes the document and returns whatever the tail was.
//!
//! # The invariant
//!
//! For any way of splitting the same text into deltas:
//!
//! ```text
//! concat(push(δ₁), push(δ₂), …, finish()) == render(whole text)
//! ```
//!
//! Byte for byte, style for style. It holds because [`render`] gives every
//! top-level block a leading blank row, which makes rendering distributive over
//! a block boundary, and because [`Doc`] checks that distribution *actually*
//! held before it commits to a cut. A hole in [`seal`]'s reasoning therefore
//! costs a delayed seal — the text stays live a little longer — and never a
//! transcript that disagrees with itself. `tests/invariant.rs` asserts the
//! identity over a corpus, over every chunking of it, and over pseudo-random
//! documents.
//!
//! The one documented exception is a link reference definition that arrives
//! *after* the paragraph using it has been sealed. See
//! `a_late_reference_definition_is_the_one_known_divergence`.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::OnceLock;

mod optimistic;
mod render;
mod seal;
mod style;
mod wrap;

pub use render::{
    Groups, Highlighter, Join, RowSource, options, render, render_with, render_with_sources,
};
pub use seal::boundary;
pub use style::{Color, Row, Span, Style, plain, sketch};

/// A width-independent position in a document's committed output.
/// Checkpoints belong to the document that produced them, not to physical rows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Checkpoint {
    block: usize,
    end: usize,
}

struct Sealed {
    start: usize,
    end: usize,
    defs: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct TableKey {
    start: usize,
    end: usize,
    defs: usize,
    width: usize,
    sample_to: usize,
}

struct TableCache {
    key: TableKey,
    layouts: render::TableLayouts,
}

/// A Markdown document that is still being written.
pub struct Doc {
    text: String,
    /// Everything below this offset has been rendered and handed out.
    sealed: usize,
    /// Original rendering boundaries and definition scope, for width-independent
    /// replay. Keeping these also preserves the late-reference limitation.
    history: Vec<Sealed>,
    /// Rows of the open region already handed out. Empty in the common case;
    /// non-empty while a code fence, table or loose-list prefix streams.
    emitted: Vec<Row>,
    /// Source boundary that produced `emitted`. Unlike `sealed`, advancing this
    /// does not discard parser context: list prefixes need their ancestors when
    /// the remainder is rendered. Physical row counts change with width, so the
    /// source boundary must not move when the open region is rewrapped.
    emitted_to: usize,
    /// Link reference definitions from text already sealed, as their own
    /// source. Prepended to the open region so `[foo]` still resolves on the
    /// far side of a cut. They emit no rows, so this costs nothing and moves
    /// nothing.
    defs: String,
    width: usize,
    /// Resize source frontiers; prefix replay must use the same table sample as its tail.
    table_samples: BTreeMap<usize, usize>,
    table_cache: OnceLock<TableCache>,
    /// Terminal-neutral live layout; palette changes do not invalidate it.
    tail_cache: OnceLock<Vec<Row>>,
    sticky_cache: OnceLock<usize>,
    refused: usize,
    /// Blank lines and line prefixes in the open region, watched as they
    /// arrive. Re-scanning the region on every body-text delta would make a
    /// long block quadratic all by itself.
    watch: Watch,
    /// The region length at the last attempt.
    tried_at: usize,
    /// Colours fenced code; every render of this document goes through it, so
    /// the verification below sees exactly what is handed out.
    highlighter: Option<&'static dyn Highlighter>,
}

/// Watches for whole-block boundaries (content after a blank line) and partial
/// list boundaries (new lines and their marker prefixes).
///
/// A blank line alone proves nothing — the cut is at the start of the *next*
/// block, and until a non-blank character arrives there is no next block. So
/// this arms on a blank line and fires on the content after it.
///
/// CRLF counts: a provider sending it is not a hypothetical, and treating the
/// `\r` as content meant this never fired, so nothing was ever sealed. A lone
/// `\r` is not a line ending here, because it is not one to the parser either
/// — see `seal::ends_blank`.
#[derive(Default, Clone, Copy)]
struct Watch {
    /// A line ending has been seen with nothing but blanks since.
    open: bool,
    /// A blank line has completed and its next block has not started.
    armed: bool,
    fire: bool,
    /// New lines and their marker prefixes can expose an inner list boundary
    /// without a blank line. Keep probing through a split `2`, `.`, ` `, but
    /// stop once ordinary body text starts so long paragraphs cost no scans.
    prefix: bool,
    list: bool,
}

impl Watch {
    fn scan(s: &str) -> Self {
        let mut w = Watch::default();
        w.feed(s);
        w
    }

    fn feed(&mut self, s: &str) {
        for c in s.chars() {
            match c {
                '\n' => {
                    self.armed |= self.open;
                    self.open = true;
                    self.prefix = true;
                    self.list = true;
                }
                // Indentation is not content. A space after a marker, though,
                // can be the byte that turns an apparent paragraph into a list.
                ' ' | '\t' | '\r' => {
                    if self.prefix && !self.open {
                        self.list = true;
                        self.prefix = false;
                    }
                }
                _ => {
                    self.list |= self.prefix;
                    self.prefix &=
                        c.is_ascii_digit() || matches!(c, '.' | ')' | '-' | '+' | '*' | '`' | '~');
                    self.open = false;
                    if self.armed {
                        self.armed = false;
                        self.fire = true;
                    }
                }
            }
        }
    }

    fn take(&mut self) -> bool {
        std::mem::take(&mut self.fire)
    }

    fn take_list(&mut self) -> bool {
        std::mem::take(&mut self.list)
    }
}

impl Doc {
    pub fn new(width: usize) -> Self {
        Doc {
            text: String::new(),
            sealed: 0,
            history: Vec::new(),
            emitted: Vec::new(),
            emitted_to: 0,
            defs: String::new(),
            width: width.max(1),
            table_samples: BTreeMap::from([(width.max(1), 0)]),
            table_cache: OnceLock::new(),
            tail_cache: OnceLock::new(),
            sticky_cache: OnceLock::new(),
            refused: 0,
            watch: Watch::default(),
            tried_at: 0,
            highlighter: None,
        }
    }

    /// A document whose fenced code is coloured by `highlighter`.
    pub fn with_highlighter(width: usize, highlighter: &'static dyn Highlighter) -> Self {
        Doc {
            highlighter: Some(highlighter),
            ..Doc::new(width)
        }
    }

    fn render(&self, src: &str, width: usize) -> Vec<Row> {
        render_with(src, width, self.highlighter)
    }

    fn render_region(
        &self,
        start: usize,
        end: usize,
        defs: &str,
        width: usize,
        optimistic: bool,
    ) -> Vec<Row> {
        let source = if defs.is_empty() {
            Cow::Borrowed(&self.text[start..end])
        } else {
            Cow::Owned(format!("{defs}{}", &self.text[start..end]))
        };
        let source = if optimistic {
            optimistic::close(&source)
        } else {
            Cow::Borrowed(source.as_ref())
        };
        let context_end = self
            .history
            .binary_search_by_key(&start, |block| block.start)
            .map_or(self.text.len(), |index| self.history[index].end);
        let context = if defs.is_empty() {
            Cow::Borrowed(&self.text[start..context_end])
        } else {
            Cow::Owned(format!("{defs}{}", &self.text[start..context_end]))
        };
        if !context.contains('|') {
            return self.render(&source, width);
        }
        let sample_to = self
            .table_samples
            .get(&width)
            .copied()
            .unwrap_or(self.text.len());
        let sample_to = if sample_to > start {
            defs.len() + sample_to.saturating_sub(start).min(context_end - start)
        } else {
            0
        };
        let key = TableKey {
            start,
            end: context_end,
            defs: defs.len(),
            width,
            sample_to,
        };
        let cached = self.table_cache.get_or_init(|| TableCache {
            key,
            layouts: render::collect_table_layouts(&context, width, self.highlighter, sample_to),
        });
        let layouts = if cached.key == key {
            Cow::Borrowed(&cached.layouts)
        } else {
            Cow::Owned(render::collect_table_layouts(
                &context,
                width,
                self.highlighter,
                sample_to,
            ))
        };
        render::render_with_tables(&source, width, self.highlighter, &layouts)
    }

    /// Everything received so far, as the model wrote it.
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn width(&self) -> usize {
        self.width
    }

    /// How many times a proposed cut was rejected by verification.
    ///
    /// Zero on every document this crate is tested against. It is public
    /// because a number that only ever goes up when a rule is wrong is worth
    /// being able to assert on.
    pub fn refused(&self) -> usize {
        self.refused
    }

    /// Lay the open region out at a new width.
    ///
    /// Re-render the source boundary already handed out so the live tail still
    /// begins there at the new width, without repeating old
    /// rows or skipping unfinished ones.
    pub fn set_width(&mut self, width: usize) {
        let width = width.max(1);
        if width == self.width {
            return;
        }
        self.invalidate_tail();
        self.width = width;
        self.table_samples.insert(width, self.text.len());
        self.emitted = self.render_region(self.sealed, self.emitted_to, &self.defs, width, false);
    }

    /// Everything before this source position has been handed out. Replaying
    /// it does not consume any output or change the live tail.
    pub fn checkpoint(&self) -> Checkpoint {
        Checkpoint {
            block: self.history.len(),
            end: self.emitted_to,
        }
    }

    /// Re-render an emitted interval at another width. Both checkpoints must
    /// belong to this document, in order (default is the beginning). A partial
    /// list/fence still parses from its original block start, then skips the prefix at
    /// `from`; it must not be parsed as a new, unindented standalone fragment.
    pub fn replay(&self, from: Checkpoint, to: Checkpoint, width: usize) -> Vec<Row> {
        if from == to {
            return Vec::new();
        }
        let mut out = Vec::new();
        for index in from.block..=to.block {
            let (start, end, defs) = self
                .history
                .get(index)
                .map_or((self.sealed, self.emitted_to, self.defs.len()), |block| {
                    (block.start, block.end, block.defs)
                });
            let end = if index == to.block { to.end } else { end };
            let render_prefix =
                |end| self.render_region(start, end, &self.defs[..defs], width.max(1), false);
            let skip = if index == from.block && from.end > start {
                render_prefix(from.end).len()
            } else {
                0
            };
            out.extend(render_prefix(end).into_iter().skip(skip));
        }
        out
    }

    /// The open region, with any definitions from sealed text back in scope.
    fn region(&self, from: usize, to: usize) -> Cow<'_, str> {
        let text = &self.text[from..to];
        if self.defs.is_empty() {
            Cow::Borrowed(text)
        } else {
            Cow::Owned(format!("{}{text}", self.defs))
        }
    }

    /// Take a delta. Returns the rows that just became permanent.
    pub fn push(&mut self, delta: &str) -> Vec<Row> {
        self.invalidate_tail();
        self.text.push_str(delta);
        self.watch.feed(delta);
        let mut out = Vec::new();
        // The size fallback covers a cut that was refused for a reason which
        // later stopped applying — a `[foo` that turned out not to be a
        // reference definition after all.
        let grown = self.text.len() - self.sealed;
        let boundary_arrived = self.watch.take();
        let list_boundary = self.watch.take_list();
        if boundary_arrived || grown > self.tried_at + RETRY_BYTES {
            self.tried_at = grown;
            self.seal_blocks(&mut out);
        }
        if boundary_arrived || list_boundary {
            self.seal_open_list(&mut out);
        }
        if delta.contains('\n') {
            self.seal_open_code(&mut out);
            self.seal_open_table(&mut out);
        }
        out
    }

    /// The rows that are not permanent yet, as they should look right now.
    ///
    /// Redraw this every frame; never append it to anything.
    pub fn tail(&self) -> Vec<Row> {
        self.tail_rows().to_vec()
    }

    /// Borrow the live layout, rendering it only once between changes.
    ///
    /// A bounded frontend can select visible rows before cloning or styling
    /// them. Like `tail`, these rows must never be appended to the transcript.
    pub fn tail_rows(&self) -> &[Row] {
        self.tail_cache.get_or_init(|| {
            if self.emitted_to == self.text.len() {
                return Vec::new();
            }
            self.render_region(self.sealed, self.text.len(), &self.defs, self.width, true)
                .into_iter()
                .skip(self.emitted.len())
                .collect()
        })
    }

    fn invalidate_tail(&mut self) {
        self.tail_cache.take();
        self.sticky_cache.take();
        self.table_cache.take();
    }

    /// How many rows at the *top* of the tail have to stay visible when a
    /// frontend cannot show all of it.
    ///
    /// A bounded frontend shows the newest rows, except that an uncommitted
    /// table header and its rule stay visible above the live body. Once the
    /// first body row completes, the header is in scrollback and is not sticky.
    pub fn tail_sticky(&self) -> usize {
        *self.sticky_cache.get_or_init(|| {
            let region = self.region(self.sealed, self.text.len());
            let blocks = seal::top_blocks(&region);
            // A partial next row (even just `|`) may parse as a paragraph after
            // the table until the next delta arrives. The table is still unsealed
            // and visible; its header must not blink out on those parser transitions.
            let Some((range, _)) = blocks
                .iter()
                .rev()
                .find(|(_, kind)| *kind == seal::Kind::Table)
            else {
                return 0;
            };
            // Rows of everything before the table, plus its leading blank, its
            // header and its rule.
            let before = self.render(&region[..range.start], self.width).len();
            (before + 3).saturating_sub(self.emitted.len())
        })
    }

    /// No more text is coming. Returns everything still owed.
    pub fn finish(&mut self) -> Vec<Row> {
        self.invalidate_tail();
        let rows = self.render_region(self.sealed, self.text.len(), &self.defs, self.width, false);
        let from = self.emitted.len().min(rows.len());
        let out = rows[from..].to_vec();
        self.history.push(Sealed {
            start: self.sealed,
            end: self.text.len(),
            defs: self.defs.len(),
        });
        self.sealed = self.text.len();
        self.emitted.clear();
        self.emitted_to = self.sealed;
        self.watch = Watch::default();
        self.tried_at = 0;
        out
    }

    /// Seal whole blocks, as many as have closed.
    fn seal_blocks(&mut self, out: &mut Vec<Row>) {
        loop {
            let at = self.sealed;
            let Some(cut) = seal::boundary(&self.text[at..]) else {
                return;
            };
            let head = self.render_region(at, at + cut, &self.defs, self.width, false);
            // The tail is rendered as it *will* be once the cut is taken: with
            // the definitions the head is about to contribute already in scope.
            // Verifying anything else would be verifying a state that never
            // exists, and would refuse every cut a definition sits in front of.
            let carried = seal::definitions(&self.text[at..at + cut]);
            let tail = self.render_region(
                at + cut,
                self.text.len(),
                &format!("{}{carried}", self.defs),
                self.width,
                false,
            );
            let whole = self.render_region(at, self.text.len(), &self.defs, self.width, false);
            // The two things that have to be true, checked rather than
            // trusted: the cut is invisible to the renderer, and it does not
            // contradict rows already handed out.
            let split_holds = head.len() + tail.len() == whole.len()
                && head.iter().chain(tail.iter()).eq(whole.iter());
            if !split_holds || !head.starts_with(&self.emitted) {
                self.refused += 1;
                return;
            }
            out.extend_from_slice(&head[self.emitted.len()..]);
            self.emitted.clear();
            self.history.push(Sealed {
                start: at,
                end: at + cut,
                defs: self.defs.len(),
            });
            // Whatever the head defined stays in scope for everything after it.
            self.defs.push_str(&carried);
            self.sealed = at + cut;
            self.emitted_to = self.sealed;
            self.watch = Watch::scan(&self.text[self.sealed..]);
            self.tried_at = self.text.len() - self.sealed;
        }
    }

    /// Emit the completed rows before the open branch of a loose list.
    ///
    /// Keep the source and its ancestor containers in the open region. Only the
    /// rendered prefix advances; reparsing the remainder as a standalone list
    /// is what made nested and bullet lists impossible to stream safely.
    fn seal_open_list(&mut self, out: &mut Vec<Row>) {
        let at = self.sealed;
        let Some(cut) = seal::open_list_prefix(&self.text[at..]) else {
            return;
        };
        let emitted_to = at + cut;
        if emitted_to <= self.emitted_to {
            return;
        }
        let head = self.render_region(at, emitted_to, &self.defs, self.width, false);
        let whole = self.render_region(at, self.text.len(), &self.defs, self.width, false);
        if !whole.starts_with(&head) || !head.starts_with(&self.emitted) {
            self.refused += 1;
            return;
        }
        out.extend_from_slice(&head[self.emitted.len()..]);
        self.emitted = head;
        self.emitted_to = emitted_to;
    }

    fn seal_open_table(&mut self, out: &mut Vec<Row>) {
        let at = self.sealed;
        let Some(cut) = seal::open_table_prefix(&self.text[at..]) else {
            return;
        };
        let emitted_to = at + cut;
        if emitted_to <= self.emitted_to {
            return;
        }
        let head = self.render_region(at, emitted_to, &self.defs, self.width, false);
        let stable = emitted_to == self.text.len()
            || self
                .render_region(at, self.text.len(), &self.defs, self.width, false)
                .starts_with(&head);
        if !stable || !head.starts_with(&self.emitted) {
            self.refused += 1;
            return;
        }
        out.extend_from_slice(&head[self.emitted.len()..]);
        self.emitted = head;
        self.emitted_to = emitted_to;
    }

    /// Seal the complete lines of a code fence that is still open.
    fn seal_open_code(&mut self, out: &mut Vec<Row>) {
        let at = self.sealed;
        let Some(cut) = seal::open_code_prefix(&self.text[at..]) else {
            return;
        };
        let head = self.render_region(at, at + cut, &self.defs, self.width, false);
        if head.len() <= self.emitted.len() {
            return;
        }
        let whole = self.render_region(at, self.text.len(), &self.defs, self.width, false);
        if !whole.starts_with(&head) || !head.starts_with(&self.emitted) {
            self.refused += 1;
            return;
        }
        out.extend_from_slice(&head[self.emitted.len()..]);
        self.emitted = head;
        self.emitted_to = at + cut;
    }
}

/// How far a region may grow before a refused cut is reconsidered.
const RETRY_BYTES: usize = 4096;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_highlighted_fence_streams_to_exactly_what_it_renders_to() {
        static KEYWORDS: crate::render::tests::Keywords = crate::render::tests::Keywords;
        let src = "intro\n\n```rust\nfn a() {}\nfn b() {}\n```\n\nafter\n";
        for size in [1, 3, 7] {
            let mut doc = Doc::with_highlighter(40, &KEYWORDS);
            let mut out = Vec::new();
            let chars: Vec<char> = src.chars().collect();
            for piece in chars.chunks(size) {
                out.extend(doc.push(&piece.iter().collect::<String>()));
            }
            out.extend(doc.finish());
            assert_eq!(doc.refused(), 0);
            assert_eq!(sketch(&out), sketch(&render_with(src, 40, Some(&KEYWORDS))));
            assert!(sketch(&out).contains("[c:@keyword fn]"));
        }
    }

    /// Everything a document produced, in order.
    fn stream(deltas: &[&str], width: usize) -> Vec<Row> {
        let mut doc = Doc::new(width);
        let mut out = Vec::new();
        for d in deltas {
            out.extend(doc.push(d));
        }
        out.extend(doc.finish());
        assert_eq!(doc.refused(), 0, "a proposed cut was rejected");
        out
    }

    /// Rows handed out as permanent, only.
    fn sealed(deltas: &[&str], width: usize) -> Vec<Row> {
        let mut doc = Doc::new(width);
        let mut out = Vec::new();
        for d in deltas {
            out.extend(doc.push(d));
        }
        out
    }

    #[test]
    fn live_layout_is_lazy_and_reused_between_unchanged_reads() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Doc>();

        let mut doc = Doc::new(80);
        doc.push("| a | b |\n|---|---|\n");
        assert!(doc.tail_cache.get().is_none());
        assert!(doc.sticky_cache.get().is_none());
        let rows = doc.tail_rows().as_ptr();
        assert!(doc.tail_cache.get().is_some());
        assert!(doc.sticky_cache.get().is_none(), "rows need no sticky scan");
        assert_eq!(doc.tail_rows().as_ptr(), rows);
        assert_eq!(doc.tail(), doc.tail_rows());
        assert_eq!(doc.tail_sticky(), 3);
        assert_eq!(doc.sticky_cache.get(), Some(&3));

        doc.set_width(80);
        assert_eq!(doc.tail_rows().as_ptr(), rows);
        assert_eq!(doc.sticky_cache.get(), Some(&3));

        // The compatibility API hands out an independent copy.
        let mut owned = doc.tail();
        owned.clear();
        assert!(!doc.tail_rows().is_empty());
    }

    #[test]
    fn live_layout_is_invalidated_by_input_resize_and_finish() {
        fn invalidated(doc: &Doc) {
            assert!(doc.tail_cache.get().is_none());
            assert!(doc.sticky_cache.get().is_none());
        }
        fn warm(doc: &Doc) {
            assert!(!doc.tail_rows().is_empty());
            doc.tail_sticky();
        }

        let mut doc = Doc::new(80);
        doc.push("| a | b |\n|---|---|\n| one | two");
        warm(&doc);
        doc.push(" |\n| a very long new row | another value |");
        invalidated(&doc);
        warm(&doc);
        doc.set_width(12);
        invalidated(&doc);
        warm(&doc);
        let expected = doc.tail();
        assert_eq!(doc.finish(), expected);
        invalidated(&doc);
        assert!(doc.tail_rows().is_empty());
        assert_eq!(doc.tail_sticky(), 0);

        doc.push("say **hel");
        invalidated(&doc);
        assert_eq!(sketch(doc.tail_rows()), "\nsay [b hel]");
        warm(&doc);
        doc.push("");
        invalidated(&doc);
        assert_eq!(sketch(doc.tail_rows()), "\nsay [b hel]");
        assert_eq!(plain(&doc.finish()), "\nsay **hel");
        assert!(doc.tail_rows().is_empty());
    }

    #[test]
    fn cached_projection_matches_fresh_layout_through_streaming_and_resizes() {
        fn check(doc: &Doc) {
            let region = doc.region(doc.sealed, doc.text.len());
            let rows = render(&optimistic::close(&region), doc.width);
            let expected = rows.get(doc.emitted.len()..).unwrap_or(&[]);
            assert_eq!(doc.tail_rows(), expected);
            assert_eq!(doc.tail(), expected);
            let sticky = seal::top_blocks(&region)
                .iter()
                .rev()
                .find(|(_, kind)| *kind == seal::Kind::Table)
                .map_or(0, |(range, _)| {
                    (render(&region[..range.start], doc.width).len() + 3)
                        .saturating_sub(doc.emitted.len())
                });
            assert_eq!(doc.tail_sticky(), sticky);
        }

        for source in [
            "# Heading\n\n**bold** and `code` with 界 and *unfinished",
            "[ref]: /target\n\n[link][ref]\n\n| a | b |\n|---|---|\n| one | two |\n| next",
            "- first\n\n  paragraph\n\n  - nested\n\n- second\n\nlast",
            "```rust\nfn main() {}\nlet partial\n```\n\nafter",
        ] {
            let mut doc = Doc::new(80);
            check(&doc);
            for ch in source.chars() {
                doc.push(&ch.to_string());
                check(&doc);
                for width in [1, 12, 80] {
                    doc.set_width(width);
                    check(&doc);
                }
            }
            doc.finish();
            check(&doc);
        }
    }

    #[test]
    fn a_document_streamed_in_pieces_equals_the_same_document_rendered_once() {
        let src =
            "# Title\n\nSome *prose* here.\n\n- one\n- two\n\n```rs\nfn a() {}\n```\n\nEnd.\n";
        let pieces: Vec<&str> = src.split_inclusive(' ').collect();
        assert_eq!(sketch(&stream(&pieces, 40)), sketch(&render(src, 40)));
    }

    #[test]
    fn nothing_is_sealed_before_the_block_after_it_starts() {
        assert!(sealed(&["hello world\n"], 40).is_empty());
        assert!(sealed(&["hello world\n\n"], 40).is_empty());
        let rows = sealed(&["hello world\n\n", "next"], 40);
        assert_eq!(plain(&rows), "\nhello world");
    }

    #[test]
    fn a_paragraph_lands_once_and_only_once() {
        let mut doc = Doc::new(40);
        let mut permanent = Vec::new();
        permanent.extend(doc.push("one\n\n"));
        permanent.extend(doc.push("two\n\n"));
        permanent.extend(doc.push("three"));
        // "one" sealed when "two" started, "two" when "three" did.
        assert_eq!(plain(&permanent), "\none\n\ntwo");
        assert_eq!(plain(&doc.tail()), "\nthree");
        permanent.extend(doc.finish());
        assert_eq!(plain(&permanent), "\none\n\ntwo\n\nthree");
        assert!(doc.tail().is_empty(), "nothing is owed after finish");
    }

    #[test]
    fn an_open_code_fence_streams_line_by_line() {
        let mut doc = Doc::new(40);
        // The block's own leading blank is final the moment the fence opens.
        assert_eq!(plain(&doc.push("```rust\n")), "");
        assert_eq!(plain(&doc.push("fn a() {\n")), "  fn a() {");
        assert_eq!(plain(&doc.push("    b();\n")), "      b();");
        assert_eq!(plain(&doc.push("}\n")), "  }");
        // The closing fence adds nothing, because it was never a row.
        assert!(doc.push("```\n").is_empty());
        assert!(doc.finish().is_empty());
    }

    #[test]
    fn a_half_written_code_line_waits_in_the_tail() {
        let mut doc = Doc::new(40);
        doc.push("```\n");
        assert_eq!(plain(&doc.push("complete\n")), "  complete");
        doc.push("partia");
        assert_eq!(plain(&doc.tail()), "  partia");
        assert_eq!(plain(&doc.push("l\n")), "  partial");
        assert!(doc.tail().is_empty());
    }

    #[test]
    fn only_the_first_item_of_a_tight_list_can_leave_early() {
        // Later input can make a tight list loose and insert spacing between
        // every pair of items. The first completed one-block item is special:
        // that spacing can only land after its rows, so those rows are final.
        let mut doc = Doc::new(40);
        assert!(doc.push("- a\n").is_empty());
        assert_eq!(plain(&doc.push("- b\n")), "\n• a");
        assert!(doc.push("- c\n").is_empty());
        assert_eq!(plain(&doc.tail()), "• b\n• c");
        assert_eq!(plain(&doc.push("\ntext")), "• b\n• c");
    }

    #[test]
    fn completed_items_of_a_loose_ordered_list_become_permanent() {
        let mut doc = Doc::new(40);
        doc.push("## Findings\n\n1. first finding and its explanation\n\n");

        let rows = doc.push("2. second finding");

        assert!(
            plain(&rows).contains("1. first finding and its explanation"),
            "the completed first item vanished from the live region instead of landing: {:?}",
            plain(&rows)
        );
        assert_eq!(plain(&doc.tail()), "\n2. second finding");
    }

    #[test]
    fn a_list_marker_split_across_deltas_still_releases_the_previous_item() {
        let mut doc = Doc::new(40);
        doc.push("1. first finding\n\n");
        assert!(doc.push("2").is_empty());
        let mut rows = doc.push(".");
        rows.extend(doc.push(" "));
        rows.extend(doc.push("second"));
        assert_eq!(plain(&rows), "\n1. first finding");
        assert_eq!(plain(&doc.tail()), "\n2. second");
        assert_eq!(doc.refused(), 0);
    }

    #[test]
    fn completed_blocks_inside_a_loose_list_item_become_permanent() {
        let mut doc = Doc::new(36);
        let mut permanent = Vec::new();
        permanent.extend(doc.push(
            "1. `examples/matcher.go`\n\n   ◦ Previously accepted only named-field expressions:\n",
        ));
        permanent.extend(doc.push("   ```\n   item.field != \"value\"\n   ```\n"));
        assert!(
            plain(&permanent).contains("◦ Previously accepted"),
            "the completed bullet paragraph remained trapped in the live list: {:?}",
            plain(&permanent)
        );

        permanent.extend(doc.push(
            "   ◦ Now also accepts whole-value expressions:\n   ```\n   item != \"value\"\n   ```\n",
        ));
        assert!(
            plain(&permanent).contains("item.field != \"value\""),
            "the completed fenced block remained trapped in the live list: {:?}",
            plain(&permanent)
        );

        permanent.extend(doc.push(
            "   ◦ `Matcher.Accepts` now receives `any`, allowing it to compare the scalar itself.\n\n2. `examples/predicate.go`",
        ));
        assert!(
            plain(&permanent).contains("Matcher.Accepts"),
            "the completed outer item did not land when item 2 started: {:?}",
            plain(&permanent)
        );
        assert_eq!(plain(&doc.tail()), "\n2. examples/predicate.go");
        assert_eq!(doc.refused(), 0);
    }

    #[test]
    fn loose_nested_bullets_stream_without_losing_the_outer_marker() {
        let mut doc = Doc::new(40);
        let mut first = doc.push("1. outer\n\n   - first nested\n\n");
        first.extend(doc.push("   - second nested\n\n"));
        assert_eq!(plain(&first), "\n1. outer\n\n   ◦ first nested");

        let second = doc.push("   - third nested");
        assert_eq!(plain(&second), "\n   ◦ second nested");
        assert_eq!(plain(&doc.tail()), "\n   ◦ third nested");
        assert_eq!(doc.refused(), 0);
    }

    #[test]
    fn a_width_change_keeps_a_partially_emitted_list_at_its_source_boundary() {
        for before in [1, 6, 12, 80] {
            for after in [1, 6, 12, 80] {
                let mut doc = Doc::new(before);
                doc.push("- the first item is deliberately wide\n\n");
                let rows = doc.push("- second item");
                assert_eq!(
                    rows,
                    render("- the first item is deliberately wide", before)
                );

                doc.set_width(after);
                assert_eq!(doc.tail(), render("- second item", after));
                assert_eq!(doc.finish(), render("- second item", after));
                assert_eq!(doc.refused(), 0);
            }
        }
    }

    #[test]
    fn repeated_ordered_markers_keep_their_rendered_numbers() {
        let mut doc = Doc::new(40);
        doc.push("7. first\n\n");
        assert_eq!(plain(&doc.push("7. second")), "\n7. first");
        assert_eq!(doc.refused(), 0);
        assert_eq!(plain(&doc.tail()), "\n8. second");
    }

    #[test]
    fn the_tail_closes_markup_that_is_still_being_written() {
        let mut doc = Doc::new(40);
        doc.push("say **hel");
        assert_eq!(sketch(&doc.tail()), "\nsay [b hel]");
        doc.push("lo**");
        assert_eq!(sketch(&doc.tail()), "\nsay [b hello]");
    }

    #[test]
    fn finish_is_exact_where_the_tail_was_optimistic() {
        let mut doc = Doc::new(40);
        doc.push("a **dangling");
        assert_eq!(plain(&doc.tail()), "\na dangling");
        // Nothing closed it, so the finished document has literal asterisks —
        // the transcript agrees with the text, not with the guess.
        assert_eq!(plain(&doc.finish()), "\na **dangling");
    }

    #[test]
    fn a_setext_heading_is_never_sealed_as_a_paragraph_first() {
        let mut doc = Doc::new(40);
        assert!(doc.push("Title\n").is_empty());
        assert!(doc.push("=====\n").is_empty());
        let rows = doc.push("\nbody\n\nmore");
        assert_eq!(sketch(&rows), "\n[b [c:magenta Title]]\n\nbody");
    }

    #[test]
    fn a_table_is_never_sealed_as_the_paragraph_it_looked_like() {
        let mut doc = Doc::new(40);
        for line in ["| a | b |\n", "|---|---|\n", "| 1 | 2 |"] {
            assert!(doc.push(line).is_empty(), "{line:?} sealed too early");
        }
        let complete = doc.push("\n");
        assert_eq!(complete, render(doc.text(), 40));
        assert!(doc.push("\nafter").is_empty());
        assert_eq!(doc.refused(), 0);
    }

    #[test]
    fn completed_table_rows_become_permanent_independently_of_chunks() {
        let header = "| Name | Value |\n|---|---|\n";
        let first = "| Kirby | 1992 |\n";
        let later = "| Dedede | 1992 |\n| Meta Knight | 1993 |\n";
        let src = format!("{header}{first}{later}| unfinished");
        for width in [1, 3, 12, 46, 80] {
            for chunk in [1, 3, 7, src.len()] {
                let mut doc = Doc::new(width);
                let mut permanent = Vec::new();
                for bytes in src.as_bytes().chunks(chunk) {
                    permanent.extend(doc.push(std::str::from_utf8(bytes).unwrap()));
                    assert!(render(&src, width).starts_with(&permanent));
                    let prefix = doc.checkpoint();
                    assert_eq!(doc.replay(Checkpoint::default(), prefix, width), permanent);
                    if doc.text().len() >= header.len() + first.len() {
                        assert!(!permanent.is_empty());
                        assert_eq!(doc.tail_sticky(), 0);
                    }
                }
                assert_eq!(doc.emitted_to, header.len() + first.len() + later.len());
                permanent.extend(doc.finish());
                assert_eq!(permanent, render(&src, width));
                assert_eq!(doc.refused(), 0);
            }
        }
        let mut doc = Doc::new(46);
        let mut permanent = doc.push(&format!("{header}{first}"));
        let next = doc.push("| Dedede | 1992 |\n");
        assert!(plain(&next).contains("Dedede"), "{}", plain(&next));
        permanent.extend(next);
        assert!(doc.tail().is_empty());
        assert_eq!(plain(&permanent).matches("Name").count(), 1);
    }

    #[test]
    fn an_unfinished_first_table_row_never_commits_the_header() {
        for ending in ["", "\n", "\r\n"] {
            let src = format!("| a | b |\n|---|---|\n| body | value |{ending}");
            let mut doc = Doc::new(30);
            let rows = doc.push(&src);
            assert_eq!(rows.is_empty(), ending.is_empty());
            assert_eq!(doc.tail_sticky(), if ending.is_empty() { 3 } else { 0 });
            let mut output = rows;
            output.extend(doc.finish());
            assert_eq!(output, render(&src, 30));
            assert_eq!(doc.refused(), 0);
        }
    }

    #[test]
    fn table_resize_rebuilds_use_all_complete_rows_and_keep_the_frontier() {
        let first = "| Name | Value |\n|---|---|\n| a | 1 |\n";
        let later = "| a much longer body cell | 123456789 |\n";
        let incomplete = "| enormous unfinished body cell that must not affect layout | value";
        let src = format!("{first}{later}{incomplete}");
        let mut doc = Doc::new(40);
        let mut original = doc.push(first);
        original.extend(doc.push(later));
        assert!(doc.push(incomplete).is_empty());
        let frontier = doc.checkpoint();
        assert_eq!(doc.replay(Checkpoint::default(), frontier, 40), original);
        for width in [12, 80, 3, 40] {
            doc.set_width(width);
            assert_eq!(doc.checkpoint(), frontier);
            let layouts = render::collect_table_layouts(&src, width, None, src.len());
            let exact = render::render_with_tables(&src, width, None, &layouts);
            let permanent = doc.replay(Checkpoint::default(), frontier, width);
            assert_eq!(
                permanent,
                render::render_with_tables(&format!("{first}{later}"), width, None, &layouts)
            );
            let mut shown = permanent;
            shown.extend(doc.tail());
            assert_eq!(shown, exact);
            if width != 40 {
                assert_eq!(doc.replay(Checkpoint::default(), frontier, 40), original);
            }
        }
        assert_ne!(doc.replay(Checkpoint::default(), frontier, 40), original);
        let prior = doc.replay(Checkpoint::default(), frontier, 40);
        assert_eq!(doc.finish(), doc.replay(frontier, doc.checkpoint(), 40));
        let mut complete = prior;
        complete.extend(doc.replay(frontier, doc.checkpoint(), 40));
        assert_eq!(
            complete,
            doc.replay(Checkpoint::default(), doc.checkpoint(), 40)
        );
        assert_eq!(doc.refused(), 0);
    }

    #[test]
    fn table_replay_intervals_keep_multiple_tables_and_carried_definitions() {
        let src = "[ref]: /target\n\nIntro [ref].\n\n| Name | Value |\n|---|---|\n| [ref] | one |\n| longer first table cell | two |\n\nBetween.\n\n| Other | Value |\n|---|---|\n| first | three |\n| longer second table cell | four |\n\nAfter.\n";
        let mut doc = Doc::new(40);
        let mut intervals = Vec::new();
        let mut output = Vec::new();
        for line in src.split_inclusive('\n') {
            let from = doc.checkpoint();
            output.extend(doc.push(line));
            intervals.push((from, doc.checkpoint()));
        }
        let from = doc.checkpoint();
        output.extend(doc.finish());
        intervals.push((from, doc.checkpoint()));
        assert_eq!(output, render(src, 40));
        for width in [1, 12, 80, 40] {
            doc.set_width(width);
            let replay: Vec<_> = intervals
                .iter()
                .flat_map(|(from, to)| doc.replay(*from, *to, width))
                .collect();
            assert_eq!(
                replay,
                doc.replay(Checkpoint::default(), doc.checkpoint(), width)
            );
            assert!(
                sketch(&replay).contains("[c:blue"),
                "link style was lost at width {width}"
            );
            assert!(replay.iter().all(|row| row.width() <= width));
        }
        assert_eq!(doc.refused(), 0);
    }

    #[test]
    fn a_tight_list_that_becomes_loose_adds_spacing_after_emitted_rows() {
        let mut doc = Doc::new(40);
        let mut rows = Vec::new();
        rows.extend(doc.push("- a\n"));
        rows.extend(doc.push("- b\n"));
        rows.extend(doc.push("\n- c\n\n"));
        rows.extend(doc.push("after"));
        assert_eq!(plain(&rows), "\n• a\n\n• b\n\n• c");
    }

    #[test]
    fn width_changes_only_affect_what_has_not_been_written_yet() {
        let mut doc = Doc::new(10);
        doc.push("```\n");
        let first = doc.push("0123456789abc\n");
        assert_eq!(plain(&first), "  01234567\n  89abc");
        doc.set_width(40);
        let second = doc.push("short\n");
        assert_eq!(
            plain(&second),
            "  short",
            "no row is repeated after a resize"
        );
    }

    #[test]
    fn resizing_an_open_fence_preserves_the_committed_source_boundary() {
        for initial in [10, 40] {
            let mut doc = Doc::new(initial);
            let committed = "```rs\n0123456789abcdefghij\n";
            let unfinished = "pending 日本語 line";
            assert_eq!(
                doc.push(&format!("{committed}{unfinished}")),
                render(committed, initial)
            );
            for width in [60, 6, 2, 17, 40] {
                doc.set_width(width);
                assert_eq!(
                    doc.tail(),
                    render(&format!("```rs\n{unfinished}"), width)[1..],
                    "initial {initial}, resized to {width}: old code repeated or new code hidden"
                );
            }
            let remaining = "pending 日本語 line completed\nsecond line\n";
            assert_eq!(
                doc.push(" completed\nsecond line\n"),
                render(&format!("```rs\n{remaining}"), 40)[1..]
            );
            // Closing the fence and sealing its block must not replay the
            // prefix, including when another block arrives in the same delta.
            let mut final_rows = doc.push("```\n\nafter\n\nlast");
            final_rows.extend(doc.finish());
            assert_eq!(final_rows, render("after\n\nlast", 40));
            assert_eq!(doc.refused(), 0);
        }
    }

    #[test]
    fn finishing_a_resized_fence_does_not_repeat_committed_code() {
        let mut doc = Doc::new(40);
        doc.push("```\n0123456789abcdefghij\n");
        doc.set_width(6);
        assert!(doc.tail().is_empty());
        assert!(doc.finish().is_empty());
    }

    #[test]
    fn a_delta_carrying_several_blocks_seals_all_of_them() {
        let rows = sealed(&["a\n\nb\n\nc\n\nd"], 40);
        assert_eq!(plain(&rows), "\na\n\nb\n\nc");
    }

    #[test]
    fn a_split_inside_a_multibyte_character_is_still_one_character() {
        let src = "héllo 日本語\n\nnext\n\nmore";
        let bytes = src.as_bytes();
        let mut doc = Doc::new(40);
        let mut out = Vec::new();
        // Feed one byte at a time; a delta is not required to be valid UTF-8
        // at the provider level, but `push` takes `&str`, so cut on char
        // boundaries — the smallest a frontend can legally hand over.
        let mut at = 0;
        for i in 1..=bytes.len() {
            if src.is_char_boundary(i) {
                out.extend(doc.push(&src[at..i]));
                at = i;
            }
        }
        out.extend(doc.finish());
        assert_eq!(sketch(&out), sketch(&render(src, 40)));
    }

    #[test]
    fn a_late_reference_definition_is_the_one_known_divergence() {
        // Sealing the paragraph that uses `[foo]` before its definition arrives
        // is the single case where the transcript cannot agree with a one-shot
        // render: the rows were written before the fact that would have changed
        // them existed. Pinned here so it is a known cost and not a surprise.
        let src = "see [foo]\n\nfiller\n\n[foo]: http://x\n";
        let streamed = stream(&["see [foo]\n\n", "filler\n\n", "[foo]: http://x\n"], 40);
        assert_eq!(plain(&streamed), "\nsee [foo]\n\nfiller");
        assert_eq!(plain(&render(src, 40)), "\nsee foo\n\nfiller");
    }

    #[test]
    fn a_definition_that_arrives_before_the_seal_is_not_lost() {
        // The common shape — definitions at the bottom of a message — is fine,
        // because a cut may not leave one behind in the tail.
        let src = "see [foo]\n\n[foo]: http://x\n\nbody\n\ntail";
        let streamed = stream(&[src], 40);
        assert_eq!(sketch(&streamed), sketch(&render(src, 40)));
        assert!(
            streamed
                .iter()
                .flat_map(|r| &r.spans)
                .any(|s| s.text == "foo" && s.link.as_deref() == Some("http://x"))
        );
    }

    #[test]
    fn the_watch_fires_on_content_after_a_blank_line_however_it_is_cut_up() {
        assert!(
            !Watch::scan("a\n\n").fire,
            "a blank line alone proves nothing"
        );
        assert!(Watch::scan("a\n\nb").fire);
        assert!(Watch::scan("a\n \t \nb").fire, "a padded blank line counts");
        assert!(!Watch::scan("a\nb\nc").fire);
        assert!(
            !Watch::scan("a\n  b").fire,
            "an indented line is not a new block"
        );
        let mut split = Watch::default();
        for c in "a\n \n\nb".chars() {
            split.feed(&c.to_string());
        }
        assert!(split.fire);
    }

    #[test]
    fn the_list_watch_follows_split_markers_but_not_their_body_text() {
        let mut watch = Watch::scan("1. first\n\n");
        watch.take_list();
        for delta in ["2", ".", " "] {
            watch.feed(delta);
            assert!(watch.take_list(), "{delta:?} can complete a list marker");
        }
        for delta in ["ordinary", " paragraph", " body"] {
            watch.feed(delta);
            assert!(!watch.take_list(), "body text needs no boundary parse");
        }
        watch.feed("\n   ");
        assert!(watch.take_list());
        watch.feed("-");
        assert!(watch.take_list());
    }

    #[test]
    fn a_streaming_table_keeps_its_header_when_a_frontend_has_to_crop() {
        let mut doc = Doc::new(40);
        doc.push("| a | b |\n|---|---|\n");
        let rows = doc.tail();
        // The leading blank, the header, and the rule.
        assert_eq!(doc.tail_sticky(), 3);
        assert_eq!(&rows[..3], render("| a | b |\n|---|---|\n", 40));

        // Rows before the table count too, so the sticky prefix still reaches
        // the header when the region holds more than one block.
        let mut doc = Doc::new(40);
        doc.push("[x]: http://x\n\nprose\n\n| a | b |\n|---|---|\n");
        let rows = doc.tail();
        let sticky = doc.tail_sticky();
        assert_eq!(
            &rows[sticky - 2..sticky],
            &render("| a | b |\n|---|---|\n", 40)[1..]
        );
    }

    #[test]
    fn a_partial_next_table_row_does_not_repeat_the_committed_header() {
        for prefix in ["|", "| next", "next", "| next |", "| next | value"] {
            let mut doc = Doc::new(60);
            let permanent = doc.push("| Heading | Value |\n| --- | --- |\n| first | one |\n");
            assert!(doc.push(prefix).is_empty());
            assert_eq!(doc.tail_sticky(), 0, "partial row {prefix:?}");
            assert!(!plain(&doc.tail()).contains("Heading"));
            let mut shown = permanent;
            shown.extend(doc.tail());
            assert_eq!(plain(&shown).matches("Heading").count(), 1);
        }
        // Once the table is handed to scrollback it needs no live sticky rows.
        let mut doc = Doc::new(60);
        doc.push("| Heading | Value |\n| --- | --- |\n| first | one |\n\n");
        assert!(doc.push("Next paragraph").is_empty());
        assert_eq!(doc.tail_sticky(), 0);
    }

    #[test]
    fn nothing_but_a_table_is_sticky() {
        let mut doc = Doc::new(40);
        doc.push("- one\n- two\n");
        assert_eq!(doc.tail_sticky(), 0, "a list crops from the top");
        let mut doc = Doc::new(40);
        doc.push("```\ncode\n");
        assert_eq!(doc.tail_sticky(), 0);
        let mut doc = Doc::new(40);
        doc.push("a paragraph");
        assert_eq!(doc.tail_sticky(), 0);
    }

    #[test]
    fn a_definition_keeps_working_on_the_far_side_of_a_cut() {
        // A definition resolves `[foo]` everywhere in a document, so a cut
        // would strand it — but holding the whole region until the message ends
        // would stop the transcript growing. Instead the definition is carried
        // forward: it emits no rows, so it costs nothing to keep in scope.
        let src = "[foo]: http://x\n\nfiller\n\nsee [foo] here\n\nend";
        let mut doc = Doc::new(40);
        let mut out = Vec::new();
        for chunk in src.split_inclusive(' ') {
            out.extend(doc.push(chunk));
        }
        out.extend(doc.finish());
        assert_eq!(sketch(&out), sketch(&render(src, 40)));
        assert!(
            out.iter()
                .flat_map(|r| &r.spans)
                .any(|s| s.text == "foo" && s.link.as_deref() == Some("http://x"))
        );
        assert_eq!(doc.refused(), 0, "and no cut had to be refused for it");
    }

    #[test]
    fn definitions_carried_forward_do_not_hold_the_region_back() {
        // The measurement that goes with it: rows keep landing.
        let mut doc = Doc::new(40);
        doc.push("[foo]: http://x\n\n");
        let mut sealed = 0;
        for i in 0..12 {
            sealed += doc.push(&format!("paragraph {i} using [foo]\n\n")).len();
        }
        assert!(sealed >= 12, "only {sealed} rows landed while streaming");
        assert_eq!(doc.refused(), 0);
    }

    #[test]
    fn a_crlf_document_streams_like_any_other() {
        let src = "# Title\r\n\r\nbody text\r\n\r\nmore";
        let mut doc = Doc::new(40);
        let mut out = Vec::new();
        for chunk in src.as_bytes().chunks(3) {
            // Chunks land on ASCII boundaries here, which is what a provider
            // splitting on bytes would give us.
            out.extend(doc.push(std::str::from_utf8(chunk).unwrap()));
        }
        assert!(!out.is_empty(), "a CRLF document sealed nothing at all");
        out.extend(doc.finish());
        assert_eq!(sketch(&out), sketch(&render(src, 40)));
        assert_eq!(doc.refused(), 0);
    }

    #[test]
    fn a_document_reused_after_finish_starts_again() {
        // One `Doc` per prose block is the intended use, but a frontend that
        // keeps one must not get the previous block's rows twice.
        let mut doc = Doc::new(40);
        doc.push("first\n\nsecond");
        assert_eq!(plain(&doc.finish()), "\nsecond");
        assert!(doc.finish().is_empty(), "finished twice, printed twice");
        assert_eq!(plain(&doc.push("\n\nthird\n\nfourth")), "\nthird");
        assert_eq!(plain(&doc.finish()), "\nfourth");
    }

    #[test]
    fn an_empty_delta_changes_nothing() {
        let mut doc = Doc::new(40);
        doc.push("text");
        let before = doc.tail();
        for _ in 0..5 {
            assert!(doc.push("").is_empty());
        }
        assert_eq!(doc.tail(), before);
        assert_eq!(doc.text(), "text");
    }

    #[test]
    fn a_width_of_zero_is_a_width_of_one() {
        let mut doc = Doc::new(0);
        assert_eq!(doc.width(), 1);
        doc.set_width(0);
        assert_eq!(doc.width(), 1);
        doc.push("ab\n\ncd");
        for row in doc.tail() {
            assert!(row.width() <= 1, "{:?}", row.text());
        }
    }

    #[test]
    fn setting_the_same_width_twice_is_free_and_changes_nothing() {
        let mut doc = Doc::new(40);
        doc.push("```\nline one\n");
        let before = doc.tail();
        doc.set_width(40);
        assert_eq!(doc.tail(), before);
    }

    #[test]
    fn a_partial_utf8_sequence_is_never_handed_over_split() {
        // `push` takes `&str`, so a provider must have decoded already. What it
        // may still do is hand over one character at a time, including a
        // four-byte one.
        let src = "emoji 👨‍👩‍👧 and 日本\n\nnext\n\nmore";
        let mut doc = Doc::new(20);
        let mut out = Vec::new();
        for c in src.chars() {
            out.extend(doc.push(&c.to_string()));
        }
        out.extend(doc.finish());
        assert_eq!(sketch(&out), sketch(&render(src, 20)));
    }

    #[test]
    fn an_empty_document_produces_nothing() {
        let mut doc = Doc::new(40);
        assert!(doc.push("").is_empty());
        assert!(doc.tail().is_empty());
        assert!(doc.finish().is_empty());
    }
}
