//! What the terminal decides itself now that it reads the protocol: rules
//! the host's conversions used to apply on its way back to core, pinned
//! where they live.

use super::*;

/// Core's cost, as the protocol carries it.
fn cost(cost: bruh_core::Cost) -> pb::Cost {
    pb::Cost {
        context: cost.context,
        output: cost.output,
        steps: cost.steps,
        fresh_input: cost.fresh_input,
        cached_input: cost.cached_input,
        cache_write: cost.cache_write,
        ..Default::default()
    }
}

/// A stopped turn's repair for a call it left without a result settles in
/// the transcript, and the turn's end carries it too: it is drawn once, at
/// the end.
#[test]
fn an_interrupted_calls_repair_is_drawn_once_at_the_turns_end() {
    let mut ui = ui(false);
    let mut rec = Recorder::new(100);
    ui.root_news(link::News::Started(1), 100).unwrap();
    feed(&mut ui, Event::Item(Item::user("run it")), &mut rec);
    feed(
        &mut ui,
        Event::ToolStart {
            id: "c1".into(),
            name: "bash".into(),
            args: r#"{"command":"sleep 100"}"#.into(),
            of: 1,
        },
        &mut rec,
    );
    let repair = Item::ToolResult {
        id: "c1".into(),
        output: "interrupted by the user".into(),
        is_error: true,
        presentation: None,
        output_kind: Default::default(),
        metadata: Default::default(),
        synthetic: Some(bruh_core::item::Synthetic::MayHaveRun),
        elapsed: None,
        images: Vec::new(),
    };
    feed(&mut ui, Event::Item(repair.clone()), &mut rec);
    ui.root_news(
        ended_news(None, Some(vec![repair]), Phase::Idle, Default::default()),
        100,
    )
    .unwrap();
    ui.draw_now(&mut rec).unwrap();
    assert_eq!(rec.count("interrupted by the user"), 1, "{}", rec.text());
    let rebuilt = ui
        .transcript
        .render(100)
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        rebuilt.matches("interrupted by the user").count(),
        1,
        "{rebuilt}"
    );
    assert!(!ui.tool_transcript.has_pending());
}

/// A notice that names no source is the daemon's.
#[test]
fn a_notice_without_a_source_is_the_daemons() {
    let mut ui = ui(false);
    ui.root_news(
        link::News::Root(Change::Notice(Box::new(pb::Notice {
            text: "display-only failure".into(),
            ..Default::default()
        }))),
        100,
    )
    .unwrap();
    let lines: Vec<String> = ui
        .diagnostics
        .lines(100)
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(lines[0], "INFO · daemon", "{lines:#?}");
    assert_eq!(lines[1], "display-only failure", "{lines:#?}");
}

/// A real compaction's events, as the host publishes them: its checkpoint
/// request is auxiliary work, which never moves the conversation's context.
#[tokio::test]
async fn compaction_usage_cannot_change_the_live_conversation_context() {
    use bruh_core::session::SessionRecord;
    let provider = bruh_core::mock::Mock::new(
        serde_json::from_str(
            r#"{
            "steps":[{"text":"checkpoint","usage":{"input":12000,"output":200}}]
        }"#,
        )
        .unwrap(),
    );
    let mut agent = bruh_core::Agent::new(
        Arc::new(provider),
        bruh_core::Registry::new(),
        bruh_core::ToolCtx {
            cwd: std::env::temp_dir(),
        },
    )
    .with_plugin("compaction", bruh_core::compaction::install)
    .unwrap();
    agent
        .resume(vec![
            SessionRecord::Item(Item::user("old")),
            SessionRecord::Item(Item::assistant("answer")),
            SessionRecord::Item(Item::user("latest")),
            SessionRecord::Usage(
                Usage {
                    input: 218_000,
                    output: 100,
                    ..Default::default()
                }
                .into(),
            ),
        ])
        .unwrap();
    let mut ui = ui(false);
    let mut rec = Recorder::new(100);
    // The resumed history's last request, as the host's projection counted it.
    feed(
        &mut ui,
        Event::Usage {
            usage: Usage {
                input: 218_000,
                output: 100,
                ..Default::default()
            },
            elapsed: Duration::ZERO,
            ttft: None,
            thinking: Vec::new(),
        },
        &mut rec,
    );
    assert_eq!(ui.cost, cost(agent.cost()));
    let (tx, mut rx) = event::channel();
    agent.compact(&tx).await.unwrap();
    let mut events = 0;
    while let Ok(event) = rx.try_recv() {
        feed(&mut ui, event, &mut rec);
        events += 1;
        assert_eq!(
            ui.cost.context, 218_000,
            "auxiliary prompt replaced the displayed context"
        );
    }
    assert!(events > 0, "the compaction said nothing");
    assert_eq!(ui.cost.steps, 2);
    assert_eq!(ui.cost.output, 300);
    assert_eq!(ui.cost.fresh_input, 230_000);
    assert_eq!(
        ui.cost,
        cost(agent.cost()),
        "the terminal and core disagree"
    );
}
