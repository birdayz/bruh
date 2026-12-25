//! The screen rendered to a buffer (iocraft's canvas), driven the way the
//! connection and the terminal drive it: news in, events in, a frame out.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::Result;
use bruh_proto::pb;
use bruh_tui::link::{self, Change, News};
use iocraft::prelude::*;
use tokio::sync::{mpsc, watch};

use crate::model::{Links, Model};

#[derive(Default)]
struct Inbox {
    sent: Mutex<Vec<String>>,
}

impl link::Queue for Inbox {
    fn snapshot(&self) -> pb::InboxSnapshot {
        pb::InboxSnapshot::default()
    }
    fn delivery(&self) -> pb::Delivery {
        pb::Delivery::default()
    }
    fn push_user(&self, text: String) -> Result<()> {
        self.sent.lock().unwrap().push(text);
        Ok(())
    }
    fn push_action(&self, _action: pb::ActionSpec) {}
    fn push_action_for(&self, _generation: u64, _action: pb::ActionSpec) -> Option<u64> {
        None
    }
    fn observe_effort_options(&self, _options: pb::ObservedEffortOptions) {}
    fn is_empty(&self) -> bool {
        true
    }
}

struct Commands;

impl link::CommandSource for Commands {
    fn names(&self) -> Vec<String> {
        Vec::new()
    }
    fn prepare(&self, _line: &str) -> Result<Option<pb::SendResponse>> {
        Ok(None)
    }
    fn statuses(&self) -> Vec<pb::PluginStatusInfo> {
        Vec::new()
    }
    fn subscribe(&self) -> watch::Receiver<u64> {
        watch::channel(0).1
    }
}

struct Tasks(watch::Sender<()>);

impl link::TaskView for Tasks {
    fn tally(&self) -> pb::TaskTally {
        pb::TaskTally::default()
    }
    fn elapsed(&self, _id: u64) -> Option<std::time::Duration> {
        None
    }
    fn list(&self) -> pb::TaskList {
        pb::TaskList::default()
    }
    fn subscribe_tally(&self) -> watch::Receiver<()> {
        self.0.subscribe()
    }
}

fn start(items: Vec<pb::Entry>, inbox: Arc<Inbox>) -> link::Start {
    link::Start {
        items,
        human_turns: 0,
        provider: bruh_core::provider::ProviderId::default_instance("mock"),
        model: "mock-1".into(),
        effort: None,
        cwd: "/work/demo".into(),
        home: Some("/work".into()),
        session_path: None,
        context_files: Vec::new(),
        cost: pb::Cost::default(),
        status: pb::AgentStatus::default(),
        context_measured: false,
        inbox,
        commands: Arc::new(Commands),
        tasks: Arc::new(Tasks(watch::channel(()).0)),
        task_news: mpsc::unbounded_channel().1,
        recoveries: None,
        connection: None,
        daemon: None,
        earlier: None,
    }
}

fn model(items: Vec<pb::Entry>) -> (Model, Arc<Inbox>, link::Elsewhere) {
    let inbox = Arc::new(Inbox::default());
    let start = start(items, inbox.clone());
    let (root, elsewhere) = link::Root::elsewhere();
    let links = Links {
        inbox: start.inbox.clone(),
        commands: start.commands.clone(),
        tasks: start.tasks.clone(),
        connection: None,
        execution_calls: None,
        root: Some(root),
        owned: true,
        daemon: false,
    };
    let (model, _pages) = Model::new(&start, bruh_tui::Palette::default(), links);
    (model, inbox, elsewhere)
}

fn entry(item: bruh_core::Item) -> pb::Entry {
    bruh_web::proto_conv::item_to_entry(&item)
}

/// The screen as text, one line per row.
fn screen(model: &mut Model, width: usize, height: usize) -> Vec<String> {
    let frame = model.frame(width, height);
    let mut element = crate::ui::screen(frame);
    let canvas = element.render(Some(width));
    canvas
        .to_string()
        .lines()
        .map(|line| line.trim_end().to_string())
        .collect()
}

fn key(code: KeyCode) -> TerminalEvent {
    TerminalEvent::Key(KeyEvent::new(KeyEventKind::Press, code))
}

fn ctrl(code: KeyCode) -> TerminalEvent {
    let mut event = KeyEvent::new(KeyEventKind::Press, code);
    event.modifiers = KeyModifiers::CONTROL;
    TerminalEvent::Key(event)
}

fn mouse(kind: MouseEventKind, column: u16, row: u16) -> TerminalEvent {
    TerminalEvent::FullscreenMouse(FullscreenMouseEvent::new(kind, column, row))
}

fn row_of(lines: &[String], needle: &str) -> u16 {
    lines
        .iter()
        .position(|line| line.contains(needle))
        .unwrap_or_else(|| panic!("no {needle:?} in\n{}", lines.join("\n"))) as u16
}

const ANSWER: &str = "Here is a paragraph that is long enough to wrap at least once in a narrow terminal window.\n\n```rust\nfn main() {\n    println!(\"hi\");\n}\n```\n";

#[test]
fn a_streamed_turn_draws_its_question_answer_code_and_footer() {
    let (mut m, _inbox, _root) = model(Vec::new());
    m.news(News::Started(1));
    m.news(News::Root(Change::Entry(Box::new(entry(
        bruh_core::Item::user("show me code"),
    )))));
    for chunk in ANSWER.as_bytes().chunks(7) {
        m.news(News::Root(Change::Delta(Box::new(pb::Delta {
            kind: pb::delta::Kind::KIND_TEXT.into(),
            text: String::from_utf8_lossy(chunk).into_owned(),
            ..Default::default()
        }))));
    }
    let streaming = screen(&mut m, 60, 30).join("\n");
    assert!(streaming.contains("println!"), "{streaming}");
    m.news(News::Root(Change::Entry(Box::new(entry(
        bruh_core::Item::assistant(ANSWER),
    )))));
    m.news(News::Root(Change::TurnEnded(Box::new(pb::TurnEnded {
        reason: pb::turn_ended::Reason::REASON_COMPLETE.into(),
        ..Default::default()
    }))));
    let lines = screen(&mut m, 60, 30);
    let text = lines.join("\n");
    assert!(
        text.contains("▎ show me code"),
        "the question in its panel:\n{text}"
    );
    assert!(
        text.contains("    fn main() {"),
        "code, indented under the prose:\n{text}"
    );
    assert!(text.contains("done ·"), "the turn's footer:\n{text}");
    // The prompt, the status bar and the hint line close the screen.
    assert!(lines.iter().any(|l| l.starts_with("> ")), "{text}");
    assert_eq!(lines.len(), 30);
    // Nothing of the streamed block is left behind twice.
    assert_eq!(text.matches("println!").count(), 1, "{text}");
}

#[test]
fn dragging_over_a_wrapped_paragraph_and_code_copies_logical_text() {
    let (mut m, _inbox, _root) = model(vec![entry(bruh_core::Item::assistant(ANSWER))]);
    let lines = screen(&mut m, 40, 30);
    let top = row_of(&lines, "Here is a paragraph");
    let bottom = row_of(&lines, "    }");
    m.event(mouse(MouseEventKind::Down(MouseButton::Left), 2, top));
    m.event(mouse(MouseEventKind::Drag(MouseButton::Left), 30, bottom));
    m.event(mouse(MouseEventKind::Up(MouseButton::Left), 30, bottom));
    let copied = m.copied.pop().expect("a selection copies on release");
    assert_eq!(
        copied,
        "Here is a paragraph that is long enough to wrap at least once in a narrow terminal window.\n\nfn main() {\n    println!(\"hi\");\n}"
    );
    // Highlighted while it lasts.
    let frame = m.frame(40, 30);
    assert!(
        frame
            .placed
            .iter()
            .any(|p| p.selected.iter().any(Option::is_some))
    );
}

#[test]
fn a_double_click_selects_a_word_and_a_triple_click_its_whole_line() {
    let (mut m, _inbox, _root) = model(vec![entry(bruh_core::Item::assistant(ANSWER))]);
    let lines = screen(&mut m, 40, 30);
    let top = row_of(&lines, "Here is a paragraph");
    let col = lines[top as usize].find("paragraph").unwrap() as u16 + 1;
    for _ in 0..2 {
        m.event(mouse(MouseEventKind::Down(MouseButton::Left), col, top));
        m.event(mouse(MouseEventKind::Up(MouseButton::Left), col, top));
    }
    assert_eq!(m.copied.pop().as_deref(), Some("paragraph"));
    m.event(mouse(MouseEventKind::Down(MouseButton::Left), col, top));
    m.event(mouse(MouseEventKind::Up(MouseButton::Left), col, top));
    assert_eq!(
        m.copied.pop().as_deref(),
        Some(
            "Here is a paragraph that is long enough to wrap at least once in a narrow terminal window."
        )
    );
}

fn script_result() -> Vec<pb::Entry> {
    let call = |name: &str, args: serde_json::Value, error: bool| serde_json::json!({"name": name, "arguments": args.to_string(), "result": if error { "\"boom\"" } else { "\"ok\"" }, "is_error": error, "elapsed_ms": 3});
    let report: bruh_core::tool::CodeExecution = serde_json::from_value(serde_json::json!({
        "language": "typescript",
        "source": "await read('a')",
        "logs": [],
        "calls": [
            call("read", serde_json::json!({"path": "src/lib.rs"}), false),
            call("bash", serde_json::json!({"command": "cargo test"}), true),
            call("read", serde_json::json!({"path": "README.md"}), false),
        ],
    }))
    .unwrap();
    let mut done = bruh_core::tool::Done::ok("{}");
    done.presentation = Some(bruh_core::tool::ToolPresentation::CodeExecution(Box::new(
        report,
    )));
    vec![
        entry(bruh_core::Item::ToolCall {
            id: "s1".into(),
            name: "script".into(),
            args: serde_json::json!({"source": "await read('a')"}).to_string(),
            opaque: None,
        }),
        entry(bruh_core::Item::ToolResult {
            id: "s1".into(),
            output: done.text.clone(),
            is_error: false,
            presentation: done.presentation.clone(),
            output_kind: done.output_kind,
            metadata: done.metadata.clone(),
            synthetic: None,
            elapsed: None,
            images: Vec::new(),
        }),
    ]
}

#[test]
fn a_script_opens_and_closes_in_place_with_its_calls() {
    let (mut m, _inbox, _root) = model(script_result());
    let lines = screen(&mut m, 80, 30);
    let heading = row_of(&lines, "script · 3 calls");
    assert!(
        !lines.join("\n").contains("3 calls · 1 failed"),
        "collapsed: no call list"
    );
    m.event(mouse(MouseEventKind::Down(MouseButton::Left), 6, heading));
    m.event(mouse(MouseEventKind::Up(MouseButton::Left), 6, heading));
    let open = screen(&mut m, 80, 30).join("\n");
    assert!(
        open.contains("README.md") && open.contains("cargo test"),
        "open: every call\n{open}"
    );
    assert!(open.contains("3 calls · 1 failed"), "{open}");
    // From the keyboard too: browse, Enter.
    m.event(key(KeyCode::Tab));
    m.cursor = Some(1);
    m.event(key(KeyCode::Enter));
    let closed = screen(&mut m, 80, 30).join("\n");
    assert!(
        !closed.contains("3 calls · 1 failed"),
        "closed again\n{closed}"
    );
}

fn journal(n: usize) -> Vec<pb::Entry> {
    (0..n)
        .map(|i| {
            entry(if i % 2 == 0 {
                bruh_core::Item::user(format!("question {i}"))
            } else {
                bruh_core::Item::assistant(format!(
                    "Answer {i}, with **bold** and `code`.\n\n- one\n- two"
                ))
            })
        })
        .collect()
}

#[test]
fn a_long_transcript_lays_out_only_what_is_in_view() {
    let items = journal(10_000);
    let (mut m, _inbox, _root) = model(items);
    let started = Instant::now();
    let lines = screen(&mut m, 100, 30);
    let first = started.elapsed();
    assert!(lines.join("\n").contains("Answer 9999"));
    let placed = m.frame(100, 30).placed.len();
    assert!(placed < 20, "{placed} blocks placed");
    // A page up and back: still a handful of blocks laid out.
    m.event(key(KeyCode::PageUp));
    assert!(!m.view.follow);
    let up = screen(&mut m, 100, 30).join("\n");
    assert!(
        !up.contains("Answer 9999") || up.contains("Answer 999"),
        "{up}"
    );
    m.event(key(KeyCode::PageDown));
    m.event(key(KeyCode::PageDown));
    assert!(m.view.follow, "back at the bottom it follows again");
    eprintln!("first frame of 10,000 entries: {first:?}");
}

#[test]
fn scrolled_up_new_output_is_announced_and_end_follows_again() {
    let (mut m, _inbox, _root) = model(journal(200));
    let _ = screen(&mut m, 80, 24);
    m.event(mouse(MouseEventKind::ScrollUp, 10, 5));
    assert!(!m.view.follow);
    m.news(News::Root(Change::Entry(Box::new(entry(
        bruh_core::Item::assistant("fresh"),
    )))));
    let text = screen(&mut m, 80, 24).join("\n");
    assert!(text.contains("new output below"), "{text}");
    assert!(!text.contains("fresh"));
    m.event(ctrl(KeyCode::End));
    let text = screen(&mut m, 80, 24).join("\n");
    assert!(
        text.contains("fresh") && !text.contains("new output below"),
        "{text}"
    );
}

#[test]
fn a_paste_is_one_edit_and_enter_sends_it() {
    let (mut m, inbox, _root) = model(Vec::new());
    m.event(TerminalEvent::BracketedPaste(
        "line one\r\nline two\n".repeat(1000),
    ));
    assert!(
        inbox.sent.lock().unwrap().is_empty(),
        "a paste never submits"
    );
    let text = screen(&mut m, 80, 24).join("\n");
    assert!(text.contains("line two"), "{text}");
    m.event(key(KeyCode::Enter));
    let sent = inbox.sent.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].lines().count(), 2000);
}

#[test]
fn escape_stops_the_running_turn_and_ctrl_c_quits_after_it_ends() {
    let (mut m, _inbox, root) = model(Vec::new());
    m.news(News::Started(3));
    m.event(key(KeyCode::Esc));
    assert_eq!(*root.stop.borrow(), 3);
    m.event(ctrl(KeyCode::Char('c')));
    assert!(!m.exit, "an owned turn is waited for");
    m.news(News::Root(Change::TurnEnded(Box::new(pb::TurnEnded {
        reason: pb::turn_ended::Reason::REASON_STOPPED.into(),
        ..Default::default()
    }))));
    assert!(m.exit);
}

#[test]
fn a_drag_held_past_the_top_scrolls_and_extends_the_selection() {
    let (mut m, _inbox, _root) = model(journal(200));
    let _ = screen(&mut m, 80, 24);
    m.event(mouse(MouseEventKind::Down(MouseButton::Left), 5, 10));
    m.event(mouse(MouseEventKind::Drag(MouseButton::Left), 5, 0));
    assert_eq!(m.drag_edge, -1);
    for _ in 0..10 {
        m.drag_tick();
        let _ = screen(&mut m, 80, 24);
    }
    assert!(!m.view.follow, "it scrolled");
    m.event(mouse(MouseEventKind::Up(MouseButton::Left), 5, 0));
    let copied = m.copied.pop().expect("copied on release");
    assert!(copied.lines().count() > 10, "{copied}");
}
