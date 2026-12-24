//! The terminal must look the same whichever process runs the agent.
//!
//! `BRUH_IN_PROCESS=1 bruh` runs the agent in process on core's handles;
//! `bruh` hosts it in process behind `BruhService` and attaches to that
//! (RFC 0037); `bruh --attach` runs the same terminal on a daemon
//! conversation, fed by the `Watch` stream and RPCs instead of core's own
//! handles (RFC 0028). Each case here drives one scripted conversation all
//! three ways with the same keys and compares everything a person could see,
//! the embedded host's and the daemon's against core's handles: every row
//! that scrolled away and the screen, with colour, weight, background and
//! hyperlinks, the cursor, and the window title.
//!
//! Masked, because two runs of either kind disagree about them: elapsed times
//! and rates, random UUIDs (task owners, delivery owners), and the journal's
//! file name, since the daemon names its own `web-<id>.jsonl` (see
//! `docs/specs/daemon.md`).

#![cfg(unix)]

mod harness;

use harness::daemon::{Daemon, Setup};
use harness::{Pty, Session, key};
use std::ops::{Deref, DerefMut};
use std::time::Duration;

/// One conversation, as both terminals are given it.
struct Case<'a> {
    script: &'a str,
    /// A journal both resume, written to `.bruh/sessions/resume.jsonl`: an
    /// empty one when `Some(vec![])`. Its name is then the same both ways,
    /// which matters wherever the banner's path wraps.
    journal: Option<Vec<u8>>,
    think: bool,
    context: Option<&'a str>,
    config: Option<&'a str>,
    cols: u16,
    rows: u16,
}

impl<'a> Case<'a> {
    fn new(script: &'a str) -> Self {
        Case {
            script,
            journal: None,
            think: false,
            context: None,
            config: None,
            cols: 80,
            rows: 24,
        }
    }

    fn journal(mut self, journal: Vec<u8>) -> Self {
        self.journal = Some(journal);
        self
    }

    fn think(mut self) -> Self {
        self.think = true;
        self
    }

    fn context(mut self, context: &'a str) -> Self {
        self.context = Some(context);
        self
    }

    fn config(mut self, config: &'a str) -> Self {
        self.config = Some(config);
        self
    }

    fn size(mut self, cols: u16, rows: u16) -> Self {
        self.cols = cols;
        self.rows = rows;
        self
    }

    /// Run `drive` in process, on an embedded host and attached to a daemon,
    /// and require the same picture at every checkpoint it records and once
    /// it is done.
    fn same(self, drive: impl Fn(&mut Run)) {
        let local = self.in_process(&drive, true);
        let embedded = self.in_process(&drive, false);
        let attached = self.attached(&drive);
        let labels = |seen: &[(String, Seen)]| -> Vec<String> {
            seen.iter().map(|(label, _)| label.clone()).collect()
        };
        let mut report = String::new();
        for (kind, other) in [("embedded", &embedded), ("attached", &attached)] {
            assert_eq!(labels(&local), labels(other), "{kind} checkpoints");
            for ((label, local), (_, other)) in local.iter().zip(other) {
                if local != other {
                    report += &format!(
                        "=== {label}: {kind} differs from in process ===\n{}",
                        difference(local, other)
                    );
                }
            }
        }
        assert!(report.is_empty(), "{report}");
    }

    /// Where the resumed journal goes, after the directory is fresh.
    fn place_journal(&self) -> Option<std::path::PathBuf> {
        let journal = self.journal.as_ref()?;
        let dir = Session::directory();
        let path = dir.join(".bruh/sessions/resume.jsonl");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        if journal.is_empty() {
            use bruh_core::session_store::SessionStore;
            let store = bruh_session_store::LocalStore::new(&dir.join(".bruh")).unwrap();
            let meta = bruh_core::session::Meta {
                provider: bruh_core::provider::ProviderId::default_instance("mock"),
                model: "mock-1".into(),
                cwd: dir.display().to_string(),
            };
            drop(store.create(&path, &meta).unwrap());
        } else {
            std::fs::write(&path, journal).unwrap();
        }
        Some(path)
    }

    /// The terminal in process: on core's handles, or (`core: false`) on an
    /// embedded host.
    fn in_process(&self, drive: &impl Fn(&mut Run), core: bool) -> Vec<(String, Seen)> {
        let _ = std::fs::remove_dir_all(Session::directory());
        let mut session = Session::new(self.script)
            .size(self.cols, self.rows)
            .in_process(core)
            .session();
        if let Some(path) = self.place_journal() {
            session = session.resume_path(path);
        }
        if self.think {
            session = session.think();
        }
        if let Some(context) = self.context {
            session = session.context(context);
        }
        if let Some(config) = self.config {
            session = session.config(config);
        }
        let mut pty = session.start();
        Run::new(&mut pty).finish(drive)
    }

    fn attached(&self, drive: &impl Fn(&mut Run)) -> Vec<(String, Seen)> {
        let daemon = Daemon::start_with(Setup {
            script: self.script,
            config: self.config,
            context: self.context,
            cols: self.cols,
            rows: self.rows,
        });
        let journal = self.place_journal().map(|path| path.display().to_string());
        let mut args: Vec<&str> = Vec::new();
        if self.think {
            args.push("--think");
        }
        if let Some(journal) = &journal {
            args.extend(["--resume", journal]);
        }
        let mut pty = daemon.attach(&args);
        Run::new(&mut pty).finish(drive)
    }
}

/// One terminal being driven, and what it has looked like so far.
struct Run<'a> {
    pty: &'a mut Pty,
    seen: Vec<(String, Seen)>,
}

impl<'a> Run<'a> {
    fn new(pty: &'a mut Pty) -> Self {
        Run {
            pty,
            seen: Vec::new(),
        }
    }

    fn finish(mut self, drive: &impl Fn(&mut Run)) -> Vec<(String, Seen)> {
        drive(&mut self);
        self.look("end");
        quit(self.pty);
        self.seen
    }

    /// Record the picture once the terminal is quiet.
    fn look(&mut self, label: &str) {
        self.pty.settle();
        self.seen.push((label.into(), Seen::of(self.pty)));
    }

    /// Record the picture as it is now, while something animates: a spinner
    /// frame is not a difference, so every frame is the same glyph here.
    fn glance(&mut self, label: &str) {
        // Between frames, as a terminal shows them.
        self.pty.finish_frame();
        let mut seen = Seen::of(self.pty);
        for row in &mut seen.rows {
            let spinning = row.chars().any(|c| ('\u{2800}'..='\u{28ff}').contains(&c));
            *row = row
                .chars()
                .map(|c| {
                    if ('\u{2800}'..='\u{28ff}').contains(&c) {
                        '⠿'
                    } else {
                        c
                    }
                })
                .collect();
            // A running call shows its elapsed time only after a second, and
            // masking it leaves the row that much narrower than the padding
            // after it. Whether a second has gone by is timing, so only the
            // row's text is compared.
            if spinning {
                *row = row.trim_end_matches(' ').to_string();
            }
        }
        self.seen.push((label.into(), seen));
    }
}

impl Deref for Run<'_> {
    type Target = Pty;
    fn deref(&self) -> &Pty {
        self.pty
    }
}

impl DerefMut for Run<'_> {
    fn deref_mut(&mut self) -> &mut Pty {
        self.pty
    }
}

fn quit(pty: &mut Pty) {
    pty.send(key::CTRL_D);
    pty.wait_for_exit(Duration::from_secs(60));
}

/// What a person sees, once the terminal has gone quiet.
///
/// The live region keeps the rows it has grown to as blanks above the prompt
/// until history takes them (`live_rows`' floor in the TUI), so how many
/// blanks sit there is the tallest frame a terminal happened to draw, which
/// is timing, not parity. Those blanks, and the empty rows above the first
/// one written, are left out; every other blank row is compared. Under an
/// alternate screen the primary rows it covers are included
/// (`styled_document`), and the blanks they end in are the same leftover. A
/// held blank also moves everything up a row, so the cursor's row is
/// counted from the end.
#[derive(PartialEq)]
struct Seen {
    rows: Vec<String>,
    /// Column, visibility, and how many rows follow the cursor's, to the last written one.
    cursor: (usize, bool, usize),
    title: Option<String>,
}

impl Seen {
    fn of(pty: &Pty) -> Self {
        let (document, cursor_row, alternate) = pty.vt.styled_document();
        let mut rows: Vec<String> = document
            .iter()
            .map(|row| {
                let masked = mask_receipt(&mask_uuids(&mask_journal(&harness::mask_timings(row))));
                // A masked time is not as wide as the one it replaced, so
                // the padding after it cannot be compared. A nested call's
                // time is left out under a millisecond, so whether its row
                // has one at all is timing too.
                if masked.contains("<t>") || masked.contains("<rate>") || nested_call(&masked) {
                    masked.trim_end_matches(' ').replace("<t> ", "")
                } else {
                    masked
                }
            })
            .collect();
        let last = rows.iter().rposition(|row| !row.is_empty()).unwrap_or(0);
        let after = last.saturating_sub(cursor_row);
        rows.truncate(last + 1);
        if let Some(alternate) = alternate.filter(|at| *at <= rows.len()) {
            // The covered screen ends where its live region was: what it held
            // there is the same leftover as above a prompt.
            let held = rows[..alternate]
                .iter()
                .rev()
                .take_while(|row| row.is_empty())
                .count();
            rows.drain(alternate - held..alternate);
        } else if let Some(prompt) = rows.iter().rposition(|row| is_prompt(row)) {
            let held = rows[..prompt]
                .iter()
                .rev()
                .take_while(|row| row.is_empty())
                .count();
            rows.drain(prompt - held..prompt);
        }
        let first = rows.iter().position(|row| !row.is_empty()).unwrap_or(0);
        rows.drain(..first);
        mask_daemon(&mut rows);
        Seen {
            rows,
            cursor: (pty.vt.cx, pty.vt.visible, after),
            title: pty
                .vt
                .titles
                .last()
                .map(|title| harness::mask_timings(title)),
        }
    }
}

/// The prompt row: `>` with or without a draft, under its styles.
fn is_prompt(row: &str) -> bool {
    let plain = plain_text(row);
    plain == ">" || plain.starts_with("> ")
}

/// A styled row's text without its `⟦…⟧` style marks.
fn plain_text(row: &str) -> String {
    let mut plain = String::new();
    let mut style = false;
    for c in row.chars() {
        match c {
            '⟦' => style = true,
            '⟧' => style = false,
            c if !style => plain.push(c),
            _ => {}
        }
    }
    plain
}

/// A script's nested call row: four columns in, then a settled call's glyph.
fn nested_call(row: &str) -> bool {
    plain_text(row)
        .strip_prefix("    ")
        .and_then(|rest| rest.chars().next())
        .is_some_and(|glyph| "✎•❯✘".contains(glyph))
}

/// The banner's `daemon` row, which names the socket attached and says
/// `none` in process: the one row that differs by design. A socket path
/// wider than a narrow terminal wraps, so its continuation rows go with it.
fn mask_daemon(rows: &mut Vec<String>) {
    const LABEL: &str = "⟦dim⟧daemon";
    let Some(at) = rows.iter().position(|row| row.contains(LABEL)) else {
        return;
    };
    let start = rows[at].find(LABEL).unwrap() + LABEL.len();
    rows[at] = format!("{} <daemon>", &rows[at][..start]);
    while rows
        .get(at + 1)
        .is_some_and(|row| !row.contains('│') && !row.contains('╰'))
    {
        rows.remove(at + 1);
    }
}

/// A journal's file name in the sessions directory, which only names it.
fn mask_journal(row: &str) -> String {
    const DIR: &str = "/.bruh/sessions/";
    let Some(at) = row.find(DIR) else {
        return row.to_string();
    };
    let name = at + DIR.len();
    match row[name..].find(".jsonl") {
        Some(end) => format!("{}<journal>{}", &row[..name], &row[name + end..]),
        None => row.to_string(),
    }
}

/// Whether a background task had started when its receipt was written is a
/// race in core, the same in either process.
///
/// The receipt is a long line and the transcript clips it at a fixed width, so
/// "running" (one character wider than "queued") also moves where the clip
/// lands and the row differs by a character that masking cannot restore. Keep
/// the row only up to the status; what follows is core's constant wording.
fn mask_receipt(row: &str) -> String {
    let row = row.replace(r#""status":"running""#, r#""status":"queued""#);
    const STATUS: &str = r#""status":"queued""#;
    match row.find(STATUS) {
        Some(at) if row.contains(r#"{"future_id":"#) => row[..at + STATUS.len()].to_string(),
        _ => row,
    }
}

/// Random UUIDs, which differ between any two processes.
fn mask_uuids(row: &str) -> String {
    let chars: Vec<char> = row.chars().collect();
    let shape = |at: usize| -> bool {
        at + 36 <= chars.len()
            && chars[at..at + 36].iter().enumerate().all(|(i, c)| match i {
                8 | 13 | 18 | 23 => *c == '-',
                _ => c.is_ascii_hexdigit(),
            })
    };
    let (mut out, mut at) = (String::new(), 0);
    while at < chars.len() {
        if shape(at) {
            out.push_str("<uuid>");
            at += 36;
        } else {
            out.push(chars[at]);
            at += 1;
        }
    }
    out
}

/// Both pictures, row against row, marking the rows that differ.
fn difference(local: &Seen, attached: &Seen) -> String {
    let mut out = String::new();
    if local.cursor != attached.cursor {
        out += &format!(
            "cursor: in process {:?}, attached {:?}\n",
            local.cursor, attached.cursor
        );
    }
    if local.title != attached.title {
        out += &format!(
            "title: in process {:?}, attached {:?}\n",
            local.title, attached.title
        );
    }
    for (at, line) in diff(&local.rows, &attached.rows) {
        out += &format!("{at}{line}\n");
    }
    out
}

/// A line diff: `' '` both, `'-'` only in process, `'+'` only attached.
fn diff<'a>(a: &'a [String], b: &'a [String]) -> Vec<(char, &'a str)> {
    let mut lcs = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            lcs[i][j] = if a[i] == b[j] {
                lcs[i + 1][j + 1] + 1
            } else {
                lcs[i + 1][j].max(lcs[i][j + 1])
            };
        }
    }
    let (mut i, mut j, mut out) = (0, 0, Vec::new());
    while i < a.len() || j < b.len() {
        if i < a.len() && j < b.len() && a[i] == b[j] {
            out.push((' ', a[i].as_str()));
            i += 1;
            j += 1;
        } else if j < b.len() && (i == a.len() || lcs[i][j + 1] >= lcs[i + 1][j]) {
            out.push(('+', b[j].as_str()));
            j += 1;
        } else {
            out.push(('-', a[i].as_str()));
            i += 1;
        }
    }
    out
}

fn submit(pty: &mut Pty, text: &str) {
    pty.type_text(text);
    pty.send(key::ENTER);
}

/// Press a key that changes what is on screen, and wait for it to have.
///
/// Settling on silence alone returns early on a loaded machine, and the next
/// key then lands on a screen the program has not finished leaving.
fn press(pty: &mut Pty, keys: &[u8]) {
    let before = pty.vt.screen();
    pty.send(keys);
    pty.until_within(Duration::from_secs(60), |vt| vt.screen() != before);
    pty.settle();
}

fn until_shown(pty: &mut Pty, text: &str) {
    let wanted = text.to_string();
    pty.until_within(Duration::from_secs(60), move |vt| {
        vt.transcript().iter().any(|row| row.contains(&wanted))
    });
}

/// Release a fixture waiting in this test's directory for `name`.
fn release(name: &str) {
    std::fs::write(Session::directory().join(name), "release").unwrap();
}

/// Wait until a fixture has created `name` in this test's directory.
fn until_file(pty: &mut Pty, name: &str) {
    let path = Session::directory().join(name);
    let started = std::time::Instant::now();
    while !path.exists() {
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "waiting for {name}\n{}",
            pty.vt.screen()
        );
        pty.pump_for(Duration::from_millis(20));
    }
}

/// A bash call that holds until `release` exists, after creating `entered`.
fn held_bash(id: &str, entered: &str, release: &str, output: &str) -> serde_json::Value {
    serde_json::json!({"id": id, "name": "bash", "args": serde_json::json!({
        "command": format!("touch {entered}; while [ ! -e {release} ]; do sleep 0.02; done; echo {output}")
    }).to_string()})
}

/// Wait until the last turn has ended: the prompt is back, nothing runs, and
/// the turn's footer is under its `── YOU` header. An idle agent alone is not
/// that: its turn's end may not have reached the terminal yet, and a message
/// typed then would join the same turn in one terminal and start a new one in
/// another.
fn until_idle(pty: &mut Pty) {
    pty.until_within(Duration::from_secs(60), |vt| {
        vt.prompt().is_some()
            && !vt.status().contains("TOOLCLL")
            && !vt.status().contains("RUN")
            && last_turn_ended(&vt.transcript())
    });
}

/// Whether a turn footer ("  done · 1 tool · …") follows the last `── YOU`.
fn last_turn_ended(rows: &[String]) -> bool {
    let Some(header) = rows.iter().rposition(|row| row.starts_with("── YOU")) else {
        return true;
    };
    rows[header..].iter().any(|row| {
        let Some(rest) = row.strip_prefix("  ") else {
            return false;
        };
        let mut parts = rest.split(" · ");
        let label = parts.next().unwrap_or_default();
        let tools = parts.next().unwrap_or_default();
        !label.is_empty()
            && !label.contains(' ')
            && tools
                .split_once(' ')
                .is_some_and(|(n, word)| n.parse::<usize>().is_ok() && word.starts_with("tool"))
    })
}

#[test]
fn startup() {
    Case::new(r#"{"steps":[]}"#).same(|_| {});
}

#[test]
fn a_plain_answer() {
    Case::new(&harness::says("Hello from the model.")).same(|pty| {
        submit(pty, "say hello");
        until_shown(pty, "Hello from the model.");
        until_idle(pty);
    });
}

#[test]
fn markdown() {
    let text = "# Heading\n\nSome **bold**, *italic* and `code`, with [a link](https://example.com).\n\n- one\n- two\n  - nested\n\n1. first\n2. second\n\n> quoted\n\n```rust\nfn main() {\n    println!(\"hi\");\n}\n```\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\nDone.";
    // In one delta. How a code block is highlighted depends on how much of it
    // had arrived when its rows were laid out, and `Watch` gathers streamed
    // text into frames where core's handles deliver every delta: streamed in
    // small pieces, the terminal on core's handles colours `main` from a
    // parse of the unfinished block. Streaming itself is compared below.
    let script = serde_json::json!({"window": 200000, "steps": [{
        "text": text, "chunk": text.len(), "usage": {"input": 100, "output": 10}
    }]})
    .to_string();
    Case::new(&script).same(|pty| {
        submit(pty, "format something");
        until_shown(pty, "Done.");
        until_idle(pty);
    });
}

#[test]
fn tool_calls() {
    Case::new(
        r#"{"window":200000,"steps":[
        {"calls":[
            {"id":"a","name":"bash","args":"{\"command\":\"while [ ! -e second-done ]; do sleep 0.02; done; sleep 0.5; echo first-output\"}"},
            {"id":"b","name":"bash","args":"{\"command\":\"echo second-output; touch second-done; exit 3\"}"}
        ],"usage":{"input":120,"output":12}},
        {"calls":[{"id":"c","name":"read","args":"{\"path\":\"script.json\",\"limit\":2}"}],"usage":{"input":200,"output":20}},
        {"text":"Ran the tools.","usage":{"input":300,"output":30}}
    ]}"#,
    )
    .same(|pty| {
        submit(pty, "run some tools");
        until_shown(pty, "Ran the tools.");
        until_idle(pty);
    });
}

#[test]
fn reasoning() {
    Case::new(
        r#"{"window":200000,"steps":[
        {"reasoning":"Thinking about it **carefully**.","text":"Thought it through.","usage":{"input":100,"output":10}}
    ]}"#,
    )
    .think()
    .same(|pty| {
        submit(pty, "think");
        until_shown(pty, "Thought it through.");
        until_idle(pty);
    });
}

#[test]
fn a_retried_attempt() {
    Case::new(
        r#"{"steps":[
        {"reasoning":"Failed reasoning.","text":"Failed partial.","error":"temporary fixture failure","retryable":true},
        {"text":"Successful retry."}
    ]}"#,
    )
    .think()
    .same(|pty| {
        submit(pty, "try");
        until_shown(pty, "Successful retry.");
        until_idle(pty);
    });
}

#[test]
fn a_failed_turn() {
    Case::new(r#"{"steps":[{"text":"Partial.","error":"permanent fixture failure"}]}"#).same(
        |pty| {
            submit(pty, "fail");
            until_shown(pty, "permanent fixture failure");
            until_idle(pty);
        },
    );
}

#[test]
fn several_turns() {
    Case::new(
        r#"{"window":200000,"steps":[
        {"text":"First answer.","usage":{"input":100,"output":10}},
        {"text":"Second answer.","usage":{"input":150,"output":15,"cache_read":50}},
        {"text":"Third answer.","usage":{"input":250,"output":25}}
    ]}"#,
    )
    .same(|pty| {
        for (input, answer) in [
            ("one", "First answer."),
            ("two", "Second answer."),
            ("three", "Third answer."),
        ] {
            submit(pty, input);
            until_shown(pty, answer);
            until_idle(pty);
        }
    });
}

#[test]
fn a_configured_palette() {
    Case::new(
        r#"{"window":200000,"steps":[
        {"text":"**Answer one** with `code`.","usage":{"input":100,"output":10}},
        {"text":"Answer two.","usage":{"input":200,"output":10}}
    ]}"#,
    )
    .config("version: 1\npalette:\n  turns:\n    user: ['#000000', '#646464']\n    bruh: ['#781e1e', '#1e781e', '#1e1e78']\n")
    .same(|pty| {
        for (input, answer) in [("one", "Answer one"), ("two", "Answer two.")] {
            submit(pty, input);
            until_shown(pty, answer);
            until_idle(pty);
        }
    });
}

#[test]
fn project_instructions() {
    Case::new(&harness::says("Read them."))
        .context("# Project\n\nBe brief.\n")
        .same(|pty| {
            submit(pty, "hi");
            until_shown(pty, "Read them.");
            until_idle(pty);
        });
}

#[test]
fn a_script_with_nested_calls() {
    let script = serde_json::json!({"window":200000, "steps": [
        {"calls": [{"id":"s", "name":"script", "args": serde_json::json!({
            "source":"const out = await bash`echo nested-output`; console.log('logged'); return out.stdout.trim();"
        }).to_string()}]},
        {"text":"Script done."}
    ]})
    .to_string();
    Case::new(&script).same(|pty| {
        submit(pty, "run a script");
        until_shown(pty, "Script done.");
        until_idle(pty);
    });
}

/// A script drawn as its activity rows, then its whole trace in Ctrl-O with
/// the calls past the itemized prefix paged in from the call log: through
/// the store in process, `ListExecutionCalls` on a host (RFC 0036).
#[test]
fn a_script_as_its_activity_and_its_detail() {
    let source = "await write('src/lib.rs', 'pub fn one() -> u32 { 1 }\\n');\nawait write('build.sh', \"echo 'error[E0425]: cannot find value' >&2; exit 101\\n\");\nawait bash`ls src`;\nawait bash`sh build.sh`;\nfor (let i = 0; i < 140; i++) await read('src/lib.rs');\nreturn { ok: true };";
    let script = serde_json::json!({"window":200000, "steps": [
        {"calls": [{"id":"s", "name":"script", "args": serde_json::json!({"source": source}).to_string()}]},
        {"text":"Script done."}
    ]})
    .to_string();
    Case::new(&script)
        .journal(Vec::new())
        .size(100, 40)
        .same(|pty| {
            submit(pty, "run a script");
            until_shown(pty, "Script done.");
            until_idle(pty);
            press(pty, key::CTRL_O);
            pty.until_within(Duration::from_secs(30), |vt| {
                vt.screen().contains("Script detail")
            });
            pty.look("detail");
            press(pty, b"m");
            pty.until_within(Duration::from_secs(30), |vt| {
                !vt.screen().contains("more calls")
            });
            press(pty, b"G");
            pty.until_within(Duration::from_secs(30), |vt| vt.screen().contains("· #144"));
            pty.look("paged");
            press(pty, key::ESC);
            pty.until_within(Duration::from_secs(30), |vt| {
                !vt.screen().contains("Script detail")
            });
        });
}

#[test]
fn local_commands() {
    Case::new(&harness::says("Named.")).same(|pty| {
        submit(pty, ":name parity-check");
        pty.until_within(Duration::from_secs(60), |vt| {
            vt.status().contains("parity-check")
        });
        submit(pty, ":pwd");
        pty.settle();
        submit(pty, ":nonsense");
        pty.settle();
    });
}

#[test]
fn a_live_stream_and_a_running_tool() {
    let script = serde_json::json!({"window":200000, "steps": [
        {"text":"Streaming a reply that is held open.", "chunk": 5,
         "finish_gate": {"entered":"stream-entered", "release":"stream-release"},
         "usage":{"input":100,"output":10}},
        {"calls":[held_bash("t", "tool-entered", "tool-release", "tool-finished")],
         "usage":{"input":150,"output":15}},
        {"text":"All done.", "usage":{"input":200,"output":20}}
    ]})
    .to_string();
    // Wide enough that the running tool's row is not clipped: a running call
    // shows an elapsed time once it has run a second, and whether it has is
    // timing, so it would move where the clip lands in one terminal only.
    Case::new(&script).size(160, 24).same(|pty| {
        submit(pty, "first");
        until_file(pty, "stream-entered");
        pty.until_volatile_within(Duration::from_secs(60), |vt| {
            vt.screen().contains("held open.")
        });
        pty.pump_for(Duration::from_millis(300));
        pty.glance("streaming");
        release("stream-release");
        until_shown(pty, "Streaming a reply that is held open.");
        until_idle(pty);
        submit(pty, "second");
        until_file(pty, "tool-entered");
        // The tool having started is not the terminal having drawn it.
        pty.until_volatile_within(Duration::from_secs(60), |vt| {
            vt.status().contains("TOOLCLL") && vt.screen().contains("touch tool-entered")
        });
        pty.pump_for(Duration::from_millis(300));
        pty.glance("tool running");
        submit(pty, "queued while running");
        pty.until_volatile_within(Duration::from_secs(60), |vt| {
            vt.screen().contains("⇢ queued while running")
        });
        pty.pump_for(Duration::from_millis(300));
        pty.glance("queued");
        release("tool-release");
        until_shown(pty, "All done.");
        until_idle(pty);
    });
}

#[test]
fn interrupting_a_running_tool() {
    Case::new(
        r#"{"window":200000,"steps":[
        {"calls":[{"id":"a","name":"sleep","args":"{\"ms\":10000}"}],"usage":{"input":100,"output":10}},
        {"text":"After the interruption.","usage":{"input":200,"output":20}}
    ]}"#,
    )
    .same(|pty| {
        submit(pty, "start");
        pty.until_volatile_within(Duration::from_secs(60), |vt| {
            vt.screen().contains("sleep ms=10000")
        });
        pty.pump_for(Duration::from_millis(200));
        pty.send(key::ESC);
        until_shown(pty, "interrupted by the user");
        until_idle(pty);
        pty.look("interrupted");
        submit(pty, "again");
        until_shown(pty, "After the interruption.");
        until_idle(pty);
    });
}

#[test]
fn a_collected_background_task() {
    // Held until the test releases it, once the collecting call is running: a
    // timed sleep can finish before or after the rows around it, depending on
    // how fast each terminal's turn happens to go.
    let script = serde_json::json!({"window":200000, "steps": [
        {"calls":[{"id":"bg","name":"bash","args":serde_json::json!({
            "command": "while [ ! -e bg-release ]; do sleep 0.02; done; echo background-finished",
            "background": true
        }).to_string()}],"usage":{"input":100,"output":5}},
        {"calls":[{"id":"collect","name":"tasks","args":"{\"action\":\"collect\"}","future_id_from":"bg"}],"usage":{"input":200,"output":5}},
        {"text":"Verified the result.","usage":{"input":300,"output":5}}
    ]})
    .to_string();
    // Wide enough that the receipt is not cut where its status's width moves it.
    Case::new(&script).size(240, 30).same(|pty| {
        submit(pty, "start and collect");
        pty.until_volatile_within(Duration::from_secs(60), |vt| {
            vt.screen().contains("tasks collect")
        });
        release("bg-release");
        until_shown(pty, "Verified the result.");
        until_idle(pty);
    });
}

#[test]
fn a_background_task_that_wakes_the_idle_agent() {
    // Held until the test releases it, once the agent is idle: a timed sleep
    // can finish while the first turn is still running, and then its
    // notification joins that turn instead of waking the agent.
    let script = serde_json::json!({"window":200000, "steps": [
        {"calls":[{"id":"bg","name":"bash","args":serde_json::json!({
            "command": "while [ ! -e bg-release ]; do sleep 0.02; done; echo background-finished",
            "background": true
        }).to_string()}],"usage":{"input":100,"output":5}},
        {"text":"Started it.","usage":{"input":200,"output":5}},
        {"text":"Saw it finish.","usage":{"input":300,"output":5}}
    ]})
    .to_string();
    Case::new(&script).size(240, 30).same(|pty| {
        submit(pty, "start in the background");
        until_shown(pty, "Started it.");
        until_idle(pty);
        release("bg-release");
        until_shown(pty, "Saw it finish.");
        until_idle(pty);
    });
}

#[test]
fn compaction() {
    Case::new(
        r#"{"window":200000,"steps":[
        {"text":"first answer","usage":{"input":100,"output":10}},
        {"text":"second answer","usage":{"input":200,"output":10}},
        {"text":"checkpoint","usage":{"input":300,"output":10}}
    ]}"#,
    )
    .same(|pty| {
        for (input, answer) in [
            ("first question", "first answer"),
            ("second question", "second answer"),
        ] {
            submit(pty, input);
            until_shown(pty, answer);
            until_idle(pty);
        }
        submit(pty, ":compact");
        until_shown(pty, "compacted history");
        until_idle(pty);
    });
}

#[test]
fn agents() {
    let script = serde_json::json!({"window":200000, "steps": [
        {"calls": [{"id":"create", "name":"script", "args": serde_json::json!({
            "source":"return await agents.spawn({name:'worker'});"
        }).to_string()}], "usage":{"input":100,"output":10}},
        {"text":"Worker created.", "usage":{"input":200,"output":10}},
        {"agent":"worker", "calls": [{"id":"w", "name":"bash", "args": serde_json::json!({
            "command":"echo worker-output"
        }).to_string()}], "usage":{"input":50,"output":5}},
        {"agent":"worker", "text":"The worker answered.", "usage":{"input":60,"output":6}}
    ]})
    .to_string();
    Case::new(&script).same(|pty| {
        submit(pty, "create the worker");
        until_shown(pty, "Worker created.");
        until_idle(pty);
        submit(pty, ":agents");
        pty.until_within(Duration::from_secs(60), |vt| vt.screen().contains("AGENT"));
        pty.look("agents panel");
        pty.send(key::ESC);
        pty.settle();
        submit(pty, ":agent worker");
        until_shown(pty, "viewing worker");
        pty.look("empty worker view");
        submit(pty, "do your work");
        until_shown(pty, "The worker answered.");
        pty.settle();
        pty.look("worker view");
        submit(pty, ":root");
        pty.until_within(Duration::from_secs(60), |vt| {
            !vt.screen().contains("viewing worker") && vt.screen().contains("Worker created.")
        });
    });
}

#[test]
fn panels() {
    let script = r#"{"window":200000,"models":["mock-2"],"efforts":["low","high"],"steps":[
        {"calls":[{"id":"a","name":"bash","args":"{\"command\":\"seq 1 40\"}"}],"usage":{"input":100,"output":10}},
        {"text":"Counted.","usage":{"input":200,"output":20}}
    ]}"#;
    Case::new(script).same(|pty| {
        submit(pty, ":name parity-panels");
        pty.until_within(Duration::from_secs(60), |vt| {
            vt.status().contains("parity-panels")
        });
        submit(pty, "count");
        until_shown(pty, "Counted.");
        until_idle(pty);
        for (label, open, shown) in [
            ("help", ":help", "available commands"),
            ("delivery", ":delivery", "Input delivery"),
            ("diagnostics", ":diagnostics", "Diagnostics"),
            ("outputs", ":outputs", "Tool outputs"),
            ("skills", ":skills", "Skills"),
        ] {
            submit(pty, open);
            pty.until_within(Duration::from_secs(60), |vt| vt.screen().contains(shown));
            pty.look(label);
            press(pty, key::ESC);
            pty.look(&format!("after {label}"));
        }
        pty.send(key::CTRL_P);
        pty.until_within(Duration::from_secs(60), |vt| {
            vt.screen().contains("Choose model")
        });
        pty.look("provider picker");
        pty.send(key::ENTER);
        pty.until_within(Duration::from_secs(60), |vt| vt.screen().contains("mock-2"));
        pty.look("model picker");
        pty.send(key::DOWN);
        pty.send(key::ENTER);
        pty.until_within(Duration::from_secs(60), |vt| {
            vt.screen().contains("effort · mock/mock-2")
        });
        pty.look("effort picker");
        for _ in 0..3 {
            press(pty, key::ESC);
        }
        submit(pty, ":effort");
        pty.until_within(Duration::from_secs(60), |vt| {
            vt.screen().contains("effort: ")
        });
        pty.look("effort");
        pty.send(key::ESC);
        pty.settle();
        pty.send(key::CTRL_S);
        pty.until_within(Duration::from_secs(60), |vt| {
            vt.screen().contains("Resume session")
        });
        pty.look("sessions");
        press(pty, key::ESC);
        let before = pty.vt.screen();
        submit(pty, ":secrets");
        pty.until_within(Duration::from_secs(60), |vt| vt.screen() != before);
        pty.look("secrets");
    });
}

/// Known difference, not yet decided: in process, every settings change is
/// saved as the next startup selection, and the configuration runtime then
/// warns that `selection` needs a restart (the ⚠ badge). Attached saves
/// nothing and has no configuration diagnostics (`docs/specs/daemon.md`);
/// a running daemon reads `selection` only at startup.
#[test]
#[ignore = "known difference: selection saving and configuration diagnostics are in-process only"]
fn choosing_a_model_and_effort() {
    let script = r#"{"window":200000,"models":["mock-2"],"efforts":["low","high"],"steps":[
        {"text":"On the new model.","usage":{"input":100,"output":10}}
    ]}"#;
    Case::new(script).same(|pty| {
        pty.send(key::CTRL_P);
        pty.until_within(Duration::from_secs(60), |vt| {
            vt.screen().contains("Choose model")
        });
        pty.send(key::ENTER);
        pty.until_within(Duration::from_secs(60), |vt| vt.screen().contains("mock-2"));
        pty.send(key::DOWN);
        pty.send(key::ENTER);
        pty.until_within(Duration::from_secs(60), |vt| {
            vt.screen().contains("effort · mock/mock-2")
        });
        pty.send(key::DOWN);
        pty.send(key::ENTER);
        // Not looked at until a turn has printed: whether a frame catches the
        // selection queued while idle is a race in process too.
        pty.until_within(Duration::from_secs(60), |vt| vt.status().contains("mock-2"));
        submit(pty, ":effort high");
        pty.until_within(Duration::from_secs(60), |vt| vt.status().contains("high"));
        submit(pty, "go");
        until_shown(pty, "On the new model.");
        until_idle(pty);
    });
}

#[test]
fn changing_directory() {
    Case::new(&harness::says("Moved.")).same(|pty| {
        std::fs::create_dir_all(Session::directory().join("sub")).unwrap();
        std::fs::write(Session::directory().join("sub/AGENTS.md"), "Sub rules.\n").unwrap();
        submit(pty, ":cd sub");
        pty.until_within(Duration::from_secs(60), |vt| vt.status().contains("sub"));
        pty.look("moved");
        submit(pty, ":pwd");
        pty.settle();
        submit(pty, "where");
        until_shown(pty, "Moved.");
        until_idle(pty);
    });
}

/// The tools whose results have their own presentation, a failing one, and
/// Markdown and reasoning, in one turn.
fn rich_script() -> String {
    serde_json::json!({"window":200000, "steps": [
        {"reasoning":"Plan: write, edit, read, fail.", "calls":[
            {"id":"w","name":"write","args":serde_json::json!({"path":"notes.txt","content":"alpha\nbeta\ngamma\n"}).to_string()}
        ], "usage":{"input":100,"output":10,"reasoning":4}},
        {"calls":[
            {"id":"e","name":"edit","args":serde_json::json!({"path":"notes.txt","old":"beta","new":"BETA and more"}).to_string()}
        ], "usage":{"input":150,"output":12}},
        {"calls":[
            {"id":"r","name":"read","args":serde_json::json!({"path":"notes.txt"}).to_string()},
            {"id":"f","name":"bash","args":serde_json::json!({"command":"sleep 0.5; echo to-stderr >&2; false"}).to_string()}
        ], "usage":{"input":200,"output":14,"cache_read":120}},
        {"text":"## Summary\n\n- wrote `notes.txt`\n- edited **one** line\n\n```text\nalpha\nBETA and more\n```", "usage":{"input":260,"output":30}}
    ]})
    .to_string()
}

/// Long content and short chrome: what wraps on a narrow terminal is the
/// content, not the timing text whose width varies from run to run. No output
/// tokens, so no rate.
fn narrow_script() -> String {
    let long = "This sentence is long enough to wrap on any terminal narrower than eighty columns, twice over.";
    serde_json::json!({"window":200000, "steps": [
        {"reasoning": long, "calls":[
            {"id":"w","name":"write","args":serde_json::json!({"path":"n.txt","content":format!("{long}\nshort\n{long}\n")}).to_string()}
        ], "usage":{"input":100}},
        {"calls":[
            {"id":"r","name":"read","args":serde_json::json!({"path":"n.txt"}).to_string()},
            {"id":"b","name":"bash","args":serde_json::json!({"command":"sleep 0.5; cat n.txt"}).to_string()}
        ], "usage":{"input":150}},
        {"text": format!("## A heading that is itself long enough to wrap\n\n{long} **Bold {long}**\n\n- {long}\n  - {long}\n\n> {long}\n\n```text\n{long}\n```\n\n| column | another column |\n|---|---|\n| {long} | x |\n\nEnd of the narrow answer."), "usage":{"input":200}}
    ]})
    .to_string()
}

fn run_narrow_turn(pty: &mut Run) {
    submit(pty, "do the narrow thing");
    until_shown(pty, "End of the narrow answer.");
    until_idle(pty);
}

fn run_rich_turn(pty: &mut Run) {
    submit(pty, "do the rich thing");
    until_shown(pty, "edited one line");
    until_idle(pty);
}

#[test]
fn a_rich_turn_and_its_rebuild() {
    let script = rich_script();
    Case::new(&script).think().same(|pty| {
        run_rich_turn(pty);
        pty.look("live");
        pty.send(key::CTRL_L);
        pty.settle();
        pty.look("rebuilt");
        submit(pty, ":redraw");
        pty.settle();
    });
}

#[test]
fn a_narrow_terminal() {
    let script = narrow_script();
    Case::new(&script)
        .journal(Vec::new())
        .think()
        .size(56, 18)
        .same(run_narrow_turn);
}

#[test]
fn resizing() {
    let script = narrow_script();
    Case::new(&script).journal(Vec::new()).same(|pty| {
        run_narrow_turn(pty);
        pty.resize_repainted(56, 20);
        pty.until_within(Duration::from_secs(60), |vt| {
            vt.size() == (56, 20) && vt.prompt().is_some()
        });
        pty.look("narrowed");
        pty.resize_repainted(100, 30);
        pty.until_within(Duration::from_secs(60), |vt| {
            vt.size() == (100, 30) && vt.prompt().is_some()
        });
    });
}

/// A journal written by a real in-process session of `script`.
fn journal_of(script: &str, drive: impl Fn(&mut Pty)) -> Vec<u8> {
    let _ = std::fs::remove_dir_all(Session::directory());
    let mut pty = Session::new(script).size(80, 24).session().think().start();
    drive(&mut pty);
    quit(&mut pty);
    let sessions = Session::directory().join(".bruh/sessions");
    let journal = std::fs::read_dir(&sessions)
        .unwrap()
        .filter_map(|entry| Some(entry.ok()?.path()))
        .find(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .expect("a journal");
    std::fs::read(journal).unwrap()
}

#[test]
fn resuming_a_saved_conversation() {
    let journal = journal_of(&rich_script(), |pty| {
        submit(pty, "do the rich thing");
        until_shown(pty, "edited one line");
        until_idle(pty);
    });
    Case::new(&harness::says("Picked up where we left off."))
        .journal(journal.clone())
        .same(|pty| {
            pty.look("resumed");
            submit(pty, "continue");
            until_shown(pty, "Picked up where we left off.");
            until_idle(pty);
        });
    Case::new(r#"{"steps":[]}"#)
        .journal(journal)
        .think()
        .same(|_| {});
}

#[test]
fn agent_notes_and_replies() {
    let script = serde_json::json!({"window":200000, "steps": [
        {"calls": [{"id": "create", "name": "script", "args": serde_json::json!({"source":"agents.spawn({name:'helper', task:'report progress'});"}).to_string()}], "usage":{"input":100,"output":10}},
        {"text": "Root parked.", "usage":{"input":110,"output":10}},
        {"text": "Progress observed.", "usage":{"input":120,"output":10}},
        {"text": "All updates handled.", "usage":{"input":130,"output":10}},
        {"agent": "helper", "delay_ms": 400, "calls": [{"id": "note", "name": "script", "args": serde_json::json!({"source": "return await agents.send('root', 'A **note** from the helper.');"}).to_string()}]},
        {"agent": "helper", "delay_ms": 800, "text": "Verified **reply** from the helper."}
    ]})
    .to_string();
    Case::new(&script).same(|pty| {
        submit(pty, "delegate");
        until_shown(pty, "All updates handled.");
        until_idle(pty);
        pty.pump_for(Duration::from_millis(300));
    });
}

/// A script's calls appear under it as they start and settle, while it runs.
#[test]
fn a_running_script_shows_its_calls() {
    let source = "await write('notes.txt', 'alpha\\nbeta\\ngamma\\n');\nawait edit('notes.txt', 'beta', 'BETA and more');\nconst text = await read.text('notes.txt');\nawait bash`touch started; while [ ! -e release ]; do sleep 0.02; done; echo done`;\nconsole.log(text.length);\nreturn 'ok';";
    let script = serde_json::json!({"window":200000, "steps": [
        {"calls":[{"id":"s","name":"script","args":serde_json::json!({"source":source}).to_string()}],"usage":{"input":100,"output":10}},
        {"text":"Script finished.","usage":{"input":200,"output":20}}
    ]})
    .to_string();
    Case::new(&script).same(|pty| {
        submit(pty, "run the script");
        until_file(pty, "started");
        // Past a second, so every running timer is showing in both.
        pty.pump_for(Duration::from_millis(1500));
        let screen = pty.vt.screen();
        assert!(
            screen.contains("⎿ 4 tool calls") && screen.contains("edit notes.txt"),
            "{screen}"
        );
        pty.glance("running");
        release("release");
        until_shown(pty, "Script finished.");
        until_idle(pty);
    });
}
