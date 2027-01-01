use super::*;
use crate::commands::{Command, Panel};
use bruh_tui::link::{AgentTable, AgentTranscript, Agents, Change, News};
use crossterm::event::{Event, KeyCode, KeyEvent};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Table {
    items: Mutex<Option<AgentTranscript>>,
    told: Mutex<Vec<(String, String)>>,
}

impl AgentTable for Table {
    fn entries(&self) -> Vec<pb::AgentStatus> {
        if self.items.lock().unwrap().is_none() {
            return vec![];
        }
        vec![pb::AgentStatus {
            name: "worker".into(),
            parent: "root".into(),
            execution: pb::ExecutionTarget {
                computer: "devbox".into(),
                ..Default::default()
            }
            .into(),
            ..Default::default()
        }]
    }
    fn transcript(&self, name: &str) -> Option<AgentTranscript> {
        assert_eq!(name, "worker");
        self.items.lock().unwrap().clone()
    }
    fn tell(&self, name: &str, text: &str) -> anyhow::Result<()> {
        anyhow::ensure!(self.entry(name).is_some(), "agent deleted");
        self.told.lock().unwrap().push((name.into(), text.into()));
        Ok(())
    }
    fn deleted(&self) -> Vec<pb::DeletedAgent> {
        Vec::new()
    }
    fn delivery(&self, _: &str) -> Option<pb::Delivery> {
        None
    }
    fn subscribe(&self) -> tokio::sync::watch::Receiver<u64> {
        tokio::sync::watch::channel(0).1
    }
    fn stop(&self, _: &str) -> anyhow::Result<()> {
        unreachable!()
    }
    fn delete(&self, _: &str) -> anyhow::Result<Vec<String>> {
        unreachable!()
    }
    fn human_input(&self) {
        unreachable!()
    }
    fn shutdown(&self, _: std::time::Duration) -> futures_util::future::BoxFuture<'static, ()> {
        unreachable!()
    }
}

#[test]
fn a_lost_recipient_cannot_redirect_a_queued_enter_to_root() {
    let mut app = app();
    let table = Arc::new(Table::default());
    *table.items.lock().unwrap() = Some(AgentTranscript {
        revision: 1,
        items: vec![],
    });
    let agents: Agents = table.clone();
    app.view_agent(Some(&agents), "worker");
    assert_eq!(
        app.key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)),
        Action::None
    );
    app.composer.paste(":fork");
    assert_eq!(app.event(key(KeyCode::Enter)), Action::None);
    assert!(app.message.as_ref().unwrap().contains(":root"));
    app.composer.paste("for the worker");
    *table.items.lock().unwrap() = None;
    app.refresh_view(&agents);
    assert_eq!(app.event(key(KeyCode::Enter)), Action::None);
    assert_eq!(app.composer.text(), "for the worker");
    assert!(app.message.as_ref().unwrap().contains("Enter again"));
    assert_eq!(
        app.event(key(KeyCode::Enter)),
        Action::Submit("for the worker".into())
    );
}

fn switch() -> bruh_tui::link::Recovery {
    bruh_tui::link::Recovery {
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
        applied: None,
        reconnected: None,
        earlier: None,
    }
}

#[test]
fn a_lost_recipient_warning_follows_the_draft_across_local_switches() {
    use std::path::Path;
    let mut app = app();
    let table = Arc::new(Table::default());
    *table.items.lock().unwrap() = Some(AgentTranscript {
        revision: 1,
        items: vec![],
    });
    let agents: Agents = table;
    for discard in [false, true] {
        app.view_agent(Some(&agents), "worker");
        app.composer.paste("private");
        let mut recovery = switch();
        let source = recovery.switch_from.clone().unwrap();
        let other = Path::new("/sessions/other.jsonl");
        app.recover(&recovery, Some(other));
        app.composer.paste("unrelated");
        assert_eq!(
            app.event(key(KeyCode::Enter)),
            Action::Submit("unrelated".into())
        );
        recovery.switch_from = Some(other.into());
        app.recover(&recovery, Some(&source));
        assert_eq!(app.composer.text(), "private");
        if discard {
            app.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
            app.composer.paste("fresh");
            assert_eq!(
                app.event(key(KeyCode::Enter)),
                Action::Submit("fresh".into())
            );
        } else {
            assert_eq!(app.event(key(KeyCode::Enter)), Action::None);
            assert_eq!(
                app.event(key(KeyCode::Enter)),
                Action::Submit("private".into())
            );
        }
    }
}

#[test]
fn switching_sessions_disarms_a_pending_child_dictation() {
    let mut app = app();
    let table = Arc::new(Table::default());
    *table.items.lock().unwrap() = Some(AgentTranscript {
        revision: 1,
        items: vec![],
    });
    let agents: Agents = table;
    app.view_agent(Some(&agents), "worker");
    let (session, _far) = bruh_speech::Dictation::channel();
    app.dictation = Some(bruh_tui::dictation::Dictating::with(
        session,
        None,
        &app.composer,
    ));
    app.event(key(KeyCode::Enter));
    assert!(app.dictation.as_ref().unwrap().send);
    let mut recovery = switch();
    recovery.switched_to = Some("target".into());
    app.recover(&recovery, None);
    assert!(app.viewed().is_none());
    let interim = bruh_speech::Event::Text(bruh_speech::Text {
        committed: String::new(),
        tentative: String::new(),
    });
    app.dictation_news(Some(bruh_tui::dictation::News::Speech(interim)));
    app.event(key(KeyCode::Enter));
    let done = bruh_speech::Event::Done("only for worker".into());
    assert_eq!(
        app.dictation_news(Some(bruh_tui::dictation::News::Speech(done))),
        Action::None
    );
    assert_eq!(app.composer.text(), "only for worker");
    assert_eq!(app.event(key(KeyCode::Enter)), Action::None);
    assert!(app.message.as_ref().unwrap().contains("Enter again"));
    assert_eq!(
        app.event(key(KeyCode::Enter)),
        Action::Submit("only for worker".into())
    );
}

#[test]
fn view_and_message_a_child_while_the_root_keeps_streaming() {
    let mut app = app();
    app.load(&[user("root question")], 1);
    app.news(News::Started(2), Default::default);
    app.text_delta("root ");
    let table = Arc::new(Table::default());
    *table.items.lock().unwrap() = Some(AgentTranscript {
        revision: 3,
        items: vec![assistant("child reply")],
    });
    let agents: Agents = table.clone();
    app.beside.agents = agents.entries();
    let mut terminal = Terminal::new(TestBackend::new(120, 25)).unwrap();
    app.composer.paste(":agent worker");
    let view = Action::Command(Command::View("worker".into()));
    assert_eq!(app.event(key(KeyCode::Enter)), view);
    app.view_agent(Some(&agents), "worker");
    app.text_delta("answer");
    let shown = draw(&mut app, &mut terminal);
    assert!(
        shown.contains("child reply") && !shown.contains("root answer"),
        "{shown}"
    );
    assert!(
        shown.contains("⇄ viewing worker ⌁devbox disconnected"),
        "{shown}"
    );
    assert!(
        shown.contains("root working · Esc returns") && !shown.contains("interrupt"),
        "{shown}"
    );
    app.answered("plugin reply\nsecond line");
    assert_eq!(app.message.as_deref(), Some("in :root · plugin reply"));
    app.composer.paste("more please");
    let Action::Submit(text) = app.event(key(KeyCode::Enter)) else {
        panic!()
    };
    app.tell_viewed(Some(&agents), &text);
    assert_eq!(
        *table.told.lock().unwrap(),
        [("worker".into(), "more please".into())]
    );
    app.scroll = Scroll::At(0, 0);
    *table.items.lock().unwrap() = Some(AgentTranscript {
        revision: 4,
        items: vec![assistant("child reply"), assistant("new reply")],
    });
    app.refresh_view(&agents);
    assert!(app.unseen);
    *table.items.lock().unwrap() = Some(AgentTranscript {
        revision: 5,
        items: vec![assistant("replaced history")],
    });
    app.refresh_view(&agents);
    let shown = draw(&mut app, &mut terminal);
    assert!(
        shown.contains("replaced history") && !shown.contains("child reply"),
        "{shown}"
    );
    let ctrl_t = Event::Key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
    assert_eq!(app.event(ctrl_t), Action::Open(Panel::Agents));
    app.open_overlay(Box::new(bruh_tui::overlays::Agents::open(
        agents.clone(),
        app.root_status(),
        app.look.places.clone(),
        app.viewed().unwrap(),
    )));
    assert_eq!(app.event(key(KeyCode::Enter)), view);
    assert_eq!(app.event(key(KeyCode::Esc)), Action::None);
    let shown = draw(&mut app, &mut terminal);
    assert!(
        shown.contains("root answer") && !shown.contains("replaced history"),
        "{shown}"
    );
    app.view_agent(Some(&agents), "worker");
    app.composer.paste(":root");
    assert_eq!(
        app.event(key(KeyCode::Enter)),
        Action::Command(Command::View("root".into()))
    );
    *table.items.lock().unwrap() = None;
    app.tell_viewed(Some(&agents), "unsent");
    assert_eq!(app.composer.text(), "unsent");
    app.composer.clear();
    let (session, _far) = bruh_speech::Dictation::channel();
    app.dictation = Some(bruh_tui::dictation::Dictating::with(
        session,
        None,
        &app.composer,
    ));
    app.event(key(KeyCode::Enter));
    assert!(app.dictation.as_ref().unwrap().send);
    app.refresh_view(&agents);
    assert!(app.viewed().is_none());
    let final_words = bruh_speech::Event::Done("only for worker".into());
    assert_eq!(
        app.dictation_news(Some(bruh_tui::dictation::News::Speech(final_words))),
        Action::None
    );
    assert_eq!(app.composer.text(), "only for worker");
    app.news(
        News::Root(Change::Entry(Box::new(assistant("settled answer")))),
        Default::default,
    );
    let shown = draw(&mut app, &mut terminal);
    assert!(
        shown.contains("settled answer") && !shown.contains("root answer"),
        "{shown}"
    );
}
