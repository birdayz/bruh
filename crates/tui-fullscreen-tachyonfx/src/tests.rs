//! Rendering to a test backend: what a frame shows, what a selection copies,
//! and that a long transcript lays out only what is on screen.

use bruh_core::provider::ProviderId;
use bruh_proto::pb;
use bruh_tui::Palette;
use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::Terminal;
use ratatui::backend::TestBackend;

use crate::app::{Action, App, Scroll, Seed};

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
    let started = std::time::Instant::now();
    let shown = draw(&mut app, &mut terminal);
    let first_frame = started.elapsed();
    assert!(shown.contains("Answer 9999"), "{shown}");
    assert!(shown.contains("question 9998"), "{shown}");
    let laid_out = app.blocks.iter().filter(|b| b.cached().is_some()).count();
    assert!(laid_out < 20, "laid out {laid_out} blocks");
    assert!(
        first_frame < std::time::Duration::from_millis(500),
        "{first_frame:?}"
    );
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
        crate::commands::help(),
    )));
    let shown = draw(&mut app, &mut terminal);
    assert!(
        shown.contains("Keys") && shown.contains("Ctrl-P"),
        "{shown}"
    );
    // Keys go to the panel, not the composer.
    app.event(key(KeyCode::Char('x')));
    assert!(app.composer.is_empty());
    app.event(key(KeyCode::Esc));
    assert!(app.overlay.is_none());
    assert_eq!(app.focus, crate::app::Focus::Composer);
    let shown = draw(&mut app, &mut terminal);
    assert!(!shown.contains("Ctrl-P"), "{shown}");
}

#[test]
fn a_click_outside_a_panel_closes_it() {
    let mut app = app();
    app.load(&[assistant("text")], 0);
    let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
    app.open_overlay(Box::new(bruh_tui::overlays::Help::open(
        crate::commands::help(),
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
    assert_eq!(
        app.event(Event::Key(KeyEvent::new(
            KeyCode::Char('g'),
            KeyModifiers::CONTROL,
        ))),
        Action::None
    );
    assert!(app.overlay.is_none());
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
    app.composer.home();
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
            app.news(News::Root(Change::Entry(Box::new(entry.clone()))));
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

#[test]
fn an_empty_session_says_where_the_keys_are() {
    let mut app = app();
    app.load(&[], 0);
    let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
    let shown = draw(&mut app, &mut terminal);
    assert!(shown.contains("F1 keys"), "{shown}");
}
