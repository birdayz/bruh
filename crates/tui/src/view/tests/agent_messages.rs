use super::*;

fn message(kind: &str, body: &str, width: usize) -> Vec<OutputRow> {
    agent_message(
        &format!("[{kind} from tests]\n{body}"),
        width,
        &MarkdownPalette::default(),
        &AgentPalette::default(),
    )
}

#[test]
fn notes_and_replies_preserve_readable_word_spacing_and_literal_dense_text() {
    let body = "Actual Node 22.16: safe **SMOKE** PASS. Run `npm start` with explicit flags.\n\nActualNode22.16 safeSMOKE alreadyPASS remains literal.";
    let note = message("note", body, 160);
    let reply = message("reply", body, 160);
    assert_eq!(&note[2..], &reply[2..]);
    let shown = text_of(&note);
    assert!(
        shown.contains("Actual Node 22.16: safe SMOKE PASS."),
        "{shown}"
    );
    assert!(
        shown.contains("Run npm start with explicit flags."),
        "{shown}"
    );
    assert!(
        shown.contains("ActualNode22.16 safeSMOKE alreadyPASS remains literal."),
        "{shown}"
    );
}

#[test]
fn agent_chrome_is_muted_without_dimming_the_message_body() {
    let rows = message("note", "Readable **result**.", 80);
    let colour = AgentPalette::default().colour("tests");
    assert_eq!(rows[1].spans[0].style, dim().fg(colour));
    assert_eq!(
        rows[1].spans[1].style,
        AgentPalette::default().style("tests")
    );
    assert_eq!(rows[1].spans[2].style, dim());
    assert_eq!(rows[2].spans[0].content, "  │ ");
    assert_eq!(rows[2].spans[0].style, dim().fg(colour));
    assert!(
        rows[2]
            .spans
            .iter()
            .skip(1)
            .all(|span| !span.style.add_modifier.contains(Modifier::DIM))
    );
    assert!(
        rows[2].spans.iter().any(
            |span| span.content == "result" && span.style.add_modifier.contains(Modifier::BOLD)
        )
    );
}

#[test]
fn agent_markdown_keeps_first_line_code_indentation() {
    let rows = message("note", "    let ready = true;\n    check();", 80);
    assert!(text_of(&rows).contains("let ready = true;"));
    assert!(
        rows[2..]
            .iter()
            .flat_map(|row| &row.spans)
            .any(|span| span.style.fg == Some(Color::Green)),
        "{rows:?}"
    );
}

#[test]
fn agent_messages_keep_a_readable_column_and_fit_tiny_viewports() {
    let body = "Normal word spacing survives every wrapped line. ".repeat(20);
    for kind in ["note", "reply", "request #123"] {
        for width in [1, 2, 3, 4, 5, 12, 32, 80, 104, 160, 240] {
            let rows = message(kind, &body, width);
            assert!(
                rows.iter().all(|row| row.width() <= width.min(104)),
                "{kind}, width {width}: {rows:?}"
            );
            if width >= 6 {
                assert!(
                    rows[2..]
                        .iter()
                        .all(|row| row.to_string().starts_with("  │ "))
                );
                if width >= 12 {
                    let words = rows[2..]
                        .iter()
                        .map(|row| row.to_string().strip_prefix("  │ ").unwrap().to_owned())
                        .collect::<Vec<_>>()
                        .join(" ");
                    assert_eq!(
                        words.split_whitespace().collect::<Vec<_>>(),
                        body.split_whitespace().collect::<Vec<_>>(),
                        "{kind}, width {width}"
                    );
                }
            }
        }
    }
}

fn body_graphemes(rows: &[OutputRow]) -> Vec<String> {
    rows.iter()
        .skip(2)
        .flat_map(|row| {
            let body: String = row
                .spans
                .iter()
                .skip(1)
                .map(|span| span.content.as_ref())
                .collect();
            body.graphemes(true)
                .filter(|grapheme| !grapheme.trim().is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .collect()
}

#[test]
fn tiny_agent_messages_shrink_the_gutter_before_clipping_wide_graphemes() {
    let body = "界面 **e\u{301}** 👩‍💻";
    for width in 2..=6 {
        let note = message("note", body, width);
        let reply = message("reply", body, width);
        assert_eq!(&note[2..], &reply[2..], "width {width}");
        for (kind, rows) in [("note", note), ("reply", reply)] {
            assert!(
                rows.iter().all(|row| row.width() <= width),
                "{kind}, width {width}: {rows:?}"
            );
            assert_eq!(
                body_graphemes(&rows),
                ["界", "面", "e\u{301}", "👩‍💻"],
                "{kind}, width {width}"
            );
            assert!(
                rows[2..]
                    .iter()
                    .flat_map(|row| row.spans.iter().skip(1))
                    .any(|span| {
                        span.content == "e\u{301}"
                            && span.style.add_modifier.contains(Modifier::BOLD)
                    }),
                "{kind}, width {width}: {rows:?}"
            );
            assert!(
                rows[2..]
                    .iter()
                    .flat_map(|row| row.spans.iter().skip(1))
                    .all(|span| !span.style.add_modifier.contains(Modifier::DIM)),
                "{kind}, width {width}: {rows:?}"
            );
        }
    }
}

#[test]
fn unicode_agent_messages_survive_tiny_and_wide_resize_replay() {
    let body = "界面 **e\u{301}** 👩‍💻 with normal word spacing. ".repeat(10);
    let expected_graphemes = body
        .replace("**", "")
        .graphemes(true)
        .filter(|grapheme| !grapheme.trim().is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    for kind in ["note", "reply"] {
        let item = Item::user_from(
            format!("[{kind} from tests]\n{body}"),
            Some(MessageOrigin::Agent),
        );
        let original = item.clone();
        let palette = Palette::default();
        let mut conversation = Conversation::default();
        let before = conversation.clone();
        let live = conversation.item_lines(&entry(&item), false, 2, &palette);
        let mut transcript = crate::transcript::Transcript::default();
        transcript.item(&entry(&item), false, palette.clone(), before);
        for width in [2, 160, 3, 80, 4, 5, 6, 160, 2] {
            let expected =
                Conversation::default().item_lines(&entry(&item), false, width, &palette);
            let rows = transcript.render(width);
            assert_eq!(rows, expected, "{kind}, width {width}");
            assert!(
                rows.iter().all(|row| row.width() <= width.min(104)),
                "{kind}, width {width}: {rows:?}"
            );
            assert_eq!(
                body_graphemes(&rows),
                expected_graphemes,
                "{kind}, width {width}"
            );
        }
        assert_eq!(transcript.render(2), live);
        assert_eq!(conversation.turn, 0);
        assert_eq!(item, original);
    }
}

#[test]
fn unknown_agent_headers_share_the_normal_markdown_gutter() {
    let rows = agent_message(
        "**Legacy note** with normal spaces.",
        80,
        &MarkdownPalette::default(),
        &AgentPalette::default(),
    );
    assert_eq!(
        text_of(&rows),
        "\n── AGENT\n  │ Legacy note with normal spaces."
    );
}

#[test]
fn agent_delivery_and_resize_replay_share_layout_without_changing_the_source() {
    let body = "Readable update with **emphasis**, `code`, and normal word spacing. ".repeat(10);
    let item = Item::user_from(
        format!("[note from tests]\n{body}"),
        Some(MessageOrigin::Agent),
    );
    let original = item.clone();
    let palette = Palette::default();
    let mut conversation = Conversation::default();
    let before = conversation.clone();
    let live = conversation.item_lines(&entry(&item), false, 160, &palette);
    let mut transcript = crate::transcript::Transcript::default();
    transcript.item(&entry(&item), false, palette.clone(), before);
    for width in [160, 32, 80, 160] {
        let expected = Conversation::default().item_lines(&entry(&item), false, width, &palette);
        assert_eq!(transcript.render(width), expected, "width {width}");
    }
    assert_eq!(transcript.render(160), live);
    assert_eq!(conversation.turn, 0);
    assert_eq!(item, original);
}

#[test]
fn task_and_usage_metadata_have_secondary_alignment_and_muted_styles() {
    let row = task_end(
        432,
        "bash",
        bruh_proto::pb::TaskStateKind::Finished,
        false,
        Some(Duration::from_millis(28_700)),
    );
    assert_eq!(row.to_string(), "  ⇣ task 432 bash finished · 28.7s");
    assert!(
        row.spans[1]
            .style
            .add_modifier
            .contains(Modifier::DIM | Modifier::BOLD)
    );
    let ready = task_report_ready();
    assert!(
        ready
            .to_string()
            .starts_with("  ⎿ Code execution report ready")
    );
    assert_eq!(ready.style, dim());
    let usage = bruh_core::Usage {
        input: 169_000,
        cached_input: 168_000,
        output: 85,
        reasoning: 51,
        ..Default::default()
    };
    let elapsed = Duration::from_millis(13_600);
    let ttft = Some(Duration::from_millis(13_200));
    let step = step_usage(
        &pb::StepUsage {
            input: usage.input,
            cached_input: usage.cached_input,
            output: usage.output,
            reasoning: usage.reasoning,
            ..Default::default()
        },
        elapsed,
        ttft,
    );
    assert_eq!(
        step.to_string(),
        format!("  step · {}", bruh_core::fmt::step(&usage, elapsed, ttft))
    );
    assert_eq!(step.style, dim());
    assert_eq!(step.spans[1].content, "step");
    assert!(step.spans[1].style.add_modifier.contains(Modifier::BOLD));
}
