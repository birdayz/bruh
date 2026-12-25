//! RFC 0037's performance thresholds, measured: the terminal on an embedded
//! host, on this machine with the scripted model. Ignored by default (they
//! take a minute and measure the machine as much as the code); run them in
//! release:
//!
//! ```sh
//! cargo test --release --test embedded_performance -- --ignored --nocapture --test-threads=1
//! ```
//!
//! The in-process terminal they were judged against is gone (RFC 0037, stage
//! 2). `BRUH_BASELINE` names another bruh binary to measure beside this
//! build, interleaved run by run: a stage-1 build, whose terminal ran on
//! core's handles with `BRUH_IN_PROCESS=1`, which the baseline is given, or
//! any later build (which ignores it), such as `main` before a change.
//! Each probe prints its medians for every bruh it ran. They assert only that
//! each ran; the thresholds are judged in the PR that records the numbers.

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

/// The bruh binaries to measure: this build's (`None`), and the baseline
/// `BRUH_BASELINE` names, if any, first.
fn subjects() -> Vec<Option<std::path::PathBuf>> {
    let baseline = std::env::var_os("BRUH_BASELINE").map(std::path::PathBuf::from);
    baseline.map(Some).into_iter().chain([None]).collect()
}

fn label(subject: &Option<std::path::PathBuf>) -> &'static str {
    match subject {
        Some(_) => "baseline (BRUH_BASELINE)",
        None => "embedded host",
    }
}

/// `session`, run by `subject`.
fn run_by(session: Session, subject: &Option<std::path::PathBuf>) -> Session {
    match subject {
        Some(baseline) => session.program(baseline, &[("BRUH_IN_PROCESS", "1")]),
        None => session,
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
    // Interleaved, so a machine whose load drifts biases neither path.
    let subjects = subjects();
    let mut samples = vec![vec![]; subjects.len()];
    for _ in 0..RUNS {
        for (slot, subject) in subjects.iter().enumerate() {
            let started = Instant::now();
            let session = Session::new(r#"{"steps":[]}"#)
                .size(100, 30)
                .session()
                .config("tui:\n  scrollback-items: 30\n")
                .resume_path(journal.clone());
            let mut pty = run_by(session, subject).start_unready();
            pty.until_volatile_within(Duration::from_secs(60), |vt| vt.prompt().is_some());
            samples[slot].push(started.elapsed());
            pty.settle();
            quit(&mut pty);
        }
    }
    for (slot, subject) in subjects.iter().enumerate() {
        let label = label(subject);
        let median = median(samples[slot].clone());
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
    let subjects = subjects();
    let mut samples = vec![vec![]; subjects.len()];
    for _ in 0..3 {
        for (slot, subject) in subjects.iter().enumerate() {
            let mut pty = run_by(Session::new(&script).size(100, 30), subject).start();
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
                samples[slot].push(sent.elapsed());
                pty.pump_for(Duration::from_millis(80));
            }
            // Still streaming throughout, or the numbers say nothing.
            assert!(
                !pty.vt.screen().contains("Line 399 of"),
                "the turn ended before the keystrokes did"
            );
            pty.until_within(Duration::from_secs(60), |vt| vt.screen().contains("done ·"));
            // Ctrl-D quits from an empty prompt only.
            pty.send(key::CTRL_U);
            quit(&mut pty);
        }
    }
    for (slot, subject) in subjects.iter().enumerate() {
        let label = label(subject);
        let median = median(samples[slot].clone());
        let p90 = percentile(samples[slot].clone(), 0.9);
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
    let subjects = subjects();
    let (mut samples, mut walls) = (vec![vec![]; subjects.len()], vec![vec![]; subjects.len()]);
    for _ in 0..5 {
        for (slot, subject) in subjects.iter().enumerate() {
            let mut pty = run_by(Session::new(&script).size(100, 30), subject).start();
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
    for (slot, subject) in subjects.iter().enumerate() {
        let label = label(subject);
        let cpu = median(samples[slot].clone());
        let wall = median(walls[slot].clone());
        println!("CPU for a streamed turn, {label}: median {cpu:?} over {wall:?} (5 runs)");
    }
}

/// One streamed turn under `perf record` (flat: this machine allows no call
/// graphs to unprivileged users), for each bruh measured:
/// `BRUH_PERF_OUT` names a directory for `baseline.data` and
/// `embedded.data`. Startup and quitting are in the profile too.
#[test]
#[ignore]
fn profile_a_streamed_turn() {
    let Some(out) = std::env::var_os("BRUH_PERF_OUT").map(std::path::PathBuf::from) else {
        eprintln!("set BRUH_PERF_OUT to a directory");
        return;
    };
    std::fs::create_dir_all(&out).unwrap();
    let script = streaming_script();
    for subject in subjects() {
        let name = if subject.is_some() {
            "baseline"
        } else {
            "embedded"
        };
        let data = out.join(format!("{name}.data"));
        let data = data.to_str().unwrap();
        let session = Session::new(&script)
            .size(100, 30)
            .wrapped(&["perf", "record", "-q", "-F", "2999", "-o", data, "--"]);
        let mut pty = run_by(session, &subject).start();
        pty.settle();
        pty.type_text("stream please");
        pty.send(key::ENTER);
        pty.until_within(Duration::from_secs(120), |vt| {
            vt.screen().contains("done ·")
        });
        quit(&mut pty);
    }
}

/// Resuming the 10,000-entry journal to its first frame, under `perf record`
/// as [`profile_a_streamed_turn`] is: `first-baseline.data` and
/// `first-embedded.data` in `BRUH_PERF_OUT`.
#[test]
#[ignore]
fn profile_the_first_frame() {
    let Some(out) = std::env::var_os("BRUH_PERF_OUT").map(std::path::PathBuf::from) else {
        eprintln!("set BRUH_PERF_OUT to a directory");
        return;
    };
    std::fs::create_dir_all(&out).unwrap();
    let journal = big_journal(10_000);
    for subject in subjects() {
        let name = if subject.is_some() {
            "first-baseline"
        } else {
            "first-embedded"
        };
        let data = out.join(format!("{name}.data"));
        let data = data.to_str().unwrap();
        let session = Session::new(r#"{"steps":[]}"#)
            .size(100, 30)
            .session()
            .config("tui:\n  scrollback-items: 30\n")
            .resume_path(journal.clone())
            .wrapped(&["perf", "record", "-q", "-F", "9999", "-o", data, "--"]);
        let mut pty = run_by(session, &subject).start_unready();
        pty.until_volatile_within(Duration::from_secs(60), |vt| vt.prompt().is_some());
        // Quit at once: what follows the first frame is not its cost.
        quit(&mut pty);
    }
}
