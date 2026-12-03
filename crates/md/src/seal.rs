//! Where a growing document can be cut.
//!
//! Append-only scrollback cannot revise a row it has already written, so a row
//! may only leave the live region when *no future byte can change it*. That is
//! the only interesting question in streaming Markdown, and this is where it is
//! answered.
//!
//! Three answers, and they are different in kind:
//!
//! - [`boundary`] is a full cut. Everything before it is a closed sequence of
//!   blocks, and rendering it in isolation gives the same rows as rendering it
//!   as part of whatever the document becomes.
//! - [`open_code_prefix`] is a partial cut inside an unterminated fenced code
//!   block. A model can emit four hundred lines of code in one block; waiting
//!   for the closing fence would mean either a live region taller than the
//!   terminal or a transcript that arrives in one lump.
//! - [`open_list_prefix`] is a partial cut before the open branch of a list
//!   with stable prefix spacing. The source stays intact; only the completed
//!   rendered row prefix is handed out, so nested and bullet-list context is
//!   not lost.
//!
//! All are proposals. [`crate::Doc`] verifies each one against the rendered
//! rows before acting on it, so a hole in the reasoning here costs a delayed
//! seal, never a corrupt transcript.

use crate::render::{fence_open, is_open_fence, options};
use pulldown_cmark::{CodeBlockKind, Event, Parser, Tag};
use std::ops::Range;

#[derive(PartialEq, Eq, Debug, Clone, Copy)]
pub(crate) enum Kind {
    FencedCode,
    List,
    Table,
    Other,
}

/// Every top-level block in `src`, in order, with the byte range it occupies.
///
/// The ranges do not include the blank lines between blocks, which is exactly
/// what makes them usable as cut points.
pub(crate) fn top_blocks(src: &str) -> Vec<(Range<usize>, Kind)> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    for (ev, range) in Parser::new_ext(src, options()).into_offset_iter() {
        match ev {
            Event::Start(tag) => {
                if depth == 0 {
                    let kind = match tag {
                        Tag::CodeBlock(CodeBlockKind::Fenced(_)) => Kind::FencedCode,
                        Tag::List(_) => Kind::List,
                        Tag::Table(_) => Kind::Table,
                        _ => Kind::Other,
                    };
                    out.push((range, kind));
                }
                depth += 1;
            }
            Event::End(_) => depth = depth.saturating_sub(1),
            // A rule is a block with no body, so it never opens a level.
            _ if depth == 0 => out.push((range, Kind::Other)),
            _ => {}
        }
    }
    out
}

/// The largest offset at which `src` can be split into a final head and a
/// still-growing tail.
///
/// The rule, and why each clause is there:
///
/// - **Cut at the start of the last top-level block.** A block that has started
///   at top level proves every block before it is closed — nearly. The parser's
///   own nesting does most of what omp's `stableBlockBoundary` needs a
///   hand-written continuation check for: while a list can still take another
///   item, that item is *inside* the list, so the list is not a previous block,
///   it is the last one. What nesting cannot see is a marker still being typed
///   — `7` is a paragraph until `. ` lands and makes it item two of the list
///   above. Hence `list_may_continue`.
/// - **Never at the end of the text.** The next byte is unknown, and by
///   definition more are coming.
/// - **A blank line must end the head.** Two adjacent blocks with no blank line
///   between them are one append away from being a different pair of blocks
///   (`Title` + `\n===`, `a` + `\n- b`).
/// - **Whatever sits between the two blocks must be whitespace.** A link
///   reference definition produces no events at all, so it would otherwise be
///   left in the tail while the paragraph that used it went out in the head.
pub fn boundary(src: &str) -> Option<usize> {
    let blocks = top_blocks(src);
    if blocks.len() < 2 {
        return None;
    }
    let cut = blocks[blocks.len() - 1].0.start;
    let (prev, prev_kind) = &blocks[blocks.len() - 2];
    let prev_end = prev.end;
    if cut < prev_end || cut >= src.len() {
        return None;
    }
    // A list swallows the blank line after its last item, so the separator
    // between the ranges is often empty and the blank line is inside the head.
    if !src[prev_end..cut].chars().all(char::is_whitespace) || !ends_blank(&src[..cut]) {
        return None;
    }
    // `[foo]: http://x` is a link reference definition, and a definition is
    // invisible: it produces no events, and it resolves `[foo]` in every block
    // of the document — before it as well as after. A cut with a definition on
    // one side and a use on the other renders the use as literal brackets, so
    // do not make one: hold the definition and everything after it in the same
    // region.
    if starts_definition(&src[cut..]) {
        return None;
    }
    // A list is only closed by something that cannot be one of its items — and
    // `7` is a paragraph until `. ` arrives, at which point it joins the list
    // above and renumbers it. The thing that will move is in the tail, so no
    // amount of looking at the head can rule it out.
    if *prev_kind == Kind::List && list_may_continue(&src[prev.clone()], &src[cut..]) {
        return None;
    }
    Some(cut)
}

/// The source prefix before the open branch of a list.
///
/// This is a row-prefix cut, not a source split. Keeping the complete source
/// preserves ancestor looseness, indentation and numbering, including when a
/// later append makes a previously simple item contain several blocks.
///
/// Candidates are boundaries between items and their direct child blocks, also
/// in directly nested lists, tried newest first. Every containing list must
/// already be loose in the prefix, or have just one one-block item: later
/// looseness can add spacing after that single block, never inside it. The
/// newest branch stays live.
pub(crate) fn open_list_prefix(src: &str) -> Option<usize> {
    // The tail may currently be a paragraph containing only `2`: it can
    // still become the next item when `. ` arrives. Whole-block sealing must
    // wait, but that does not make completed blocks *inside* the list mutable.
    let (range, _) = top_blocks(src)
        .into_iter()
        .rev()
        .find(|(_, kind)| *kind == Kind::List)?;
    let lists = list_shapes(src);
    let root = lists.iter().position(|list| list.start == range.start)?;
    let mut candidates = Vec::new();
    for (index, list) in lists.iter().enumerate() {
        let mut ancestors = vec![index];
        while let Some(parent) = lists[*ancestors.last()?].parent {
            ancestors.push(parent);
        }
        if ancestors.last() != Some(&root) {
            continue; // not a direct descendant of the last top-level list
        }
        for (index, item) in list.items.iter().enumerate() {
            if index > 0 {
                candidates.push((item.start, ancestors.clone()));
            }
            for blocks in item.blocks.windows(2) {
                // A paragraph after a nested list may still become another
                // item of that list. Do not commit its apparent closing boundary.
                if blocks[0].kind != ItemBlockKind::List {
                    candidates.push((blocks[1].start, ancestors.clone()));
                }
            }
        }
    }
    candidates.sort_by_key(|(cut, _)| *cut);
    for (cut, ancestors) in candidates.into_iter().rev() {
        // An adjacent block must have a complete first line. A partial fence
        // opener can still become plain paragraph text, taking the previous
        // paragraph back with it. A blank line already prevents that merge.
        if !ends_blank(src[..cut].trim_end_matches([' ', '\t'])) && !src[cut..].contains('\n') {
            continue;
        }
        if starts_definition(&src[cut..]) {
            continue;
        }
        if ancestors
            .iter()
            .any(|&ancestor| !lists[ancestor].stable_spacing_before(cut))
        {
            continue;
        }
        // Parse the *whole* prefix, not a substring starting at a nested
        // marker: removing only its first line's indent changes the parse.
        let prefix = list_shapes(&src[..cut]);
        let stable = ancestors.iter().all(|&ancestor| {
            prefix
                .iter()
                .find(|list| list.start == lists[ancestor].start)
                .is_some_and(ListShape::stable_spacing)
        });
        if stable {
            return Some(cut);
        }
    }
    None
}

struct ListShape {
    start: usize,
    /// Only a direct list-in-item parent, never one across a quote or another
    /// block whose continuation rules this partial cut does not handle.
    parent: Option<usize>,
    loose: bool,
    items: Vec<ListItem>,
}

impl ListShape {
    fn stable_spacing(&self) -> bool {
        self.loose || (self.items.len() == 1 && self.items[0].blocks.len() <= 1)
    }

    /// A tight multi-block prefix cannot be stable even in its full context.
    /// Reject it before reparsing, so a long tight list does not need one parse
    /// per older candidate just to find its single safe first item.
    fn stable_spacing_before(&self, cut: usize) -> bool {
        if self.loose {
            return true;
        }
        let mut items = self.items.iter().take_while(|item| item.start < cut);
        let Some(item) = items.next() else {
            return false;
        };
        items.next().is_none()
            && item
                .blocks
                .iter()
                .take_while(|block| block.start < cut)
                .take(2)
                .count()
                <= 1
    }
}

struct ListItem {
    start: usize,
    blocks: Vec<ItemBlock>,
}

struct ItemBlock {
    start: usize,
    kind: ItemBlockKind,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ItemBlockKind {
    Inline,
    List,
    Other,
}

enum ListFrame {
    List(usize),
    Item { list: usize, item: usize },
    Other,
}

/// List layout facts in the parser's original context. A loose item starts
/// with `Paragraph`; a tight paragraph is a run of bare inline events. Count
/// that run even when its first event is `Start(Strong)` rather than `Text`.
fn list_shapes(src: &str) -> Vec<ListShape> {
    let mut lists = Vec::<ListShape>::new();
    let mut stack = Vec::<ListFrame>::new();
    for (event, range) in Parser::new_ext(src, options()).into_offset_iter() {
        if let Some(ListFrame::Item { list, item }) = stack.last() {
            let list = &mut lists[*list];
            let blocks = &mut list.items[*item].blocks;
            let kind = match &event {
                Event::Start(Tag::List(_)) => Some(ItemBlockKind::List),
                Event::Start(tag) if direct_item_block(tag) => {
                    if blocks.is_empty() && matches!(tag, Tag::Paragraph) {
                        list.loose = true;
                    }
                    Some(ItemBlockKind::Other)
                }
                Event::Rule => Some(ItemBlockKind::Other),
                Event::End(_) => None,
                _ => Some(ItemBlockKind::Inline),
            };
            if let Some(kind) = kind
                && (kind != ItemBlockKind::Inline
                    || blocks.last().is_none_or(|block| block.kind != kind))
            {
                blocks.push(ItemBlock {
                    start: range.start,
                    kind,
                });
            }
        }
        match event {
            Event::Start(Tag::List(_)) => {
                let parent = match stack.last() {
                    Some(ListFrame::Item { list, .. }) => Some(*list),
                    _ => None,
                };
                let index = lists.len();
                lists.push(ListShape {
                    start: range.start,
                    parent,
                    loose: false,
                    items: Vec::new(),
                });
                stack.push(ListFrame::List(index));
            }
            Event::Start(Tag::Item) => {
                let Some(ListFrame::List(list)) = stack.last() else {
                    stack.push(ListFrame::Other);
                    continue;
                };
                let list = *list;
                let item = lists[list].items.len();
                lists[list].items.push(ListItem {
                    start: range.start,
                    blocks: Vec::new(),
                });
                stack.push(ListFrame::Item { list, item });
            }
            Event::Start(_) => stack.push(ListFrame::Other),
            Event::End(_) => {
                stack.pop();
            }
            _ => {}
        }
    }
    lists
}

fn direct_item_block(tag: &Tag<'_>) -> bool {
    matches!(
        tag,
        Tag::Paragraph
            | Tag::Heading { .. }
            | Tag::BlockQuote(_)
            | Tag::CodeBlock(_)
            | Tag::HtmlBlock
            | Tag::FootnoteDefinition(_)
            | Tag::Table(_)
            | Tag::MetadataBlock(_)
            | Tag::DefinitionList
    )
}

/// The last newline-complete body row of a top-level table.
///
/// The header remains live until the first complete body row fixes its column
/// widths. Keep the table source intact when emitting this prefix, so later
/// rows retain the same layout sample and parser context.
pub(crate) fn open_table_prefix(src: &str) -> Option<usize> {
    let (range, _) = top_blocks(src)
        .into_iter()
        .rev()
        .find(|(_, kind)| *kind == Kind::Table)?;
    Parser::new_ext(&src[range.clone()], options())
        .into_offset_iter()
        .filter_map(|(event, row)| {
            if matches!(event, Event::Start(Tag::TableRow))
                && src[range.start + row.start..range.start + row.end].ends_with('\n')
            {
                Some(range.start + row.end)
            } else {
                None
            }
        })
        .last()
}

/// Could `tail` still turn into another item of the list `list_src`?
///
/// Conservative in both directions it can be: an unreadable list shape, or a
/// marker that is still being typed, both answer "yes" and hold the cut back.
/// A marker of the wrong kind answers "no" — a `-` list cannot take a `+` item,
/// and an ordered list cannot take a bullet — because CommonMark closes the
/// list and starts a new one, which is what the head already rendered.
fn list_may_continue(list_src: &str, tail: &str) -> bool {
    let Some(marker) = list_marker(list_src) else {
        return true;
    };
    let line = tail.lines().next().unwrap_or("");
    let body = line.trim_start_matches(' ');
    if line.len() - body.len() > 3 {
        return false;
    }
    let after = match marker {
        Marker::Bullet(bullet) => {
            let Some(first) = body.chars().next() else {
                return true;
            };
            if first != bullet {
                return false;
            }
            &body[1..]
        }
        Marker::Ordered(delim) => {
            let digits = body.chars().take_while(|c| c.is_ascii_digit()).count();
            if digits == 0 || digits > 9 {
                return false;
            }
            let rest = &body[digits..];
            match rest.chars().next() {
                // The delimiter has not arrived yet, so it still could.
                None => return true,
                Some(c) if c == delim => &rest[1..],
                Some(_) => return false,
            }
        }
    };
    // A marker must be followed by a space, a tab, or the end of the line.
    matches!(after.chars().next(), None | Some(' ') | Some('\t'))
}

#[derive(Clone, Copy)]
enum Marker {
    Bullet(char),
    Ordered(char),
}

fn list_marker(list_src: &str) -> Option<Marker> {
    let body = list_src.trim_start_matches(' ');
    let first = body.chars().next()?;
    if matches!(first, '-' | '+' | '*') {
        return Some(Marker::Bullet(first));
    }
    let digits = body.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    match body[digits..].chars().next()? {
        c @ ('.' | ')') => Some(Marker::Ordered(c)),
        _ => None,
    }
}

/// Could the first line of `tail` grow into a link reference definition?
fn starts_definition(tail: &str) -> bool {
    let line = tail.lines().next().unwrap_or("");
    line.trim_start_matches(' ').starts_with('[') && line.len() - line.trim_start().len() <= 3
}

/// Every link reference definition in `src`, as its own source text.
///
/// A definition emits no events and no rows: it resolves `[foo]` everywhere in
/// the document, before it as well as after. So a cut cannot simply leave one
/// behind — but it does not have to hold the region either. Collect them, and
/// the rows on the other side of a cut can be rendered with them in scope for
/// nothing. Reconstructing the text would risk changing it; this copies the
/// parser's own span, and a trailing blank line keeps the definition from
/// swallowing whatever is prepended to it.
pub fn definitions(src: &str) -> String {
    let parser = Parser::new_ext(src, options());
    let mut spans: Vec<Range<usize>> = parser
        .reference_definitions()
        .iter()
        .map(|(_, def)| def.span.clone())
        .collect();
    if spans.is_empty() {
        return String::new();
    }
    // In source order: CommonMark gives the first definition of a label, and
    // the parser hands them back in no particular order.
    spans.sort_by_key(|s| s.start);
    let mut out = String::new();
    for span in spans {
        out.push_str(src[span].trim_end());
        out.push('\n');
    }
    out.push('\n');
    out
}

/// Does `head` end with a blank line?
///
/// CRLF counts, because a provider sending it is not a hypothetical and reading
/// only `\n` left the `\r` in the way: no blank line was ever found, so nothing
/// was ever sealed and a whole message stayed live.
///
/// A *lone* `\r` deliberately does not count. CommonMark calls it a line
/// ending; the parser we use treats it as a break inside a paragraph, and this
/// has to agree with the parser rather than with the spec — a cut the parser
/// does not see is a cut that renders differently on each side of it. The cost
/// is that a lone-CR document never seals, which is exactly right: to the
/// parser it is one block, and one block is never cut.
fn ends_blank(head: &str) -> bool {
    let Some(rest) = strip_line_end(head) else {
        return false;
    };
    strip_line_end(rest.trim_end_matches([' ', '\t', '\r'])).is_some()
}

/// One line ending off the end of `s`: `\r\n` or `\n`.
fn strip_line_end(s: &str) -> Option<&str> {
    s.strip_suffix("\r\n").or_else(|| s.strip_suffix('\n'))
}

/// How much of `src` is safe to render when it ends in an open code fence:
/// every complete line of it.
///
/// Nothing inside a fence is reinterpreted later. The closing fence adds no
/// row, the info string is on the opener and the opener is already complete, so
/// a newline-terminated line of code is final the moment it arrives.
pub fn open_code_prefix(src: &str) -> Option<usize> {
    let blocks = top_blocks(src);
    let (range, kind) = blocks.last()?;
    if *kind != Kind::FencedCode {
        return None;
    }
    let block = &src[range.start..];
    if !is_open_fence(block) {
        return None;
    }
    // At least the opener line has to be complete, or there is no fence yet.
    let opener = block.find('\n')? + 1;
    fence_open(&block[..opener])?;
    let cut = src.rfind('\n')? + 1;
    if cut < range.start + opener {
        return None;
    }
    Some(cut)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The head a cut would produce, for readable assertions.
    fn head(src: &str) -> Option<&str> {
        boundary(src).map(|at| &src[..at])
    }

    fn list_head(src: &str) -> Option<usize> {
        open_list_prefix(src)
    }

    #[test]
    fn a_list_item_marker_being_typed_holds_the_cut_back() {
        // `7` is a paragraph now and item two of the list above in a moment.
        assert_eq!(head("1. a\n\n7"), None);
        assert_eq!(head("1. a\n\n7."), None);
        assert_eq!(head("1. a\n\n7. b"), None);
        assert_eq!(head("- a\n\n-"), None);
        assert_eq!(head("- a\n\n- b"), None);
        // A different marker starts a different list, which the head already
        // rendered correctly, so there is nothing to wait for.
        assert_eq!(head("- a\n\n+ b"), Some("- a\n\n"));
        assert_eq!(head("1. a\n\n1) b"), Some("1. a\n\n"));
        assert_eq!(head("- a\n\ntext"), Some("- a\n\n"));
        assert_eq!(head("1. a\n\n7x"), Some("1. a\n\n"));
    }

    #[test]
    fn an_ordered_list_renumbers_across_a_cut_so_it_is_never_cut() {
        // The bug this rule was written for, end to end: `2.` renders as item
        // two of the list above, not as a new list starting at two.
        let src = "1. one\n\n2. two\n\nafter";
        let at = boundary(src).expect("a cut after the list");
        assert_eq!(&src[..at], "1. one\n\n2. two\n\n");
    }

    #[test]
    fn nothing_seals_until_a_second_block_has_started() {
        assert_eq!(head("hello"), None);
        assert_eq!(head("hello\n"), None);
        assert_eq!(head("hello\n\n"), None, "a blank line alone proves nothing");
        assert_eq!(head("hello\n\nw"), Some("hello\n\n"));
    }

    #[test]
    fn a_list_that_could_take_another_item_is_never_the_head() {
        // The case omp needs `listMayContinueAt` for. Here the parser keeps the
        // whole list as one open block, so there is nothing to get wrong.
        assert_eq!(head("- a\n\n"), None);
        assert_eq!(head("- a\n\n- b\n\n"), None);
        assert_eq!(head("- a\n\n- b\n\nafter"), Some("- a\n\n- b\n\n"));
    }

    #[test]
    fn a_loose_list_offers_completed_blocks_inside_its_open_item() {
        let src = "1. path\n\n   ◦ first point\n   ```\n   value\n   ```\n   ◦ second point\n";
        let at = list_head(src).expect("a completed prefix");
        assert_eq!(
            src[..at].trim_end(),
            "1. path\n\n   ◦ first point\n   ```\n   value\n   ```"
        );
    }

    #[test]
    fn list_prefixes_keep_nested_and_discontinuous_source_context() {
        let nested = "1. outer\n\n   - first\n\n   - second\n\n   - third\n";
        let at = list_head(nested).expect("a nested prefix");
        assert_eq!(
            nested[..at].trim_end(),
            "1. outer\n\n   - first\n\n   - second"
        );

        let discontinuous = "7. first\n\n7. second";
        let at = list_head(discontinuous).expect("a numbered prefix");
        assert_eq!(discontinuous[..at].trim_end(), "7. first");
    }

    #[test]
    fn a_tight_multi_item_prefix_waits_for_stable_looseness() {
        // One item may leave because future spacing can only follow it. After
        // two tight items, making the list loose would insert a row inside the
        // proposed prefix, so item two stays live.
        let two = "- first\n- second\n";
        let at = list_head(two).expect("the first item is final");
        assert_eq!(two[..at].trim_end(), "- first");
        assert_eq!(list_head("- first\n- second\n- third\n"), Some(at));
    }

    #[test]
    fn an_ambiguous_sibling_after_a_nested_list_does_not_seal_the_list() {
        let src = "1. outer\n\n   - nested\n\n   7";
        let at = list_head(src).expect("the outer paragraph is already final");
        assert_eq!(src[..at].trim_end(), "1. outer");
    }

    #[test]
    fn an_open_fence_swallows_blank_lines_so_no_cut_appears_inside_it() {
        assert_eq!(head("text\n\n```\ncode\n\nmore code\n"), Some("text\n\n"));
        assert_eq!(head("```\ncode\n\nmore\n"), None);
    }

    #[test]
    fn a_closed_fence_can_be_the_head() {
        assert_eq!(head("```\ncode\n```\n\nafter"), Some("```\ncode\n```\n\n"));
    }

    #[test]
    fn adjacent_blocks_with_no_blank_line_do_not_seal() {
        // `Title` is one keystroke from being a setext heading.
        assert_eq!(head("Title\nbody is a lazy continuation"), None);
        assert_eq!(head("# h\nnext"), None);
        assert_eq!(head("para\n- list"), None);
    }

    #[test]
    fn a_reference_definition_between_blocks_goes_out_with_the_head() {
        // It may go out, because `Doc` carries the definition forward and keeps
        // it in scope for everything after the cut — see
        // `a_definition_keeps_working_on_the_far_side_of_a_cut`.
        let src = "see [foo]\n\n[foo]: http://x\n\nlater\n\nmore";
        let at = boundary(src).expect("a cut");
        assert!(
            src[..at].contains("[foo]: http://x"),
            "the definition was left in the tail: {:?}",
            &src[..at]
        );
    }

    #[test]
    fn a_definition_still_being_typed_holds_the_cut_back() {
        // Until the `:` lands this is a paragraph, and a paragraph is a block
        // that would happily be sealed in front of.
        assert_eq!(head("see [foo]\n\n[foo]"), None);
        assert_eq!(head("see [foo]\n\n[foo]: "), None);
        assert_eq!(head("see [foo]\n\n   [foo]: x\n\nmore"), None);
        // Four spaces is indented code, not a definition.
        assert_eq!(
            head("see [foo]\n\n    [foo]: x\n\nmore"),
            Some("see [foo]\n\n    [foo]: x\n\n")
        );
    }

    #[test]
    fn a_table_is_not_sealed_while_its_delimiter_row_could_still_arrive() {
        assert_eq!(head("| a | b |\n"), None);
        assert_eq!(head("| a | b |\n|---|---|\n"), None);
    }

    #[test]
    fn a_table_prefix_waits_for_its_first_complete_body_row() {
        for src in [
            "| a | b |\n",
            "| a | b |\n|---|---|\n",
            "| a | b |\n|---|---|\n| first | row |",
        ] {
            assert_eq!(open_table_prefix(src), None, "{src:?}");
        }
        let src = "| a | b |\n|---|---|\n| first | row |\n";
        assert_eq!(open_table_prefix(src), Some(src.len()));
    }

    #[test]
    fn a_table_prefix_leaves_unfinished_rows_live() {
        let head = "before\n\n| a | b |\n|---|---|\n| first | row |\n";
        for tail in ["", "|", "| wider partial | value", "paragraph"] {
            assert_eq!(
                open_table_prefix(&format!("{head}{tail}")),
                Some(head.len())
            );
        }
        let next = "| another | row |\n";
        assert_eq!(
            open_table_prefix(&format!("{head}{next}| unfinished")),
            Some(head.len() + next.len())
        );
    }

    #[test]
    fn a_table_prefix_reads_crlf_but_not_a_lone_cr() {
        let src = "| a | b |\r\n|---|---|\r\n| first | row |\r\n";
        assert_eq!(open_table_prefix(src), Some(src.len()));
        assert_eq!(open_table_prefix(src.trim_end_matches(['\r', '\n'])), None);
        assert_eq!(open_table_prefix(&src.replace("\r\n", "\r")), None);
    }

    #[test]
    fn a_table_prefix_does_not_drop_ancestor_containers() {
        assert_eq!(open_table_prefix("> | a |\n> |---|\n> | first |\n"), None);
        assert_eq!(open_table_prefix("- | a |\n  |---|\n  | first |\n"), None);
    }

    #[test]
    fn a_blank_line_with_spaces_on_it_is_still_a_blank_line() {
        assert_eq!(head("a\n   \nb"), Some("a\n   \n"));
    }

    #[test]
    fn definitions_are_collected_in_source_order_and_kept_verbatim() {
        let src = "[b]: http://b\n[a]: http://a \"a title\"\n\ntext [a] and [b]\n";
        assert_eq!(
            definitions(src),
            "[b]: http://b\n[a]: http://a \"a title\"\n\n"
        );
        assert_eq!(definitions("no definitions here"), "");
    }

    #[test]
    fn collected_definitions_still_parse_as_definitions() {
        // The point of the blank line: without it the next block could be read
        // as the definition's title and vanish.
        let defs = definitions("[a]: http://a\n\nwhatever\n");
        let joined = format!("{defs}\"not a title\" and [a]\n");
        assert_eq!(top_blocks(&joined).len(), 1, "the definition took a block");
        assert!(definitions(&joined).len() == defs.len());
    }

    #[test]
    fn crlf_seals_and_a_lone_cr_does_not() {
        assert_eq!(head("hello\r\n\r\nworld"), Some("hello\r\n\r\n"));
        assert_eq!(
            head("- a\r\n\r\n- b\r\n\r\nafter"),
            Some("- a\r\n\r\n- b\r\n\r\n")
        );
        assert_eq!(head("a\r\n \t\r\nb"), Some("a\r\n \t\r\n"));
        // A lone CR is a paragraph break to the parser, so the document is one
        // block and one block is never cut.
        assert_eq!(head("hello\r\rworld"), None);
    }

    #[test]
    fn open_code_reads_crlf_lines() {
        let src = "```rust\r\nfn a() {}\r\npartial";
        let at = open_code_prefix(src).expect("a prefix");
        assert_eq!(&src[..at], "```rust\r\nfn a() {}\r\n");
    }

    #[test]
    fn the_cut_is_always_a_char_boundary() {
        let src = "héllo wörld 日本\n\nnext 語";
        let at = boundary(src).expect("a cut");
        assert!(src.is_char_boundary(at));
    }

    #[test]
    fn open_code_offers_its_complete_lines_only() {
        let src = "```rust\nfn a() {}\npartial";
        let at = open_code_prefix(src).expect("a prefix");
        assert_eq!(&src[..at], "```rust\nfn a() {}\n");
    }

    #[test]
    fn open_code_needs_a_complete_opener() {
        assert_eq!(open_code_prefix("```rust"), None);
        assert_eq!(open_code_prefix("```rust\n"), Some(8));
    }

    #[test]
    fn a_closed_fence_offers_no_partial_prefix() {
        assert_eq!(open_code_prefix("```\na\n```\n"), None);
    }

    #[test]
    fn a_paragraph_offers_no_partial_prefix() {
        assert_eq!(open_code_prefix("just prose\nmore prose\n"), None);
    }

    #[test]
    fn an_indented_fence_inside_a_list_is_not_a_top_level_fence() {
        assert_eq!(open_code_prefix("- item\n  ```\n  code\n"), None);
    }
}
