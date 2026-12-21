use super::*;
use crate::tool::{OutputKind, ResultMetadata};

fn call(id: &str) -> Item {
    Item::ToolCall {
        id: id.into(),
        name: "script".into(),
        args: "{}".into(),
        opaque: None,
    }
}

fn result(id: &str, output: String) -> Item {
    Item::ToolResult {
        id: id.into(),
        output,
        output_kind: OutputKind::Text,
        metadata: ResultMetadata::default(),
        elapsed: None,
        is_error: false,
        presentation: None,
        synthetic: None,
        images: Vec::new(),
    }
}

/// A user message, then one call and its result per step, with these sizes.
fn history(sizes: &[usize]) -> Vec<Item> {
    let mut items = vec![Item::Message {
        role: Role::User,
        text: "go".into(),
        origin: None,
        opaque: None,
    }];
    for (step, &size) in sizes.iter().enumerate() {
        let id = format!("call_{step}");
        items.push(call(&id));
        let head = format!("line one of {id}\n");
        let body = format!("{head}{}", "x".repeat(size.saturating_sub(head.len())));
        items.push(result(&id, body));
    }
    items
}

fn ids(items: &[Item], picked: &[usize]) -> Vec<String> {
    picked
        .iter()
        .map(|&index| match &items[index] {
            Item::ToolResult { id, .. } => id.clone(),
            other => panic!("not a result: {other:?}"),
        })
        .collect()
}

const POLICY: StubPolicy = StubPolicy {
    after_steps: 2,
    min_bytes: 1000,
    batch_tokens: 1000,
};

#[test]
fn nothing_is_stubbed_until_old_large_results_fill_a_batch() {
    // 2,000 bytes = 500 tokens each: one old result is not a batch, two are.
    let items = history(&[2000, 2000, 100, 2000]);
    // Result 0 has been seen by responses 1, 2 and 3; result 1 by 2 and 3.
    assert_eq!(ids(&items, &select(&items, &POLICY)), ["call_0", "call_1"]);
    let young = history(&[2000, 2000]);
    assert!(
        select(&young, &POLICY).is_empty(),
        "one old result is no batch"
    );
}

#[test]
fn small_young_and_image_results_stay_whole() {
    let mut items = history(&[4000, 999, 4000, 4000, 4000]);
    let Item::ToolResult { images, .. } = &mut items[6] else {
        unreachable!()
    };
    images.push(crate::item::Image {
        media_type: "image/png".into(),
        data: String::new(),
    });
    // call_1 is small, call_2 carries an image, call_3 and call_4 are young.
    assert_eq!(ids(&items, &select(&items, &POLICY)), ["call_0"]);
}

#[test]
fn stubs_only_grow_and_change_in_batches_as_history_grows() {
    let sizes = [2000; 30];
    let full = history(&sizes);
    let mut previous: Vec<String> = Vec::new();
    let mut passes = 0;
    // Every request the conversation sent: the history before each response.
    for steps in 0..=sizes.len() {
        let items = &full[..1 + 2 * steps];
        let now = ids(items, &select(items, &POLICY));
        assert!(now.starts_with(&previous), "{previous:?} -> {now:?}");
        if now.len() > previous.len() {
            passes += 1;
            assert!(now.len() - previous.len() >= 2, "a pass carries a batch");
        }
        previous = now;
    }
    // 30 results of 500 tokens, two per batch: a pass on every other step.
    assert!(passes <= sizes.len() / 2, "{passes} passes");
    assert_eq!(previous.len(), 28);
    // A larger batch means fewer, larger passes over the same history.
    let rare = StubPolicy {
        batch_tokens: 2500,
        ..POLICY
    };
    let mut changes = 0;
    let mut last = 0;
    for steps in 0..=sizes.len() {
        let items = &full[..1 + 2 * steps];
        let count = select(items, &rare).len();
        if count != last {
            changes += 1;
            assert!(count - last >= 5);
        }
        last = count;
    }
    assert!(changes <= 6, "{changes} cache rewrites");
}

#[test]
fn apply_saves_the_full_text_once_and_leaves_history_alone() {
    let dir = tempfile::tempdir().unwrap();
    let canonical = history(&[3000, 3000, 10, 10]);
    let mut request = canonical.clone();
    let stubbed = apply(&mut request, &POLICY, dir.path());
    assert_eq!(
        stubbed,
        Stubbed {
            results: 2,
            bytes: 6000
        }
    );
    let Item::ToolResult { output, .. } = &request[2] else {
        unreachable!()
    };
    let Item::ToolResult { output: full, .. } = &canonical[2] else {
        unreachable!()
    };
    assert!(!output.contains('\n'), "one line: {output}");
    assert!(
        output.starts_with(
            "[older tool result omitted to save context: 3000 bytes, 2 lines, first line: \"line one of call_0\"; full text in "
        ),
        "{output}"
    );
    let path = output
        .rsplit_once("full text in ")
        .unwrap()
        .1
        .trim_end_matches(']');
    assert_eq!(std::fs::read_to_string(path).unwrap(), *full);
    // The same history names the same file and writes nothing new.
    let mut again = canonical.clone();
    apply(&mut again, &POLICY, dir.path());
    assert_eq!(again, request);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[test]
fn a_result_whose_file_cannot_be_written_stays_whole() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing");
    let canonical = history(&[3000, 3000, 10, 10]);
    let mut request = canonical.clone();
    assert!(apply(&mut request, &POLICY, &missing).is_empty());
    assert_eq!(request, canonical);
}

#[test]
fn the_stub_quotes_a_bounded_first_line_without_control_characters() {
    let text = format!("\n\n  a\tb {}\nrest", "y".repeat(200));
    let line = stub(&text, Path::new("/s/out.txt"));
    let quoted = format!("{:?}", format!("a b {}…", "y".repeat(116)));
    assert!(line.contains(&format!("first line: {quoted};")), "{line}");
    assert!(line.ends_with("full text in /s/out.txt]"));
}
