//! Restoring a long conversation: only what a bounded write shows is laid
//! out, the rest waits unprojected in the ledger, and history still being
//! loaded takes its place until it arrives.

use super::*;

fn call(id: &str, command: &str) -> Item {
    Item::ToolCall {
        id: id.into(),
        name: "bash".into(),
        args: serde_json::json!({ "command": command }).to_string(),
        opaque: None,
    }
}

fn result(id: &str, output: &str) -> Item {
    Item::ToolResult {
        id: id.into(),
        output: output.into(),
        output_kind: Default::default(),
        metadata: Default::default(),
        is_error: false,
        elapsed: None,
        presentation: None,
        synthetic: None,
        images: vec![],
    }
}

/// `turns` human turns, each a question, a command and its output, and an
/// answer.
fn history(turns: usize) -> Vec<Item> {
    (0..turns)
        .flat_map(|turn| {
            [
                Item::user(format!("question {turn}")),
                call(&format!("call-{turn}"), &format!("echo {turn}")),
                result(&format!("call-{turn}"), &format!("output {turn}")),
                Item::assistant(format!("answer {turn}")),
            ]
        })
        .collect()
}

fn bounded(items: usize) -> Ui {
    let mut ui = ui(false);
    ui.opts.scrollback = tokio::sync::watch::channel(Scrollback {
        rebuild: true,
        items,
    })
    .1;
    ui
}

fn shown(rec: &Recorder) -> String {
    format!("{}\n{}", rec.text(), rec.live_rows.join("\n"))
}

#[test]
fn a_long_history_lays_out_only_its_newest_entries_and_the_rest_on_ctrl_l() {
    let items = history(400);
    let mut ui = bounded(30);
    let mut rec = Recorder::new(100);
    ui.emit_history(100, &entries(&items), 400, None);
    // Bounded: a deferred entry and little more than what was shown, not an
    // entry for each of the 1600 items.
    assert!(ui.transcript.len() < 200, "{}", ui.transcript.len());
    ui.draw_now(&mut rec).unwrap();
    let text = shown(&rec);
    assert!(text.contains("answer 399"), "{text}");
    assert!(text.contains("earlier items not shown"), "{text}");
    assert!(!text.contains("question 10\n"), "{text}");
    assert!(!text.contains("answer 0\n") && !text.contains("answer 0 "));
    // Numbered as the whole history numbers them.
    assert!(text.contains("YOU · 400"), "{text}");
    assert!(!text.contains("YOU · 401"), "{text}");

    // Ctrl-L writes every entry: the deferred history too, once, in order.
    ui.rebuild_requested = true;
    ui.full_rebuild = true;
    ui.refit(&mut rec).unwrap();
    let all = rec.text();
    let mut at = 0;
    for turn in 0..400 {
        let question = format!("question {turn}");
        let found = all[at..]
            .find(&question)
            .unwrap_or_else(|| panic!("{question} missing or out of order"));
        at += found + question.len();
        assert_eq!(all.matches(&format!("── YOU · {}\n", turn + 1)).count(), 1);
    }
    assert!(all.contains("output 0"));
    assert!(!all.contains("not shown"), "a complete write omits nothing");
}

#[test]
fn a_bounded_restore_shows_the_same_newest_entries_as_projecting_everything() {
    let items = history(120);
    let mut whole = bounded(0);
    whole.emit_history(100, &entries(&items), 120, None);
    let mut part = bounded(30);
    part.emit_history(100, &entries(&items), 120, None);
    let tail = |ui: &mut Ui| -> Vec<String> {
        ui.transcript
            .render_tail(100, 30)
            .iter()
            .skip(1)
            .map(|row| row.line.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    };
    assert_eq!(tail(&mut part), tail(&mut whole));
}

#[test]
fn deferred_outputs_are_listed_before_the_laid_out_ones_when_asked_for() {
    let items = history(200);
    let mut ui = bounded(30);
    ui.emit_history(100, &entries(&items), 200, None);
    let laid_out = ui.tool_transcript.outputs.len();
    assert!(laid_out < 200, "{laid_out}");
    let mut earlier = ui.transcript.take_outputs();
    assert_eq!(earlier.len() + laid_out, 200);
    earlier.append(&mut ui.tool_transcript.outputs);
    let texts: Vec<_> = earlier.iter().map(|output| output.text.clone()).collect();
    let expected: Vec<_> = (0..200).map(|turn| format!("output {turn}")).collect();
    assert_eq!(texts, expected);
    assert!(ui.transcript.take_outputs().is_empty(), "handed out once");
}

#[tokio::test]
async fn history_still_loading_holds_its_place_until_it_arrives() {
    for limit in [30, 0] {
        let earlier = history(50);
        let window: Vec<Item> = history(53).split_off(200);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut ui = bounded(limit);
        let mut rec = Recorder::new(100);
        ui.emit_history(
            100,
            &entries(&window),
            53,
            Some(link::Earlier {
                count: 200,
                items: rx,
            }),
        );
        ui.draw_now(&mut rec).unwrap();
        let text = shown(&rec);
        assert!(text.contains("answer 52"), "{text}");
        assert!(!text.contains("answer 10"), "{text}");
        assert!(
            text.contains("YOU · 51"),
            "numbered past what is loading: {text}"
        );
        assert!(text.contains("200 earlier entries not shown"), "{text}");
        assert!(ui.earlier.is_some());

        tx.send(entries(&earlier)).unwrap();
        let loaded = ui.earlier.take().unwrap().await;
        ui.earlier_loaded(loaded);
        // Everything was asked for: written again; otherwise left unwritten.
        assert_eq!(ui.rebuild_requested, limit == 0);
        let all: String = ui
            .transcript
            .render_tail(100, 0)
            .iter()
            .map(|row| {
                row.line
                    .spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
                    + "\n"
            })
            .collect();
        let first = all.find("question 0").expect("loaded history is in place");
        assert!(first < all.find("question 50").unwrap());
        assert_eq!(all.matches("── YOU · 1\n").count(), 1, "{all}");
        assert_eq!(all.matches("── YOU · 51\n").count(), 1, "{all}");
        assert!(!all.contains("200 earlier"), "{all}");
    }
}

#[tokio::test]
async fn history_that_cannot_be_loaded_says_so_in_its_place() {
    let (tx, rx) = tokio::sync::oneshot::channel::<Vec<pb::Entry>>();
    let mut ui = bounded(0);
    ui.emit_history(
        100,
        &entries(&history(2)),
        12,
        Some(link::Earlier {
            count: 40,
            items: rx,
        }),
    );
    drop(tx);
    let loaded = ui.earlier.take().unwrap().await;
    ui.earlier_loaded(loaded);
    assert!(!ui.rebuild_requested);
    let all: String = ui
        .transcript
        .render_tail(100, 0)
        .iter()
        .map(|row| {
            row.line
                .spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
                + "\n"
        })
        .collect();
    assert!(
        all.contains("40 earlier entries could not be loaded"),
        "{all}"
    );
    assert!(all.contains("question 1"), "{all}");
}

#[test]
fn a_recovered_long_history_is_bounded_and_keeps_a_running_call_live() {
    let mut items = history(300);
    items.push(Item::user("still going"));
    items.push(call("running", "sleep 100"));
    let mut ui = bounded(30);
    let mut recovery = recovery(items);
    recovery.running_turn = Some(9);
    ui.recover(recovery, 100).unwrap();
    assert!(ui.transcript.len() < 200, "{}", ui.transcript.len());
    assert!(
        ui.tool_transcript.has_pending(),
        "the running call stays live"
    );
    ui.event(
        Event::ToolEnd {
            id: "running".into(),
            output: "woke up".into(),
            output_kind: Default::default(),
            metadata: Box::default(),
            elapsed: None,
            is_error: false,
            presentation: None,
        },
        &mut Recorder::new(100),
    )
    .unwrap();
    assert!(!ui.tool_transcript.has_pending());
}

#[test]
fn a_tool_output_shows_its_first_lines_as_it_did_when_all_of_it_was_read() {
    /// What `tool_end` was before it read only what it shows.
    fn reference(output: &str, is_error: bool, max_lines: usize) -> Vec<Line<'static>> {
        let style = if is_error {
            ratatui::style::Style::default().fg(view::ERROR)
        } else {
            view::dim()
        };
        let output = view::display_input(output);
        let total = output.lines().count();
        let mut clipped = false;
        let mut out: Vec<Line<'static>> = output
            .lines()
            .take(max_lines)
            .enumerate()
            .map(|(i, l)| {
                let prefix = if i == 0 { "  ⎿ " } else { "    " };
                clipped |= l.width() > view::TOOL_OUTPUT_COLUMNS;
                let preview = view::clip_columns(l, view::TOOL_OUTPUT_COLUMNS);
                Line::styled(format!("{prefix}{preview}"), style)
            })
            .collect();
        if out.is_empty() {
            out.push(Line::styled("  ⎿ (no output)", style));
        }
        if total > max_lines {
            out.push(Line::styled(
                format!("    … {} more lines", total - max_lines),
                style,
            ));
        }
        if clipped {
            out.push(Line::styled(
                "    … long lines clipped · Ctrl-R for full output",
                style,
            ));
        }
        out
    }
    let wide = "界".repeat(200);
    let exact = "x".repeat(view::TOOL_OUTPUT_COLUMNS);
    let over = "x".repeat(view::TOOL_OUTPUT_COLUMNS + 1);
    let tabs = format!("{}\t{}", "\t".repeat(30), "y".repeat(10));
    let marks = "\u{301}".repeat(130);
    let controls = "\x07\x1b[31m".repeat(40);
    let many: String = (0..50_000).map(|i| format!("line {i}\n")).collect();
    for output in [
        "",
        "one",
        "a\r\nb\rc\n",
        &wide,
        &exact,
        &over,
        &tabs,
        &marks,
        &controls,
        &format!("{over}\n{wide}\n{tabs}\n{marks}\n{controls}\n{many}"),
    ] {
        for max_lines in [1, 3, 8] {
            for is_error in [false, true] {
                assert_eq!(
                    view::tool_end(output, is_error, max_lines),
                    reference(output, is_error, max_lines),
                    "{:?}",
                    &output[..output.len().min(80)]
                );
            }
        }
    }
}
