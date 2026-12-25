//! The full-screen iocraft prototype (`--renderer fullscreen-iocraft`)
//! measured beside the inline terminal, interleaved run by run, with the
//! scripted model: RFC 0037's probes (first frame resuming 10,000 entries,
//! keystroke to frame while streaming, CPU for a streamed turn) and idle CPU.
//! Ignored by default; run them in release:
//!
//! ```sh
//! cargo test --release --test fullscreen_iocraft_performance -- --ignored --nocapture --test-threads=1
//! ```

#![cfg(unix)]

mod harness;

use harness::{Session, key};
use std::time::{Duration, Instant};

const RENDERERS: [&str; 2] = ["inline", "fullscreen-iocraft"];

fn median(mut samples: Vec<Duration>) -> Duration {
    samples.sort();
    samples[samples.len() / 2]
}

fn percentile(mut samples: Vec<Duration>, p: f64) -> Duration {
    samples.sort();
    samples[((samples.len() - 1) as f64 * p).round() as usize]
}

fn with(session: Session, renderer: &str) -> Session {
    session.args(&["--renderer", renderer])
}

/// A journal of `entries` items, alternating questions and answers.
fn big_journal(entries: usize) -> std::path::PathBuf {
    use bruh_core::session_store::SessionStore;
    let dir = Session::directory();
    let path = dir.join(".bruh/sessions/big.jsonl");
    if path.exists() {
        return path;
    }
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let store = bruh_session_store::LocalStore::new(&dir.join(".bruh")).unwrap();
    let meta = bruh_core::session::Meta {
        provider: bruh_core::provider::ProviderId::default_instance("mock"),
        model: "mock-1".into(),
        cwd: dir.display().to_string(),
    };
    let mut writer = store.create(&path, &meta).unwrap();
    for i in 0..entries {
        let item = if i % 2 == 0 {
            bruh_core::Item::user(format!("question {i}: what does the {i}th module do?"))
        } else {
            bruh_core::Item::assistant(format!(
                "Answer {i}. It parses the input, checks **every** field and \
                 returns `Ok(())` when the record is whole.\n\n- one\n- two\n- three"
            ))
        };
        writer.append(&item).unwrap();
    }
    drop(writer);
    path
}

fn quit(pty: &mut harness::Pty) {
    pty.send(key::CTRL_D);
    pty.wait_for_exit(Duration::from_secs(60));
}

#[test]
#[ignore]
fn first_frame_resuming_a_10000_entry_journal() {
    let journal = big_journal(10_000);
    let mut samples = vec![vec![]; RENDERERS.len()];
    for _ in 0..7 {
        for (slot, renderer) in RENDERERS.iter().enumerate() {
            let started = Instant::now();
            let session = Session::new(r#"{"steps":[]}"#)
                .size(100, 30)
                .session()
                .config("tui:\n  scrollback-items: 30\n")
                .resume_path(journal.clone());
            let mut pty = with(session, renderer).start_unready();
            pty.until_volatile_within(Duration::from_secs(60), |vt| {
                vt.prompt().is_some() && vt.screen().contains("Answer 9999")
            });
            samples[slot].push(started.elapsed());
            pty.settle();
            quit(&mut pty);
        }
    }
    for (slot, renderer) in RENDERERS.iter().enumerate() {
        let all = samples[slot].clone();
        println!(
            "first frame, 10,000 entries, {renderer}: median {:?} of 7 (min {:?})",
            median(all.clone()),
            all.iter().min().unwrap()
        );
    }
}

fn streaming_script() -> String {
    let text: String = (0..400)
        .map(|i| format!("Line {i} of the streamed answer, with *some* markdown in it.\n"))
        .collect();
    serde_json::json!({"steps": [{"text": text, "chunk": 12, "delta_delay_ms": 5}]}).to_string()
}

#[test]
#[ignore]
fn keystroke_to_frame_while_streaming() {
    let script = streaming_script();
    let mut samples = vec![vec![]; RENDERERS.len()];
    for _ in 0..3 {
        for (slot, renderer) in RENDERERS.iter().enumerate() {
            let mut pty = with(Session::new(&script).size(100, 30), renderer).start();
            pty.type_text("stream please");
            pty.send(key::ENTER);
            // Wrapped where the renderer's width puts it: words, not rows.
            pty.until_volatile(|vt| {
                vt.screen()
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .contains("Line 20 of")
            });
            let mut typed = String::new();
            for i in 0..30 {
                let c = char::from(b'a' + (i % 26) as u8);
                typed.push(c);
                let sent = Instant::now();
                pty.send(c.to_string().as_bytes());
                while pty.vt.typed() != typed {
                    assert!(sent.elapsed() < Duration::from_secs(10), "keystroke lost");
                    pty.pump(Duration::from_millis(1));
                }
                samples[slot].push(sent.elapsed());
                pty.pump_for(Duration::from_millis(80));
            }
            assert!(
                !pty.vt.screen().contains("done ·"),
                "the turn ended before the keystrokes did"
            );
            pty.until_within(Duration::from_secs(60), |vt| vt.screen().contains("done ·"));
            pty.send(key::CTRL_U);
            quit(&mut pty);
        }
    }
    for (slot, renderer) in RENDERERS.iter().enumerate() {
        println!(
            "keystroke to frame while streaming, {renderer}: median {:?}, p90 {:?} (90 keys)",
            median(samples[slot].clone()),
            percentile(samples[slot].clone(), 0.9)
        );
    }
}

#[test]
#[ignore]
fn cpu_for_a_streamed_turn() {
    let script = streaming_script();
    let (mut samples, mut walls) = (vec![vec![]; RENDERERS.len()], vec![vec![]; RENDERERS.len()]);
    for _ in 0..5 {
        for (slot, renderer) in RENDERERS.iter().enumerate() {
            let mut pty = with(Session::new(&script).size(100, 30), renderer).start();
            pty.settle();
            let before = pty.cpu_time();
            let started = Instant::now();
            pty.type_text("stream please");
            pty.send(key::ENTER);
            pty.until_within(Duration::from_secs(60), |vt| vt.screen().contains("done ·"));
            walls[slot].push(started.elapsed());
            samples[slot].push(pty.cpu_time() - before);
            quit(&mut pty);
        }
    }
    for (slot, renderer) in RENDERERS.iter().enumerate() {
        println!(
            "CPU for a streamed turn, {renderer}: median {:?} over {:?} (5 runs)",
            median(samples[slot].clone()),
            median(walls[slot].clone())
        );
    }
}

#[test]
#[ignore]
fn idle_cpu() {
    for renderer in RENDERERS {
        let mut pty = with(
            Session::new(&harness::says("hello")).size(100, 30),
            renderer,
        )
        .start();
        pty.type_text("hi");
        pty.send(key::ENTER);
        pty.until_within(Duration::from_secs(60), |vt| vt.screen().contains("done ·"));
        // Let startup's late wake (RFC 0037: about 1.6 s) pass.
        pty.pump_for(Duration::from_secs(3));
        let before = pty.cpu_time();
        pty.pump_for(Duration::from_secs(10));
        let spent = pty.cpu_time() - before;
        println!("idle CPU over 10 s, {renderer}: {spent:?}");
        quit(&mut pty);
    }
}
