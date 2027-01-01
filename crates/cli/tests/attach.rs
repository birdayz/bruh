//! The terminal attached to a daemon (RFC 0028): the real binary twice — a
//! `bruh daemon` owning the conversation and a `bruh --attach` on a pty
//! showing it — against a scripted model.

#![cfg(unix)]

mod harness;

use harness::daemon::Daemon;
use harness::{Pty, Session, key};
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn shows(pty: &Pty, text: &str) -> bool {
    pty.vt.screen().contains(text)
}

/// What the prompt holds, without its marker.
fn draft(pty: &Pty) -> String {
    let row = pty.vt.prompt().map(|y| pty.vt.row(y)).unwrap_or_default();
    row.strip_prefix('>').unwrap_or(&row).trim().to_string()
}

fn until_shown(pty: &mut Pty, text: &str) {
    let wanted = text.to_string();
    pty.until_within(Duration::from_secs(20), move |vt| {
        vt.screen().contains(&wanted)
    });
}

#[test]
fn fullscreen_can_interrupt_an_unresponsive_host_during_startup() {
    let home = tempfile::tempdir().unwrap();
    let socket = home.path().join("waiting.sock");
    // Accept connections into the backlog but never answer GetAccount.
    let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_bruh"));
    cmd.args(["--fullscreen", "--attach", "--socket"])
        .arg(socket)
        .env("TERM", "xterm-256color")
        .env("HOME", home.path())
        .current_dir(home.path());
    let mut pty = Pty::spawn(cmd, 100, 25).unwrap();
    until_shown(&mut pty, "opening the session");
    assert!(pty.vt.styled_document().2.is_some());
    // What is typed meanwhile waits for the composer, not echoed into the frame.
    pty.type_text("typed early");
    pty.pump_for(Duration::from_millis(300));
    assert!(!pty.vt.screen().contains("typed"));
    pty.send(key::CTRL_C);
    pty.wait_for_exit(Duration::from_secs(5));
    assert!(pty.vt.styled_document().2.is_none());
}

#[test]
fn interactive_terminal_automatically_attaches_to_a_running_daemon() {
    let daemon = Daemon::start(r#"{"steps":[{"text":"Automatic attachment works."}]}"#);
    let mut pty = daemon.auto_terminal(&[]);
    until_shown(&mut pty, "Message bruh");
    assert!(pty.vt.styled_document().2.is_some());
    pty.type_text("hello");
    pty.send(key::ENTER);
    until_shown(&mut pty, "Automatic attachment works.");
    pty.settle();
    pty.send(key::CTRL_D);
    pty.wait_for_exit(Duration::from_secs(20));
    assert_eq!(daemon.journals().len(), 1);
}

#[test]
fn fullscreen_and_inline_share_a_daemon_conversation() {
    let daemon = Daemon::start_with(harness::daemon::Setup {
        config: Some("tui:\n  renderer: fullscreen\n"),
        ..harness::daemon::Setup::new(
            r#"{"steps":[
                {"text":"First answer from the daemon."},
                {"text":"Both terminals see this."}
            ]}"#,
        )
    });
    let mut full = daemon.terminal(&[]);
    until_shown(&mut full, "Message bruh");
    assert!(full.vt.styled_document().2.is_some());
    full.type_text("first question");
    full.send(key::ENTER);
    until_shown(&mut full, "First answer from the daemon.");
    let journal = journal_with_input(&daemon, "first question");

    // Override the config without disabling automatic attachment. The second
    // terminal sees history; the first watches the second's turn live.
    let mut inline = daemon.auto_terminal(&["--inline", "--resume", journal.to_str().unwrap()]);
    until_shown(&mut inline, "First answer from the daemon.");
    assert!(inline.vt.styled_document().2.is_none());
    inline.type_text("second question");
    inline.send(key::ENTER);
    for pty in [&mut inline, &mut full] {
        until_shown(pty, "Both terminals see this.");
        assert!(shows(pty, "second question"), "{}", pty.vt.screen());
        pty.send(key::CTRL_D);
        assert!(pty.wait_for_exit(Duration::from_secs(20)).success());
        assert!(pty.vt.styled_document().2.is_none());
    }
    assert_eq!(daemon.journals().len(), 1);
    assert_eq!(user_inputs(&journal), ["first question", "second question"]);
}

#[test]
fn fullscreen_auto_attach_recovers_the_draft_and_history_after_a_daemon_restart() {
    let mut daemon = Daemon::start(r#"{"steps":[{"text":"History before restart."}]}"#);
    let mut pty = daemon.auto_terminal(&["--fullscreen"]);
    until_shown(&mut pty, "Message bruh");
    assert!(pty.vt.styled_document().2.is_some());
    pty.type_text("before");
    pty.send(key::ENTER);
    until_shown(&mut pty, "History before restart.");
    pty.type_text("draft across restart");
    until_shown(&mut pty, "draft across restart");
    daemon.stop();
    pty.until_volatile(|vt| vt.screen().contains("disconnected"));
    daemon.start_again(r#"{"steps":[{"text":"Answer after restart."}]}"#);
    until_shown(&mut pty, "reconnected to the daemon");
    assert!(shows(&pty, "History before restart."));
    assert!(shows(&pty, "draft across restart"));
    pty.send(key::ENTER);
    until_shown(&mut pty, "Answer after restart.");
    pty.send(key::CTRL_D);
    assert!(pty.wait_for_exit(Duration::from_secs(20)).success());
    assert_eq!(daemon.journals().len(), 1);
    assert_eq!(
        user_inputs(&daemon.journals()[0]),
        ["before", "draft across restart"]
    );
}

#[test]
fn an_attached_terminal_runs_a_turn_in_the_daemon_and_detaching_keeps_the_conversation() {
    let daemon = Daemon::start(
        r#"{"steps":[
            {"text":"The daemon answered."},
            {"text":"Still here after reattaching."}
        ]}"#,
    );
    let mut pty = daemon.attach(&[]);
    pty.type_text("hello from the terminal");
    pty.send(key::ENTER);
    until_shown(&mut pty, "The daemon answered.");
    pty.settle();
    pty.send(key::CTRL_D);
    pty.wait_for_exit(Duration::from_secs(20));

    // The daemon kept the conversation; its journal is in the daemon's store.
    let journals = daemon.journals();
    assert_eq!(journals.len(), 1, "{journals:?}");
    let journal = journals[0].display().to_string();

    let mut again = daemon.attach(&["--resume", &journal]);
    until_shown(&mut again, "The daemon answered.");
    assert!(shows(&again, "hello from the terminal"));
    again.type_text("are you still there");
    again.send(key::ENTER);
    until_shown(&mut again, "Still here after reattaching.");
    again.settle();
    again.send(key::CTRL_D);
    again.wait_for_exit(Duration::from_secs(20));
}

#[test]
fn a_hung_up_terminal_leaves_its_turn_running_in_the_daemon() {
    let daemon = Daemon::start(
        r#"{"steps":[
            {"text":"Finished without anyone watching.","delay_ms":1500}
        ]}"#,
    );
    let mut pty = daemon.attach(&[]);
    pty.type_text("take your time");
    pty.send(key::ENTER);
    pty.pump_for(Duration::from_millis(300));
    pty.hang_up();

    let journal = loop {
        if let Some(journal) = daemon.journals().into_iter().next() {
            break journal;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    // The answer lands in the journal although nobody is attached.
    let started = Instant::now();
    loop {
        let written = std::fs::read_to_string(&journal).unwrap_or_default();
        if written.contains("Finished without anyone watching.") {
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the turn did not finish in the daemon: {written}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn two_terminals_watch_the_same_turn_and_attaching_mid_tool_keeps_it_live() {
    let daemon = Daemon::start(
        r#"{"steps":[
        {"calls":[{"id":"shared","name":"bash","args":"{\"command\":\"touch tool-started; while [ ! -e release-tool ]; do sleep 0.02; done; echo shared-tool; touch tool-completed\"}"}]},
        {"text":"Ran the shared tool."}
    ]}"#,
    );
    let mut first = daemon.attach(&[]);
    first.type_text("run the shared tool");
    first.send(key::ENTER);
    until_shown(&mut first, "tool-started");
    let journal = daemon.journals()[0].display().to_string();
    let mut second = daemon.terminal(&["--inline", "--resume", &journal]);
    // The running call's spinner never lets the terminal settle; wait for a
    // whole frame (outside a synchronized update) that shows the call running.
    second.until_volatile_within(Duration::from_secs(20), |vt| {
        vt.sync_depth == 0
            && vt.status().contains("TOOLCLL")
            && vt.screen().contains("tool-started")
    });
    assert!(!daemon.dir.join("tool-completed").exists());
    assert!(!second.vt.screen().contains('⏹'), "{}", second.vt.screen());
    std::fs::write(daemon.dir.join("release-tool"), "release").unwrap();
    until_shown(&mut first, "Ran the shared tool.");
    until_shown(&mut second, "Ran the shared tool.");
    for pty in [&mut first, &mut second] {
        pty.settle();
        assert!(shows(pty, "shared-tool"));
        pty.send(key::CTRL_D);
        pty.wait_for_exit(Duration::from_secs(20));
    }
    assert_eq!(daemon.journals().len(), 1);
}

/// Name through the server, so picker tests never depend on journal ordering.
fn name_session(pty: &mut Pty, name: &str) {
    pty.type_text(&format!(":name {name}"));
    pty.send(key::ENTER);
    pty.until_within(Duration::from_secs(20), |vt| vt.status().contains(name));
}

fn pick_session(pty: &mut Pty, name: &str) {
    pty.send(key::CTRL_S);
    select_named_session(pty, name);
}

fn select_named_session(pty: &mut Pty, name: &str) {
    pty.until_volatile_within(Duration::from_secs(20), |vt| {
        vt.screen().contains("Resume session") && vt.screen().contains("Newest first")
    });
    pty.type_text(&format!("/{name}"));
    pty.until_volatile_within(Duration::from_secs(20), |vt| {
        vt.screen().contains("Searching names · 1 of ")
            && vt
                .rows()
                .iter()
                .any(|row| row.contains('❯') && row.contains(name))
    });
    pty.send(key::ENTER);
}

fn until_file(pty: &mut Pty, path: &std::path::Path) {
    let started = Instant::now();
    while !path.exists() {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "waiting for {}\n{}",
            path.display(),
            pty.vt.screen()
        );
        pty.pump_for(Duration::from_millis(20));
    }
}

fn user_inputs(path: &std::path::Path) -> Vec<String> {
    bruh_session_store::load(path)
        .unwrap()
        .items
        .into_iter()
        .filter_map(|item| match item {
            bruh_core::Item::Message {
                role: bruh_core::Role::User,
                text,
                ..
            } => Some(text),
            _ => None,
        })
        .collect()
}

fn journal_with_input(daemon: &Daemon, input: &str) -> PathBuf {
    let matching: Vec<_> = daemon
        .journals()
        .into_iter()
        .filter(|path| user_inputs(path).iter().any(|text| text == input))
        .collect();
    assert_eq!(
        matching.len(),
        1,
        "journals containing {input:?}: {matching:?}"
    );
    matching.into_iter().next().unwrap()
}

#[test]
fn the_attached_session_picker_joins_another_terminals_live_conversation() {
    let daemon = Daemon::start(
        r#"{"steps":[
        {"calls":[{"id":"picker-held","name":"bash","args":"{\"command\":\"touch picker-started; while [ ! -e release-picker ]; do sleep 0.02; done; echo picker-shared-output; touch picker-completed\"}"}]},
        {"text":"Only beta has this seed answer."},
        {"text":"The picker shared this answer."},
        {"calls":[{"id":"picker-serialize","name":"bash","args":"{\"command\":\"touch serialize-started; while [ ! -e release-serialize ]; do sleep 0.02; done; echo serialized-output; touch serialize-completed\"}"}]},
        {"text":"Beta routed after switching."},
        {"text":"Both attached inputs were serialized."},
        {"text":"Beta stayed isolated after alpha finished."}
    ]}"#,
    );
    let mut first = daemon.attach(&[]);
    name_session(&mut first, "picker-alpha");
    let mut second = daemon.attach(&[]);
    name_session(&mut second, "picker-beta");
    first.type_text("hold the alpha conversation");
    first.send(key::ENTER);
    until_file(&mut first, &daemon.dir.join("picker-started"));
    second.type_text("seed the beta conversation");
    second.send(key::ENTER);
    until_shown(&mut second, "Only beta has this seed answer.");
    second.type_text("beta local draft");
    pick_session(&mut second, "picker-alpha");
    second.until_volatile_within(Duration::from_secs(20), |vt| {
        vt.status().contains("picker-alpha") && vt.status().contains("TOOLCLL")
    });
    assert!(!daemon.dir.join("picker-completed").exists());
    assert!(!second.vt.screen().contains('⏹'), "{}", second.vt.screen());
    assert_eq!(second.vt.typed(), "");
    second.type_text("alpha input from the second client");
    std::fs::write(daemon.dir.join("release-picker"), "release").unwrap();
    for pty in [&mut first, &mut second] {
        until_shown(pty, "The picker shared this answer.");
        assert!(shows(pty, "picker-shared-output"));
    }

    first.type_text("alpha input from the first client");
    first.send(key::ENTER);
    until_file(&mut first, &daemon.dir.join("serialize-started"));
    second.until_volatile_within(Duration::from_secs(20), |vt| {
        vt.status().contains("TOOLCLL")
    });
    pick_session(&mut second, "picker-beta");
    second.until_within(Duration::from_secs(20), |vt| {
        vt.status().contains("picker-beta") && vt.typed() == "beta local draft"
    });
    assert!(shows(&second, "Only beta has this seed answer."));
    assert!(!shows(&second, "hold the alpha conversation"));
    assert!(!shows(&second, "picker-started"));

    // Switching only this observer must not stop alpha. A request/reply in
    // beta while alpha's second tool is still held checks input routing.
    second.send(key::ENTER);
    until_shown(&mut second, "Beta routed after switching.");
    assert!(!shows(&second, "The picker shared this answer."));
    pick_session(&mut second, "picker-alpha");
    second.until_volatile_within(Duration::from_secs(20), |vt| {
        vt.status().contains("picker-alpha")
            && vt.status().contains("TOOLCLL")
            && vt.typed() == "alpha input from the second client"
    });
    assert!(!shows(&second, "Beta routed after switching."));

    // Submit the restored alpha draft into the same live turn, not a new
    // remote owner. Both projections see its queue and one durable completion.
    second.send(key::ENTER);
    for pty in [&mut first, &mut second] {
        pty.until_volatile_within(Duration::from_secs(20), |vt| {
            vt.screen().contains("⇢ alpha input from the second client")
        });
    }
    assert!(!daemon.dir.join("serialize-completed").exists());
    pick_session(&mut second, "picker-beta");
    second.until_within(Duration::from_secs(20), |vt| {
        vt.status().contains("picker-beta") && vt.typed().is_empty()
    });
    let beta_output = second.raw.len();
    std::fs::write(daemon.dir.join("release-serialize"), "release").unwrap();
    until_shown(&mut first, "Both attached inputs were serialized.");
    second.type_text("beta after alpha completion");
    second.send(key::ENTER);
    until_shown(&mut second, "Beta stayed isolated after alpha finished.");
    assert!(!shows(&second, "Both attached inputs were serialized."));
    assert!(!shows(&second, "serialized-output"));
    assert!(
        !String::from_utf8_lossy(&second.raw[beta_output..])
            .contains("Both attached inputs were serialized.")
    );
    pick_session(&mut second, "picker-alpha");
    for pty in [&mut first, &mut second] {
        until_shown(pty, "Both attached inputs were serialized.");
        let transcript = pty.vt.transcript().join("\n");
        for input in [
            "alpha input from the first client",
            "alpha input from the second client",
        ] {
            assert!(transcript.contains(input), "{transcript}");
        }
        pty.send(key::CTRL_D);
        pty.wait_for_exit(Duration::from_secs(20));
    }
    let alpha = journal_with_input(&daemon, "hold the alpha conversation");
    let beta = journal_with_input(&daemon, "seed the beta conversation");
    assert_ne!(alpha, beta);
    assert_eq!(
        user_inputs(&alpha),
        [
            "hold the alpha conversation",
            "alpha input from the first client",
            "alpha input from the second client",
        ]
    );
    assert_eq!(
        user_inputs(&beta),
        [
            "seed the beta conversation",
            "beta local draft",
            "beta after alpha completion",
        ]
    );
    assert_eq!(daemon.journals().len(), 2);
}

#[test]
fn stopping_after_a_picker_switch_targets_the_lower_numbered_selected_turn() {
    for (case, stop_key) in [("escape", key::ESC), ("quit", key::CTRL_D)] {
        let daemon = Daemon::start(
            r#"{"steps":[
            {"text":"High conversation warmup one."},
            {"text":"High conversation warmup two."},
            {"text":"High conversation warmup three."},
            {"calls":[{"id":"high-held","name":"bash","args":"{\"command\":\"touch high-started; while [ ! -e release-high ]; do sleep 0.02; done; touch high-completed; echo high-survived\"}"}]},
            {"calls":[{"id":"low-held","name":"bash","args":"{\"command\":\"touch low-started; while [ ! -e release-low ]; do sleep 0.02; done; touch low-completed\"}"}]},
            {"text":"High turn survived the selected stop."},
            {"text":"Low conversation accepted another input."}
        ]}"#,
        );
        let mut high = daemon.attach(&[]);
        name_session(&mut high, "stop-alpha");
        let mut low = daemon.attach(&[]);
        name_session(&mut low, "stop-beta");
        for (input, answer) in [
            ("high warmup one", "High conversation warmup one."),
            ("high warmup two", "High conversation warmup two."),
            ("high warmup three", "High conversation warmup three."),
        ] {
            high.type_text(input);
            high.send(key::ENTER);
            until_shown(&mut high, answer);
        }
        high.type_text("hold high turn four");
        high.send(key::ENTER);
        until_file(&mut high, &daemon.dir.join("high-started"));
        low.type_text("hold low turn one");
        low.send(key::ENTER);
        until_file(&mut low, &daemon.dir.join("low-started"));
        pick_session(&mut high, "stop-beta");
        high.until_volatile_within(Duration::from_secs(20), |vt| {
            vt.status().contains("stop-beta") && vt.status().contains("TOOLCLL")
        });
        high.send(stop_key);
        until_shown(&mut low, "interrupted");
        if case == "quit" {
            high.wait_for_exit(Duration::from_secs(20));
        } else {
            high.until_within(Duration::from_secs(20), |vt| {
                vt.status().contains("stop-beta") && vt.status().contains("WAITING")
            });
        }
        assert!(!daemon.dir.join("low-completed").exists(), "{case}");
        assert!(!daemon.dir.join("release-high").exists(), "{case}");
        assert!(!daemon.dir.join("high-completed").exists(), "{case}");

        // The old high-numbered turn must still be alive, not the accidental
        // target of a stale monotonic frontend turn id.
        let journal = journal_with_input(&daemon, "hold high turn four");
        let mut watching_high =
            daemon.terminal(&["--inline", "--resume", journal.to_str().unwrap()]);
        watching_high.until_volatile_within(Duration::from_secs(20), |vt| {
            vt.status().contains("stop-alpha") && vt.status().contains("TOOLCLL")
        });
        std::fs::write(daemon.dir.join("release-high"), "release").unwrap();
        until_shown(&mut watching_high, "High turn survived the selected stop.");
        low.type_text("beta remains usable after stop");
        low.send(key::ENTER);
        until_shown(&mut low, "Low conversation accepted another input.");
        assert!(!shows(&low, "High turn survived the selected stop."));
        assert_eq!(
            user_inputs(&journal),
            [
                "high warmup one",
                "high warmup two",
                "high warmup three",
                "hold high turn four",
            ],
            "{case}"
        );
        assert_eq!(
            user_inputs(&journal_with_input(&daemon, "hold low turn one")),
            ["hold low turn one", "beta remains usable after stop"],
            "{case}"
        );
        for pty in [&mut low, &mut watching_high] {
            pty.send(key::CTRL_D);
            pty.wait_for_exit(Duration::from_secs(20));
        }
        if case != "quit" {
            high.send(key::CTRL_D);
            high.wait_for_exit(Duration::from_secs(20));
        }
    }
}

#[test]
fn the_attached_picker_refuses_a_standalone_writer_without_losing_its_old_session() {
    let daemon = Daemon::start(
        r#"{"steps":[
            {"text":"Attached seed before refusal."},
            {"text":"Attached stayed usable after refusal."}
        ]}"#,
    );
    let mut attached = daemon.attach(&[]);
    name_session(&mut attached, "attached-kept");
    attached.type_text("attached input before refusal");
    attached.send(key::ENTER);
    until_shown(&mut attached, "Attached seed before refusal.");

    // Session uses this same thread's HOME/store but owns an ordinary process,
    // not a daemon conversation. Its writer lease must never be stolen.
    let mut standalone = Session::new(
        r#"{"steps":[
        {"calls":[{"id":"standalone-held","name":"bash","args":"{\"command\":\"touch standalone-started; while [ ! -e release-standalone ]; do sleep 0.02; done; touch standalone-completed\"}"}]},
        {"text":"Standalone completed after refusal."}
    ]}"#,
    )
    .size(80, 24)
    .session()
    .start();
    name_session(&mut standalone, "standalone-owned");
    standalone.type_text("standalone input under an exclusive lease");
    standalone.send(key::ENTER);
    until_file(&mut standalone, &daemon.dir.join("standalone-started"));
    attached.type_text(":sessions");
    attached.send(key::ENTER);
    select_named_session(&mut attached, "standalone-owned");
    until_shown(&mut attached, "open in another bruh session");
    assert!(!shows(
        &attached,
        "session changed while the panel was open"
    ));
    assert!(attached.vt.status().contains("attached-kept"));
    assert!(shows(&attached, "Attached seed before refusal."));
    assert!(!shows(
        &attached,
        "standalone input under an exclusive lease"
    ));
    assert!(!daemon.dir.join("standalone-completed").exists());
    attached.type_text("attached input after refusal");
    attached.send(key::ENTER);
    until_shown(&mut attached, "Attached stayed usable after refusal.");
    std::fs::write(daemon.dir.join("release-standalone"), "release").unwrap();
    until_shown(&mut standalone, "Standalone completed after refusal.");
    assert_eq!(
        user_inputs(&journal_with_input(
            &daemon,
            "attached input before refusal"
        )),
        [
            "attached input before refusal",
            "attached input after refusal"
        ]
    );
    assert_eq!(
        user_inputs(&journal_with_input(
            &daemon,
            "standalone input under an exclusive lease"
        )),
        ["standalone input under an exclusive lease"]
    );
    assert_eq!(daemon.journals().len(), 2);
    for pty in [&mut attached, &mut standalone] {
        pty.send(key::CTRL_D);
        pty.wait_for_exit(Duration::from_secs(20));
    }
}

/// Drop a terminal's transport without stopping the daemon it is watching.
struct Relay {
    path: PathBuf,
    hold: tokio_util::sync::CancellationToken,
    stop: tokio_util::sync::CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl Relay {
    fn start(daemon: &Daemon) -> Self {
        let path = daemon.dir.join("proxy.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let stop = tokio_util::sync::CancellationToken::new();
        let hold = tokio_util::sync::CancellationToken::new();
        let token = stop.clone();
        let pause = hold.clone();
        let target = daemon.socket.clone();
        let task = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    _ = token.cancelled() => break,
                    accepted = listener.accept() => {
                        let (mut incoming, _) = accepted.unwrap();
                        let mut backend = tokio::net::UnixStream::connect(&target).await.unwrap();
                        let pause = pause.clone();
                        connections.spawn(async move {
                            tokio::select! {
                                biased;
                                _ = pause.cancelled() => std::future::pending::<()>().await,
                                _ = tokio::io::copy_bidirectional(&mut incoming, &mut backend) => {}
                            }
                        });
                    }
                }
            }
            connections.abort_all();
            while connections.join_next().await.is_some() {}
        });
        Self {
            path,
            hold,
            stop,
            task,
        }
    }

    async fn disconnect(self) {
        self.stop.cancel();
        self.task.await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn losing_the_connection_shows_it_quits_at_once_and_keeps_daemon_work_alive() {
    let daemon = Daemon::start(
        r#"{"steps":[
        {"calls":[{"id":"held","name":"bash","args":"{\"command\":\"touch connection-held; while [ ! -e release-connection ]; do sleep 0.02; done\"}"}]},
        {"text":"Finished after connection loss."}
    ]}"#,
    );
    let relay = Relay::start(&daemon);
    let mut pty = daemon.terminal(&["--inline", "--socket", relay.path.to_str().unwrap()]);
    pty.until_within(Duration::from_secs(20), |vt| vt.prompt().is_some());
    pty.type_text("hold this turn through a connection loss");
    pty.send(key::ENTER);
    let started = Instant::now();
    while !daemon.dir.join("connection-held").exists() {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "{}",
            pty.vt.screen()
        );
        pty.pump_for(Duration::from_millis(50));
    }
    relay.disconnect().await;
    // Nothing listens on the relay any more: the terminal says so, keeps
    // trying, and keeps the turn it last saw rather than ending it.
    // Why it was lost, or — when the first attempt failed before the terminal
    // looked — why it is still lost.
    until_shown(&mut pty, "⚠ disconnected:");
    pty.until_within(Duration::from_secs(20), |vt| {
        vt.status().contains("OFFLINE")
    });
    until_shown(&mut pty, "Enter retries now");
    // Whatever is typed meanwhile stays typed.
    pty.type_text("typed while away");
    pty.send(key::ENTER);
    until_shown(&mut pty, "kept your message");
    assert_eq!(draft(&pty), "typed while away", "{}", pty.vt.screen());
    // Quitting does not wait for a turn end that cannot arrive.
    pty.send(key::CTRL_U);
    pty.send(key::CTRL_D);
    pty.wait_for_exit(Duration::from_secs(20));
    assert!(
        pty.vt.screen().contains("was not stopped"),
        "{}",
        pty.vt.screen()
    );
    assert!(!daemon.dir.join("release-connection").exists());
    std::fs::write(daemon.dir.join("release-connection"), "release").unwrap();
    let journal = daemon.journals()[0].display().to_string();
    let mut again = daemon.attach(&["--resume", &journal]);
    until_shown(&mut again, "Finished after connection loss.");
    again.send(key::CTRL_D);
    again.wait_for_exit(Duration::from_secs(20));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fullscreen_quit_detaches_when_the_connection_drops_before_or_after_quit() {
    for quit_first in [false, true] {
        let daemon = Daemon::start(
            r#"{"steps":[
                {"text":"Completed before the outage."},
                {"calls":[{"id":"held","name":"bash","args":"{\"command\":\"touch fullscreen-held; while [ ! -e fullscreen-release ]; do sleep 0.02; done\"}"}]},
                {"text":"Finished after fullscreen detached."}
            ]}"#,
        );
        let relay = Relay::start(&daemon);
        let mut pty = daemon.terminal(&["--fullscreen", "--socket", relay.path.to_str().unwrap()]);
        pty.until(|vt| vt.screen().contains("Message bruh") && vt.screen().contains(" idle "));
        assert!(pty.vt.styled_document().2.is_some());
        pty.type_text("complete one fullscreen turn");
        pty.send(key::ENTER);
        until_shown(&mut pty, "Completed before the outage.");
        pty.type_text("hold this fullscreen turn");
        pty.send(key::ENTER);
        until_file(&mut pty, &daemon.dir.join("fullscreen-held"));
        pty.until_volatile(|vt| vt.screen().contains("interrupt"));

        if quit_first {
            // Keep the connection open but hold its bytes so neither the stop
            // nor its reply can pass. Lose the link only once quit is waiting.
            relay.hold.cancel();
            pty.send(key::CTRL_D);
            pty.until_volatile(|vt| vt.screen().contains("stopping the turn before quitting"));
        }
        relay.disconnect().await;
        if !quit_first {
            // The loss stays on screen, whatever is typed.
            pty.type_text("x");
            pty.send(b"\x7f");
            pty.until_volatile(|vt| {
                vt.screen().contains("⚠ disconnected")
                    && vt.screen().contains(" offline ")
                    && vt.screen().contains("daemon not running")
                    && vt.screen().contains("Message bruh")
            });
            assert!(!pty.vt.screen().contains("interrupt"));
            pty.until_volatile(|vt| vt.screen().contains("retrying in 3s"));
            pty.until_volatile(|vt| vt.screen().contains("retrying in 2s"));
            pty.send(key::CTRL_D);
        }
        assert!(pty.wait_for_exit(Duration::from_secs(20)).success());
        assert!(pty.vt.styled_document().2.is_none());
        let written = pty.written();
        assert!(written.contains("\x1b[?2004l"));
        assert!(written.contains("\x1b[?1006l"));
        assert!(
            pty.vt
                .transcript()
                .join("\n")
                .contains("Completed before the outage.")
        );

        // The daemon, not this terminal, still owns the original turn.
        std::fs::write(daemon.dir.join("fullscreen-release"), "release").unwrap();
        let journal = journal_with_input(&daemon, "hold this fullscreen turn");
        let mut again = daemon.terminal(&["--resume", journal.to_str().unwrap()]);
        until_shown(&mut again, "Finished after fullscreen detached.");
        again.send(key::CTRL_D);
        assert!(again.wait_for_exit(Duration::from_secs(20)).success());
    }
}

#[test]
fn a_restarted_daemon_is_reconnected_and_the_conversation_carries_on() {
    let mut daemon = Daemon::start(r#"{"steps":[{"text":"Answered before the restart."}]}"#);
    let mut pty = daemon.attach(&[]);
    pty.type_text("before");
    pty.send(key::ENTER);
    until_shown(&mut pty, "Answered before the restart.");
    pty.settle();
    pty.type_text("a draft across the restart");

    daemon.stop();
    pty.until_within(Duration::from_secs(20), |vt| {
        vt.status().contains("OFFLINE")
    });
    until_shown(&mut pty, "disconnected:");
    daemon.start_again(r#"{"steps":[{"text":"Answered after the restart."}]}"#);
    until_shown(&mut pty, "reconnected to the daemon");
    pty.until_within(Duration::from_secs(20), |vt| {
        !vt.status().contains("OFFLINE")
    });
    assert!(
        shows(&pty, "reopened it from its journal"),
        "{}",
        pty.vt.screen()
    );
    // The history came back from the journal, and the draft never left.
    assert!(
        shows(&pty, "Answered before the restart."),
        "{}",
        pty.vt.screen()
    );
    assert_eq!(
        draft(&pty),
        "a draft across the restart",
        "{}",
        pty.vt.screen()
    );
    pty.send(key::CTRL_U);
    pty.type_text("after");
    pty.send(key::ENTER);
    until_shown(&mut pty, "Answered after the restart.");
    pty.settle();
    pty.send(key::CTRL_D);
    pty.wait_for_exit(Duration::from_secs(20));
    assert_eq!(daemon.journals().len(), 1);
}

#[test]
fn retry_partials_are_sealed_once_on_the_shared_watch_path() {
    let daemon = Daemon::start(
        r#"{"steps":[
        {"reasoning":"Failed reasoning fragment.","text":"Failed response fragment.","error":"temporary fixture failure","retryable":true},
        {"text":"Successful retry response."}
    ]}"#,
    );
    let mut pty = daemon.attach(&["--think"]);
    pty.type_text("try this request");
    pty.send(key::ENTER);
    until_shown(&mut pty, "Successful retry response.");
    pty.settle();
    let transcript = pty.vt.transcript().join("\n");
    for text in [
        "Failed reasoning fragment.",
        "Failed response fragment.",
        "Successful retry response.",
    ] {
        assert_eq!(transcript.matches(text).count(), 1, "{transcript}");
    }
    assert_eq!(
        transcript
            .to_lowercase()
            .matches("provider attempt failed")
            .count(),
        1,
        "{transcript}"
    );
    pty.send(key::CTRL_D);
    pty.wait_for_exit(Duration::from_secs(20));
}

#[test]
fn an_empty_remote_child_view_opens_without_its_journal_and_tracks_deletion() {
    let script = serde_json::json!({"steps": [
        {"calls": [{"id":"create", "name":"script", "args": serde_json::json!({
            "source":"return await agents.spawn({name:'worker'});"
        }).to_string()}]},
        {"text":"Worker created."},
        {"agent":"worker", "calls": [{"id":"hold", "name":"bash", "args": serde_json::json!({
            "command":"touch child-started; while [ ! -e release-child ]; do sleep 0.02; done; echo child-complete"
        }).to_string()}]},
        {"agent":"worker", "text":"The remote worker answered."}
    ]}).to_string();
    let daemon = Daemon::start(&script);
    let mut pty = daemon.attach(&[]);
    pty.type_text("create the worker");
    pty.send(key::ENTER);
    until_shown(&mut pty, "Worker created.");
    pty.settle();
    let root = daemon.journals()[0].clone();
    let manifest = root
        .parent()
        .unwrap()
        .join("agents")
        .join(root.file_stem().unwrap())
        .join("agents.json");
    let agents: serde_json::Value =
        serde_json::from_slice(&std::fs::read(manifest).unwrap()).unwrap();
    let journal = PathBuf::from(
        agents
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["name"] == "worker")
            .unwrap()["journal"]
            .as_str()
            .unwrap(),
    );
    // The idle writer does no work here. Hide its pathname only while the
    // frontend selects the empty view, then restore it before driving a turn.
    let hidden = journal.with_extension("hidden");
    std::fs::rename(&journal, &hidden).unwrap();
    pty.type_text(":agent worker");
    pty.send(key::ENTER);
    until_shown(&mut pty, "viewing worker");
    assert!(
        !journal.exists(),
        "the empty remote view has no journal to read"
    );
    assert!(!shows(&pty, "The remote worker answered."));
    std::fs::rename(&hidden, &journal).unwrap();
    pty.type_text("reply in your own view");
    pty.send(key::ENTER);
    let started = Instant::now();
    while !daemon.dir.join("child-started").exists() {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "{}",
            pty.vt.screen()
        );
        pty.pump_for(Duration::from_millis(50));
    }
    std::fs::write(daemon.dir.join("release-child"), "release").unwrap();
    until_shown(&mut pty, "The remote worker answered.");
    pty.settle();
    pty.type_text(":root");
    pty.send(key::ENTER);
    until_shown(&mut pty, "Worker created.");
    std::fs::rename(&journal, &hidden).unwrap();
    pty.type_text(":agent worker");
    pty.send(key::ENTER);
    until_shown(&mut pty, "The remote worker answered.");
    assert!(
        !journal.exists(),
        "the populated remote view reads Watch, not this journal"
    );
    std::fs::rename(&hidden, &journal).unwrap();
    pty.type_text(":agents");
    pty.send(key::ENTER);
    until_shown(&mut pty, "AGENT");
    pty.type_text("dd");
    until_shown(&mut pty, "Deleted: worker");
    pty.send(key::ESC);
    until_shown(&mut pty, "back to root");
    pty.send(key::CTRL_D);
    pty.wait_for_exit(Duration::from_secs(20));
}

#[test]
fn tool_calls_render_live_and_on_reattach_as_in_process() {
    let script = r#"{"steps":[
        {"calls":[{"id":"c1","name":"bash","args":"{\"command\":\"echo attached-output\"}"}]},
        {"text":"Ran it."}
    ]}"#;
    let daemon = Daemon::start(script);
    let mut pty = daemon.attach(&[]);
    pty.type_text("run it");
    pty.send(key::ENTER);
    until_shown(&mut pty, "Ran it.");
    pty.settle();
    let live = harness::mask_timings(&pty.vt.transcript().join("\n"));
    pty.send(key::CTRL_D);
    pty.wait_for_exit(Duration::from_secs(20));

    let journal = daemon.journals()[0].display().to_string();
    let mut again = daemon.attach(&["--resume", &journal]);
    until_shown(&mut again, "Ran it.");
    again.settle();
    let replayed = harness::mask_timings(&again.vt.transcript().join("\n"));
    again.send(key::CTRL_D);
    again.wait_for_exit(Duration::from_secs(20));
    println!("--- live ---\n{live}\n--- replayed ---\n{replayed}");
    assert!(live.contains("attached-output"), "{live}");
    assert!(replayed.contains("attached-output"), "{replayed}");

    // The same script in-process draws the same tool rows.
    let mut local = Session::new(script).size(80, 24).start();
    local.type_text("run it");
    local.send(key::ENTER);
    local.until_within(Duration::from_secs(20), |vt| {
        vt.screen().contains("Ran it.")
    });
    local.settle();
    let in_process = harness::mask_timings(&local.vt.transcript().join("\n"));
    println!("--- in process ---\n{in_process}");
    let tool_rows = |text: &str| -> Vec<String> {
        text.lines()
            .filter(|line| line.contains("attached-output") || line.contains("Ran it."))
            .map(str::to_owned)
            .collect()
    };
    assert_eq!(tool_rows(&live), tool_rows(&in_process));
}

#[test]
fn ctrl_m_shows_the_daemons_mcp_servers_attached() {
    let daemon = Daemon::start_with(harness::daemon::Setup {
        config: Some(
            "version: 1\nmcp:\n  slow:\n    stdio:\n      command: /bin/sh\n      args: [\"-c\", \"sleep 1000\"]\n",
        ),
        ..harness::daemon::Setup::new(r#"{"steps":[]}"#)
    });
    let mut pty = daemon.terminal(&["--inline"]);
    // Without the kitty protocol, Ctrl-M is Enter.
    pty.vt.kitty = true;
    pty.until_within(Duration::from_secs(20), |vt| vt.prompt().is_some());
    pty.send(key::CTRL_M);
    pty.until_within(Duration::from_secs(20), |vt| {
        vt.rows()
            .iter()
            .any(|row| row.contains("slow") && row.contains("CONNECTING"))
    });
    assert!(
        !shows(&pty, "MCP runtime is unavailable"),
        "the attached terminal has the daemon's MCP runtime"
    );
}

#[test]
fn detaching_before_any_turn_omits_unwritten_resume_hint() {
    let daemon = Daemon::start(r#"{"steps":[]}"#);
    let mut pty = daemon.attach(&[]);
    pty.until_within(Duration::from_secs(20), |vt| vt.prompt().is_some());
    pty.send(key::CTRL_D);
    pty.wait_for_exit(Duration::from_secs(20));

    assert!(daemon.journals().is_empty(), "{:?}", daemon.journals());
    let written = pty.written();
    assert!(written.contains("detached from conversation "), "{written}");
    assert!(!written.contains("--resume"), "{written}");
}
