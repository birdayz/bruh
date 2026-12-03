//! The one property that matters.
//!
//! Every test in here asserts the same thing in a different way: **what the
//! transcript has been told is permanent is always a prefix of the finished
//! document.** Not approximately, not modulo whitespace — the same rows, with
//! the same styles, in the same order.
//!
//! If that holds, streaming Markdown into append-only scrollback is safe. If it
//! does not, the terminal is showing a reader something the model did not say
//! and there is no way to take it back. So it is checked over a hand-written
//! corpus, over every chunking of that corpus, over pseudo-random documents
//! built from a grammar, and over pseudo-random punctuation soup.

use bruh_md::{Doc, Row, plain, render, sketch};

/// Feed `src` to a `Doc` in `chunks`, checking the prefix property at every
/// single step, and return everything it handed out.
fn play(src: &str, chunks: &[&str], width: usize) -> Vec<Row> {
    let final_rows = render(src, width);
    let mut doc = Doc::new(width);
    let mut permanent: Vec<Row> = Vec::new();
    for (i, chunk) in chunks.iter().enumerate() {
        permanent.extend(doc.push(chunk));
        assert!(
            final_rows.starts_with(&permanent),
            "after chunk {i} ({chunk:?}) the transcript is not a prefix of the \
             finished document.\n  source:     {src:?}\n  transcript: {:?}\n  finished:   {:?}",
            plain(&permanent),
            plain(&final_rows),
        );
        let current = render(doc.text(), width);
        assert!(
            current.starts_with(&permanent),
            "permanent rows disagree with the current source after chunk {i}: {:?}",
            doc.text()
        );
        // Final-output equality alone lets a renderer hoard or hide rows until
        // finish. Compare the complete current view, including styles, with a
        // fresh document's optimistic rendering after every delta as well.
        let mut shown = permanent.clone();
        shown.extend(doc.tail());
        let mut fresh = Doc::new(width);
        let mut expected = fresh.push(doc.text());
        expected.extend(fresh.tail());
        assert_eq!(
            shown,
            expected,
            "sealed + tail changed with chunking after chunk {i}: {:?}",
            doc.text()
        );
    }
    permanent.extend(doc.finish());
    assert_eq!(
        sketch(&permanent),
        sketch(&final_rows),
        "streamed and one-shot renders disagree"
    );
    assert_eq!(
        doc.refused(),
        0,
        "a cut this crate proposed did not verify, in {src:?}"
    );
    permanent
}

/// Cut `src` into chunks of `n` characters.
fn by_chars(src: &str, n: usize) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut count = 0;
    for (at, _) in src.char_indices() {
        if count == n && at > start {
            out.push(&src[start..at]);
            start = at;
            count = 0;
        }
        count += 1;
    }
    if start < src.len() {
        out.push(&src[start..]);
    }
    out
}

/// Deterministic, so a failure is reproducible from the seed alone.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn pick<'a>(&mut self, from: &[&'a str]) -> &'a str {
        from[self.below(from.len())]
    }
}

/// Cut `src` at random char boundaries.
fn by_chance<'s>(src: &'s str, rng: &mut Rng) -> Vec<&'s str> {
    let mut out = Vec::new();
    let mut start = 0;
    while start < src.len() {
        let want = start + 1 + rng.below(12);
        let mut end = want.min(src.len());
        while !src.is_char_boundary(end) {
            end += 1;
        }
        out.push(&src[start..end]);
        start = end;
    }
    out
}

/// Documents chosen to break things, not to look pretty.
fn corpus() -> Vec<&'static str> {
    vec![
        // The ordinary case.
        "Hello. Here is an answer.\n",
        "Two paragraphs.\n\nAnd the second one.\n",
        // Every block type, together.
        "# Title\n\nSome **bold** and *italic* and `code` prose that is long \
         enough to need wrapping at any sensible width.\n\n## Subtitle\n\n\
         - first item\n- second item\n  - nested item\n- third\n\n1. one\n2. two\n\n\
         > a quotation\n> over two lines\n\n```rust\nfn main() {\n    \
         println!(\"hi\");\n}\n```\n\n| col | other |\n|-----|-------|\n\
         | a   | b     |\n\n---\n\nThe end.\n",
        // A paragraph that becomes a heading, retroactively.
        "Title\n=====\n\nbody\n",
        "Title\n-----\n\nbody\n",
        // A list that turns loose after looking tight.
        "- a\n- b\n\n- c\n\nafter\n",
        // A list that keeps going after a blank line.
        "- a\n\n- b\n\n- c\n\nnot a list\n",
        // The regression: several completed blocks inside one loose item used
        // to stay live and crop each other until the next outer item arrived.
        include_str!("fixtures/nested-release-notes.md"),
        // The same hierarchy with actual Markdown bullets. Both list levels
        // must remain in parser context when a rendered prefix is emitted.
        r#"1. outer item

   - first nested item

   - second nested item

   - third nested item

2. next outer item
"#,
        // A paragraph that turns into a table.
        "| a | b |\n|---|---|\n| 1 | 2 |\n\nafter\n",
        // A table with no body, then one with alignment.
        "| a | b |\n|:--|--:|\n\ntext\n",
        // A fence with blank lines and a nested fence-looking line inside.
        "```\ncode\n\nmore code\n``\nstill code\n```\n\nafter\n",
        // A fence that never closes.
        "text\n\n```python\nx = 1\n\ny = 2\n",
        // A tilde fence closed by backticks that are not a closer.
        "~~~\na\n```\nb\n~~~\n\nafter\n",
        // Indented code, which is a block with no marker at all.
        "text\n\n    indented code\n    more\n\nafter\n",
        // Nested containers.
        "> - a\n> - b\n>\n> ```\n> code\n> ```\n\nafter\n",
        // Lists whose items hold several blocks.
        "1. first\n\n   with a second paragraph\n\n2. second\n\n   ```\n   code\n   ```\n\nafter\n",
        // Hard breaks, soft breaks, trailing spaces.
        "one  \ntwo\nthree   \n\nfour\n",
        // Dangling markup that never closes.
        "an **unclosed bold\n\nand *italic too\n\nand `code\n",
        // Markup that closes on a later line.
        "a **bold\nrun over a line break**\n\nnext\n",
        // Links, images, autolinks, and a definition where it belongs.
        "see [docs](http://x) and ![img](y.png) and <http://z>\n\nend\n",
        "[authorize **the account**](https://example.com/oauth/authorize?force_reauthorization=true&scopes=read%3Aissue%3Ajira%2Cwrite%3Aissue%3Ajira)[other](https://other.test) after\n\n| Link |\n| --- |\n| [a long label](https://example.com/path) |\n\nend\n",
        "see [foo] and [bar]\n\n[foo]: http://x\n[bar]: http://y\n\nend\n",
        // Definitions far away from their uses, on both sides of several cuts.
        "[a]: http://a\n[b]: http://b \"titled\"\n\nfiller\n\nsee [a]\n\nmore          filler\n\nand [b] and [a]\n\nend\n",
        // Non-ASCII, wide glyphs, emoji.
        "日本語のテキストです。これは長い行になります。\n\n- 項目\n- 項目\n\nおわり\n",
        "emoji 🎉 and combining é and a wide 全角 mix\n\nend\n",
        // Rules that could be list markers or setext underlines.
        "a\n\n---\n\nb\n\n***\n\nc\n\n___\n\nd\n",
        // HTML.
        "<div class=\"x\">\n  <p>hi</p>\n</div>\n\nafter\n",
        // Task lists.
        "- [ ] todo\n- [x] done\n\nafter\n",
        // Deep nesting.
        "- a\n  - b\n    - c\n      - d\n\nafter\n",
        // Ordered list that renumbers across a width.
        "8. eight\n9. nine\n10. ten\n11. eleven\n\nafter\n",
        // Blank lines everywhere.
        "\n\n\na\n\n\n\nb\n\n\n",
        // No trailing newline at all.
        "just one line with no newline",
        // A single character.
        "x",
        // Nothing.
        "",
    ]
}

/// The same document with every line ending a provider might send.
///
/// A `\r` is a line ending in CommonMark too, and a provider sending CRLF is
/// not a hypothetical. Reading only `\n` when looking for a blank line meant
/// nothing was ever sealed — the whole message stayed live — and the corpus
/// could not see it, because every document in it was Unix.
fn endings(src: &str) -> Vec<String> {
    vec![
        src.to_string(),
        src.replace('\n', "\r\n"),
        src.replace('\n', "\r"),
    ]
}

#[test]
fn every_line_ending_seals_the_same_way() {
    for src in corpus() {
        for src in endings(src) {
            for width in [20, 40] {
                play(&src, &by_chars(&src, 3), width);
                let lines: Vec<&str> = src.split_inclusive(['\n', '\r']).collect();
                play(&src, &lines, width);
            }
        }
    }
}

#[test]
fn crlf_is_sealed_as_it_streams_and_not_hoarded() {
    // The bug, stated as a measurement: a CRLF document must hand out rows
    // while it is still arriving, exactly as a Unix one does.
    let src = "one\r\n\r\ntwo\r\n\r\nthree\r\n\r\nfour";
    let mut doc = Doc::new(40);
    let mut sealed = 0;
    for chunk in by_chars(src, 2) {
        sealed += doc.push(chunk).len();
    }
    assert!(sealed >= 6, "only {sealed} rows were sealed before the end");
}

#[test]
fn the_corpus_survives_every_chunking_at_every_width() {
    for src in corpus() {
        for width in [8, 20, 40, 80] {
            for n in [1, 2, 3, 5, 7, 13, 64] {
                let chunks = by_chars(src, n);
                play(src, &chunks, width);
            }
            play(src, &[src], width);
            // By line and by word: how a provider actually chunks.
            let lines: Vec<&str> = src.split_inclusive('\n').collect();
            play(src, &lines, width);
            let words: Vec<&str> = src.split_inclusive(' ').collect();
            play(src, &words, width);
        }
    }
}

#[test]
fn the_corpus_survives_random_chunkings() {
    let mut rng = Rng(0x5eed_1234_5678_9abc);
    for src in corpus() {
        for _ in 0..20 {
            let chunks = by_chance(src, &mut rng);
            play(src, &chunks, 40);
        }
    }
}

/// A document built from Markdown shapes at random. Nonsense to read, but every
/// piece of it is something a model emits.
fn grown(rng: &mut Rng) -> String {
    let ending = rng.pick(&["\n", "\r\n", "\r"]);
    let inline = [
        "plain words ",
        "**bold** ",
        "*em* ",
        "`code` ",
        "~~struck~~ ",
        "[link](http://x) ",
        "a_b_c ",
        "2 * 3 ",
        "trailing ** ",
        "日本語 ",
        "🎉 ",
        "a very long word aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa ",
    ];
    let mut out = String::new();
    for _ in 0..rng.below(8) + 1 {
        match rng.below(11) {
            0 => {
                out.push_str(&"#".repeat(rng.below(6) + 1));
                out.push(' ');
                out.push_str(rng.pick(&inline));
                out.push('\n');
            }
            1 => {
                for _ in 0..rng.below(4) + 1 {
                    out.push_str(rng.pick(&inline));
                }
                out.push('\n');
            }
            2 => {
                for i in 0..rng.below(4) + 1 {
                    out.push_str(&"  ".repeat(rng.below(3)));
                    out.push_str(if rng.below(2) == 0 {
                        "- "
                    } else {
                        ["1. ", "2. ", "7. "][i.min(2)]
                    });
                    out.push_str(rng.pick(&inline));
                    out.push('\n');
                    if rng.below(4) == 0 {
                        out.push('\n');
                    }
                }
            }
            3 => {
                out.push_str(rng.pick(&["```", "```rust", "~~~", "    "]));
                out.push('\n');
                for _ in 0..rng.below(4) {
                    out.push_str(rng.pick(&["x = 1", "  indented", "", "``", "# not a heading"]));
                    out.push('\n');
                }
                if rng.below(4) > 0 {
                    out.push_str("```\n");
                }
            }
            4 => {
                out.push_str("| a | bb |\n");
                if rng.below(5) > 0 {
                    out.push_str("|---|----|\n");
                    for _ in 0..rng.below(3) {
                        out.push_str("| 1 | 2 |\n");
                    }
                }
            }
            5 => {
                for _ in 0..rng.below(3) + 1 {
                    out.push_str("> ");
                    out.push_str(rng.pick(&inline));
                    out.push('\n');
                }
            }
            6 => out.push_str(rng.pick(&["---\n", "***\n", "___\n"])),
            7 => {
                out.push_str(rng.pick(&inline));
                out.push_str("\n===\n");
            }
            8 => out.push_str("<div>\nraw\n</div>\n"),
            // No `see [x]` here: a *reference* whose definition arrives in a
            // later block is the one shape that cannot hold, and it has its own
            // test — `a_late_reference_definition_is_the_one_known_divergence`.
            9 => out.push_str(rng.pick(&["[x]: http://x\n", "- [ ] task\n"])),
            _ => out.push('\n'),
        }
        for _ in 0..rng.below(3) {
            out.push('\n');
        }
    }
    if ending == "\n" {
        return out;
    }
    out.replace('\n', ending)
}

#[test]
fn grown_documents_hold_the_property_byte_by_byte() {
    let mut rng = Rng(0x0d15_ea5e_0000_0001);
    for _ in 0..400 {
        let src = grown(&mut rng);
        let chunks = by_chars(&src, 1);
        play(&src, &chunks, 40);
    }
}

#[test]
fn grown_documents_hold_the_property_at_hostile_widths() {
    let mut rng = Rng(0xba5e_ba11_0000_0002);
    for _ in 0..120 {
        let src = grown(&mut rng);
        for width in [1, 2, 3, 6, 17] {
            let chunks = by_chance(&src, &mut rng);
            play(&src, &chunks, width);
        }
    }
}

/// Punctuation soup: not valid anything, and it still may not lie.
#[test]
fn random_markdown_punctuation_holds_the_property() {
    let alphabet: Vec<&str> = vec![
        "*", "_", "`", "#", "-", "|", ">", "~", "[", "]", "(", ")", "!", "\\", "\n", " ", "a", "1",
        ".", ":", "=", "+", "\t", "日", "\u{200b}",
    ];
    let mut rng = Rng(0xf00d_0000_0000_0003);
    for _ in 0..400 {
        let mut src = String::new();
        for _ in 0..rng.below(120) + 1 {
            src.push_str(rng.pick(&alphabet));
        }
        let chunks = by_chars(&src, 1);
        play(&src, &chunks, 24);
    }
}

#[test]
fn a_document_is_never_rendered_wider_than_its_width() {
    let mut rng = Rng(0xc0ff_ee00_0000_0004);
    for _ in 0..200 {
        let src = grown(&mut rng);
        for width in [1, 4, 13, 40] {
            for row in render(&src, width) {
                assert!(
                    row.width() <= width,
                    "width {width}: {:?} is {} columns",
                    row.text(),
                    row.width()
                );
            }
        }
    }
}

#[test]
fn the_live_tail_covers_exactly_what_is_not_sealed() {
    // sealed ++ tail is always the whole document as it stands, so a frontend
    // that draws both shows everything received and nothing twice.
    let mut rng = Rng(0xfeed_0000_0000_0005);
    for _ in 0..100 {
        let src = grown(&mut rng);
        let mut doc = Doc::new(40);
        let mut permanent = Vec::new();
        for chunk in by_chance(&src, &mut rng) {
            permanent.extend(doc.push(chunk));
            let mut shown = permanent.clone();
            shown.extend(doc.tail());
            // A document handed the same text in one piece: what it sealed
            // plus what it still shows is the same screen.
            let so_far = doc.text().to_string();
            let mut fresh = Doc::new(40);
            let mut expect = fresh.push(&so_far);
            expect.extend(fresh.tail());
            assert_eq!(
                plain(&shown),
                plain(&expect),
                "sealed + tail is not the whole of {so_far:?}"
            );
        }
    }
}

#[test]
fn completed_example_blocks_land_before_the_next_outer_item_for_every_chunking() {
    let source = include_str!("fixtures/nested-release-notes.md");
    let checkpoints = [
        "   ```\n   item.field",
        "   ◦ Now also",
        "   ```\n   item !=",
        "   ◦ `Matcher.Accepts`",
        "2. `examples/predicate.go`",
        "   ```\n   func(map",
        "   to:",
        "   ```\n   func(any)",
        "3. `examples/collection.go`",
    ];
    for ending in ["\n", "\r\n"] {
        let src = source.replace('\n', ending);
        for width in [1, 6, 20, 36, 80] {
            let checkpoints: Vec<_> = checkpoints
                .iter()
                .map(|needle| {
                    let start = src.find(&needle.replace('\n', ending)).unwrap();
                    let ready = start + src[start..].find('\n').unwrap() + 1;
                    (ready, render(&src[..start], width))
                })
                .collect();
            for n in [1, 2, 3, 5, 7, 13, 64, 1024] {
                let mut doc = Doc::new(width);
                let mut permanent = Vec::new();
                let expected = render(&src, width);
                for chunk in by_chars(&src, n) {
                    permanent.extend(doc.push(chunk));
                    assert!(expected.starts_with(&permanent));
                    for (ready, prefix) in &checkpoints {
                        if doc.text().len() >= *ready {
                            assert!(
                                permanent.starts_with(prefix),
                                "completed inner blocks stayed live: width={width}, chunk={n}, \
                                 ending={ending:?}, received={} bytes, checkpoint={ready}\n\
                                 permanent: {:?}\nexpected prefix: {:?}",
                                doc.text().len(),
                                plain(&permanent),
                                plain(prefix)
                            );
                        }
                    }
                }
                permanent.extend(doc.finish());
                assert_eq!(permanent, expected);
                assert_eq!(doc.refused(), 0);
            }
        }
    }
}

#[test]
fn list_context_survives_every_two_way_split_and_every_possible_end_of_stream() {
    let sources = [
        // Dropping the first item loses the second item's inherited looseness.
        "- first\n\n- second\n  - nested\n\nafter",
        // An empty repeated source marker has no rendered number to verify yet.
        "7. first\n\n7. second\n\nafter",
        // A partial adjacent fence opener can become plain paragraph text.
        "1. first\n   ```rust`not a fence\n\n2. second",
        // Inline markup must still count as a block before a nested list.
        "1. **bold**\n   - first\n\n   - second\n\n2. outer",
        // A nested marker's first line cannot be de-indented on its own.
        "1. outer\n\n   7. first\n\n   7. second\n      - deep\n\n2. outer",
        "1. outer\n\n   > quoted\n   > - inner\n   >\n   > - second\n\n2. outer",
        "1. outer\n\n   - nested\n\n   7. another list\n\n2. outer",
    ];
    for src in sources {
        for width in [1, 6, 24, 80] {
            let boundaries: Vec<_> = src
                .char_indices()
                .map(|(at, _)| at)
                .chain([src.len()])
                .collect();
            for &at in &boundaries {
                play(src, &[&src[..at], &src[at..]], width);
                // EOF while a marker, delimiter, or inline span is unfinished
                // must also agree with a one-shot render of exactly those bytes.
                let prefix = &src[..at];
                play(prefix, &by_chars(prefix, 1), width);
            }
        }
    }
}

#[test]
fn combinations_of_list_bodies_keep_spacing_numbering_and_styles() {
    let bodies = [
        "plain words",
        "**bold** and *italic*",
        "`inline code`",
        "[ ] task",
        "heading\n=======",
        "> quoted\n>\n> second paragraph",
        "```rust\nlet x = 1;\n```",
        "plain\n```\ncode\n```",
        "- child\n- sibling",
        "- child\n\n- sibling",
        "**bold**\n- child\n  - grandchild",
        "first paragraph\n\nsecond paragraph",
        "table\n\n| a | b |\n|---|---|\n| 1 | 2 |",
        "日本語 🎉 and [link](http://x)",
    ];
    let mut rng = Rng(0x1157_5afe_1234_5678);
    for marker in ["- ", "* ", "1. ", "7) "] {
        for first in bodies {
            for second in bodies {
                let mut src = String::new();
                for body in [first, second, "last"] {
                    src.push_str(marker);
                    src.push_str(&body.replace('\n', &format!("\n{}", " ".repeat(marker.len()))));
                    src.push_str(rng.pick(&["\n", "\n\n"]));
                }
                src.push_str("\nend\n");
                if rng.below(2) == 0 {
                    src = src.replace('\n', "\r\n");
                }
                play(&src, &by_chars(&src, 1), 24);
                play(&src, &by_chance(&src, &mut rng), 6);
            }
        }
    }
}

/// A guard against the shape of bug that does not show up on a small document:
/// re-parsing the whole message on every delta.
///
/// Cost has to stay proportional to the *open* block, not to the transcript.
/// The bound is deliberately loose — this is here to catch a quadratic, not to
/// measure a machine.
#[test]
fn a_long_message_does_not_get_slower_as_it_grows() {
    let mut src = String::new();
    for i in 0..600 {
        src.push_str(&format!(
            "## Section {i}\n\nSome prose about section {i} that runs on for a while so the \
             paragraph has to wrap more than once at any reasonable width.\n\n- one\n- two\n\
             - three\n\n```rust\nfn thing_{i}() {{\n    do_work();\n}}\n```\n\n"
        ));
    }
    assert!(src.len() > 100_000, "{} bytes", src.len());

    let chunks: Vec<&str> = src.split_inclusive(' ').collect();
    let start = std::time::Instant::now();
    let mut doc = Doc::new(80);
    let mut rows = 0;
    for chunk in &chunks {
        rows += doc.push(chunk).len();
        // A frontend redraws the live region every frame; that is part of the
        // cost, so it is part of the measurement.
        rows += doc.tail().len();
    }
    rows += doc.finish().len();
    let took = start.elapsed();
    assert!(rows > 10_000, "{rows} rows");
    assert!(
        took < std::time::Duration::from_secs(20),
        "{} bytes in {} chunks took {took:?}",
        src.len(),
        chunks.len()
    );
    eprintln!("{} bytes, {} chunks, {took:?}", src.len(), chunks.len());
}

#[test]
fn deeply_nested_containers_stream_and_hold_the_invariant() {
    let quotes = format!("{}deep quote\n\nafter\n", "> ".repeat(12_000));
    let lists = format!("{}deep list\n\nafter\n", "- ".repeat(10_000));
    for src in [&quotes, &lists] {
        // Chunk in ~2 KB pieces so both partial streaming and final render run.
        let chunks: Vec<&str> = src
            .as_bytes()
            .chunks(2048)
            .map(|c| std::str::from_utf8(c).unwrap())
            .collect();
        let rows = play(src, &chunks, 80);
        assert!(bruh_md::plain(&rows).contains("after"));
    }
}
