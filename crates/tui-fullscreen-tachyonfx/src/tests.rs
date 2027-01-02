//! Rendering to a test backend: what a frame shows, what a selection copies,
//! and that a long transcript lays out only what is on screen.

use bruh_core::provider::ProviderId;
use bruh_proto::pb;
use bruh_tui::Palette;
use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::Terminal;
use ratatui::backend::TestBackend;

use crate::app::{Action, App, Scroll, Seed};

mod names;
mod sign_in;
mod snapshots;
mod viewing;

fn app() -> App {
    App::new(Seed {
        provider: ProviderId::default_instance("mock"),
        model: "mock-1".into(),
        effort: None,
        cwd: "/work".into(),
        home: None,
        cost: pb::Cost::default(),
        status: pb::AgentStatus::default(),
        palette: Palette::default(),
    })
}

fn message(role: pb::message::Role, text: &str) -> pb::Entry {
    pb::Entry {
        kind: Some(
            pb::Message {
                role: role.into(),
                text: text.into(),
                ..Default::default()
            }
            .into(),
        ),
        ..Default::default()
    }
}

fn user(text: &str) -> pb::Entry {
    message(pb::message::Role::ROLE_USER, text)
}

fn assistant(text: &str) -> pb::Entry {
    message(pb::message::Role::ROLE_ASSISTANT, text)
}

#[test]
fn fullscreen_links_survive_wrapping_and_diff_by_destination() {
    use ratatui::backend::{Backend, CrosstermBackend};
    use ratatui::buffer::Buffer;
    let render = |text: &str, width| {
        let mut app = app();
        app.load(&[assistant(text)], 0);
        let mut terminal = Terminal::new(TestBackend::new(width, 20)).unwrap();
        draw(&mut app, &mut terminal);
        let mut buf = terminal.backend().buffer().clone();
        app.encode_links(&mut buf);
        assert!(
            app.layout(0)
                .logical
                .iter()
                .all(|l| !l.contains('\x1b') && !l.contains("https://"))
        );
        buf
    };
    let diff = |a: &Buffer, b: &Buffer| {
        let mut out = Vec::new();
        CrosstermBackend::new(&mut out)
            .draw(a.diff_iter(b))
            .unwrap();
        String::from_utf8(out).unwrap()
    };
    let a = render("[see 界](https://one.test)", 60);
    let b = render("[see 界](https://two.test)", 60);
    assert_eq!(a.diff_iter(&a).count(), 0);
    assert!(diff(&a, &b).contains("\x1b]8;;https://two.test\x1b\\see 界\x1b]8;;\x1b\\"));
    let plain = render("see 界", 60);
    let removed = diff(&b, &plain);
    assert!(removed.contains("see 界") && !removed.contains("]8;;"));
    let wrapped = render(
        "[one two three four five six seven eight nine ten](https://wide.test)",
        22,
    );
    let bytes = diff(&Buffer::empty(wrapped.area), &wrapped);
    let opens = bytes.matches("\x1b]8;;https://wide.test\x1b\\").count();
    assert!(opens > 1);
    assert_eq!(opens, bytes.matches("\x1b]8;;\x1b\\").count());
}

fn screen(terminal: &Terminal<TestBackend>) -> String {
    let buffer = terminal.backend().buffer();
    let mut out = String::new();
    for y in 0..buffer.area.height {
        for x in 0..buffer.area.width {
            out.push_str(buffer[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

fn draw(app: &mut App, terminal: &mut Terminal<TestBackend>) -> String {
    terminal.draw(|frame| app.draw(frame)).unwrap();
    screen(terminal)
}

#[test]
fn a_running_snapshot_keeps_its_unanswered_tools_live() {
    use bruh_tui::link::Recovery;

    let call = |id: &str| pb::Entry {
        kind: Some(pb::__buffa::oneof::entry::Kind::ToolCall(Box::new(
            pb::ToolCall {
                id: id.into(),
                name: "bash".into(),
                ..Default::default()
            },
        ))),
        ..Default::default()
    };
    let mut recovery = Recovery {
        switch_from: None,
        switched_to: None,
        reloaded: false,
        items: vec![user("first"), call("old"), user("next"), call("active")],
        human_turns: 3,
        status: pb::AgentStatus::default(),
        context_files: vec![],
        context_measured: true,
        running_turn: Some(3),
        streaming_text: String::new(),
        streaming_reasoning: String::new(),
        title: None,
        title_revision: 0,
        applied: None,
        reconnected: None,
        earlier: None,
    };
    let mut app = app();
    app.recover(&recovery, None);
    assert!(!app.blocks[1].volatile());
    assert!(app.blocks[3].volatile());

    app.prepend(&[user("earlier"), call("earlier")]);
    assert!(!app.blocks[1].volatile());
    assert!(app.blocks[5].volatile());

    recovery.running_turn = None;
    app.recover(&recovery, None);
    assert!(!app.blocks[3].volatile());
}

#[test]
fn an_agent_message_has_a_sender_and_its_body_is_markdown() {
    use bruh_tui::link::{Change, News};
    for (header, label) in [
        ("note", "NOTE"),
        ("reply", "REPLY"),
        ("request #4", "REQUEST #4"),
    ] {
        let entry = pb::Entry {
            kind: Some(pb::Message {
                role: pb::message::Role::ROLE_USER.into(),
                origin: pb::message::Origin::ORIGIN_AGENT.into(),
                text: format!("[{header} from tests]\nA **long** message with [a link](https://example.org) that wraps."),
                ..Default::default()
            }.into()),
            ..Default::default()
        };
        let mut app = app();
        app.load(&[], 0);
        app.news(
            News::Root(Change::Entry(Box::new(entry.clone()))),
            Default::default,
        );
        for width in [37, 130] {
            let mut terminal = Terminal::new(TestBackend::new(width, 20)).unwrap();
            let shown = draw(&mut app, &mut terminal);
            assert!(shown.contains(&format!("── tests · {label}")), "{shown}");
            assert!(shown.contains("│ A long message"), "{shown}");
            let layout = app.layout(0);
            assert_eq!(
                layout.logical,
                ["", "A long message with a link that wraps."]
            );
            let row = layout
                .rows
                .iter()
                .find(|row| !row.line.links.is_empty())
                .unwrap();
            assert_eq!(
                &row.line.to_string()[row.line.links[0].range.clone()],
                "a link"
            );
            app.load(std::slice::from_ref(&entry), 0);
        }
    }
}

#[test]
fn find_selects_wrapped_text_and_esc_keeps_the_draft_and_turn() {
    use crossterm::event::{Event, KeyCode};
    let mut app = app();
    app.load(
        &[
            user("a very long message 🙂 with a word"),
            assistant("the same **🙂 with** a word"),
        ],
        1,
    );
    app.running_turn = Some(7);
    let mut terminal = Terminal::new(TestBackend::new(27, 16)).unwrap();
    draw(&mut app, &mut terminal);
    let press = |app: &mut App, code| assert_eq!(app.event(key(code)), Action::None);
    press(&mut app, KeyCode::Char('/'));
    app.composer.paste("draft");
    press(&mut app, KeyCode::Tab);
    press(&mut app, KeyCode::Char('/'));
    app.event(Event::Paste("🙂 with".into()));
    let shown = draw(&mut app, &mut terminal);
    assert!(
        shown
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .contains("Find: 🙂 with"),
        "{shown}"
    );
    // The host can replace the transcript or open a panel between keys.
    app.load(
        &[
            user("a very long message 🙂 with a word"),
            assistant("the same **🙂 with** a word"),
        ],
        1,
    );
    app.open_overlay(Box::new(bruh_tui::overlays::Help::open(
        crate::commands::help(&[]),
    )));
    press(&mut app, KeyCode::Esc);
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.selected_text(), "🙂 with");
    for (key, block) in [('n', 1), ('n', 0), ('N', 1)] {
        press(&mut app, KeyCode::Char(key));
        assert_eq!(app.selection.unwrap().anchor.block, block);
        assert_eq!(app.selected_text(), "🙂 with");
    }
    press(&mut app, KeyCode::Esc);
    assert!(app.search.is_none() && app.selection.is_none());
    assert_eq!(app.composer.text(), "/draft");
    assert_eq!(app.running_turn, Some(7));
    press(&mut app, KeyCode::Tab);
    press(&mut app, KeyCode::Char('/'));
    press(&mut app, KeyCode::Char('x'));
    press(&mut app, KeyCode::Esc);
    assert_eq!(app.composer.text(), "/draft");
}

fn script_card(failed: bool, syntax: bruh_tui::SyntaxPalette) -> App {
    let mut app = app();
    app.look.palette.markdown.syntax = syntax.into();
    let call = pb::ToolCall {
        id: "one".into(),
        name: "script".into(),
        ..Default::default()
    };
    let report = serde_json::json!({
        "kind": "code_execution", "language": "typescript",
        "source": "await read('missing')", "logs": [],
        "error": failed.then_some("not found"),
        "calls": [{"name": "read", "arguments": "file", "result": "ok", "is_error": false},
                  {"name": "read", "arguments": "missing", "result": "not found",
                   "is_error": true, "images": 0}]
    });
    let result = pb::ToolResult {
        id: "one".into(),
        is_error: failed,
        presentation_json: Some(report.to_string()),
        elapsed_ms: Some(50),
        ..Default::default()
    };
    app.load(
        &[
            pb::Entry {
                kind: Some(call.into()),
                ..Default::default()
            },
            pb::Entry {
                kind: Some(result.into()),
                ..Default::default()
            },
        ],
        0,
    );
    app.resize(60);
    app
}

#[test]
fn a_failed_nested_call_does_not_decide_the_script_heading() {
    for failed in [false, true] {
        let mut app = script_card(failed, Default::default());
        for chevron in ["▸", "▾"] {
            let layout = app.layout(0);
            let row = &layout.rows[layout.heading.unwrap()];
            let mark = if failed { "✘ " } else { "" };
            assert_eq!(
                crate::wrap::text(&row.line),
                format!("{chevron} {mark}script · 2 calls")
            );
            let mut out = Vec::new();
            crate::term::write_row(&mut out, row.bar, &row.line).unwrap();
            let text = String::from_utf8(out).unwrap();
            assert!(!text.contains(chevron));
            assert_eq!(text.contains('✘'), failed);
            app.toggle(0);
        }
    }
}

#[test]
fn a_light_script_card_adapts_call_colours_in_both_the_exchange_and_expanded_trace() {
    use crate::theme::{self, Kind, Output};
    use ratatui::style::{Color, Style};
    let light = Output {
        kind: Kind::Light,
        ..Default::default()
    };
    for scheme in ["tokyonight", "ansi"] {
        let mut app = script_card(false, bruh_tui::SyntaxPalette::colorscheme(scheme).unwrap());
        let mut terminal = Terminal::new(TestBackend::new(60, 32)).unwrap();
        for copies in [1, 2] {
            app.anims.clear();
            terminal
                .draw(|frame| {
                    app.draw(frame);
                    light.apply(frame.buffer_mut());
                })
                .unwrap();
            for (glyph, ansi, role) in [
                ("•", Color::Cyan, theme::CYAN),
                ("✘", Color::Red, theme::ERR),
            ] {
                let expected = if scheme == "ansi" {
                    ansi
                } else {
                    light.style(Style::default().fg(role)).fg.unwrap()
                };
                let colours: Vec<_> = terminal
                    .backend()
                    .buffer()
                    .content
                    .iter()
                    .filter(|c| c.symbol() == glyph)
                    .map(|c| c.fg)
                    .collect();
                assert_eq!(colours, vec![expected; copies], "{scheme} {glyph}");
            }
            app.toggle(0);
        }
    }
}

#[test]
fn the_root_recipient_keeps_its_fallback_colour_in_tool_cards() {
    use ratatui::style::Color;
    let mut syntax = bruh_tui::SyntaxPalette::default();
    for key in ["@operator", "@string.escape"] {
        syntax.set(key, Default::default());
    }
    let mut app = app();
    let agents = bruh_tui::AgentPalette::scheme(&syntax);
    assert_eq!(agents.colour("root"), Color::Cyan);
    app.look.places.agents = agents.clone();
    app.look.palette.agents = agents;
    app.look.palette.markdown.syntax = syntax.into();
    let call = pb::ToolCall {
        id: "send".into(),
        name: "agents".into(),
        args: r#"{"action":"send","to":"root","message":"hello"}"#.into(),
        ..Default::default()
    };
    let result = pb::ToolResult {
        id: "send".into(),
        ..Default::default()
    };
    let note = pb::Message {
        role: pb::message::Role::ROLE_USER.into(),
        origin: pb::message::Origin::ORIGIN_AGENT.into(),
        text: "[note from root]\nhello".into(),
        ..Default::default()
    };
    let entries = [call.into(), result.into(), note.into()].map(|kind| pb::Entry {
        kind: Some(kind),
        ..Default::default()
    });
    app.load(&entries, 1);
    for block in [0, 1] {
        let root = app
            .layout(block)
            .rows
            .iter()
            .flat_map(|r| &r.line.spans)
            .find(|s| s.content == "root")
            .unwrap();
        assert_eq!(root.style.fg, Some(Color::Cyan));
    }
}

#[test]
fn find_only_searches_visible_tool_output() {
    use crossterm::event::KeyCode;
    let mut app = app();
    let call = pb::ToolCall {
        id: "one".into(),
        name: "bash".into(),
        args: r#"{"command":"echo test"}"#.into(),
        ..Default::default()
    };
    let result = pb::ToolResult {
        id: "one".into(),
        output: format!("{}needle\n{}", "before\n".repeat(32), "after\n".repeat(32)),
        ..Default::default()
    };
    app.load(
        &[
            pb::Entry {
                kind: Some(call.into()),
                ..Default::default()
            },
            pb::Entry {
                kind: Some(result.into()),
                ..Default::default()
            },
        ],
        0,
    );
    app.composer.paste(":find needle");
    app.event(key(KeyCode::Enter));
    assert!(app.message.as_deref().unwrap().contains("no match"));
    assert!(app.selection.is_none());
    app.event(key(KeyCode::Enter)); // expand
    app.event(key(KeyCode::Char('n')));
    assert_eq!(app.selected_text(), "needle");
}

#[test]
fn find_skips_hidden_wrap_spaces_and_clears_a_disappearing_preview() {
    use crossterm::event::KeyCode;
    let mut app = app();
    app.width = 8;
    app.load(&[user("1234567 abc")], 1);
    app.event(key(KeyCode::Tab));
    app.autoscroll = 1;
    app.event(key(KeyCode::Char('/')));
    assert_eq!(app.autoscroll, 0);
    app.event(key(KeyCode::Char(' ')));
    app.event(key(KeyCode::Enter));
    assert!(app.selection.is_none());
    app.event(key(KeyCode::Esc));

    for (line, query, expected) in [
        ("1234567 a a b", " a ", " a "),
        ("        abc", "        abc", ""),
    ] {
        app.load(&[user(line)], 1);
        app.event(key(KeyCode::Tab));
        app.event(key(KeyCode::Char('/')));
        app.event(crossterm::event::Event::Paste(query.into()));
        app.event(key(KeyCode::Enter));
        assert_eq!(app.selected_text(), expected);
        app.event(key(KeyCode::Esc));
    }

    app.load(&[], 0);
    app.think_delta("abc");
    app.composer.paste(":find abc");
    app.event(key(KeyCode::Enter));
    assert_eq!(app.selected_text(), "abc");
    app.think_delta("\nxyz");
    app.event(key(KeyCode::Char('n')));
    assert!(app.selection.is_none());
}

#[test]
fn find_does_not_trap_typing_or_swallow_a_modal_escape() {
    use crossterm::event::{Event, KeyCode};
    let mut app = app();
    app.composer.paste(":find abc");
    app.event(key(KeyCode::Enter));
    app.event(key(KeyCode::Char('a')));
    assert_eq!(app.composer.text(), "a");
    app.composer.clear();
    app.load(&[user("abc")], 1);
    app.composer.paste(":find abc");
    app.event(key(KeyCode::Enter));
    app.quit.prompt = true;
    app.event(key(KeyCode::Esc));
    assert!(!app.quit.prompt);
    app.event(Event::Paste("message".into()));
    assert!(app.search.is_none() && app.selection.is_none());
    assert_eq!(app.composer.text(), "message");
}

#[test]
fn find_from_the_command_line_visits_each_match_in_one_line() {
    use crossterm::event::KeyCode;
    let mut app = app();
    app.load(&[user("one one")], 1);
    app.composer.paste(":find one");
    assert_eq!(app.event(key(KeyCode::Enter)), Action::None);
    assert_eq!(app.selected_text(), "one");
    assert_eq!(app.selection.unwrap().anchor.col, 0);
    app.event(key(KeyCode::Char('n')));
    assert_eq!(app.selection.unwrap().anchor.col, 4);
    app.event(key(KeyCode::Esc));
    app.composer.paste(":find missing");
    app.event(key(KeyCode::Enter));
    assert!(app.message.as_deref().unwrap().contains("no match"));
    assert!(app.selection.is_none());
}

#[test]
fn esc_in_the_idle_composer_cancels_maintenance() {
    use crossterm::event::KeyCode;

    let mut app = app();
    app.composer.paste(":compact");
    assert_eq!(
        app.event(key(KeyCode::Enter)),
        Action::Command(crate::commands::Command::Compact)
    );
    assert_eq!(app.event(key(KeyCode::Esc)), Action::Stop);
    assert!(app.message.is_none());
}

#[test]
fn fullscreen_footer_uses_turn_deltas_and_keeps_zero_fields_on_resize() {
    use bruh_tui::link::{Change, News};
    let mut app = app();
    let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
    let send = |app: &mut App, news| app.news(news, Default::default);
    let finish = |cost: pb::Cost| {
        News::Root(Change::TurnEnded(Box::new(pb::TurnEnded {
            cost: cost.into(),
            ..Default::default()
        })))
    };
    send(&mut app, News::Started(1));
    send(
        &mut app,
        finish(pb::Cost {
            steps: 1,
            fresh_input: 100,
            output: 10,
            ..Default::default()
        }),
    );
    let first = draw(&mut app, &mut terminal);
    assert!(first.contains("1 step · 0 tools · 100 in · 0 cached · 10 out"));
    assert!(!first.contains("Done"));
    send(&mut app, News::Started(2));
    send(
        &mut app,
        News::Root(Change::Entry(Box::new(pb::Entry {
            kind: Some(
                pb::ToolResult {
                    id: "tool".into(),
                    ..Default::default()
                }
                .into(),
            ),
            ..Default::default()
        }))),
    );
    send(
        &mut app,
        finish(pb::Cost {
            steps: 4,
            fresh_input: 200,
            cached_input: 300,
            cache_write: 20,
            output: 50,
            ..Default::default()
        }),
    );
    for width in [100, 32] {
        let mut terminal = Terminal::new(TestBackend::new(width, 25)).unwrap();
        let text = draw(&mut app, &mut terminal)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            text.contains("3 steps · 1 tool · 420 in · 300 cached · 40 out"),
            "{text}"
        );
    }
}

#[test]
fn streamed_reasoning_text_and_tool_settle_in_place() {
    use bruh_tui::link::{Change, News};

    let mut app = app();
    let root = |app: &mut App, change| app.news(News::Root(change), Default::default);
    let entry = |kind| {
        Change::Entry(Box::new(pb::Entry {
            kind: Some(kind),
            ..Default::default()
        }))
    };
    app.think_delta("Thinking");
    app.text_delta("The ");
    assert!(!app.blocks[0].volatile());

    root(
        &mut app,
        Change::Notice(Box::new(pb::Notice {
            source: Some("command".into()),
            text: "command: A notice".into(),
            ..Default::default()
        })),
    );
    app.text_delta("answer");
    assert_eq!(app.blocks[1].copy_all(), "The answer");

    root(
        &mut app,
        Change::Status(Box::new(pb::AgentStatus {
            activity: pb::Call {
                id: Some("call-1".into()),
                tool: "bash".into(),
                ..Default::default()
            }
            .into(),
            ..Default::default()
        })),
    );
    assert_eq!(app.blocks.len(), 4);
    assert!(app.blocks[3].volatile());

    root(
        &mut app,
        entry(
            pb::ToolCall {
                id: "call-1".into(),
                name: "bash".into(),
                args: "echo done".into(),
                ..Default::default()
            }
            .into(),
        ),
    );
    root(
        &mut app,
        entry(
            pb::Reasoning {
                text: "Thinking, settled".into(),
                ..Default::default()
            }
            .into(),
        ),
    );
    root(
        &mut app,
        Change::Entry(Box::new(assistant("The answer, settled"))),
    );
    root(
        &mut app,
        entry(
            pb::ToolResult {
                id: "call-1".into(),
                output: "done".into(),
                ..Default::default()
            }
            .into(),
        ),
    );
    assert_eq!(app.blocks.len(), 4);
    assert_eq!(app.blocks[0].copy_all(), "Thinking, settled");
    assert_eq!(app.blocks[1].copy_all(), "The answer, settled");
    assert!(app.blocks[2].copy_all().ends_with("A notice"));
    assert_eq!(app.blocks[3].copy_all(), "done");
    assert_eq!(app.tool_calls()[0].1, "echo done");
}

#[test]
fn a_completed_background_task_reaches_the_transcript_and_outputs() {
    let mut app = app();
    let mut task = pb::TaskUpdate {
        id: 8,
        state: pb::TaskStateKind::Running.into(),
        tool: "bash".into(),
        ..Default::default()
    };
    app.task_update(task.clone());
    assert!(app.blocks.is_empty());
    task.state = pb::TaskStateKind::Finished.into();
    task.result = pb::ToolResult {
        output: "built".into(),
        ..Default::default()
    }
    .into();
    app.task_update(task);
    let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
    let shown = draw(&mut app, &mut terminal);
    assert!(shown.contains("task 8 · bash finished"), "{shown}");
    assert_eq!(app.tool_calls()[0].2.output, "built");
}

#[test]
fn a_colon_in_a_multiline_paste_is_not_a_command() {
    for draft in [":quit\nexample", " :quit", ":quit\n"] {
        let mut app = app();
        app.composer.paste(draft);
        assert_eq!(
            app.event(key(crossterm::event::KeyCode::Enter)),
            Action::Submit(draft.into())
        );
    }
}

#[test]
fn collapsed_splits_preserve_the_draft_until_the_terminal_grows() {
    let mut app = app();
    app.load(&[user("hello")], 1);
    app.composer.paste("one\ntwo\nthree\nfour");
    for (width, height) in [(1, 1), (80, 2), (12, 6), (80, 6), (80, 24)] {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let shown = draw(&mut app, &mut terminal);
        if height >= 6 {
            assert!(shown.contains("four"), "{shown}");
        }
    }
}

#[test]
fn scrollback_only_emits_its_own_terminal_controls() {
    let mut out = Vec::new();
    crate::term::write_row(&mut out, None, &"a\x1b]title\x07b".into()).unwrap();
    assert!(out.starts_with(b"  a]titleb"));
}

#[test]
fn a_frame_shows_the_transcript_the_composer_and_the_status_bar() {
    let mut app = app();
    app.load(
        &[
            user("show me some code"),
            assistant(
                "Here it is:\n\n```rust\nfn main() {\n    println!(\"hi\");\n}\n```\n\nDone.",
            ),
        ],
        1,
    );
    let mut terminal = Terminal::new(TestBackend::new(70, 20)).unwrap();
    let shown = draw(&mut app, &mut terminal);
    assert!(shown.contains("show me some code"), "{shown}");
    assert!(shown.contains("fn main() {"), "{shown}");
    assert!(
        shown.contains("⧉ copy"),
        "a code block offers a copy marker:\n{shown}"
    );
    assert!(shown.contains("Message bruh"), "{shown}");
    assert!(
        shown.contains(" idle ") && shown.contains("mock-1"),
        "{shown}"
    );
    // Its marker copies the code, exactly.
    let (y, line) = shown
        .lines()
        .enumerate()
        .find(|(_, l)| l.contains("⧉ copy"))
        .unwrap();
    let x = line.chars().take_while(|c| *c != '⧉').count() as u16;
    let click = |kind| MouseEvent {
        kind,
        column: x + 2,
        row: y as u16,
        modifiers: KeyModifiers::NONE,
    };
    assert_eq!(
        app.mouse(click(MouseEventKind::Down(MouseButton::Left))),
        Action::Copy("fn main() {\n    println!(\"hi\");\n}".into())
    );
    app.mouse(click(MouseEventKind::Up(MouseButton::Left)));
}

#[test]
fn only_local_copy_success_gets_a_toast() {
    use crate::clipboard::Outcome;
    let mut app = app();
    let text = String::from("abc");
    drop(crate::start_copy(&mut app, text.clone()));
    crate::copy_finished(&mut app, Outcome::Copied("copied 3 chars".into()));
    assert_eq!(app.toast.as_ref().unwrap().0, "copied 3 chars");

    drop(crate::start_copy(&mut app, text.clone()));
    assert!(app.toast.is_none());
    crate::copy_finished(&mut app, Outcome::Requested);
    assert!(app.toast.is_none());
    assert_eq!(app.message.as_deref(), Some("copy requested (OSC 52)"));

    drop(crate::start_copy(&mut app, text));
    crate::copy_finished(&mut app, Outcome::Failed(std::io::Error::other("broken")));
    assert!(app.toast.is_none());
    assert_eq!(app.message.as_deref(), Some("copy failed: broken"));
    assert_eq!(app.diagnostics.lock().unwrap().tally().unwrap().1, 1);
}

#[test]
fn dragging_over_a_wrapped_paragraph_copies_one_line() {
    let mut app = app();
    let paragraph = "This paragraph is long enough that it wraps over several rows of a narrow terminal window.";
    app.load(&[assistant(paragraph)], 0);
    let mut terminal = Terminal::new(TestBackend::new(40, 16)).unwrap();
    let shown = draw(&mut app, &mut terminal);
    let rows: Vec<&str> = shown.lines().collect();
    let first = rows
        .iter()
        .position(|r| r.contains("This paragraph"))
        .expect("drawn") as u16;
    let last = rows
        .iter()
        .rposition(|r| r.contains("window."))
        .expect("drawn") as u16;
    assert!(last > first, "wrapped:\n{shown}");
    let mouse = |kind, column, row| MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };
    app.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 2, first));
    app.mouse(mouse(MouseEventKind::Drag(MouseButton::Left), 30, last));
    let action = app.mouse(mouse(MouseEventKind::Up(MouseButton::Left), 30, last));
    assert_eq!(action, Action::Copy(paragraph.into()));
    // The highlight is drawn.
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let buffer = terminal.backend().buffer();
    assert_eq!(buffer[(4, first)].bg, crate::theme::SELECT);
}

#[test]
fn a_triple_click_selects_the_whole_logical_line() {
    let mut app = app();
    app.load(
        &[assistant(
            "first line here\n\nsecond paragraph that wraps around the edge of the screen",
        )],
        0,
    );
    let mut terminal = Terminal::new(TestBackend::new(34, 16)).unwrap();
    let shown = draw(&mut app, &mut terminal);
    let row = shown.lines().position(|r| r.contains("second")).unwrap() as u16;
    let click = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 5,
        row,
        modifiers: KeyModifiers::NONE,
    };
    let up = MouseEvent {
        kind: MouseEventKind::Up(MouseButton::Left),
        ..click
    };
    let mut last = Action::None;
    for _ in 0..3 {
        app.mouse(click);
        last = app.mouse(up);
    }
    assert_eq!(
        last,
        Action::Copy("second paragraph that wraps around the edge of the screen".into())
    );
}

#[test]
fn a_release_after_a_marker_click_does_not_copy_an_older_selection() {
    let mut app = app();
    app.load(&[assistant("Some text here.\n\n```sh\nls -la\n```")], 0);
    let mut terminal = Terminal::new(TestBackend::new(50, 14)).unwrap();
    let shown = draw(&mut app, &mut terminal);
    let text_row = shown.lines().position(|l| l.contains("Some text")).unwrap() as u16;
    let ev = |kind, column, row| MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };
    for _ in 0..2 {
        app.mouse(ev(MouseEventKind::Down(MouseButton::Left), 3, text_row));
        app.mouse(ev(MouseEventKind::Up(MouseButton::Left), 3, text_row));
    }
    assert!(app.selection.is_some());
    draw(&mut app, &mut terminal);
    let (y, line) = shown
        .lines()
        .enumerate()
        .find(|(_, l)| l.contains("⧉ copy"))
        .unwrap();
    let x = line.chars().take_while(|c| *c != '⧉').count() as u16 + 1;
    std::thread::sleep(std::time::Duration::from_millis(450));
    assert_eq!(
        app.mouse(ev(MouseEventKind::Down(MouseButton::Left), x, y as u16)),
        Action::Copy("ls -la".into())
    );
    assert_eq!(
        app.mouse(ev(MouseEventKind::Up(MouseButton::Left), x, y as u16)),
        Action::None
    );
}

#[test]
fn a_long_transcript_lays_out_only_what_is_on_screen() {
    let mut app = app();
    let items: Vec<pb::Entry> = (0..10_000)
        .map(|i| {
            if i % 2 == 0 {
                user(&format!("question {i}"))
            } else {
                assistant(&format!(
                    "Answer {i}, with **markdown** and `code`.\n\n- one\n- two"
                ))
            }
        })
        .collect();
    app.load(&items, 5_000);
    let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
    let shown = draw(&mut app, &mut terminal);
    assert!(shown.contains("Answer 9999"), "{shown}");
    assert!(shown.contains("question 9998"), "{shown}");
    let laid_out = app.blocks.iter().filter(|b| b.cached().is_some()).count();
    assert!(laid_out < 20, "laid out {laid_out} blocks");
    // Scrolled to the top, the end is not laid out again.
    app.jump_top();
    let shown = draw(&mut app, &mut terminal);
    assert!(shown.contains("question 0"), "{shown}");
    assert_eq!(app.scroll, Scroll::At(0, 0));
}

#[test]
fn scrolled_up_new_output_waits_below_and_end_follows_again() {
    let mut app = app();
    let items: Vec<pb::Entry> = (0..40).map(|i| assistant(&format!("line {i}"))).collect();
    app.load(&items, 0);
    let mut terminal = Terminal::new(TestBackend::new(60, 16)).unwrap();
    draw(&mut app, &mut terminal);
    app.live = true;
    app.scroll_by(-10);
    let before = draw(&mut app, &mut terminal);
    app.text_delta("streamed while scrolled up");
    let after = draw(&mut app, &mut terminal);
    let strip = |s: &str| s.lines().take(8).collect::<Vec<_>>().join("\n");
    assert_eq!(strip(&before), strip(&after), "the view held still");
    assert!(after.contains("new output"), "{after}");
    app.follow_tail();
    let tail = draw(&mut app, &mut terminal);
    assert!(tail.contains("streamed while scrolled up"), "{tail}");
}

fn key(code: crossterm::event::KeyCode) -> crossterm::event::Event {
    crossterm::event::Event::Key(crossterm::event::KeyEvent::new(code, KeyModifiers::NONE))
}

#[test]
fn f1_opens_the_keys_panel_over_a_dimmed_transcript_and_esc_gives_the_composer_back() {
    use crossterm::event::KeyCode;
    let mut app = app();
    app.load(&[user("hello"), assistant("A reply.")], 1);
    let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
    draw(&mut app, &mut terminal);
    let action = app.event(key(KeyCode::F(1)));
    assert_eq!(action, Action::Open(crate::commands::Panel::Help));
    app.open_overlay(Box::new(bruh_tui::overlays::Help::open(
        crate::commands::help(&[]),
    )));
    let shown = draw(&mut app, &mut terminal);
    assert!(
        shown.contains("Keys") && shown.contains("Ctrl-Space"),
        "{shown}"
    );
    // Keys go to the panel, not the composer.
    app.event(key(KeyCode::Char('x')));
    assert!(app.composer.is_empty());
    app.event(key(KeyCode::Esc));
    assert!(app.overlay.is_none());
    assert_eq!(app.focus, crate::app::Focus::Composer);
    let shown = draw(&mut app, &mut terminal);
    assert!(!shown.contains("Ctrl-Space"), "{shown}");
}

#[test]
fn a_click_outside_a_panel_closes_it() {
    let mut app = app();
    app.load(&[assistant("text")], 0);
    let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
    app.open_overlay(Box::new(bruh_tui::overlays::Help::open(
        crate::commands::help(&[]),
    )));
    let shown = draw(&mut app, &mut terminal);
    assert!(shown.contains("Keys"), "{shown}");
    app.event(crossterm::event::Event::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 0,
        row: 0,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(app.overlay.is_none());
}

#[test]
fn colon_commands_go_to_the_queue_or_open_panels() {
    use crossterm::event::KeyCode;
    let mut app = app();
    for c in ":effort high".chars() {
        app.event(key(KeyCode::Char(c)));
    }
    assert_eq!(
        app.event(key(KeyCode::Enter)),
        Action::Command(crate::commands::Command::Effort("high".into()))
    );
    for c in ":ski".chars() {
        app.event(key(KeyCode::Char(c)));
    }
    app.event(key(KeyCode::Tab));
    assert_eq!(app.composer.text(), ":skills");
    assert_eq!(
        app.event(key(KeyCode::Enter)),
        Action::Open(crate::commands::Panel::Skills)
    );
}

#[test]
fn fork_shortcut_and_command_request_the_same_action() {
    use crossterm::event::{Event, KeyCode, KeyEvent};
    let mut app = app();
    app.composer.paste("keep this draft");
    assert_eq!(
        app.event(Event::Key(KeyEvent::new(
            KeyCode::Char('f'),
            KeyModifiers::CONTROL,
        ))),
        Action::Fork
    );
    assert_eq!(app.composer.text(), "keep this draft");
    app.composer.clear();
    app.composer.paste(":fork");
    assert_eq!(app.event(key(KeyCode::Enter)), Action::Fork);
    assert!(app.composer.is_empty());
}

#[test]
fn a_fork_opens_with_its_own_composer_and_restores_each_draft() {
    use bruh_tui::link::Recovery;
    use std::path::Path;

    let source = Path::new("/sessions/source.jsonl");
    let fork = Path::new("/sessions/fork.jsonl");
    let mut app = app();
    app.composer.paste("source draft");
    app.composer.go(bruh_tui::kit::Input::home);
    app.title = Some("source title".into());
    app.running_turn = Some(42);
    app.turn_started = Some(std::time::Instant::now());
    app.progress = Some("source progress".into());
    app.switching = true;
    let mut recovery = Recovery {
        switch_from: Some(source.into()),
        switched_to: None,
        reloaded: false,
        items: vec![user("shared thought")],
        human_turns: 1,
        status: pb::AgentStatus::default(),
        context_files: vec![],
        context_measured: true,
        running_turn: None,
        streaming_text: String::new(),
        streaming_reasoning: String::new(),
        title: None,
        title_revision: 0,
        applied: None,
        reconnected: None,
        earlier: None,
    };
    app.recover(&recovery, Some(fork));
    assert!(app.composer.is_empty());
    assert!(app.title.is_none());
    assert!(app.running_turn.is_none());
    assert!(app.turn_started.is_none());
    assert!(app.progress.is_none());
    assert!(!app.switching);
    assert!(app.blocks[0].copy_all().contains("shared thought"));

    app.composer.paste("fork draft");
    recovery.switch_from = Some(fork.into());
    app.recover(&recovery, Some(source));
    app.composer.insert("my ");
    assert_eq!(app.composer.text(), "my source draft");

    recovery.switch_from = Some(source.into());
    app.recover(&recovery, Some(fork));
    assert_eq!(app.composer.text(), "fork draft");

    recovery.switch_from = None;
    app.recover(&recovery, Some(fork));
    assert_eq!(app.composer.text(), "fork draft");
}

#[test]
fn browser_shortcut_opens_the_view_without_changing_the_draft() {
    use crossterm::event::{Event, KeyCode, KeyEvent};
    let mut app = app();
    app.composer.paste("keep this draft");
    app.mouse = false;
    assert_eq!(
        app.event(Event::Key(KeyEvent::new(
            KeyCode::Char('n'),
            KeyModifiers::CONTROL,
        ))),
        Action::Browser
    );
    assert_eq!(app.composer.text(), "keep this draft");
    assert!(!app.mouse);
    for (command, action) in [
        (":browser", Action::Browser),
        (":browser-profile", Action::BrowserProfile(None)),
        (
            ":browser-profile /profiles/a b",
            Action::BrowserProfile(Some("/profiles/a b".into())),
        ),
        (
            ":browser-profile --unlink",
            Action::BrowserProfile(Some("--unlink".into())),
        ),
    ] {
        app.composer.clear();
        app.composer.paste(command);
        assert_eq!(app.event(key(KeyCode::Enter)), action);
        assert!(app.composer.is_empty());
    }
}

#[test]
fn a_browser_handoff_is_summarized_in_history_and_live_messages() {
    use bruh_tui::link::{Change, News};
    let mut app = app();
    let entry = pb::Entry {
        kind: Some(
            pb::Message {
                role: pb::message::Role::ROLE_USER.into(),
                text: "Use the page I opened".into(),
                browser_activity: pb::BrowserActivity {
                    total: 3,
                    agent: "root".into(),
                    steps: vec!["opened a local page".into()],
                    ..Default::default()
                }
                .into(),
                ..Default::default()
            }
            .into(),
        ),
        ..Default::default()
    };
    let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
    for live in [false, true] {
        app.load(&[], 0);
        if live {
            app.news(
                News::Root(Change::Entry(Box::new(entry.clone()))),
                Default::default,
            );
        } else {
            app.load(std::slice::from_ref(&entry), 1);
        }
        let shown = draw(&mut app, &mut terminal);
        for expected in [
            "Use the page I opened",
            "3 browser steps in root's browser",
            "opened a local page",
            "and 2 more",
        ] {
            assert!(shown.contains(expected), "{shown}");
        }
        assert_eq!(app.blocks[0].copy_all(), "Use the page I opened");
    }
}

fn panel(name: &str) -> std::sync::Arc<pb::Panel> {
    std::sync::Arc::new(pb::Panel {
        sections: vec![pb::PanelSection {
            id: "progress".into(),
            agent: "root".into(),
            title: name.into(),
            ..Default::default()
        }],
        ..Default::default()
    })
}

fn toggle_panel(app: &mut App) {
    use crossterm::event::{Event, KeyCode, KeyEvent};
    assert_eq!(
        app.event(Event::Key(KeyEvent::new(
            KeyCode::Char('g'),
            KeyModifiers::CONTROL
        ))),
        Action::None,
    );
}

#[test]
fn a_hidden_panel_keeps_the_latest_update_without_repainting() {
    let mut app = app();
    let mut terminal = Terminal::new(TestBackend::new(136, 24)).unwrap();
    draw(&mut app, &mut terminal);
    let composer = app.map.composer;
    app.replace_panel(panel("Old progress"));
    app.replace_panel(panel("Current progress"));
    assert!(!app.dirty, "hidden updates must not schedule frames");
    toggle_panel(&mut app);
    assert!(app.dirty);
    let shown = draw(&mut app, &mut terminal);
    assert!(shown.contains("Current progress") && !shown.contains("Old progress"));
    assert!(app.map.composer.width < composer.width);
    assert_eq!(app.map.sidebar.width, 44);
    assert_eq!(app.map.sidebar.bottom(), app.map.pill.y);
    assert_eq!(app.map.composer.right(), app.map.sidebar.x);
    assert!(!app.dirty);
    app.replace_panel(panel("Updated while shown"));
    assert!(app.dirty);
    assert!(draw(&mut app, &mut terminal).contains("Updated while shown"));
    toggle_panel(&mut app);
    assert!(!draw(&mut app, &mut terminal).contains("Updated while shown"));
    assert_eq!(app.map.composer, composer);
}

#[test]
fn a_narrow_panel_overlays_only_the_transcript_and_dismisses_without_editing() {
    use crossterm::event::{Event, KeyCode};
    let mut app = app();
    let mut terminal = Terminal::new(TestBackend::new(70, 24)).unwrap();
    app.load(&[assistant("Conversation")], 0);
    app.composer.paste("keep this draft");
    draw(&mut app, &mut terminal);
    let (transcript, composer) = (app.map.transcript, app.map.composer);
    app.event(key(KeyCode::Tab));
    app.event(key(KeyCode::Char('/')));
    app.event(key(KeyCode::Char('o')));
    app.event(key(KeyCode::Enter));
    let first = app.selection.unwrap().anchor;
    toggle_panel(&mut app);
    let shown = draw(&mut app, &mut terminal);
    assert!(shown.contains("keep this draft"));
    assert!(app.panel_overlay);
    assert_eq!(
        (app.map.transcript, app.map.composer),
        (transcript, composer)
    );
    assert!(app.map.sidebar.bottom() <= composer.y);
    app.event(key(KeyCode::Esc));
    assert!(!app.panel_open && !app.panel_overlay);
    app.event(key(KeyCode::Char('n')));
    assert!(app.selection.unwrap().anchor.col > first.col);
    assert_eq!(app.composer.text(), "keep this draft");
    app.event(key(KeyCode::Esc));
    toggle_panel(&mut app);
    draw(&mut app, &mut terminal);
    app.event(Event::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: composer.x,
        row: composer.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(!app.panel_open);
    assert_eq!(app.composer.text(), "keep this draft");
    app.composer.clear();
    app.composer.paste(":pan");
    app.event(key(KeyCode::Tab));
    assert_eq!(app.composer.text(), ":panel");
    app.event(key(KeyCode::Enter));
    assert!(app.panel_open && app.composer.is_empty());
}

#[test]
fn opening_a_wide_panel_preserves_transcript_selection_and_does_not_follow_the_tail() {
    use crate::app::{Pos, Selection};
    use crossterm::event::{Event, KeyCode, KeyEvent};
    let mut app = app();
    let mut terminal = Terminal::new(TestBackend::new(136, 24)).unwrap();
    let paragraph = format!(
        "{} preserve this selection {}",
        "first ".repeat(14),
        "last ".repeat(25)
    );
    let entries: Vec<_> = (0..35).map(|_| assistant(&paragraph)).collect();
    app.load(&entries, 0);
    draw(&mut app, &mut terminal);
    app.scroll = Scroll::At(6, 1);
    let row = app
        .layout(6)
        .rows
        .iter()
        .position(|row| crate::wrap::text(&row.line).contains("preserve this selection"))
        .unwrap();
    let text = crate::wrap::text(&app.layout(6).rows[row].line);
    let col = text.find("preserve this selection").unwrap();
    app.selection = Some(Selection {
        anchor: Pos { block: 6, row, col },
        head: Pos {
            block: 6,
            row,
            col: col + "preserve this selection".len() - 1,
        },
    });
    assert_eq!(app.selected_text(), "preserve this selection");
    app.composer.paste("draft");
    toggle_panel(&mut app);
    draw(&mut app, &mut terminal);
    assert_eq!(app.selected_text(), "preserve this selection");
    assert!(matches!(app.scroll, Scroll::At(6, _)));
    let scroll = app.scroll;
    app.event(Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::ALT)));
    app.event(Event::Mouse(MouseEvent {
        kind: MouseEventKind::ScrollDown,
        column: app.map.sidebar.x + 1,
        row: app.map.sidebar.y + 1,
        modifiers: KeyModifiers::NONE,
    }));
    assert_eq!(
        app.scroll, scroll,
        "panel scrolling must not move the transcript"
    );
    assert_eq!(app.selected_text(), "preserve this selection");
    assert_eq!(app.composer.text(), "draft");
    toggle_panel(&mut app);
    draw(&mut app, &mut terminal);
    assert!(matches!(app.scroll, Scroll::At(6, _)));
    assert_eq!(app.selected_text(), "preserve this selection");
}

#[test]
fn panel_reflow_near_the_end_does_not_resume_following_output() {
    let mut app = app();
    let mut terminal = Terminal::new(TestBackend::new(136, 24)).unwrap();
    let entries: Vec<_> = (0..20).map(|_| assistant("a short paragraph")).collect();
    app.load(&entries, 0);
    app.scroll = Scroll::At(16, 1);
    toggle_panel(&mut app);
    draw(&mut app, &mut terminal);
    assert_eq!(app.scroll, Scroll::At(16, 1));
    toggle_panel(&mut app);
    draw(&mut app, &mut terminal);
    assert_eq!(app.scroll, Scroll::At(16, 1));
    app.scroll_by(1);
    assert_eq!(
        app.scroll,
        Scroll::Tail,
        "scrolling down can still follow the tail"
    );
}

#[test]
fn panel_scrolls_independently_at_the_pointer_or_on_alt_keys() {
    use crossterm::event::{Event, KeyCode, KeyEvent};
    let mut app = app();
    let mut terminal = Terminal::new(TestBackend::new(136, 24)).unwrap();
    let sections = (0..28)
        .map(|i| pb::PanelSection {
            id: i.to_string(),
            title: format!("fixture section {i:02}"),
            ..Default::default()
        })
        .collect();
    app.replace_panel(std::sync::Arc::new(pb::Panel {
        sections,
        ..Default::default()
    }));
    toggle_panel(&mut app);
    let start = draw(&mut app, &mut terminal);
    assert!(start.contains("fixture section 00") && !start.contains("fixture section 27"));
    app.event(Event::Mouse(MouseEvent {
        kind: MouseEventKind::ScrollDown,
        column: app.map.sidebar.x + 1,
        row: app.map.sidebar.y + 1,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(!draw(&mut app, &mut terminal).contains("fixture section 00"));
    app.event(Event::Key(KeyEvent::new(KeyCode::End, KeyModifiers::ALT)));
    assert!(draw(&mut app, &mut terminal).contains("fixture section 27"));
    app.event(Event::Key(KeyEvent::new(KeyCode::Home, KeyModifiers::ALT)));
    assert!(draw(&mut app, &mut terminal).contains("fixture section 00"));
    assert_eq!(app.scroll, Scroll::Tail);
}

#[test]
fn recovery_replaces_the_panel_before_acknowledging_an_empty_snapshot() {
    let mut app = app();
    let mut terminal = Terminal::new(TestBackend::new(136, 24)).unwrap();
    let (tx, mut rx) = tokio::sync::watch::channel(panel("Old source panel"));
    app.replace_panel(rx.borrow_and_update().clone());
    toggle_panel(&mut app);
    assert!(draw(&mut app, &mut terminal).contains("Old source panel"));
    let (applied, mut done) = tokio::sync::oneshot::channel();
    let recovery = bruh_tui::link::Recovery {
        switch_from: Some("/sessions/source.jsonl".into()),
        switched_to: None,
        reloaded: false,
        items: vec![],
        human_turns: 0,
        status: pb::AgentStatus::default(),
        context_files: vec![],
        context_measured: true,
        running_turn: None,
        streaming_text: String::new(),
        streaming_reasoning: String::new(),
        title: None,
        title_revision: 0,
        applied: Some(applied),
        reconnected: None,
        earlier: None,
    };
    tx.send_replace(Default::default());
    crate::apply_recovery(
        &mut app, &mut None, &mut None, recovery, None, &mut rx, &mut None,
    );
    assert_eq!(done.try_recv(), Ok(()));
    assert!(!rx.has_changed().unwrap());
    assert!(app.panel_open && app.dirty);
    assert!(!draw(&mut app, &mut terminal).contains("Old source panel"));
}

#[tokio::test]
async fn live_provider_model_and_effort_changes_are_saved_once() {
    use std::sync::{Arc, Mutex};

    use bruh_core::action::Settings;
    use bruh_tui::link::{Change, News};

    let records = Arc::new(Mutex::new(Vec::new()));
    let mut preferences = crate::Preferences {
        current: Some(Settings {
            provider: ProviderId::new("mock", "personal"),
            model: "model-1".into(),
            effort: None,
        }),
        saves: bruh_tui::selection::Saves::new(Some(Arc::new({
            let records = records.clone();
            move |provider, model, effort| {
                records.lock().unwrap().push(Settings {
                    provider: provider.clone(),
                    model: model.to_owned(),
                    effort: effort.map(str::to_owned),
                });
                Ok(())
            }
        }))),
    };
    let mut app = app();
    for (provider, model, effort) in [
        ("personal", "model-1", ""),
        ("work", "model-2", ""),
        ("work", "model-2", "high"),
        ("work", "model-2", "high"),
    ] {
        let status = pb::AgentStatus {
            provider: pb::ProviderIdentity {
                r#type: "mock".into(),
                name: provider.into(),
                ..Default::default()
            }
            .into(),
            model: model.into(),
            effort: effort.into(),
            ..Default::default()
        };
        preferences.news(
            &mut app,
            News::Root(Change::Status(Box::new(status))),
            Default::default,
        );
    }
    assert!(preferences.saves.finish().await.is_empty());
    assert_eq!(
        *records.lock().unwrap(),
        [
            Settings {
                provider: ProviderId::new("mock", "work"),
                model: "model-2".into(),
                effort: None,
            },
            Settings {
                provider: ProviderId::new("mock", "work"),
                model: "model-2".into(),
                effort: Some("high".into()),
            },
        ]
    );
}

#[test]
fn an_empty_session_says_where_the_keys_are() {
    let mut app = app();
    app.load(&[], 0);
    let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
    let shown = draw(&mut app, &mut terminal);
    assert!(shown.contains("F1 keys"), "{shown}");
}

#[test]
fn empty_conversation_names_the_live_model_and_effort_even_after_setup() {
    let mut app = app();
    app.load(&[], 0);
    let mut terminal = Terminal::new(TestBackend::new(60, 16)).unwrap();
    app.opening = true;
    let opening = draw(&mut app, &mut terminal);
    assert!(opening.contains("opening the session…"));
    assert!(!opening.contains("Reasoning"));
    app.opening = false;
    let shown = draw(&mut app, &mut terminal);
    assert!(shown.contains("Model  mock-1"), "{shown}");
    assert!(shown.contains("Reasoning  default"), "{shown}");
    assert!(shown.contains("Ctrl-P model"), "{shown}");

    let mut status = app.root_status();
    status.model = "example-large-instruct-v1".into();
    status.effort = "high".into();
    app.status_update(&status, true);
    app.message = Some("First session".into());
    app.setup_greeting = app.message.clone();
    let shown = draw(&mut app, &mut terminal);
    assert!(shown.contains("First session"), "{shown}");
    assert!(
        shown.contains("Model  example-large-instruct-v1"),
        "{shown}"
    );
    assert!(shown.contains("Reasoning  high"), "{shown}");

    let mut narrow = Terminal::new(TestBackend::new(30, 16)).unwrap();
    let shown = draw(&mut app, &mut narrow);
    assert!(
        shown.contains("Ctrl-P model") && shown.contains("F1 keys"),
        "{shown}"
    );

    for height in [7, 9] {
        let mut short = Terminal::new(TestBackend::new(40, height)).unwrap();
        let shown = draw(&mut app, &mut short);
        assert!(
            shown.contains("Model  example-large-instruct-v1"),
            "{shown}"
        );
        assert!(shown.contains("Reasoning  high"), "{shown}");
        if height == 9 {
            assert!(
                shown.contains("Ctrl-P model") && shown.contains("F1 keys"),
                "{shown}"
            );
        }
    }
    let mut small = Terminal::new(TestBackend::new(20, 12)).unwrap();
    let shown = draw(&mut app, &mut small);
    assert!(shown.contains("Model  example-larg…"), "{shown}");
    assert!(shown.contains("Reasoning  high"), "{shown}");
    assert!(shown.contains("F1 keys"), "{shown}");
}

#[test]
fn narrow_status_keeps_the_phase_and_prioritizes_model_over_provider() {
    let mut app = app();
    app.load(&[user("hello")], 1);
    app.status.provider = ProviderId::new("example-provider", "local");
    app.status.model = "example-large-instruct-v1".into();
    app.status.effort = "high".into();
    app.status.window = Some(200_000);
    app.status.phase = pb::Phase::PHASE_AWAITING_PROVIDER;
    let mut terminal = Terminal::new(TestBackend::new(60, 16)).unwrap();
    let shown = draw(&mut app, &mut terminal);
    let bar = shown.lines().last().unwrap();
    assert!(
        bar.contains(" thinking  example-large-instruct-v1 · high"),
        "{bar}"
    );
    assert!(bar.contains("0/200k 0%"), "{bar}");
    for (width, model, totals) in [
        (64, "example-large-instruct-v1", true),
        (48, "…-large-instruct-v1", false),
    ] {
        let mut resized = Terminal::new(TestBackend::new(width, 16)).unwrap();
        let shown = draw(&mut app, &mut resized);
        let bar = shown.lines().last().unwrap();
        assert!(bar.contains(&format!("{model} · high")), "{bar}");
        assert_eq!(bar.contains("0↑ 0↓"), totals, "{bar}");
        assert!(!bar.contains("example-provider"), "{bar}");
    }
    app.message = Some("n/N next/previous · Esc close".into());
    let shown = draw(&mut app, &mut terminal);
    let bar = shown.lines().last().unwrap();
    assert!(
        bar.contains(" thinking ") && bar.contains("n/N next/previous · Esc close"),
        "{bar}"
    );
    let mut tiny = Terminal::new(TestBackend::new(40, 16)).unwrap();
    let shown = draw(&mut app, &mut tiny);
    let bar = shown.lines().last().unwrap();
    assert!(
        bar.contains(" thinking ") && bar.contains("n/N next"),
        "{bar}"
    );
}

#[test]
fn a_queued_selection_reaches_the_welcome_and_shares_one_marker_on_a_narrow_bar() {
    let mut app = app();
    app.load(&[], 0);
    app.status.phase = pb::Phase::PHASE_AWAITING_PROVIDER;
    app.beside.inbox.desired = pb::DesiredSettings {
        settings: pb::SettingsInfo {
            provider: app.root_status().provider,
            model: "mock-2".into(),
            ..Default::default()
        }
        .into(),
        effort_label: Some("high".into()),
        model_pending: true,
        effort_pending: true,
        ..Default::default()
    }
    .into();
    let mut terminal = Terminal::new(TestBackend::new(40, 16)).unwrap();
    let shown = draw(&mut app, &mut terminal);
    assert!(shown.contains("Model  mock-2 (pending)"), "{shown}");
    assert!(shown.contains("Reasoning  high (pending)"), "{shown}");
    let bar = shown.lines().last().unwrap();
    assert!(bar.contains("mock-2 · high (pending)"), "{bar}");
    let mut desired = app.beside.inbox.desired.as_option().unwrap().clone();
    desired.effort_label = Some("default".into());
    app.load(&[user("hello")], 1);
    app.status.context = Some(100);
    app.status.phase = pb::Phase::PHASE_AWAITING_PROVIDER;
    app.beside.inbox.desired = desired.into();
    let mut short = Terminal::new(TestBackend::new(40, 10)).unwrap();
    let shown = draw(&mut app, &mut short);
    let bar = shown.lines().last().unwrap();
    assert!(bar.contains("mock-2 default (pending)"), "{bar}");

    app.beside.plugins.push(pb::PluginStatusInfo {
        label: "goal".into(),
        state: pb::PluginStateKind::Working.into(),
        ..Default::default()
    });
    let mut goal = Terminal::new(TestBackend::new(48, 10)).unwrap();
    let shown = draw(&mut app, &mut goal);
    let bar = shown.lines().last().unwrap();
    assert!(
        bar.contains("…ck-2 (pending)") && bar.contains("goal working"),
        "{bar}"
    );

    app.beside.plugins.clear();
    app.status.window = Some(200_000);
    app.beside.inbox.desired = pb::DesiredSettings {
        settings: pb::SettingsInfo {
            provider: app.root_status().provider,
            model: "mock-1".into(),
            ..Default::default()
        }
        .into(),
        effort_label: Some("high".into()),
        effort_pending: true,
        ..Default::default()
    }
    .into();
    let shown = draw(&mut app, &mut short);
    let bar = shown.lines().last().unwrap();
    assert!(
        bar.contains("high (pending)") && !bar.contains("mock-1 (pending)"),
        "{bar}"
    );
}

#[test]
fn resizing_clears_a_selection_on_a_reflowed_table_row() {
    use crate::app::{Pos, Selection};

    let mut app = app();
    app.load(
        &[assistant(
            "| Name | Value |\n| --- | --- |\n| alpha | beta |\n",
        )],
        0,
    );
    app.resize(70);
    let row = app
        .layout(0)
        .rows
        .iter()
        .position(|row| crate::wrap::text(&row.line).starts_with("alpha"))
        .unwrap();
    // The endpoint in the wide row's padding falls inside `│` at 50 columns.
    app.selection = Some(Selection {
        anchor: Pos {
            block: 0,
            row,
            col: 0,
        },
        head: Pos {
            block: 0,
            row,
            col: 23,
        },
    });
    assert_eq!(app.selected_text().trim_end(), "alpha");
    app.resize(50);
    assert!(app.selection.is_none());
}

#[test]
fn unchanged_mouse_hover_preserves_a_pending_panel_redraw() {
    use crossterm::event::Event;

    let mut app = app();
    let mut terminal = Terminal::new(TestBackend::new(136, 24)).unwrap();
    toggle_panel(&mut app);
    draw(&mut app, &mut terminal);
    let moved = MouseEvent {
        kind: MouseEventKind::Moved,
        column: app.map.composer.x,
        row: app.map.composer.y,
        modifiers: KeyModifiers::NONE,
    };
    app.event(Event::Mouse(moved));
    assert!(!app.dirty);
    app.replace_panel(panel("Pending panel update"));
    app.event(Event::Mouse(moved));
    assert!(app.dirty);
    assert!(draw(&mut app, &mut terminal).contains("Pending panel update"));
}

#[test]
fn dragging_below_the_tail_schedules_a_frame_on_each_tick() {
    use crossterm::event::Event;

    let mut app = app();
    app.load(&[assistant("select to the end")], 0);
    let mut terminal = Terminal::new(TestBackend::new(70, 24)).unwrap();
    let shown = draw(&mut app, &mut terminal);
    let row = shown
        .lines()
        .position(|line| line.contains("select to the end"))
        .unwrap() as u16;
    let column = app.map.content_x;
    app.event(Event::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column,
        row,
        modifiers: KeyModifiers::NONE,
    }));
    app.event(Event::Mouse(MouseEvent {
        kind: MouseEventKind::Drag(MouseButton::Left),
        column,
        row: app.map.transcript.bottom(),
        modifiers: KeyModifiers::NONE,
    }));
    draw(&mut app, &mut terminal);
    assert_eq!(app.autoscroll, 1);
    assert!(!app.dirty);
    app.autoscroll_tick();
    assert_eq!(app.scroll, Scroll::Tail);
    assert!(app.dirty, "the next paint must advance the tick deadline");
}

#[test]
fn a_horizontal_drag_on_row_zero_survives_an_autoscroll_tick() {
    let mut app = app();
    app.load(&vec![assistant("first second third"); 40], 0);
    let mut terminal = Terminal::new(TestBackend::new(60, 16)).unwrap();
    draw(&mut app, &mut terminal);
    app.scroll = Scroll::At(10, 1);
    let shown = draw(&mut app, &mut terminal);
    let x = shown.lines().next().unwrap().find("first").unwrap() as u16;
    let mouse = |kind, column| MouseEvent {
        kind,
        column,
        row: 0,
        modifiers: KeyModifiers::NONE,
    };
    let left = MouseButton::Left;
    app.mouse(mouse(MouseEventKind::Down(left), x + 6));
    app.mouse(mouse(MouseEventKind::Drag(left), x + 11));
    app.autoscroll_tick();
    assert_eq!(
        app.mouse(mouse(MouseEventKind::Up(left), x + 11)),
        Action::Copy("second".into())
    );
}

#[test]
fn dragging_to_the_first_screen_row_scrolls_up_and_extends_the_selection() {
    use crossterm::event::Event;

    let mut app = app();
    let items: Vec<_> = (0..40).map(|i| assistant(&format!("line {i}"))).collect();
    app.load(&items, 0);
    let mut terminal = Terminal::new(TestBackend::new(60, 16)).unwrap();
    draw(&mut app, &mut terminal);
    let old_top = app.top;
    let top = app.map.transcript.y;
    assert_eq!(top, 0);
    let column = app.map.content_x;
    app.event(Event::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column,
        row: top + 3,
        modifiers: KeyModifiers::NONE,
    }));
    app.event(Event::Mouse(MouseEvent {
        kind: MouseEventKind::Drag(MouseButton::Left),
        column,
        row: top,
        modifiers: KeyModifiers::NONE,
    }));
    assert_eq!(app.autoscroll, -1);
    app.autoscroll_tick();
    assert!(app.top < old_top);
    let head = app.selection.unwrap().head;
    assert_eq!((head.block, head.row), app.top);
}

#[test]
fn transcript_big_g_keeps_following_the_tail_of_a_tall_last_block() {
    use crossterm::event::KeyCode;

    let mut app = app();
    let last = format!("tail start\n\n{}tail finish", "middle\n\n".repeat(20));
    app.load(&[assistant("first block"), assistant(&last)], 0);
    let mut terminal = Terminal::new(TestBackend::new(60, 16)).unwrap();
    draw(&mut app, &mut terminal);
    app.event(key(KeyCode::Tab));
    app.event(key(KeyCode::Char('g')));
    assert!(draw(&mut app, &mut terminal).contains("first block"));

    app.event(key(KeyCode::Char('G')));
    assert_eq!(app.focused, Some(1));
    assert_eq!(app.scroll, Scroll::Tail);
    let shown = draw(&mut app, &mut terminal);
    assert!(shown.contains("tail finish") && !shown.contains("tail start"));
    app.text_delta("new tail output");
    assert!(draw(&mut app, &mut terminal).contains("new tail output"));
}

#[test]
fn focusing_the_last_block_from_an_empty_composer_shows_the_full_tail() {
    use crossterm::event::KeyCode;

    let mut app = app();
    let items: Vec<_> = (0..40).map(|i| assistant(&format!("line {i}"))).collect();
    app.load(&items, 0);
    app.jump_top();
    let mut terminal = Terminal::new(TestBackend::new(60, 16)).unwrap();
    draw(&mut app, &mut terminal);

    app.event(key(KeyCode::Up));
    assert_eq!(app.focused, Some(39));
    assert_eq!(app.scroll, Scroll::Tail);
    let shown = draw(&mut app, &mut terminal);
    assert!(shown.contains("line 38") && shown.contains("line 39"));
}

#[tokio::test]
async fn dictation_fills_the_composer_and_enter_sends_what_was_said() {
    use crossterm::event::{KeyCode, KeyEvent};
    let mut app = app();
    app.load(&[], 0);
    // Without a speech engine, Ctrl-Space says so and leaves the draft alone.
    app.event(crossterm::event::Event::Key(KeyEvent::new(
        KeyCode::Char(' '),
        KeyModifiers::CONTROL,
    )));
    assert!(app.dictation.is_none());
    assert_eq!(
        app.message.as_deref(),
        Some("dictation is not available in this terminal")
    );

    app.composer.insert("Bitte ");
    let (session, far) = bruh_speech::Dictation::channel();
    app.dictation = Some(bruh_tui::dictation::Dictating::with(
        session,
        None,
        &app.composer,
    ));
    let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
    let shown = draw(&mut app, &mut terminal);
    assert!(shown.contains("listening"), "{shown}");

    far.events
        .send(bruh_speech::Event::Text(bruh_speech::Text {
            committed: "teste".into(),
            tentative: "das".into(),
        }))
        .unwrap();
    let news = app.dictation.as_mut().unwrap().next().await;
    assert_eq!(app.dictation_news(news), Action::None);
    assert_eq!(app.composer.text(), "Bitte teste das");
    draw(&mut app, &mut terminal);
    let buffer = terminal.backend().buffer();
    let (y, x) = (0..buffer.area.height)
        .find_map(|y| {
            let row: String = (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect();
            row.find("teste das").map(|x| (y, x as u16))
        })
        .expect("dictated words on screen");
    assert_ne!(
        buffer[(x, y)].fg,
        crate::theme::DIM,
        "settled words are not dim"
    );
    assert_eq!(
        buffer[(x + 6, y)].fg,
        crate::theme::DIM,
        "tentative words are"
    );

    // Typed keys do not edit beneath the dictation; Enter stops and sends.
    app.event(key(KeyCode::Char('x')));
    app.event(key(KeyCode::Enter));
    assert!(app.dictation.as_ref().unwrap().send);
    far.events
        .send(bruh_speech::Event::Done("teste das.".into()))
        .unwrap();
    let news = app.dictation.as_mut().unwrap().next().await;
    assert_eq!(
        app.dictation_news(news),
        Action::Submit("Bitte teste das.".into())
    );
    assert!(app.dictation.is_none());
}

#[test]
fn ctrl_enter_is_a_new_line() {
    use crossterm::event::{KeyCode, KeyEvent};
    let mut app = app();
    app.load(&[], 0);
    app.composer.insert("one");
    let action = app.event(crossterm::event::Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::CONTROL,
    )));
    assert_eq!(action, Action::None);
    assert_eq!(app.composer.text(), "one\n");
}

#[tokio::test]
async fn ctrl_c_takes_the_dictated_words_back_and_esc_keeps_them() {
    use crossterm::event::{KeyCode, KeyEvent};
    let ctrl =
        |c| crossterm::event::Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
    for (stop, kept) in [(ctrl('c'), ""), (key(KeyCode::Esc), "Hallo")] {
        let mut app = app();
        app.load(&[], 0);
        let (session, far) = bruh_speech::Dictation::channel();
        app.dictation = Some(bruh_tui::dictation::Dictating::with(
            session,
            None,
            &app.composer,
        ));
        far.events
            .send(bruh_speech::Event::Text(bruh_speech::Text {
                committed: "Hallo".into(),
                tentative: String::new(),
            }))
            .unwrap();
        let news = app.dictation.as_mut().unwrap().next().await;
        app.dictation_news(news);
        // A paste would land inside the dictated words.
        app.event(crossterm::event::Event::Paste("x".into()));
        assert_eq!(app.composer.text(), "Hallo");
        assert_eq!(app.event(stop), Action::None, "the turn is not stopped");
        if kept.is_empty() {
            assert!(app.dictation.is_none());
        } else {
            assert!(app.dictation.as_ref().unwrap().finishing);
            far.events
                .send(bruh_speech::Event::Done("Hallo".into()))
                .unwrap();
            let news = app.dictation.as_mut().unwrap().next().await;
            assert_eq!(app.dictation_news(news), Action::None, "Esc does not send");
        }
        assert_eq!(app.composer.text(), kept);
    }
}

#[test]
fn the_composer_edits_and_recalls_as_the_inline_terminal_does() {
    use crossterm::event::{Event, KeyCode, KeyEvent};
    let ctrl = |c| Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
    let mut app = app();
    app.composer.paste("first");
    assert_eq!(
        app.event(key(KeyCode::Enter)),
        Action::Submit("first".into())
    );
    app.composer.paste(":pwd");
    app.event(key(KeyCode::Enter));

    // Up recalls what was sent, Down returns to the draft.
    app.composer.paste("draft");
    app.event(key(KeyCode::Up));
    assert_eq!(app.composer.text(), ":pwd");
    app.event(key(KeyCode::Up));
    assert_eq!(app.composer.text(), "first");
    app.event(key(KeyCode::Down));
    app.event(key(KeyCode::Down));
    assert_eq!(app.composer.text(), "draft");

    // A wheel without mouse reporting arrives as arrows, and recalls nothing.
    app.mouse = false;
    app.event(key(KeyCode::Up));
    assert_eq!(app.composer.text(), "draft");
    app.mouse = true;

    // Ctrl-D does not throw a draft away, Ctrl-H is Backspace, Ctrl-U
    // deletes up to the caret.
    assert_eq!(app.event(ctrl('d')), Action::None);
    app.event(ctrl('h'));
    assert_eq!(app.composer.text(), "draf");
    app.event(key(KeyCode::Left));
    app.event(ctrl('u'));
    assert_eq!(app.composer.text(), "f");

    // Esc leaves the command line.
    app.composer.clear();
    app.composer.paste(":mc");
    app.event(key(KeyCode::Esc));
    assert!(app.composer.is_empty());
    assert_eq!(app.event(ctrl('d')), Action::Quit);
}

#[test]
fn a_panel_that_opens_during_a_drag_ends_it() {
    let mut app = app();
    app.load(&[assistant("some text to select")], 0);
    app.autoscroll = 1;
    app.open_overlay(Box::new(bruh_tui::overlays::Help::open(Vec::new())));
    assert_eq!(app.autoscroll, 0);
}

#[test]
fn what_was_sent_is_recalled_in_its_own_session() {
    use crossterm::event::KeyCode;
    use std::path::Path;
    let (first, second) = (Path::new("/s/first.jsonl"), Path::new("/s/second.jsonl"));
    let switch = |from: &Path| bruh_tui::link::Recovery {
        switch_from: Some(from.into()),
        switched_to: None,
        reloaded: false,
        items: vec![],
        human_turns: 0,
        status: pb::AgentStatus::default(),
        context_files: vec![],
        context_measured: true,
        running_turn: None,
        streaming_text: String::new(),
        streaming_reasoning: String::new(),
        title: None,
        title_revision: 0,
        applied: None,
        reconnected: None,
        earlier: None,
    };
    let mut app = app();
    app.setup_greeting = Some("First session".into());
    app.overlay_step(bruh_tui::overlays::Step::Setup {
        action: 1,
        greeting: "First session selected".into(),
    });
    app.composer.paste("only here");
    app.event(key(KeyCode::Enter));
    app.recover(&switch(first), Some(second));
    assert!(app.setup_greeting.is_none());
    // The second session can reuse the first session's action ID.
    app.status_update(
        &pb::AgentStatus {
            action_finished: pb::ActionFinishedUpdate {
                action: pb::PendingActionInfo {
                    id: 1,
                    ..Default::default()
                }
                .into(),
                result: Some(
                    pb::__buffa::oneof::action_finished_update::Result::Selection(
                        Default::default(),
                    ),
                ),
                ..Default::default()
            }
            .into(),
            ..Default::default()
        },
        true,
    );
    assert!(app.setup_greeting.is_none());
    app.event(key(KeyCode::Up));
    assert!(app.composer.is_empty());
    app.recover(&switch(second), Some(first));
    app.event(key(KeyCode::Up));
    assert_eq!(app.composer.text(), "only here");
}

#[test]
fn only_a_failed_turn_asks_whether_its_provider_wants_a_login() {
    use bruh_tui::link::{Change, News};
    use pb::turn_ended::Reason;
    for (error, reason, due) in [
        ("401 Unauthorized", Reason::default(), true),
        ("", Reason::default(), false),
        ("interrupted", Reason::REASON_STOPPED, false),
    ] {
        let mut app = app();
        app.load(&[user("hello")], 1);
        app.news(News::Started(1), Default::default);
        let ended = pb::TurnEnded {
            error: error.into(),
            reason: reason.into(),
            ..Default::default()
        };
        app.news(
            News::Root(Change::TurnEnded(Box::new(ended))),
            Default::default,
        );
        assert_eq!(app.sign_in_due, due, "{error:?}");
    }
}

#[test]
fn what_goes_on_beside_the_conversation_is_on_screen() {
    let message = |text: &str| pb::PendingInputItem {
        kind: Some(pb::__buffa::oneof::pending_input_item::Kind::Message(
            text.into(),
        )),
        ..Default::default()
    };
    let agent = |name: &str, state: pb::AgentState| pb::AgentStatus {
        name: name.into(),
        state: state.into(),
        ..Default::default()
    };
    let mut app = app();
    app.load(&[user("hello")], 1);
    app.beside = crate::app::Beside {
        agents: vec![
            agent("lead", pb::AgentState::AGENT_STATE_RUNNING),
            agent("tests", pb::AgentState::AGENT_STATE_IDLE),
        ],
        tasks: pb::TaskTally {
            running: 2,
            ready: 1,
            ..Default::default()
        },
        computer: Some(pb::ExecutionTarget {
            computer: "devbox".into(),
            cwd: "/srv".into(),
            connection: pb::execution_target::Connection::CONNECTION_CONNECTED.into(),
            ..Default::default()
        }),
        inbox: pb::InboxSnapshot {
            pending: ["one", "two", "three", "four", "five"].map(message).into(),
            desired: pb::DesiredSettings {
                settings: pb::SettingsInfo {
                    provider: pb::ProviderIdentity {
                        r#type: "mock".into(),
                        name: "default".into(),
                        ..Default::default()
                    }
                    .into(),
                    model: "mock-2".into(),
                    ..Default::default()
                }
                .into(),
                effort_label: Some("high".into()),
                model_pending: true,
                ..Default::default()
            }
            .into(),
            ..Default::default()
        },
        plugins: vec![pb::PluginStatusInfo {
            label: "goal".into(),
            state: pb::PluginStateKind::Paused.into(),
            ..Default::default()
        }],
        commands: vec!["goal".into()],
    };
    assert!(app.ticking(), "an agent at work moves");
    let mut terminal = Terminal::new(TestBackend::new(140, 30)).unwrap();
    let shown = draw(&mut app, &mut terminal);
    for text in [
        "lead  awaiting provider",
        "⇢ one",
        "⇢ three",
        "⇢ +2 more queued",
        "tests",
        "2 bg",
        "1 ready",
        "goal paused",
        "⌁devbox:/srv",
        "mock-2 (pending) · high",
    ] {
        assert!(shown.contains(text), "{text}:\n{shown}");
    }
    // A message takes their room until the next key.
    app.message = Some("said".into());
    let shown = draw(&mut app, &mut terminal);
    assert!(shown.contains("said") && !shown.contains("2 bg"), "{shown}");
    app.event(key(crossterm::event::KeyCode::Left));
    assert!(draw(&mut app, &mut terminal).contains("2 bg"));
    // On a narrow one they give way to the state and the model.
    let mut terminal = Terminal::new(TestBackend::new(60, 30)).unwrap();
    let shown = draw(&mut app, &mut terminal);
    let bar = shown.lines().last().unwrap();
    assert!(
        bar.contains(" idle ") && bar.contains("mock-2 (pending)"),
        "{bar}"
    );
    assert!(
        bar.contains("goal paused") && !bar.contains("lead"),
        "{bar}"
    );
    app.beside.plugins.clear();
    let shown = draw(&mut app, &mut terminal);
    let bar = shown.lines().last().unwrap();
    assert!(bar.contains("2 bg") && !bar.contains("lead"), "{bar}");
    // A short screen keeps the conversation and the composer.
    let mut terminal = Terminal::new(TestBackend::new(140, 11)).unwrap();
    let shown = draw(&mut app, &mut terminal);
    assert!(shown.contains("hello") && shown.contains("Message bruh"));
    assert!(!shown.contains("⇢"), "{shown}");
}

#[test]
fn a_lost_connection_says_so_until_it_is_back() {
    use bruh_tui::link::ConnectionState;
    use crossterm::event::KeyCode;
    let now = std::time::Instant::now();
    let mut app = app();
    app.load(&[user("hello")], 1);
    app.running_turn = Some(1);
    app.turn_started = Some(now);
    app.connection_changed(ConnectionState::Reconnecting {
        error: "daemon not running".into(),
        attempts: 1,
        since: now,
        retry_at: Some(now + std::time::Duration::from_secs(9)),
    });
    app.beside.agents = vec![pb::AgentStatus {
        name: "lead".into(),
        state: pb::AgentState::AGENT_STATE_RUNNING.into(),
        ..Default::default()
    }];
    assert!(!app.ticking());
    app.event(key(KeyCode::Char('a')));
    let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
    let shown = draw(&mut app, &mut terminal);
    assert!(shown.contains("⚠ disconnected: daemon not running"));
    assert!(shown.contains(" offline ") && shown.contains("retrying in"));
    assert!(!shown.contains("interrupt"), "{shown}");
    // Nothing moves but the countdown.
    std::thread::sleep(std::time::Duration::from_millis(100));
    let later = draw(&mut app, &mut terminal);
    let agents = |shown: &str| -> Vec<String> {
        let lines = shown.lines().filter(|line| line.contains("lead"));
        lines.map(String::from).collect()
    };
    assert_eq!(agents(&shown).len(), 2, "its row and the bar: {shown}");
    assert_eq!(agents(&shown), agents(&later));
    app.connection_changed(ConnectionState::Connected);
    let shown = draw(&mut app, &mut terminal);
    assert!(!shown.contains(" offline ") && shown.contains("interrupt"));

    // What was found comes after the history, before what is being written.
    app.recover(
        &bruh_tui::link::Recovery {
            switch_from: None,
            switched_to: None,
            reloaded: false,
            items: vec![user("hello")],
            human_turns: 1,
            status: pb::AgentStatus::default(),
            context_files: vec![],
            context_measured: true,
            running_turn: None,
            streaming_text: "writing".into(),
            streaming_reasoning: String::new(),
            title: None,
            title_revision: 0,
            applied: None,
            reconnected: Some(bruh_tui::link::Reconnected {
                error: "gone".into(),
                after: std::time::Duration::from_secs(2),
                reopened: false,
                replaced: false,
            }),
            earlier: None,
        },
        None,
    );
    let shown = draw(&mut app, &mut terminal);
    let at = |text: &str| {
        shown
            .find(text)
            .unwrap_or_else(|| panic!("{text}: {shown}"))
    };
    assert!(at("hello") < at("↻ reconnected to the daemon"));
    assert!(at("the turn that was running ended") < at("writing"));
}

#[test]
fn a_plugin_answers_its_command_and_its_check_is_a_row() {
    use crossterm::event::KeyCode;
    let mut app = app();
    app.load(&[user("hello")], 1);
    app.beside.commands = vec!["goal".into()];
    app.composer.paste(":go");
    app.event(key(KeyCode::Tab));
    assert_eq!(app.composer.text(), ":goal");
    app.composer.paste(" ship it");
    assert_eq!(
        app.event(key(KeyCode::Enter)),
        Action::Plugin(":goal ship it".into())
    );
    app.answered("Goal: ship it\nStatus: working");
    app.news(
        bruh_tui::link::News::Root(bruh_tui::link::Change::Notice(Box::new(pb::Notice {
            text: "goal check: two requirements left".into(),
            stop_evaluated: pb::StopEvaluation {
                source: "goal".into(),
                outcome: pb::StopOutcomeKind::Continued.into(),
                message: "two requirements left".into(),
                ..Default::default()
            }
            .into(),
            ..Default::default()
        }))),
        Default::default,
    );
    let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
    let shown = draw(&mut app, &mut terminal);
    assert!(shown.contains("Status: working"), "{shown}");
    assert!(
        shown.contains("↻ goal check: two requirements left"),
        "{shown}"
    );
}

#[test]
fn a_rejected_control_does_not_break_a_successful_stream_or_its_footer() {
    use bruh_tui::link::{Change, News};
    let mut app = app();
    app.text_delta("hel");
    let mut send = |change| app.news(News::Root(change), Default::default);
    send(Change::Notice(Box::new(pb::Notice {
        core_error: true,
        text: "control rejected".into(),
        ..Default::default()
    })));
    send(Change::Entry(Box::new(assistant("hello"))));
    send(Change::TurnEnded(Box::new(pb::TurnEnded {
        reason: pb::turn_ended::Reason::REASON_COMPLETE.into(),
        ..Default::default()
    })));
    let mut terminal = Terminal::new(TestBackend::new(90, 20)).unwrap();
    let shown = draw(&mut app, &mut terminal);
    assert_eq!(shown.matches("hel").count(), 1, "{shown}");
    assert!(
        !shown.contains("Failed") && !shown.contains("control rejected"),
        "{shown}"
    );
}

#[test]
fn a_failed_action_is_a_single_error_even_with_its_display_notice() {
    use bruh_tui::link::{Change, News};
    use pb::__buffa::oneof::action_finished_update::Result as Finished;
    let mut app = app();
    let error = "no directory\nnot found";
    let mut send = |change| app.news(News::Root(change), Default::default);
    send(Change::Notice(Box::new(pb::Notice {
        level: pb::notice::Level::LEVEL_ERROR.into(),
        text: error.into(),
        ..Default::default()
    })));
    send(Change::Status(Box::new(pb::AgentStatus {
        action_finished: pb::ActionFinishedUpdate {
            result: Some(Finished::Error(error.into())),
            ..Default::default()
        }
        .into(),
        ..Default::default()
    })));
    assert_eq!(app.message.as_deref(), Some("no directory"));
    let log = app.diagnostics.lock().unwrap();
    let (symbol, count, _) = log.tally().unwrap();
    assert_eq!((symbol, count), ("!", 1));
}

#[test]
fn notices_go_to_the_diagnostics_and_errors_are_kept_whole() {
    use bruh_tui::link::{Change, News};
    use crossterm::event::{Event, KeyCode, KeyEvent};
    let mut app = app();
    app.load(&[user("hello")], 1);
    let notice = |app: &mut App, notice| {
        app.news(
            News::Root(Change::Notice(Box::new(notice))),
            Default::default,
        );
    };
    let blocks = app.blocks.len();
    notice(
        &mut app,
        pb::Notice {
            source: Some("automatic_name".into()),
            text: "automatic_name: no title\nsecond line".into(),
            ..Default::default()
        },
    );
    assert_eq!(app.blocks.len(), blocks, "not in the conversation");
    assert!(app.message.is_none());
    notice(
        &mut app,
        pb::Notice {
            source: Some("switch".into()),
            text: "switch: held elsewhere\nby process 7".into(),
            ..Default::default()
        },
    );
    assert_eq!(app.message.as_deref(), Some("held elsewhere"));
    // What a failed attempt wrote is closed off from the next one's.
    app.text_delta("half an ans");
    notice(
        &mut app,
        pb::Notice {
            retry: pb::RetryNotice {
                attempt: 1,
                max_retries: 5,
                error: "529 overloaded".into(),
                reset_output: true,
                ..Default::default()
            }
            .into(),
            ..Default::default()
        },
    );
    app.text_delta("the answer");
    let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
    let shown = draw(&mut app, &mut terminal);
    assert!(shown.contains("partial output above"), "{shown}");
    assert!(!shown.contains("half an ansthe answer"), "{shown}");
    assert!(shown.lines().last().unwrap().contains("! 3"), "{shown}");

    notice(
        &mut app,
        pb::Notice {
            core_error: true,
            text: "first error\nfull details".into(),
            ..Default::default()
        },
    );
    app.news(
        News::Root(Change::TurnEnded(Box::new(pb::TurnEnded {
            error: "final error".into(),
            ..Default::default()
        }))),
        Default::default,
    );
    let shown = draw(&mut app, &mut terminal);
    assert!(
        shown.contains("first error") && shown.contains("Failed"),
        "{shown}"
    );
    assert!(!shown.contains("full details") && !shown.contains("final error"));

    // Ctrl-W deletes a word of a draft, and without one opens the panel.
    let ctrl_w = Event::Key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
    app.composer.paste("draft");
    assert_eq!(app.event(ctrl_w.clone()), Action::None);
    assert!(app.composer.is_empty());
    assert_eq!(
        app.event(ctrl_w),
        Action::Open(crate::commands::Panel::Diagnostics)
    );
    app.open_overlay(Box::new(bruh_tui::overlays::Diagnostics::open(
        app.diagnostics.clone(),
    )));
    let shown = draw(&mut app, &mut terminal);
    for text in [
        "by process 7",
        "second line",
        "529 overloaded",
        "full details",
        "final error",
    ] {
        assert!(shown.contains(text), "{text}: {shown}");
    }
    app.event(key(KeyCode::Esc));
    let shown = draw(&mut app, &mut terminal);
    assert!(shown.lines().last().unwrap().contains("i 5"), "{shown}");
}
