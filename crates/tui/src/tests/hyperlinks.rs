use super::*;

const TARGET: &str = "https://auth.example.com/oauth/authorize?response_type=code&client_id=terminal&redirect_uri=https%3A%2F%2Flocalhost%3A3131%2Fcallback&state=complete-destination";

fn linked_text(row: &OutputRow) -> String {
    let text = row.to_string();
    row.links
        .iter()
        .map(|link| {
            assert_eq!(link.target.as_ref(), TARGET);
            assert!(!link.range.is_empty());
            text[link.range.clone()].to_string()
        })
        .collect()
}

#[test]
fn live_markdown_pending_and_resized_transcript_keep_complete_destinations() {
    let mut ui = ui(false);
    let mut rec = Recorder::new(13);
    let source = format!("Before [**界面** e\u{301} 👩‍💻 sign in now]({TARGET}) after.");
    ui.stream(&mut rec, &source).unwrap();
    let live = ui.head_rows(HEAD_MAX);
    assert_eq!(
        live.iter()
            .map(linked_text)
            .collect::<String>()
            .replace(' ', ""),
        "界面e\u{301}👩‍💻signinnow"
    );
    assert!(live.iter().all(|row| !row.to_string().contains('\x1b')));
    assert!(live.iter().any(|row| row.spans.iter().any(|span| {
        span.content.contains('界') && span.style.add_modifier.contains(Modifier::BOLD)
    })));
    let (_, cursor) = ui.live_rows(13, LIVE_MAX, BASE_LIVE);
    let (frame, _) = ui.live_rows(13, LIVE_MAX, BASE_LIVE);
    assert!(
        frame[cursor.1 as usize..]
            .iter()
            .all(|row| row.links.is_empty())
    );

    ui.flush_md().unwrap();
    let narrow = ui.pending.offer(7);
    assert!(narrow.rows.iter().any(|row| !row.links.is_empty()));
    let retry = ui.pending.offer(80);
    assert!(
        retry
            .rows
            .iter()
            .any(|row| row.links.iter().any(|link| link.target.as_ref() == TARGET))
    );
    let mut transcript = ui.transcript.render(80);
    assert!(
        transcript
            .iter()
            .map(linked_text)
            .collect::<String>()
            .contains("界面 e\u{301} 👩‍💻 sign in now")
    );
    for width in [7, 80, 13, 120] {
        transcript = ui.transcript.render(width);
        assert!(transcript.iter().all(|row| row.width() <= width));
        assert!(
            !transcript
                .iter()
                .map(linked_text)
                .collect::<String>()
                .is_empty()
        );
        let bytes = backend::rows(transcript, width as u16).unwrap().concat();
        assert!(String::from_utf8(bytes).unwrap().contains(TARGET));
    }
}

#[test]
fn paired_agent_tool_acknowledgement_keeps_styled_links_through_replay_and_encoding() {
    let label = "Complete authorization with the entire styled destination ".repeat(5);
    let label = label.trim_end();
    let items = [
        Item::ToolCall {
            id: "agent-request".into(),
            name: "agents".into(),
            args: r#"{"action":"send","to":"worker","message":"authorize"}"#.into(),
            opaque: None,
        },
        Item::ToolResult {
            id: "agent-request".into(),
            output: format!("[**{label}**]({TARGET})").into(),
            is_error: false,
            presentation: None,
            output_kind: Default::default(),
            metadata: Default::default(),
            synthetic: None,
            elapsed: None,
            images: Vec::new(),
        },
    ];
    let check = |rows: &[OutputRow], width: usize| {
        assert!(rows.iter().any(|row| row.to_string().contains('⇄')));
        assert!(rows.iter().any(|row| row.to_string().contains('⎿')));
        assert_eq!(
            rows.iter()
                .map(linked_text)
                .collect::<String>()
                .replace(' ', ""),
            label.replace(' ', "")
        );
        for row in rows
            .iter()
            .filter(|row| !linked_text(row).trim().is_empty())
        {
            assert!(
                row.spans.iter().any(|span| {
                    !span.content.trim().is_empty()
                        && span.style.add_modifier.contains(Modifier::BOLD)
                }),
                "missing bold link fragment at width {width}: {row:?}"
            );
        }
        let open = format!("\x1b]8;;{TARGET}\x1b\\");
        let close = "\x1b]8;;\x1b\\";
        for row in rows {
            let text = row.to_string();
            for link in &row.links {
                assert!(!text[link.range.clone()].contains('⎿'));
            }
            let encoded =
                String::from_utf8(backend::row(row.clone(), width as u16).unwrap()).unwrap();
            assert_eq!(encoded.matches(&open).count(), row.links.len());
            assert_eq!(
                encoded.matches(&open).count(),
                encoded.matches(close).count()
            );
            if let Some(gutter) = encoded.find('⎿') {
                assert!(gutter < encoded.find(&open).expect("linked acknowledgement body"));
            }
        }
    };

    let mut tools = view::ToolTranscript::default();
    let syntax = SyntaxPalette::default();
    assert!(tools.push(&entry(&items[0]), &syntax).is_empty());
    assert!(tools.has_pending());
    let completed = tools.push(&entry(&items[1]), &syntax);
    assert!(!tools.has_pending());
    check(&completed, 240);

    let mut ui = ui(false);
    ui.emit_history(80, &entries(&items), 0, None);
    for width in [7, 16, 80, 240] {
        check(&ui.transcript.render(width), width);
    }
}

#[test]
fn item_and_agent_replay_keep_links_but_not_decorative_gutters() {
    for item in [
        Item::assistant(format!("[one **styled** label]({TARGET})")),
        Item::user_from(
            format!("[reply from worker]\n[one **styled** label]({TARGET})"),
            Some(bruh_core::item::MessageOrigin::Agent),
        ),
    ] {
        let mut ui = ui(false);
        ui.emit_item(16, &entry(&item));
        for width in [6, 16, 80] {
            let rows = ui.transcript.render(width);
            assert!(rows.iter().any(|row| !row.links.is_empty()));
            for row in rows {
                let text = row.to_string();
                for link in &row.links {
                    assert_eq!(link.target.as_ref(), TARGET);
                    assert!(!text[link.range.clone()].contains('│'));
                }
            }
        }
    }
}
