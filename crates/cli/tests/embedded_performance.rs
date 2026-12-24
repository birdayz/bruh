//! RFC 0037's performance thresholds, measured: the terminal on an embedded
//! host against the in-process terminal on core's handles, on this machine
//! with the scripted model. Ignored by default (they take a minute and
//! measure the machine as much as the code); run them in release:
//!
//! ```sh
//! cargo test --release --test embedded_performance -- --ignored --nocapture --test-threads=1
//! ```
//!
//! Each prints its medians for both paths. They assert only that both ran;
//! the thresholds are judged in the PR that records the numbers.

#![cfg(unix)]

mod harness;

use harness::{Session, key};
use std::time::{Duration, Instant};

const RUNS: usize = 7;

fn median(mut samples: Vec<Duration>) -> Duration {
    samples.sort();
    samples[samples.len() / 2]
}

fn percentile(mut samples: Vec<Duration>, p: f64) -> Duration {
    samples.sort();
    samples[((samples.len() - 1) as f64 * p).round() as usize]
}

fn label(in_process: bool) -> &'static str {
    if in_process {
        "in process (BRUH_IN_PROCESS=1)"
    } else {
        "embedded host"
    }
}

/// A journal of `entries` items, alternating questions and answers of a few
/// lines each, in the session directory.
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

/// Spawn to the first frame with the prompt, resuming a 10,000-entry journal
/// with the default scrollback window (30 items written before it).
#[test]
#[ignore]
fn first_frame_resuming_a_10000_entry_journal() {
    let journal = big_journal(10_000);
    let mut results = vec![];
    for in_process in [true, false] {
        let mut samples = vec![];
        for _ in 0..RUNS {
            let started = Instant::now();
            let mut pty = Session::new(r#"{"steps":[]}"#)
                .size(100, 30)
                .session()
                .config("tui:\n  scrollback-items: 30\n")
                .resume_path(journal.clone())
                .in_process(in_process)
                .start_unready();
            pty.until_volatile_within(Duration::from_secs(60), |vt| vt.prompt().is_some());
            samples.push(started.elapsed());
            pty.settle();
            quit(&mut pty);
        }
        results.push((label(in_process), median(samples)));
    }
    for (label, median) in &results {
        println!("first frame, 10,000 entries, {label}: median {median:?} of {RUNS}");
    }
}

/// A long answer streamed in small deltas: about 200 a second for ten seconds.
fn streaming_script() -> String {
    let text: String = (0..400)
        .map(|i| format!("Line {i} of the streamed answer, with *some* markdown in it.\n"))
        .collect();
    serde_json::json!({"steps": [{"text": text, "chunk": 12, "delta_delay_ms": 5}]}).to_string()
}

/// Keystroke to the frame showing it, while a turn streams.
#[test]
#[ignore]
fn keystroke_to_frame_while_streaming() {
    let script = streaming_script();
    let mut results = vec![];
    for in_process in [true, false] {
        let mut samples = vec![];
        for _ in 0..3 {
            let mut pty = Session::new(&script)
                .size(100, 30)
                .in_process(in_process)
                .start();
            pty.type_text("stream please");
            pty.send(key::ENTER);
            pty.until_volatile(|vt| vt.screen().contains("Line 20 of"));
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
                samples.push(sent.elapsed());
                pty.pump_for(Duration::from_millis(80));
            }
            // Still streaming throughout, or the numbers say nothing.
            assert!(
                !pty.vt.screen().contains("Line 399 of"),
                "the turn ended before the keystrokes did"
            );
            pty.until_within(Duration::from_secs(60), |vt| vt.screen().contains("done ·"));
            quit(&mut pty);
        }
        results.push((
            label(in_process),
            median(samples.clone()),
            percentile(samples, 0.9),
        ));
    }
    for (label, median, p90) in &results {
        println!(
            "keystroke to frame while streaming, {label}: median {median:?}, p90 {p90:?} (90 keys)"
        );
    }
}

/// CPU the whole process spends on one streamed turn, from submitting it to
/// its footer.
#[test]
#[ignore]
fn cpu_for_a_streamed_turn() {
    let script = streaming_script();
    let mut results = vec![];
    for in_process in [true, false] {
        let mut samples = vec![];
        let mut walls = vec![];
        for _ in 0..5 {
            let mut pty = Session::new(&script)
                .size(100, 30)
                .in_process(in_process)
                .start();
            pty.settle();
            let before = pty.cpu_time();
            let started = Instant::now();
            pty.type_text("stream please");
            pty.send(key::ENTER);
            pty.until_within(Duration::from_secs(60), |vt| vt.screen().contains("done ·"));
            walls.push(started.elapsed());
            samples.push(pty.cpu_time() - before);
            quit(&mut pty);
        }
        results.push((label(in_process), median(samples), median(walls)));
    }
    for (label, cpu, wall) in &results {
        println!("CPU for a streamed turn, {label}: median {cpu:?} over {wall:?} (5 runs)");
    }
}
