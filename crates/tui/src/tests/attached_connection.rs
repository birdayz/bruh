//! The attached terminal while its connection is down and when it is back,
//! against a scripted connection and queue: what the human sees, what typing
//! does, and that nothing typed meanwhile is sent or lost.

use super::*;
use link::{ConnectionState, Reconnected};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// A connection whose state the test sets, counting retries asked for.
struct Scripted {
    state: tokio::sync::watch::Sender<ConnectionState>,
    retries: AtomicUsize,
}

impl Scripted {
    fn new(state: ConnectionState) -> Arc<Self> {
        Arc::new(Scripted {
            state: tokio::sync::watch::channel(state).0,
            retries: AtomicUsize::new(0),
        })
    }

    fn set(&self, state: ConnectionState) {
        self.state.send_replace(state);
    }
}

impl link::Connection for Scripted {
    fn state(&self) -> ConnectionState {
        self.state.borrow().clone()
    }
    fn subscribe(&self) -> tokio::sync::watch::Receiver<ConnectionState> {
        self.state.subscribe()
    }
    fn retry(&self) {
        self.retries.fetch_add(1, Ordering::SeqCst);
    }
}

/// A queue over a connection that may refuse what it is given.
struct Remote {
    inbox: fake::Queue,
    refuse: AtomicBool,
    sent: Mutex<Vec<String>>,
}

impl Default for Remote {
    fn default() -> Self {
        Remote {
            inbox: fake::Queue::new(),
            refuse: AtomicBool::new(false),
            sent: Mutex::new(Vec::new()),
        }
    }
}

impl link::Queue for Remote {
    fn snapshot(&self) -> pb::InboxSnapshot {
        link::Queue::snapshot(&self.inbox)
    }
    fn delivery(&self) -> bruh_proto::pb::Delivery {
        link::Queue::delivery(&self.inbox)
    }
    fn push_user(&self, text: String) -> Result<()> {
        anyhow::ensure!(!self.refuse.load(Ordering::SeqCst), "the daemon went away");
        self.sent.lock().unwrap().push(text);
        Ok(())
    }
    fn push_action(&self, action: pb::ActionSpec) {
        link::Queue::push_action(&self.inbox, action);
    }
    fn push_action_for(&self, generation: u64, action: pb::ActionSpec) -> Option<u64> {
        link::Queue::push_action_for(&self.inbox, generation, action)
    }
    fn observe_effort_options(&self, options: pb::ObservedEffortOptions) {
        link::Queue::observe_effort_options(&self.inbox, options);
    }
    fn select_session(&self, _: u64, _: std::path::PathBuf) -> link::Selected {
        link::Selected::Failed("switch refused\nfull details".into())
    }
    fn is_empty(&self) -> bool {
        link::Queue::is_empty(&self.inbox)
    }
}

#[test]
fn a_synchronous_switch_refusal_is_kept_in_the_log() {
    let (mut ui, _, _elsewhere) = attached(&Scripted::new(ConnectionState::Connected));
    ui.select_session(0, "/other.jsonl".into());
    assert_eq!(ui.message.as_deref(), Some("switch refused"));
    assert_eq!(
        ui.diagnostics.tally(),
        Some(("!", 1, Some(Severity::Error)))
    );
}

/// Commands that run over the connection, refused while it is down.
struct RemoteCommands;

impl link::CommandSource for RemoteCommands {
    fn names(&self) -> Vec<String> {
        vec!["goal".into()]
    }
    fn prepare(&self, line: &str) -> Result<Option<bruh_proto::pb::SendResponse>> {
        if line.starts_with(":goal") {
            anyhow::bail!("not connected to the daemon");
        }
        Ok(None)
    }
    fn statuses(&self) -> Vec<bruh_proto::pb::PluginStatusInfo> {
        Vec::new()
    }
    fn subscribe(&self) -> tokio::sync::watch::Receiver<u64> {
        tokio::sync::watch::channel(0).1
    }
}

fn reconnecting(error: &str, attempts: u32, retry_in: Option<Duration>) -> ConnectionState {
    ConnectionState::Reconnecting {
        error: error.into(),
        attempts,
        since: Instant::now(),
        retry_at: retry_in.map(|wait| Instant::now() + wait),
    }
}

/// An attached Ui on `connection`, with its root's other side.
fn attached(connection: &Arc<Scripted>) -> (Ui, Arc<Remote>, link::Elsewhere) {
    let mut ui = ui(false);
    let remote = Arc::new(Remote::default());
    ui.inbox = remote.clone();
    ui.connection_seen = link::Connection::state(&**connection);
    ui.connection = Some(connection.clone());
    let (root, elsewhere) = link::Root::elsewhere();
    ui.root = Some(root);
    (ui, remote, elsewhere)
}

fn press(code: KeyCode) -> std::io::Result<TermEvent> {
    Ok(TermEvent::Key(KeyEvent::new(code, KeyModifiers::NONE)))
}

fn typed(text: &str) -> Vec<std::io::Result<TermEvent>> {
    text.chars().map(|c| press(KeyCode::Char(c))).collect()
}

/// Run the loop over `events`, then the terminal closes.
async fn run(ui: &mut Ui, events: Vec<std::io::Result<TermEvent>>) -> Recorder {
    let (mut keys, keyboard) = Keys::scripted();
    for event in events {
        keyboard.send(event).unwrap();
    }
    drop(keyboard);
    let mut screen = Recorder::new(120);
    tokio::time::timeout(
        Duration::from_secs(5),
        ui.interact(&mut screen, &mut keys, RootLocation::Attached),
    )
    .await
    .expect("the loop finished")
    .unwrap();
    screen
}

fn message_line(rec: &Recorder) -> String {
    rec.live_rows.last().cloned().unwrap_or_default()
}

#[test]
fn the_status_bar_and_the_line_below_it_say_the_connection_is_down() {
    let connection = Scripted::new(ConnectionState::Connected);
    let (mut ui, _remote, _elsewhere) = attached(&connection);
    let mut rec = Recorder::new(140);
    ui.draw_now(&mut rec).unwrap();
    assert!(rec.status().contains("WAITING"), "{}", rec.status());
    assert!(!message_line(&rec).contains("connect"));

    connection.set(reconnecting(
        "connection refused",
        2,
        Some(Duration::from_millis(2_500)),
    ));
    ui.draw_now(&mut rec).unwrap();
    assert!(rec.status().contains("OFFLINE"), "{}", rec.status());
    assert!(!rec.status().contains("WAITING"));
    let line = message_line(&rec);
    assert!(
        line.starts_with("retrying in 3s · connection refused"),
        "{line}"
    );
    assert!(line.contains("Enter retries now"), "{line}");
    assert!(
        rec.live_styled.last().unwrap().contains("Yellow"),
        "{:?}",
        rec.live_styled.last()
    );

    connection.set(reconnecting("connection refused", 3, None));
    ui.draw_now(&mut rec).unwrap();
    assert!(message_line(&rec).contains("reconnecting… (attempt 3) · connection refused"));

    connection.set(ConnectionState::Lost {
        error: "refused: not in its sessions".into(),
        since: Instant::now(),
    });
    ui.draw_now(&mut rec).unwrap();
    assert!(rec.status().contains("OFFLINE"));
    let line = message_line(&rec);
    assert!(line.contains("not retrying: refused"), "{line}");
    assert!(line.contains("Enter tries again"), "{line}");

    // What the human was told outranks the connection's line.
    ui.message = Some("something you asked about".into());
    ui.draw_now(&mut rec).unwrap();
    assert!(message_line(&rec).contains("something you asked about"));

    connection.set(ConnectionState::Connected);
    ui.message = None;
    ui.draw_now(&mut rec).unwrap();
    assert!(rec.status().contains("WAITING"));
    assert!(!message_line(&rec).contains("connect"));
}

#[tokio::test]
async fn losing_the_connection_is_said_in_the_transcript_once_and_kept_in_diagnostics() {
    let connection = Scripted::new(ConnectionState::Connected);
    let (mut ui, _remote, _elsewhere) = attached(&connection);
    let (mut keys, keyboard) = Keys::scripted();
    let mut screen = Recorder::new(120);
    let script = async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        connection.set(reconnecting("stream reset", 0, Some(Duration::ZERO)));
        tokio::time::sleep(Duration::from_millis(20)).await;
        // Attempts and countdowns change the state, not what was lost.
        connection.set(reconnecting(
            "connection refused",
            1,
            Some(Duration::from_secs(1)),
        ));
        tokio::time::sleep(Duration::from_millis(20)).await;
        connection.set(ConnectionState::Lost {
            error: "refused".into(),
            since: Instant::now(),
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(keyboard);
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            ui.interact(&mut screen, &mut keys, RootLocation::Attached),
            script
        )
    })
    .await
    .unwrap();
    result.unwrap();
    ui.draw_now(&mut screen).unwrap();
    let text = screen.text();
    assert_eq!(
        text.matches("disconnected: stream reset").count(),
        1,
        "{text}"
    );
    assert!(!text.contains("disconnected: connection refused"), "{text}");
    assert_eq!(
        text.matches("cannot reconnect to the daemon: refused")
            .count(),
        1,
        "{text}"
    );
    let diagnostics = ui.diagnostics.lines(200);
    let diagnostics: String = diagnostics
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
                + "\n"
        })
        .collect();
    assert!(
        diagnostics.contains("disconnected: stream reset"),
        "{diagnostics}"
    );
    assert!(diagnostics.contains("ERROR"), "{diagnostics}");
}

#[test]
fn coming_back_is_said_below_the_restored_history_with_what_changed() {
    let connection = Scripted::new(reconnecting("stream reset", 4, None));
    let (mut ui, _remote, _elsewhere) = attached(&connection);
    let mut rec = Recorder::new(240);
    ui.running_turn = Some(4);
    ui.input.insert_str("half a thought");
    let mut recovery = recovery(vec![Item::user("question"), Item::assistant("answer")]);
    recovery.running_turn = None;
    recovery.streaming_text = "still being written".into();
    recovery.reconnected = Some(Reconnected {
        error: "stream reset".into(),
        after: Duration::from_millis(2_500),
        reopened: true,
        replaced: false,
    });
    connection.set(ConnectionState::Connected);
    ui.recover(recovery, 240).unwrap();
    ui.refit(&mut rec).unwrap();
    let text = format!("{}\n{}", rec.text(), rec.live_rows.join("\n"));
    let note = text
        .find("↻ reconnected to the daemon after 2.5s")
        .unwrap_or_else(|| panic!("{text}"));
    assert!(text.contains("reopened it from its journal"), "{text}");
    assert!(
        text.contains("the turn that was running ended meanwhile"),
        "{text}"
    );
    assert!(text.find("answer").unwrap() < note, "{text}");
    assert!(note < text.find("still being written").unwrap(), "{text}");
    assert_eq!(ui.input.text(), "half a thought");
    assert_eq!(ui.running_turn, None);
    assert!(ui.connection_seen.is_connected());

    // A conversation the daemon lost before it was saved is a new one.
    let mut recovery = recovery_with(Reconnected {
        error: "gone".into(),
        after: Duration::from_millis(300),
        reopened: false,
        replaced: true,
    });
    recovery.running_turn = None;
    ui.recover(recovery, 240).unwrap();
    ui.refit(&mut rec).unwrap();
    assert!(
        rec.text().contains("so this is a new one"),
        "{}",
        rec.text()
    );
    assert!(!rec.text().contains("ended meanwhile"));
}

fn recovery_with(reconnected: Reconnected) -> link::Recovery {
    let mut recovery = recovery(Vec::new());
    recovery.reconnected = Some(reconnected);
    recovery
}

#[tokio::test]
async fn enter_while_disconnected_keeps_the_message_and_retries_now() {
    let connection = Scripted::new(reconnecting(
        "connection refused",
        1,
        Some(Duration::from_secs(8)),
    ));
    let (mut ui, remote, _elsewhere) = attached(&connection);
    let mut events = typed("hello there");
    events.push(press(KeyCode::Enter));
    run(&mut ui, events).await;
    assert_eq!(ui.input.text(), "hello there");
    assert!(remote.sent.lock().unwrap().is_empty());
    assert_eq!(connection.retries.load(Ordering::SeqCst), 1);
    assert!(
        ui.message
            .as_deref()
            .unwrap_or_default()
            .contains("kept your message"),
        "{:?}",
        ui.message
    );

    // On an empty prompt, Enter only retries.
    let mut ui2 = attached(&connection).0;
    run(&mut ui2, vec![press(KeyCode::Enter)]).await;
    assert_eq!(connection.retries.load(Ordering::SeqCst), 2);
    assert_eq!(ui2.message.as_deref(), Some("retrying the daemon now"));
}

#[tokio::test]
async fn a_message_the_host_refuses_goes_back_into_the_editor() {
    let connection = Scripted::new(ConnectionState::Connected);
    let (mut ui, remote, _elsewhere) = attached(&connection);
    remote.refuse.store(true, Ordering::SeqCst);
    let mut events = typed("important words");
    events.push(press(KeyCode::Enter));
    run(&mut ui, events).await;
    assert_eq!(ui.input.text(), "important words");
    let said = ui.message.clone().unwrap_or_default();
    assert!(said.contains("not sent, kept here"), "{said}");
    assert!(said.contains("the daemon went away"), "{said}");
    assert_eq!(connection.retries.load(Ordering::SeqCst), 0);

    remote.refuse.store(false, Ordering::SeqCst);
    // The closed terminal of the first run asked to quit.
    ui.quit_requested = false;
    run(&mut ui, vec![press(KeyCode::Enter)]).await;
    assert_eq!(*remote.sent.lock().unwrap(), ["important words"]);
    assert!(ui.input.text().is_empty());
}

#[tokio::test]
async fn a_command_refused_while_disconnected_keeps_its_line() {
    let connection = Scripted::new(reconnecting("connection refused", 1, None));
    let (mut ui, _remote, _elsewhere) = attached(&connection);
    ui.commands = Arc::new(RemoteCommands);
    let mut events = typed(":goal ship it");
    events.push(press(KeyCode::Enter));
    run(&mut ui, events).await;
    assert_eq!(ui.input.text(), ":goal ship it");
    assert_eq!(ui.message.as_deref(), Some("not connected to the daemon"));
}

#[tokio::test]
async fn esc_and_quit_while_disconnected_stop_nothing_and_quit_does_not_wait() {
    let connection = Scripted::new(reconnecting("connection refused", 1, None));
    let (mut ui, _remote, elsewhere) = attached(&connection);
    ui.running_turn = Some(7);
    run(&mut ui, vec![press(KeyCode::Esc)]).await;
    assert_eq!(*elsewhere.stop.borrow(), 0);
    assert_eq!(*elsewhere.maintenance.borrow(), 0);
    assert!(
        ui.message
            .as_deref()
            .unwrap_or_default()
            .contains("turn 7 cannot be stopped"),
        "{:?}",
        ui.message
    );
    assert_eq!(ui.running_turn, Some(7));

    // Quit with the turn still running: no stop, no wait for its end.
    let (mut keys, keyboard) = Keys::scripted();
    keyboard
        .send(Ok(TermEvent::Key(KeyEvent::new(
            KeyCode::Char('d'),
            KeyModifiers::CONTROL,
        ))))
        .unwrap();
    let mut screen = Recorder::new(100);
    tokio::time::timeout(
        Duration::from_secs(2),
        ui.interact(&mut screen, &mut keys, RootLocation::Attached),
    )
    .await
    .expect("quit while disconnected must not wait for the turn")
    .unwrap();
    assert!(ui.quit_requested);
    assert_eq!(*elsewhere.stop.borrow(), 0);
    drop(keyboard);
}

#[tokio::test]
async fn a_quit_waiting_for_its_turn_to_end_detaches_when_the_connection_drops() {
    let connection = Scripted::new(ConnectionState::Connected);
    let (mut ui, _remote, mut elsewhere) = attached(&connection);
    ui.running_turn = Some(3);
    let (mut keys, keyboard) = Keys::scripted();
    keyboard
        .send(Ok(TermEvent::Key(KeyEvent::new(
            KeyCode::Char('d'),
            KeyModifiers::CONTROL,
        ))))
        .unwrap();
    let mut screen = Recorder::new(100);
    let owner = async {
        elsewhere.stop.changed().await.unwrap();
        assert_eq!(*elsewhere.stop.borrow(), 3);
        // The end never comes: the connection goes instead.
        connection.set(reconnecting("stream reset", 0, Some(Duration::ZERO)));
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(
            ui.interact(&mut screen, &mut keys, RootLocation::Attached),
            owner
        )
    })
    .await
    .expect("quit must not wait for an end that cannot arrive");
    result.unwrap();
    assert_eq!(ui.running_turn, Some(3), "no end was invented");
    drop(keyboard);
}
