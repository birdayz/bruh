use bruh_md::{Checkpoint, Doc, render};

const SOURCE: &str = "# Heading\n\nA **styled** paragraph with 界🙂, a long_identifier and [link][ref].\n\n[ref]: https://example.com\n\n7. First numbered item with enough words to wrap more than once.\n\n   - Nested paragraph with **bold words**.\n\n     ```rs\n     let one = 1;\n     let two = 2;\n     ```\n\n   - Next nested item.\n\n8. Second outer item.\n\n| Column | Value |\n| --- | --- |\n| long value here | 123 |\n\nDone.\n";

#[test]
fn checkpoints_replay_at_any_width_without_consuming_the_live_document() {
    for width in [1, 12, 60] {
        for chunk in [1, 7, 64] {
            let mut doc = Doc::new(width);
            let mut intervals = Vec::new();
            let mut original = Vec::new();
            let chars: Vec<_> = SOURCE.chars().collect();
            for delta in chars.chunks(chunk) {
                let from = doc.checkpoint();
                let emitted = doc.push(&delta.iter().collect::<String>());
                let to = doc.checkpoint();
                assert_eq!(doc.replay(from, to, width), emitted);
                intervals.push((from, to));
                original.extend(emitted);
                let tail = doc.tail();
                assert_eq!(doc.replay(Checkpoint::default(), to, width), original);
                assert_eq!(doc.tail(), tail, "replay consumed the tail");
            }
            let from = doc.checkpoint();
            original.extend(doc.finish());
            intervals.push((from, doc.checkpoint()));
            assert_eq!(original, render(SOURCE, width));
            for new_width in [1, 8, 90] {
                let replay: Vec<_> = intervals
                    .iter()
                    .flat_map(|(from, to)| doc.replay(*from, *to, new_width))
                    .collect();
                assert_eq!(
                    replay,
                    render(SOURCE, new_width),
                    "{width} -> {new_width}, chunk {chunk}"
                );
                assert_eq!(
                    replay,
                    doc.replay(Checkpoint::default(), doc.checkpoint(), new_width)
                );
            }
        }
    }
}

#[test]
fn replay_keeps_the_original_reference_scope() {
    let mut doc = Doc::new(20);
    let mut original = doc.push("See [late].\n\nNext paragraph.\n\n");
    original.extend(doc.push("[late]: https://example.com\n\nAfter.\n"));
    original.extend(doc.finish());
    // A late definition cannot retroactively change an emitted block, even on
    // a rebuild. The ledger remembers its scope instead of reparsing all text.
    assert_eq!(
        doc.replay(Checkpoint::default(), doc.checkpoint(), 20),
        original
    );
}

#[test]
fn open_list_and_fence_frontiers_survive_repeated_width_changes() {
    let mut doc = Doc::new(14);
    doc.push(
        "1. A long introduction here.\n\n   ```rs\n   let first = 1;\n   let second = 2;\n   let",
    );
    let frontier = doc.checkpoint();
    for width in [80, 3, 25, 1, 80] {
        doc.set_width(width);
        let before = doc.replay(Checkpoint::default(), frontier, width);
        assert_eq!(doc.checkpoint(), frontier);
        let mut finished = before;
        let mut reference = Doc::new(width);
        reference.push(doc.text());
        // Use finish on a separate document to avoid optimistic tail styling.
        let mut exact = reference.replay(Checkpoint::default(), reference.checkpoint(), width);
        exact.extend(reference.finish());
        finished.extend(doc.tail());
        assert_eq!(finished, exact);
    }
    let from = doc.checkpoint();
    let mut suffix = doc.push(" third = 3;\n   ```\n\n2. Finished.\n");
    suffix.extend(doc.finish());
    assert_eq!(doc.replay(from, doc.checkpoint(), 80), suffix);
    assert_eq!(
        doc.replay(Checkpoint::default(), doc.checkpoint(), 80),
        render(doc.text(), 80)
    );
}
